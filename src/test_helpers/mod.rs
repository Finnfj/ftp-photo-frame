use anyhow::Result;
use mockall::mock;
use serde::de::DeserializeOwned;
use std::time::Duration;
use syno_api::{
    dto::ApiResponse,
    foto::browse::item::dto::Item,
    foto::browse::item::dto::{Additional, Address, Thumbnail},
};

use crate::http::{self, CookieStore, Jar, MockHttpResponse, Query, StatusCode, Url};

mock! {
    pub HttpClient {}

    impl http::HttpClient for HttpClient {
        type Response = MockHttpResponse;

        fn post<'a>(
            &self,
            url: &str,
            form: &[(&'a str, &'a str)],
            query: Query<'a>,
            header: Option<(&'a str, &'a str)>,
        ) -> Result<MockHttpResponse>;

        fn post_json<'a>(
            &self,
            url: &str,
            query: &[(&'a str, &'a str)],
            json: &serde_json::Value,
        ) -> Result<MockHttpResponse>;

        fn get<'a>(&self, url: &str, query: &[(&'a str, &'a str)]) -> Result<MockHttpResponse>;
    }
}

/// A backend standing in for a real server, for testing [crate::mirror].
///
/// A hand-written fake rather than a mockall mock because [crate::api_client::ApiClient::get_exif]
/// returns a `-> Result<impl Metadata>`, which mockall cannot express. The mocks elsewhere in this
/// crate sit on the transport traits, which have no such return.
///
/// It says the things a mirror has to cope with: the album changed, the listing failed, the
/// transfer came back short, this photo always fails.
pub mod api {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use anyhow::{Result, anyhow, bail};
    use bytes::Bytes;
    use chrono::{DateTime, TimeZone, Utc};

    use crate::{
        api_client::{ApiClient, LoginError, PhotoFacts, SortBy},
        cli::SourceSize,
        metadata::{Location, Metadata},
    };

    /// A real, decodable JPEG, so that the mirror's "did this arrive whole" check sees a photo
    pub const PHOTO: &[u8] = include_bytes!("../../assets/test_loading.jpeg");

    #[derive(Clone, Debug)]
    pub struct FakePhoto {
        pub key: String,
        pub fingerprint: Option<String>,
    }

    impl FakePhoto {
        pub fn new(key: &str) -> Self {
            Self {
                key: key.to_string(),
                fingerprint: Some("v1".to_string()),
            }
        }

        pub fn with_fingerprint(mut self, fingerprint: &str) -> Self {
            self.fingerprint = Some(fingerprint.to_string());
            self
        }
    }

    #[derive(Default)]
    pub struct FakeApiClient {
        album: Mutex<Vec<FakePhoto>>,
        /// Photos whose download comes back as these bytes instead of a whole photo
        broken: Mutex<Vec<(String, Bytes)>>,
        pub listing_fails: AtomicBool,
        /// The server lists the album but every download fails, the way it does when it drops
        /// out part way through a pass
        pub downloads_fail: AtomicBool,
        pub login_fails: AtomicBool,
        pub downloads: AtomicUsize,
        pub listings: AtomicUsize,
    }

    impl FakeApiClient {
        pub fn with_album(keys: &[&str]) -> Self {
            let client = Self::default();
            client.set_album(keys);
            client
        }

        pub fn set_album(&self, keys: &[&str]) {
            *self.album.lock().unwrap() = keys.iter().map(|key| FakePhoto::new(key)).collect();
        }

        pub fn set_photos(&self, photos: Vec<FakePhoto>) {
            *self.album.lock().unwrap() = photos;
        }

        /// Makes one photo come back as something other than a whole image
        pub fn breaks(&self, key: &str, bytes: &'static [u8]) {
            self.broken
                .lock()
                .unwrap()
                .push((key.to_string(), Bytes::from_static(bytes)));
        }

        pub fn downloads(&self) -> usize {
            self.downloads.load(Ordering::Relaxed)
        }

        pub fn listings(&self) -> usize {
            self.listings.load(Ordering::Relaxed)
        }
    }

    pub struct FakeMetadata;

    impl Metadata for FakeMetadata {
        fn date(&self) -> DateTime<Utc> {
            Utc.with_ymd_and_hms(2026, 5, 1, 12, 0, 0).unwrap()
        }

        fn location(&self) -> Location {
            Location::new(Some("Somewhere".to_string()), None)
        }
    }

    impl ApiClient for FakeApiClient {
        type Photo = FakePhoto;

        fn is_logged_in(&self) -> bool {
            !self.login_fails.load(Ordering::Relaxed)
        }

