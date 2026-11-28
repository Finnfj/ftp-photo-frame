use std::{
    fmt,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

#[cfg(test)]
use crate::test_helpers::fake_sleep as thread_sleep;
#[cfg(not(test))]
use std::thread::sleep as thread_sleep;

use anyhow::{Result, bail};
use bytes::Bytes;
use chrono::Locale;

use crate::{
    api_client::{ApiClient, PhotoNotFound},
    cli::{Order, SourceSize},
    diagnostics::Diagnostics,
    metadata::Metadata,
    rand::Random,
};

/// Tells the slideshow that what it is showing has changed on the server.
///
/// The display sequence is otherwise only rebuilt once it has run out, which for a large album is
/// hours. A photo uploaded from the web app has to appear long before that, or uploading it was
/// pointless.
#[derive(Clone, Debug, Default)]
pub struct Refresh(Arc<AtomicBool>);

impl Refresh {
    /// Asks for the sequence to be rebuilt from a fresh listing. Only the web app changes the
    /// album, so without it there is nothing to ask for.
    #[cfg(any(feature = "web", test))]
    pub fn request(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// True at most once per [Refresh::request], so that one change rebuilds the sequence once
    pub fn take(&self) -> bool {
        self.0.swap(false, Ordering::Relaxed)
    }
}

/// The album has no photos in it at all.
///
/// On its own this is fatal, and deliberately so: a share link pointing at the wrong place is a
/// mistake worth reporting straight away rather than leaving somebody in front of a blank frame.
/// It is only survivable while the web app is running, because only then is there a way to put a
/// photo back without walking over to the machine.
#[derive(Debug)]
pub struct AlbumEmpty;

impl fmt::Display for AlbumEmpty {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Album is empty")
    }
}

impl std::error::Error for AlbumEmpty {}

/// Holds the slideshow state and queries API to fetch photos.
#[derive(Debug)]
pub struct Slideshow<A: ApiClient, R> {
    api_client: A,
    random: R,
    /// Album photos' metadata in reverse order (so we can pop them off easily)
    photo_display_sequence: Vec<A::Photo>,
    order: Order,
    random_start: bool,
    source_size: SourceSize,
    /// Defines formatting of date for info box
    locale: Locale,
    format: String,
    /// [None] unless the web app is running, as it is the only thing that changes the album
    refresh: Option<Refresh>,
    /// Keeps the "album is empty" warning to one line per spell of emptiness rather than one per
    /// second for as long as it lasts
    waiting_for_a_photo: bool,
    /// [None] when nothing is collecting diagnostics, which is every build without the web app
    diagnostics: Option<Arc<Diagnostics>>,
}

impl<A: ApiClient, R: Random> Slideshow<A, R> {
    pub fn new(api_client: A, random: R, locale: Locale, format: Option<&str>) -> Self {
        Self {
            api_client,
            random,
            photo_display_sequence: vec![],
            order: Order::ByDate,
            random_start: false,
            source_size: SourceSize::L,
            locale,
            format: format.unwrap_or("%x").to_string(),
            refresh: None,
            waiting_for_a_photo: false,
            diagnostics: None,
        }
    }

    pub const fn with_ordering(mut self, order: Order) -> Self {
        self.order = order;
        self
    }

    pub const fn with_random_start(mut self, random_start: bool) -> Self {
        self.random_start = random_start;
        self
    }

    pub const fn with_source_size(mut self, size: SourceSize) -> Self {
        self.source_size = size;
        self
    }

    pub fn with_refresh(mut self, refresh: Option<Refresh>) -> Self {
        self.refresh = refresh;
        self
    }

    pub fn with_diagnostics(mut self, diagnostics: Option<Arc<Diagnostics>>) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    /// Hands the backend the time the fetcher spends waiting for the display. See
    /// [ApiClient::work_while_idle].
    pub fn work_while_idle(&self) -> bool {
        self.api_client.work_while_idle()
    }

    pub fn get_next_photo(&mut self) -> Result<BytesPhoto> {
        const LOOP_SLEEP_DURATION: Duration = Duration::from_secs(1);
        /* One second is right for a photo that vanished mid-round, where the next entry of the
         * sequence is very likely still there. It is far too eager for an empty album, which can
         * last all night and costs a full recursive listing over FTP on every attempt. Ten
         * seconds is still faster than anyone gets from uploading a photo to looking at a frame. */
        const EMPTY_ALBUM_POLL: Duration = Duration::from_secs(10);
        /* Loop here prevents display of error screen when the photo has simply been removed from
         * the album since we fetched its metadata. */
        loop {
            if self.refresh.as_ref().is_some_and(Refresh::take) {
                /* What is left of the sequence predates the change, so it is dropped and rebuilt
                 * from a fresh listing. This restarts the round, which is the point: the photo
                 * somebody just uploaded should show up now rather than in a few hours. */
                log::info!("The album changed, rebuilding the display sequence");
                self.photo_display_sequence.clear();
            }
            if self.slideshow_ended() {
                match self.initialize() {
                    Ok(()) => {
                        self.waiting_for_a_photo = false;
                        self.report_album();
                    }
                    Err(error) if self.can_wait_for_a_photo(&error) => {
                        if !self.waiting_for_a_photo {
                            log::warn!("{error}, waiting for the web app to be used to add one");
                            self.waiting_for_a_photo = true;
                            self.report_album();
                        }
                        /* Whatever was on screen stays there */
                        thread_sleep(EMPTY_ALBUM_POLL);
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }

            let photo = self
                .photo_display_sequence
                .pop()
                .expect("photos should not be empty");
            let photo_bytes_result = self.api_client.get_photo_bytes(&photo, self.source_size);
            match photo_bytes_result {
                Err(error) if photo_removed(&error) => {
                    log::warn!("{error}");
                    /* Save on CPU and request flooding */
                    thread_sleep(LOOP_SLEEP_DURATION);
                    continue;
                }
                _ => {
                    break Ok(BytesPhoto {
                        bytes: photo_bytes_result?,
                        info: self.get_photo_info_from_exif(&photo),
                        key: self.api_client.photo_facts(&photo).key,
                        file: self.api_client.shareable_file(&photo),
                    });
                }
            }
        }
    }

    const fn slideshow_ended(&self) -> bool {
        self.photo_display_sequence.is_empty()
    }

    fn report_album(&self) {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.album(self.photo_display_sequence.len(), self.waiting_for_a_photo);
        }
    }

    /// An empty album is only something to sit out while the web app is running: it is the only
    /// way a photo can arrive, so without it waiting would be waiting forever.
    fn can_wait_for_a_photo(&self, error: &anyhow::Error) -> bool {
        self.refresh.is_some() && error.is::<AlbumEmpty>()
    }

    fn initialize(&mut self) -> Result<()> {
        assert!(
            self.photo_display_sequence.is_empty(),
            "already initialized"
        );
        let photos = self.api_client.get_photo_metadata(self.order.into())?;
        if photos.is_empty() {
            bail!(AlbumEmpty);
        }
        let item_count = photos.len();
        self.photo_display_sequence.reserve(item_count);
        match self.order {
            Order::ByDate | Order::ByName if self.random_start => {
                self.photo_display_sequence.extend(
                    photos
                        .into_iter()
                        .skip(self.random.random_range(0..item_count as u32) as usize)
                        .rev(),
                );
                /* RandomStart is only used when slideshow starts, and afterward continues in normal
                 * order */
                self.random_start = false;
            }
            Order::ByDate | Order::ByName => {
                self.photo_display_sequence.extend(photos.into_iter().rev())
            }
            Order::ByDateDescending | Order::ByNameDescending => {
                self.photo_display_sequence.extend(photos)
            }
            Order::Random => {
                self.photo_display_sequence.extend(photos);
                self.random.shuffle(&mut self.photo_display_sequence);
            }
        }
        Ok(())
    }

    fn get_photo_info_from_exif(&self, photo: &A::Photo) -> String {
        self.api_client
            .get_exif(photo)
            .map(|p| p.try_format_as_localized_string(self.locale, &self.format))
            .map_err(|e| log::error!("{e}"))
            .unwrap_or("".to_string())
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct BytesPhoto {
    pub bytes: Bytes,

    /// Photo shooting info to display on the screen, e.g. "10/18/25 Copenhagen, Denmark"
    pub info: String,

    /// Which photo this is, as the backend names it. Carried to the display so that what is on
    /// screen can be told by name rather than as "a photo".
    pub key: String,

    /// A file holding it the way it is shown, small enough to hand on, when there is one. See
    /// [ApiClient::shareable_file].
    pub file: Option<PathBuf>,
}

/// Photo has been removed since we fetched its metadata, try next one.
fn photo_removed(error: &anyhow::Error) -> bool {
    error.is::<PhotoNotFound>()
}

/// These tests cover both `slideshow` and `api_client::syno_client` modules
#[cfg(test)]
mod tests {
    use super::*;

    use mockall::predicate::eq;
    use syno_api::dto::List;

    use crate::{
        api_client::{
            ftp_client::{FtpApiClient, FtpPhoto},
            syno_client::SynoApiClient,
        },
        ftp::{DirEntry, EntryKind, InvalidFtpResponse, MockFtpTransport},
        http::{CookieStore, HttpClient, Jar, MockHttpResponse, StatusCode, Url},
        test_helpers::rand::FakeRandom,
        test_helpers::{self, MockHttpClient},
    };

    #[test]
    fn when_default_order_then_get_next_photo_fetches_first_photo() {
        /* Arrange */
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        const EXPECTED_API_URL: &str = "http://fake.dsm.addr/aa/sharing/webapi/entry.cgi";
        const EXPECTED_THUMBNAIL_API_URL: &str =
            "http://fake.dsm.addr/synofoto/api/v2/p/Thumbnail/get";
        let mut client_mock = MockHttpClient::new();
        const FIRST_PHOTO_ID: u32 = 1;
        const FIRST_PHOTO_CACHE_KEY: &str = "photo1";
        client_mock
            .expect_post()
            .withf(|url, form, query, header| {
                url == EXPECTED_API_URL
                    && test_helpers::is_list_form(form)
                    && query.is_empty()
                    && *header == Some(("X-SYNO-SHARING", "FakeSharingId"))
            })
            .return_once(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(FIRST_PHOTO_ID, FIRST_PHOTO_CACHE_KEY),
                        test_helpers::new_photo_dto(2, "photo2"),
                        test_helpers::new_photo_dto(3, "photo3"),
                    ],
                }))
            });
        client_mock
            .expect_get()
            .withf(|url, query| {
                url == EXPECTED_THUMBNAIL_API_URL
                    && test_helpers::is_get_photo_form(
                        query,
                        "FakeSharingId",
                        &FIRST_PHOTO_ID.to_string(),
                        FIRST_PHOTO_CACHE_KEY,
                        "xl",
                    )
            })
            .return_once(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[42, 1, 255, 50])));
                Ok(get_photo_response)
            });
        let cookie_store = Jar::default();
        let mut slideshow = new_syno_slideshow(
            &client_mock,
            FakeRandom::default(),
            &cookie_store,
            SHARE_LINK,
        );

        /* Act */
        let result = slideshow.get_next_photo();

        /* Assert */
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            BytesPhoto {
                bytes: Bytes::from_static(&[42, 1, 255, 50]),
                info: "10/18/25 Copenhagen, Denmark".to_string(),
                key: "1".to_string(),
                file: None,
            }
        );

        let expected_remaining_display_sequence = [
            test_helpers::new_photo_dto(3, "photo3"),
            test_helpers::new_photo_dto(2, "photo2"),
        ];
        assert_eq!(
            slideshow.photo_display_sequence,
            expected_remaining_display_sequence
        );

        client_mock.checkpoint();
    }

    #[test]
    fn when_desc_order_then_get_next_photo_fetches_last_photo() {
        /* Arrange */
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        const EXPECTED_API_URL: &str = "http://fake.dsm.addr/aa/sharing/webapi/entry.cgi";
        const EXPECTED_THUMBNAIL_API_URL: &str =
            "http://fake.dsm.addr/synofoto/api/v2/p/Thumbnail/get";
        let mut client_mock = MockHttpClient::new();
        const LAST_PHOTO_ID: u32 = 1;
        const LAST_PHOTO_CACHE_KEY: &str = "photo1";
        client_mock
            .expect_post()
            .withf(|url, form, query, header| {
                url == EXPECTED_API_URL
                    && test_helpers::is_list_form(form)
                    && query.is_empty()
                    && *header == Some(("X-SYNO-SHARING", "FakeSharingId"))
            })
            .return_once(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(1, "photo1"),
                        test_helpers::new_photo_dto(2, "photo2"),
                        test_helpers::new_photo_dto(LAST_PHOTO_ID, LAST_PHOTO_CACHE_KEY),
                    ],
                }))
            });
        client_mock
            .expect_get()
            .withf(|url, query| {
                url == EXPECTED_THUMBNAIL_API_URL
                    && test_helpers::is_get_photo_form(
                        query,
                        "FakeSharingId",
                        &LAST_PHOTO_ID.to_string(),
                        LAST_PHOTO_CACHE_KEY,
                        "xl",
                    )
            })
            .return_once(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[42, 1, 255, 50])));
                Ok(get_photo_response)
            });
        let cookie_store = Jar::default();
        let mut slideshow = new_syno_slideshow(
            &client_mock,
            FakeRandom::default(),
            &cookie_store,
            SHARE_LINK,
        )
        .with_ordering(Order::ByDateDescending);

        /* Act */
        let result = slideshow.get_next_photo();

        /* Assert */
        assert!(result.is_ok());
        assert_eq!(
            result.unwrap(),
            BytesPhoto {
                bytes: Bytes::from_static(&[42, 1, 255, 50]),
                info: "10/18/25 Copenhagen, Denmark".to_string(),
                key: "1".to_string(),
                file: None,
            }
        );

        let expected_remaining_display_sequence = [
            test_helpers::new_photo_dto(1, "photo1"),
            test_helpers::new_photo_dto(2, "photo2"),
        ];
        assert_eq!(
            slideshow.photo_display_sequence,
            expected_remaining_display_sequence
        );

        client_mock.checkpoint();
    }

    #[test]
    fn when_random_start_then_get_next_photo_fetches_random_photo() {
        /* Arrange */
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        let mut client_mock = MockHttpClient::new();
        const FAKE_RANDOM_NUMBER: u32 = 2;
        const RANDOM_PHOTO_ID: u32 = 43;
        const RANDOM_PHOTO_CACHE_KEY: &str = "photo43";
        client_mock
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_list_form(form))
            .return_once(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(1, "photo1"),
                        test_helpers::new_photo_dto(2, "photo2"),
                        test_helpers::new_photo_dto(RANDOM_PHOTO_ID, RANDOM_PHOTO_CACHE_KEY),
                    ],
                }))
            });
        client_mock
            .expect_get()
            .withf(|_, query| {
                test_helpers::is_get_photo_form(
                    query,
                    "FakeSharingId",
                    &RANDOM_PHOTO_ID.to_string(),
                    RANDOM_PHOTO_CACHE_KEY,
                    "xl",
                )
            })
            .return_once(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[42, 1, 255, 50])));
                Ok(get_photo_response)
            });

        let random_mock = FakeRandom::default().with_random_sequence(vec![FAKE_RANDOM_NUMBER]);
        let cookie_store = Jar::default();
        let mut slideshow =
            new_syno_slideshow(&client_mock, random_mock, &cookie_store, SHARE_LINK)
                .with_random_start(true);

        /* Act */
        let result = slideshow.get_next_photo();

        /* Assert */
        assert!(result.is_ok());
        client_mock.checkpoint();
    }

    #[test]
    fn when_source_size_specified_then_get_next_photo_fetches_photo_of_specific_size() {
        test_case(SourceSize::S, "sm");
        test_case(SourceSize::M, "m");
        test_case(SourceSize::L, "xl");

        fn test_case(source_size: SourceSize, expected_size_param: &'static str) {
            /* Arrange */
            const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
            let mut client_mock = MockHttpClient::new();
            client_mock
                .expect_post()
                .withf(|_, form, _, _| test_helpers::is_list_form(form))
                .return_once(|_, _, _, _| {
                    Ok(test_helpers::new_success_response_with_json(List {
                        list: vec![test_helpers::new_photo_dto(43, "photo43")],
                    }))
                });
            client_mock
                .expect_get()
                .withf(move |_, query| {
                    test_helpers::is_get_photo_form(
                        query,
                        "FakeSharingId",
                        "43",
                        "photo43",
                        expected_size_param,
                    )
                })
                .return_once(|_, _| {
                    let mut get_photo_response = test_helpers::new_ok_response();
                    get_photo_response
                        .expect_bytes()
                        .return_once(|| Ok(Bytes::from_static(&[42, 1, 255, 50])));
                    Ok(get_photo_response)
                });
            let cookie_store = Jar::default();
            let mut slideshow = new_syno_slideshow(
                &client_mock,
                FakeRandom::default(),
                &cookie_store,
                SHARE_LINK,
            )
            .with_source_size(source_size);

            /* Act */
            let result = slideshow.get_next_photo();

            /* Assert */
            assert!(result.is_ok());
            client_mock.checkpoint();
        }
    }

    #[test]
    fn get_next_photo_advances_to_next_photo() {
        /* Arrange */
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        const EXPECTED_API_URL: &str = "http://fake.dsm.addr/aa/sharing/webapi/entry.cgi";
        const NEXT_PHOTO_ID: u32 = 3;
        const NEXT_PHOTO_CACHE_KEY: &str = "photo3";
        let mut client_mock = MockHttpClient::new();
        client_mock
            .expect_get()
            .withf(|url, query| {
                url == "http://fake.dsm.addr/synofoto/api/v2/p/Thumbnail/get"
                    && test_helpers::is_get_photo_form(
                        query,
                        "FakeSharingId",
                        &NEXT_PHOTO_ID.to_string(),
                        NEXT_PHOTO_CACHE_KEY,
                        "xl",
                    )
            })
            .return_once(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[])));
                Ok(get_photo_response)
            });
        let cookie_store = logged_in_cookie_store(EXPECTED_API_URL);
        let mut slideshow = new_syno_slideshow(
            &client_mock,
            FakeRandom::default(),
            &cookie_store,
            SHARE_LINK,
        );
        slideshow.photo_display_sequence = vec![
            test_helpers::new_photo_dto(1, "photo1"),
            test_helpers::new_photo_dto(NEXT_PHOTO_ID, NEXT_PHOTO_CACHE_KEY),
        ];

        /* Act */
        let result = slideshow.get_next_photo();

        /* Assert */
        assert!(result.is_ok());
        assert_eq!(
            slideshow.photo_display_sequence,
            vec![test_helpers::new_photo_dto(1, "photo1")]
        );
    }

    #[test]
    fn get_next_photo_skips_the_photo_when_cached_dto_is_not_found_because_photo_was_removed_from_album()
     {
        /* Arrange */
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        const EXPECTED_API_URL: &str = "http://fake.dsm.addr/aa/sharing/webapi/entry.cgi";
        const MISSING_PHOTO_ID: u32 = 1;
        const MISSING_PHOTO_CACHE_KEY: &str = "missing_photo";
        let mut client_mock = MockHttpClient::new();
        client_mock
            .expect_get()
            .withf(|_, query| {
                test_helpers::is_get_photo_form(
                    query,
                    "FakeSharingId",
                    &MISSING_PHOTO_ID.to_string(),
                    MISSING_PHOTO_CACHE_KEY,
                    "xl",
                )
            })
            .return_once(|_, _| {
                let mut not_found_response = MockHttpResponse::new();
                not_found_response
                    .expect_status()
                    .returning(|| StatusCode::NOT_FOUND);
                Ok(not_found_response)
            });
        const NEXT_PHOTO_ID: u32 = 2;
        const NEXT_PHOTO_CACHE_KEY: &str = "photo2";
        client_mock
            .expect_get()
            .withf(|_, query| {
                test_helpers::is_get_photo_form(
                    query,
                    "FakeSharingId",
                    &NEXT_PHOTO_ID.to_string(),
                    NEXT_PHOTO_CACHE_KEY,
                    "xl",
                )
            })
            .return_once(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[])));
                Ok(get_photo_response)
            });

        const NEXT_NEXT_PHOTO_ID: u32 = 3;
        const NEXT_NEXT_PHOTO_CACHE_KEY: &str = "photo3";
        let cookie_store = logged_in_cookie_store(EXPECTED_API_URL);
        let mut slideshow = new_syno_slideshow(
            &client_mock,
            FakeRandom::default(),
            &cookie_store,
            SHARE_LINK,
        );
        slideshow.photo_display_sequence = vec![
            test_helpers::new_photo_dto(NEXT_NEXT_PHOTO_ID, NEXT_NEXT_PHOTO_CACHE_KEY),
            test_helpers::new_photo_dto(NEXT_PHOTO_ID, NEXT_PHOTO_CACHE_KEY),
            test_helpers::new_photo_dto(MISSING_PHOTO_ID, MISSING_PHOTO_CACHE_KEY),
        ];

        /* Act */
        let result = slideshow.get_next_photo();

        /* Assert */
        assert!(result.is_ok());
        assert_eq!(
            slideshow.photo_display_sequence,
            vec![test_helpers::new_photo_dto(
                NEXT_NEXT_PHOTO_ID,
                NEXT_NEXT_PHOTO_CACHE_KEY,
            )]
        );
    }

    #[test]
    fn when_random_order_then_photo_display_sequence_is_shuffled() {
        /* Arrange */
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        let mut client_mock = MockHttpClient::new();
        client_mock
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_list_form(form))
            .return_once(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(0, "photo0"),
                        test_helpers::new_photo_dto(1, "photo1"),
                        test_helpers::new_photo_dto(2, "photo2"),
                        test_helpers::new_photo_dto(3, "photo3"),
                        test_helpers::new_photo_dto(4, "photo4"),
                    ],
                }))
            });
        client_mock
            .expect_get()
            .withf(|_, query| {
                test_helpers::is_get_photo_form(query, "FakeSharingId", "1", "photo1", "xl")
            })
            .return_once(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[42, 1, 255, 50])));
                Ok(get_photo_response)
            });

        let random_mock = FakeRandom::default().with_shuffle_result(vec![
            (0, 3), /* 3 1 2 0 4 */
            (1, 4), /* 3 4 2 0 1 */
        ]);

        let cookie_store = Jar::default();
        let mut slideshow =
            new_syno_slideshow(&client_mock, random_mock, &cookie_store, SHARE_LINK)
                .with_ordering(Order::Random);

        /* Act */
        let result = slideshow.get_next_photo();

        assert!(result.is_ok());
        assert_eq!(
            slideshow.photo_display_sequence,
            vec![
                test_helpers::new_photo_dto(3, "photo3"),
                test_helpers::new_photo_dto(4, "photo4"),
                test_helpers::new_photo_dto(2, "photo2"),
                test_helpers::new_photo_dto(0, "photo0"),
                // photo1 popped
            ]
        );
    }

    /// Tests that when photos were removed, slideshow gets re-initialized when reaching the end of the album
    #[test]
    fn get_next_photo_reinitializes_when_display_sequence_is_empty() {
        /* Arrange */
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        const EXPECTED_API_URL: &str = "http://fake.dsm.addr/aa/sharing/webapi/entry.cgi";
        let mut client_mock = MockHttpClient::new();

        const FIRST_PHOTO_ID: u32 = 1;
        const SECOND_PHOTO_ID: u32 = 1;
        const FIRST_PHOTO_CACHE_KEY: &str = "photo1";
        const SECOND_PHOTO_CACHE_KEY: &str = "photo1";
        client_mock
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_list_form(form))
            .return_once(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(FIRST_PHOTO_ID, FIRST_PHOTO_CACHE_KEY),
                        test_helpers::new_photo_dto(SECOND_PHOTO_ID, SECOND_PHOTO_CACHE_KEY),
                    ],
                }))
            });
        client_mock
            .expect_get()
            .withf(|_, query| {
                test_helpers::is_get_photo_form(
                    query,
                    "FakeSharingId",
                    &FIRST_PHOTO_ID.to_string(),
                    FIRST_PHOTO_CACHE_KEY,
                    "xl",
                )
            })
            .return_once(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[])));
                Ok(get_photo_response)
            });
        let cookie_store = logged_in_cookie_store(EXPECTED_API_URL);
        let mut slideshow = new_syno_slideshow(
            &client_mock,
            FakeRandom::default(),
            &cookie_store,
            SHARE_LINK,
        );
        slideshow.photo_display_sequence = vec![];

        /* Act */
        let result = slideshow.get_next_photo();

        /* Assert */
        assert!(result.is_ok());
        assert_eq!(
            slideshow.photo_display_sequence,
            vec![test_helpers::new_photo_dto(
                SECOND_PHOTO_ID,
                SECOND_PHOTO_CACHE_KEY,
            )]
        );
    }

    /// The FTP backend reaches [Slideshow] through the same [ApiClient] interface, but reports a
    /// missing photo through the FTP protocol rather than a HTTP status code
    #[test]
    fn get_next_photo_fetches_the_first_ftp_photo() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_size().returning(|_| Ok(None));
        transport
            .expect_retrieve()
            .with(eq("/Photos/a.jpg"))
            .return_once(|_| Ok(Bytes::from_static(&[42, 1, 255, 50])));
        let mut slideshow = new_ftp_slideshow(transport, FakeRandom::default());
        slideshow.photo_display_sequence = vec![new_ftp_photo("b.jpg"), new_ftp_photo("a.jpg")];

        let result = slideshow.get_next_photo();

        assert_eq!(
            result.unwrap(),
            BytesPhoto {
                bytes: Bytes::from_static(&[42, 1, 255, 50]),
                info: "".to_string(),
                key: "a.jpg".to_string(),
                file: None,
            }
        );
        assert_eq!(
            slideshow.photo_display_sequence,
            vec![new_ftp_photo("b.jpg")]
        );
    }

    #[test]
    fn get_next_photo_skips_the_ftp_photo_when_it_was_removed_from_the_directory() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_size().returning(|_| Ok(None));
        transport
            .expect_retrieve()
            .with(eq("/Photos/missing.jpg"))
            .return_once(|_| {
                Err(anyhow::anyhow!(InvalidFtpResponse {
                    status: suppaftp::Status::FileUnavailable,
                    message: "No such file or directory".to_string(),
                }))
            });
        transport
            .expect_retrieve()
            .with(eq("/Photos/next.jpg"))
            .return_once(|_| Ok(Bytes::from_static(&[42])));
        let mut slideshow = new_ftp_slideshow(transport, FakeRandom::default());
        slideshow.photo_display_sequence = vec![
            new_ftp_photo("after_next.jpg"),
            new_ftp_photo("next.jpg"),
            new_ftp_photo("missing.jpg"),
        ];

        let result = slideshow.get_next_photo();

        assert_eq!(result.unwrap().bytes, Bytes::from_static(&[42]));
        assert_eq!(
            slideshow.photo_display_sequence,
            vec![new_ftp_photo("after_next.jpg")],
            "the missing photo must be skipped rather than displayed as an error"
        );
    }

    /// Without this, a photo uploaded through the web app would only be shown once the current
    /// round has run out, which for a large album is hours away
    #[test]
    fn get_next_photo_rebuilds_the_sequence_when_a_refresh_was_requested() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_size().returning(|_| Ok(None));
        transport.expect_list_dir().return_once(|_| {
            Ok(vec![DirEntry {
                name: "uploaded.jpg".to_string(),
                kind: EntryKind::File,
                modified: None,
                size: None,
            }])
        });
        transport
            .expect_retrieve()
            .with(eq("/Photos/uploaded.jpg"))
            .return_once(|_| Ok(Bytes::from_static(&[42])));
        let refresh = Refresh::default();
        let mut slideshow =
            new_ftp_slideshow(transport, FakeRandom::default()).with_refresh(Some(refresh.clone()));
        slideshow.photo_display_sequence = vec![new_ftp_photo("stale.jpg")];

        refresh.request();
        let result = slideshow.get_next_photo();

        assert_eq!(
            result.unwrap().bytes,
            Bytes::from_static(&[42]),
            "the photo left over from before the change must not be displayed"
        );
    }

    #[test]
    fn get_next_photo_rebuilds_the_sequence_only_once_per_change() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_size().returning(|_| Ok(None));
        transport
            .expect_list_dir()
            /* A second listing would mean the request was not cleared, and the slideshow would
             * restart its round for every single photo */
            .times(1)
            .return_once(|_| {
                Ok(vec![
                    DirEntry {
                        name: "a.jpg".to_string(),
                        kind: EntryKind::File,
                        modified: None,
                        size: None,
                    },
                    DirEntry {
                        name: "b.jpg".to_string(),
                        kind: EntryKind::File,
                        modified: None,
                        size: None,
                    },
                ])
            });
        transport
            .expect_retrieve()
            .returning(|_| Ok(Bytes::from_static(&[42])));
        let refresh = Refresh::default();
        let mut slideshow =
            new_ftp_slideshow(transport, FakeRandom::default()).with_refresh(Some(refresh.clone()));

        refresh.request();
        slideshow.get_next_photo().unwrap();
        slideshow.get_next_photo().unwrap();
    }

    /// Deleting the last photo through the web app used to take the slideshow thread down with
    /// it, which is a hard failure reached by an ordinary action
    #[test]
    fn get_next_photo_waits_while_the_album_is_empty_and_the_web_app_can_fill_it() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_size().returning(|_| Ok(None));
        transport
            .expect_list_dir()
            .times(1)
            .return_once(|_| Ok(vec![]));
        transport.expect_list_dir().times(1).return_once(|_| {
            Ok(vec![DirEntry {
                name: "late.jpg".to_string(),
                kind: EntryKind::File,
                modified: None,
                size: None,
            }])
        });
        transport
            .expect_retrieve()
            .return_once(|_| Ok(Bytes::from_static(&[42])));
        let mut slideshow = new_ftp_slideshow(transport, FakeRandom::default())
            .with_refresh(Some(Refresh::default()));

        let result = slideshow.get_next_photo();

        assert_eq!(
            result.unwrap().bytes,
            Bytes::from_static(&[42]),
            "the slideshow has to sit out the empty album and pick up the photo that arrives"
        );
    }

    /// Without the web app nothing can add a photo, so waiting would be waiting forever and an
    /// empty album stays what it always was: a share link worth complaining about
    #[test]
    fn get_next_photo_reports_an_empty_album_when_there_is_no_web_app() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_size().returning(|_| Ok(None));
        transport.expect_list_dir().return_once(|_| Ok(vec![]));
        let mut slideshow = new_ftp_slideshow(transport, FakeRandom::default());

        let result = slideshow.get_next_photo();

        assert!(result.is_err_and(|error| error.is::<AlbumEmpty>()));
    }

    /// The mock is owned by the client, so its expectations are verified when the slideshow is
    /// dropped instead of through an explicit checkpoint
    fn new_ftp_slideshow<R: Random>(
        transport: MockFtpTransport,
        random: R,
    ) -> Slideshow<FtpApiClient<MockFtpTransport>, R> {
        let share_link = Url::parse("ftp://joe@fake.nas/Photos").unwrap();
        let api_client = FtpApiClient::build(transport, &share_link).unwrap();
        Slideshow::new(api_client, random, Locale::POSIX, None)
    }

    fn new_ftp_photo(path: &str) -> FtpPhoto {
        FtpPhoto {
            path: path.to_string(),
            /* No date, so that the info box stays out of these assertions */
            modified: None,
            size: None,
        }
    }

    fn new_syno_slideshow<'a, H: HttpClient, C: CookieStore, R: Random>(
        http_client: &'a H,
        random: R,
        cookie_store: &'a C,
        share_link: &str,
    ) -> Slideshow<SynoApiClient<'a, H, C>, R> {
        let share_link = Url::parse(share_link).unwrap();
        let api_client = SynoApiClient::build(http_client, cookie_store, &share_link).unwrap();
        Slideshow::new(api_client, random, Locale::POSIX, None)
    }

    fn logged_in_cookie_store(url: &str) -> impl CookieStore {
        test_helpers::new_cookie_store(Some(url))
    }
}
