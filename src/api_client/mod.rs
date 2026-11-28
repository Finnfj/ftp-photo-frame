use std::{fmt, ops::Deref, sync::OnceLock};

use anyhow::{Result, anyhow, bail};
use bytes::Bytes;
use regex::Regex;

use crate::{
    cli::{Backend, Order, SourceSize},
    http::{InvalidHttpResponse, StatusCode, Url},
    metadata::Metadata,
};

pub mod ftp_client;
pub mod immich_client;
pub mod syno_client;

pub trait ApiClient {
    /// [Sync] so that [crate::mirror] can hold a listing behind an [std::sync::Arc] and keep
    /// fetching from it after the call that produced it has returned. The backend DTOs are plain
    /// data, so none of them had to change for this.
    type Photo: Send + Sync;

    fn is_logged_in(&self) -> bool;

    fn login(&self) -> Result<(), LoginError>;

    fn get_photo_metadata(&self, sort_by: SortBy) -> Result<Vec<Self::Photo>>;

    fn get_exif(&self, photo: &Self::Photo) -> Result<impl Metadata>;

    fn get_photo_bytes(&self, photo: &Self::Photo, source_size: SourceSize) -> Result<Bytes>;

    /// What the backend can say about a photo without fetching it: who it is, and whether its
    /// contents look like they have changed.
    ///
    /// Needed by [crate::mirror], which has to name a photo on disk and decide whether the copy it
    /// already holds is still current. Backends differ in what they can offer, so this is the
    /// narrowest thing they all have.
    fn photo_facts(&self, photo: &Self::Photo) -> PhotoFacts;

    /// A file on this machine holding the photo the way it is shown, small enough to hand on --
    /// to Home Assistant, say -- every time the photo changes. [None] when there is no such file.
    ///
    /// Only [crate::mirror] keeps photos on disk, so every other backend has none.
    fn shareable_file(&self, photo: &Self::Photo) -> Option<std::path::PathBuf> {
        let _ = photo;
        None
    }

    /// Work worth doing while nothing is being asked of the backend.
    ///
    /// Called by the fetcher while it waits for the display to take a photo, which on a frame with
    /// a motion sensor is most of the night. [crate::mirror] uses it to keep filling; every other
    /// backend has nothing to do and does nothing.
    ///
    /// Must return promptly, because the display may want its photo at any moment.
    ///
    /// Returns whether it actually did anything. The caller is in a loop, so a backend that
    /// returns `false` instantly every time would be a spin; saying so lets the caller wait.
    fn work_while_idle(&self) -> bool {
        false
    }
}

/// A photo's identity, and the cheapest available signal that its contents changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PhotoFacts {
    /// Stable for as long as the photo is the same photo, and usable as a file name once escaped.
    pub key: String,

    /// Whatever the backend can report without fetching the photo -- a modification time, a size,
    /// a server-side identifier for the contents. Compared only against an earlier value of
    /// itself, never interpreted, so each backend is free to choose what goes in it.
    ///
    /// [None] where a backend can offer nothing, which means a mirrored copy of that photo is
    /// taken to be current until the photo leaves the album. Re-downloading an album every pass on
    /// the chance that something changed is the worse failure.
    pub fingerprint: Option<String>,
}

#[derive(Debug)]
pub struct LoginError(pub anyhow::Error);

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for LoginError {}

/// A photo is no longer available on the server, most likely because it has been removed from the
/// album since its metadata was fetched. [crate::slideshow::Slideshow] skips such photos instead of
/// displaying the error screen.
///
/// Backends signal this condition in different ways, so they wrap their own "not found" error in
/// this type to keep the slideshow independent of any particular protocol.
#[derive(Debug)]
pub struct PhotoNotFound(pub anyhow::Error);

impl fmt::Display for PhotoNotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for PhotoNotFound {}

/// Translates a HTTP 404 response into [PhotoNotFound]
pub(crate) trait PhotoNotFoundMapper<T> {
    fn map_photo_not_found(self) -> Result<T>;
}

impl<T> PhotoNotFoundMapper<T> for Result<T> {
    fn map_photo_not_found(self) -> Result<T> {
        self.map_err(|error| {
            if matches!(
                error.downcast_ref::<InvalidHttpResponse>(),
                Some(InvalidHttpResponse(StatusCode::NOT_FOUND))
            ) {
                anyhow!(PhotoNotFound(error))
            } else {
                error
            }
        })
    }
}