        fn login(&self) -> Result<(), LoginError> {
            if self.login_fails.load(Ordering::Relaxed) {
                Err(LoginError(anyhow!("the server refused the login")))
            } else {
                Ok(())
            }
        }

        fn get_photo_metadata(&self, _: SortBy) -> Result<Vec<Self::Photo>> {
            self.listings.fetch_add(1, Ordering::Relaxed);
            if self.listing_fails.load(Ordering::Relaxed) {
                /* An error, never an empty list. The mirror's deletion policy rests on this
                 * distinction, so the fake has to honour it the way a backend does. */
                bail!("the server did not answer")
            }
            Ok(self.album.lock().unwrap().clone())
        }

        fn get_exif(&self, _: &Self::Photo) -> Result<impl Metadata> {
            Ok(FakeMetadata)
        }

        fn get_photo_bytes(&self, photo: &Self::Photo, _: SourceSize) -> Result<Bytes> {
            self.downloads.fetch_add(1, Ordering::Relaxed);
            if self.downloads_fail.load(Ordering::Relaxed) {
                bail!("the server did not answer")
            }
            if let Some((_, bytes)) = self
                .broken
                .lock()
                .unwrap()
                .iter()
                .find(|(key, _)| *key == photo.key)
            {
                return Ok(bytes.clone());
            }
            if !self
                .album
                .lock()
                .unwrap()
                .iter()
                .any(|known| known.key == photo.key)
            {
                bail!("{} is not in the album any more", photo.key)
            }
            Ok(Bytes::from_static(PHOTO))
        }

        fn photo_facts(&self, photo: &Self::Photo) -> PhotoFacts {
            PhotoFacts {
                key: photo.key.clone(),
                fingerprint: photo.fingerprint.clone(),
            }
        }
    }
}

pub mod rand {
    use crate::rand::Random;
    use std::cell::RefCell;
    use std::ops::Range;

    #[derive(Debug, Default)]
    pub struct FakeRandom {
        random_sequence: RefCell<Vec<u32>>,
        shuffle_swap_sequence: Vec<(usize, usize)>,
    }

    impl FakeRandom {
        pub fn with_random_sequence(self, sequence: Vec<u32>) -> Self {
            self.random_sequence.replace(sequence);
            self.random_sequence.borrow_mut().reverse();
            self
        }

        pub fn with_shuffle_result(mut self, swaps: Vec<(usize, usize)>) -> Self {
            self.shuffle_swap_sequence = swaps;
            self
        }
    }

    impl Random for FakeRandom {
        fn random_range(&self, _: Range<u32>) -> u32 {
            self.random_sequence
                .borrow_mut()
                .pop()
                .expect("should not be empty")
        }

        fn shuffle<T>(&self, slice: &mut [T]) {
            self.shuffle_swap_sequence
                .iter()
                .for_each(|s| slice.swap(s.0, s.1));
        }
    }
}

pub fn fake_sleep(_: Duration) {}

/// When `is_logged_in_to_url` is set to Some value, cookie store will simulate logged in state
pub fn new_cookie_store(is_logged_in_to_url: Option<&str>) -> impl CookieStore {
    let cookie_store = Jar::default();
    if let Some(url) = is_logged_in_to_url {
        cookie_store.add_cookie_str("sharing_id=FakeSharingId", &Url::parse(url).unwrap());
    }
    cookie_store
}

pub fn new_ok_response() -> MockHttpResponse {
    let mut response = MockHttpResponse::new();
    response.expect_status().return_const(StatusCode::OK);
    response
}

pub fn new_success_response_with_json<T: DeserializeOwned + Send + 'static>(
    data: T,
) -> MockHttpResponse {
    let mut response = new_ok_response();
    response.expect_json::<ApiResponse<T>>().return_once(|| {
        Ok(ApiResponse {
            success: true,
            error: None,
            data: Some(data),
        })
    });
    response
}