#[derive(Debug)]
struct SharingId(String);

impl Deref for SharingId {
    type Target = String;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Clone, Copy, Debug)]
pub enum SortBy {
    TakenTime,
    FileName,
}

impl From<Order> for SortBy {
    fn from(value: Order) -> Self {
        match value {
            /* Random is not an option in the API. Randomization is implemented client-side and
             * essentially makes the sort_by query parameter irrelevant. */
            Order::ByDate | Order::ByDateDescending | Order::Random => SortBy::TakenTime,
            Order::ByName | Order::ByNameDescending => SortBy::FileName,
        }
    }
}

impl fmt::Display for SortBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}",
            match self {
                SortBy::FileName => "filename",
                SortBy::TakenTime => "takentime",
            }
        )
    }
}

pub fn detect_backend(share_link: &Url) -> Result<Backend> {
    /* Checked before the patterns below, as the scheme is unambiguous */
    if matches!(share_link.scheme(), "ftp" | "ftps") {
        return Ok(Backend::Ftp);
    }

    static SYNO_LINK_RE: OnceLock<Regex> = OnceLock::new();
    let syno_link_re = SYNO_LINK_RE
        .get_or_init(|| Regex::new(r"^https?://.+/[[:word:]]{2}/sharing/[^/]+/?$").unwrap());
    if syno_link_re.is_match(share_link.as_str()) {
        return Ok(Backend::Synology);
    }

    static IMMICH_LINK_RE: OnceLock<Regex> = OnceLock::new();
    let immich_link_re =
        IMMICH_LINK_RE.get_or_init(|| Regex::new(r"^https?://.+/share/[^/]+/?$").unwrap());
    if immich_link_re.is_match(share_link.as_str()) {
        return Ok(Backend::Immich);
    }

    bail!(
        "Unable to detect the backend type from share link. \
         Try specifying the type explicitly using the --backend option"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn when_synology_share_link_with_alias_then_detect_backend_returns_synology() {
        const SHARE_LINK: &str = "https://fake.dsm/photo/mo/sharing/fakeSharingId";

        let result = detect_backend(&Url::parse(SHARE_LINK).unwrap());

        assert!(matches!(result, Ok(Backend::Synology)));
    }

    #[test]
    fn when_synology_share_link_with_port_then_detect_backend_returns_synology() {
        const SHARE_LINK: &str = "http://fake.dsm:5000/mo/sharing/fakeSharingId";

        let result = detect_backend(&Url::parse(SHARE_LINK).unwrap());

        assert!(matches!(result, Ok(Backend::Synology)));
    }

    #[test]
    fn when_immich_share_link_without_path_then_detect_backend_returns_immich() {
        const SHARE_LINK: &str = "http://fake.immich:2283/share/fake-sharing-link";

        let result = detect_backend(&Url::parse(SHARE_LINK).unwrap());

        assert!(matches!(result, Ok(Backend::Immich)));
    }

    #[test]
    fn when_immich_share_link_with_path_then_detect_backend_returns_immich() {
        const SHARE_LINK: &str = "https://fake.immich/some-path/share/fake-sharing-link";

        let result = detect_backend(&Url::parse(SHARE_LINK).unwrap());

        assert!(matches!(result, Ok(Backend::Immich)));
    }

    #[test]
    fn when_ftp_share_link_then_detect_backend_returns_ftp() {
        for share_link in [
            "ftp://fake.nas/Photos",
            "ftp://joe@fake.nas:2121/Photos/summer",
            "ftp://fake.nas",
            "ftps://fake.nas/Photos",
        ] {
            let result = detect_backend(&Url::parse(share_link).unwrap());

            assert!(
                matches!(result, Ok(Backend::Ftp)),
                "link was {share_link}, result was {result:?}"
            );
        }
    }

    #[test]
    fn when_invalid_share_link_then_detect_backend_returns_error() {
        const SHARE_LINK: &str = "http://fake.backend/unknown/path/fake-sharing-link";

        let result = detect_backend(&Url::parse(SHARE_LINK).unwrap());

        assert!(result.is_err());
    }
}