pub fn new_photo_dto(id: u32, cache_key: &str) -> Item {
    Item {
        id,
        time: 1760788393,
        additional: Some(Additional {
            thumbnail: Some(Thumbnail {
                cache_key: cache_key.to_string(),
                unit_id: id,
            }),
            address: Some(Address {
                city: "Copenhagen".to_string(),
                country: "Denmark".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub fn is_login_form(form: &[(&str, &str)], sharing_id: &str) -> bool {
    form.eq(&[
        ("api", "SYNO.Core.Sharing.Login"),
        ("method", "login"),
        ("version", "1"),
        ("sharing_id", sharing_id),
        ("password", ""),
    ])
}

pub fn is_list_form(form: &[(&str, &str)]) -> bool {
    form.eq(&[
        ("api", syno_api::foto::browse::item::API),
        ("method", "list"),
        ("version", "4"),
        ("additional", "[\"thumbnail\", \"address\"]"),
        ("offset", "0"),
        ("limit", "5000"),
        ("sort_by", "takentime"),
        ("sort_direction", "asc"),
    ])
}

pub fn is_get_photo_form(
    form: &[(&str, &str)],
    sharing_id: &str,
    photo_id: &str,
    cache_key: &str,
    size: &str,
) -> bool {
    form.eq(&[
        ("type", "unit"),
        ("id", photo_id),
        ("cache_key", cache_key),
        ("_sharing_id", sharing_id),
        ("size", size),
    ])
}

/// Photos that say which way up they are meant to be shown, for testing that everything honours
/// their orientation.
///
/// Built rather than stored, so no binary fixture enters the repo. The sensor pixels are 64x32,
/// red in their top-left quarter and blue everywhere else, so which corner ends up red says how
/// the photo was turned, and the edges say whether it was turned sideways.
pub mod oriented {
    use image::{
        DynamicImage, GenericImageView, ImageEncoder, Rgb, RgbImage, codecs::jpeg::JpegEncoder,
    };

    /// The size of the pixels as stored, before any orientation is applied
    pub const SENSOR: (u32, u32) = (64, 32);

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Corner {
        TopLeft,
        TopRight,
        BottomLeft,
        BottomRight,
    }

    /// A JPEG whose EXIF Orientation tag holds `orientation`, or that has no EXIF at all
    pub fn jpeg(orientation: Option<u16>) -> Vec<u8> {
        let (width, height) = SENSOR;
        let pixels = RgbImage::from_fn(width, height, |x, y| {
            if x < width / 2 && y < height / 2 {
                Rgb([255, 0, 0])
            } else {
                Rgb([0, 0, 255])
            }
        });
        let mut bytes = vec![];
        let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 95);
        if let Some(orientation) = orientation {
            encoder
                .set_exif_metadata(exif_with_orientation(orientation))
                .expect("a JPEG can carry EXIF");
        }
        encoder
            .encode_image(&pixels)
            .expect("the fixture has to encode");
        bytes
    }

    /// A TIFF structure with a single tag in IFD0: Orientation, a SHORT
    fn exif_with_orientation(orientation: u16) -> Vec<u8> {
        let mut tiff = b"MM\x00\x2a".to_vec();
        tiff.extend_from_slice(&8u32.to_be_bytes());
        tiff.extend_from_slice(&1u16.to_be_bytes());
        tiff.extend_from_slice(&0x0112u16.to_be_bytes());
        tiff.extend_from_slice(&3u16.to_be_bytes()); /* SHORT */
        tiff.extend_from_slice(&1u32.to_be_bytes());
        tiff.extend_from_slice(&orientation.to_be_bytes());
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&0u32.to_be_bytes());
        tiff
    }

    /// The corner the red quarter ended up in. Looked for a little way in from each corner, so
    /// that the blur of JPEG and of scaling at the edges does not decide it.
    pub fn red_corner(image: &DynamicImage) -> Corner {
        let (width, height) = image.dimensions();
        let (inset_x, inset_y) = (width / 8, height / 8);
        let (left, right) = (inset_x, width - 1 - inset_x);
        let (top, bottom) = (inset_y, height - 1 - inset_y);
        let red = [
            (Corner::TopLeft, (left, top)),
            (Corner::TopRight, (right, top)),
            (Corner::BottomLeft, (left, bottom)),
            (Corner::BottomRight, (right, bottom)),
        ]
        .into_iter()
        .filter(|(_, (x, y))| {
            let [r, _, b, _] = image.get_pixel(*x, *y).0;
            r > 128 && b < 128
        })
        .map(|(corner, _)| corner)
        .collect::<Vec<_>>();
        assert_eq!(
            red.len(),
            1,
            "exactly one corner should be red, got {red:?}"
        );
        red[0]
    }

    /// The pixels exactly as stored, with no orientation applied: what a decoder that ignores the
    /// tag would show
    pub fn as_stored(bytes: &[u8]) -> DynamicImage {
        image::load_from_memory(bytes).expect("it has to be an image")
    }

    /// The orientation the bytes carry, as the `image` crate reads it, without decoding the pixels
    pub fn tag_of(bytes: &[u8]) -> image::metadata::Orientation {
        use image::ImageDecoder as _;
        image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .expect("in-memory reads do not fail")
            .into_decoder()
            .expect("it has to be an image")
            .orientation()
            .expect("the orientation has to be readable")
    }
}
