//! What a request means, and what to answer.
//!
//! Everything here works on plain values rather than on [tiny_http] types, so that the whole route
//! table can be exercised without opening a socket.

use std::{io::Read, net::SocketAddr, sync::Arc, thread::sleep, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::{
    diagnostics::{Diagnostics, Snapshot},
    ftp::FtpTransport,
    http::Url,
    standby::Motion,
    web::{
        files::{Conflict, FtpFiles, PathRejected},
        thumbnails::Thumbnails,
    },
};

/// How much of a photo to fetch when looking for the preview a camera embedded in it.
///
/// The preview sits in the EXIF block near the start of the file. 128 KiB is generous for that and
/// still a fortieth of a typical photo from a drone or a decent camera.
const PREVIEW_HEAD_BYTES: usize = 128 * 1024;

/// Required on every request that changes something.
///
/// This is what stops another site from having the browser delete photos: HTTP Basic credentials
/// are attached to a cross-site form submission automatically, and unlike a cookie there is no
/// `SameSite` to lean on. A form cannot set a header at all, and a `fetch` that sets one has to
/// pass a preflight this server never answers.
pub const CUSTOM_HEADER: &str = "X-Photo-Frame";

/// Only what a browser needs; the hand-written dispatch is not worth widening for verbs the page
/// never sends
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Method {
    Get,
    Post,
}

/// A request, minus its body
#[derive(Debug, Default)]
pub struct Request {
    pub method: Option<Method>,
    /// Path and query as sent, for example `/api/list?path=summer`
    pub target: String,
    pub authorization: Option<String>,
    pub origin: Option<String>,
    pub host: Option<String>,
    pub custom_header: Option<String>,
    /// `Content-Length`, which an upload needs so that a transfer ending early can be told from
    /// one that finished
    pub announced_length: Option<u64>,
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    fn new(status: u16, content_type: &'static str, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type,
            /* Nothing the web app answers is worth keeping, except a thumbnail, which says so for
             * itself */
            headers: vec![("Cache-Control", "no-store".to_string())],
            body,
        }
    }

    fn json(status: u16, value: &serde_json::Value) -> Self {
        Self::new(
            status,
            "application/json; charset=utf-8",
            value.to_string().into_bytes(),
        )
    }

    /// The one shape every failure takes, so that the page has a single thing to display
    pub fn error(status: u16, message: &str) -> Self {
        Self::json(status, &json!({ "error": message }))
    }

    fn no_content() -> Self {
        Self::new(204, "application/json; charset=utf-8", vec![])
    }

    fn page(html: &str) -> Self {
        let mut response = Self::new(200, "text/html; charset=utf-8", html.as_bytes().to_vec());
        /* The page loads nothing from anywhere else, so it can afford to forbid all of it. This is
         * also what contains a photo whose file name was crafted to look like markup. */
        response.headers.push((
            "Content-Security-Policy",
            /* connect-src has to be stated: it falls back to default-src, which would leave the
             * page unable to call this very server */
            "default-src 'none'; connect-src 'self'; img-src 'self'; style-src 'unsafe-inline'; \
             script-src 'unsafe-inline'; form-action 'none'; frame-ancestors 'none'"
                .to_string(),
        ));
        response
    }

    fn thumbnail(body: Vec<u8>) -> Self {
        let mut response = Self::new(200, "image/jpeg", body);
        /* A photo never changes under a given path: an upload picks a free name rather than
         * overwriting, so the browser may keep what it has */
        response.headers = vec![("Cache-Control", "private, max-age=86400".to_string())];
        response
    }

    /// The photo itself, as it is stored. Nothing is re-encoded: the frame is on the same network
    /// as whatever is asking, and rendering a second size would mean a second cache and a second
    /// chance to get EXIF orientation wrong.
    fn photo(body: Vec<u8>, content_type: &'static str) -> Self {
        let mut response = Self::new(200, content_type, body);
        /* Same reasoning as a preview: the bytes behind a path do not change */
        response.headers = vec![("Cache-Control", "private, max-age=86400".to_string())];
        response
    }

    fn unauthorized() -> Self {
        let mut response = Self::error(401, "Log in to manage the photos on this frame");
        response.headers.push((
            "WWW-Authenticate",
            r#"Basic realm="Photo frame", charset="UTF-8""#.to_string(),
        ));
        response
    }
}

/// How the web app was started
#[derive(Clone, Debug)]
pub struct WebConfig {
    pub user: String,
    pub password: String,
    pub bind: SocketAddr,
}

/// Everything a request may need
pub struct AppState<T> {
    pub config: WebConfig,
    pub files: FtpFiles<T>,
    pub thumbnails: Thumbnails,
    pub diagnostics: Arc<Diagnostics>,
    /// The mirrored album, when there is one. Previews are made from it rather than fetched,
    /// which is why the gallery keeps working with the server away -- and why making one no
    /// longer depends on an FTP partial transfer. A preview made from the screen-sized copy
    /// decodes a couple of megapixels instead of twelve.
    pub mirror: Option<crate::mirror::Album>,
}

impl<T> AppState<T> {
    /// The first `max_bytes` of a mirrored photo, where the album is on the card.
    fn mirrored_head(&self, path: &str, max_bytes: usize) -> Option<Bytes> {
        use std::io::Read as _;
        let file = crate::mirror::mirrored_photo(&self.mirror.as_ref()?.photos, path)?;
        let mut head = Vec::new();
        std::fs::File::open(file)
            .ok()?
            .take(max_bytes as u64)
            .read_to_end(&mut head)
            .ok()?;
        (!head.is_empty()).then(|| Bytes::from(head))
    }

    /// The whole photo to make a preview from: the screen-sized copy where there is one,
    /// otherwise the original.
    ///
    /// Only reached for photos with no preview embedded in them, which on this album is about two
    /// in five -- and those are exactly the ones that used to cost a full download and a full
    /// decode. The screen-sized copy is already a quarter of the pixels.
    fn mirrored_whole(&self, path: &str) -> Option<Bytes> {
        let album = self.mirror.as_ref()?;
        let from = |directory: &std::path::Path| -> Option<Bytes> {
            let file = crate::mirror::mirrored_photo(directory, path)?;
            let bytes = std::fs::read(file).ok()?;
            (!bytes.is_empty()).then(|| Bytes::from(bytes))
        };
        from(&album.renders).or_else(|| from(&album.photos))
    }
}

#[cfg(not(target_os = "windows"))]
const INDEX_HTML: &str = include_str!("../../assets/web/index.html");
#[cfg(target_os = "windows")]
const INDEX_HTML: &str = include_str!("..\\..\\assets\\web\\index.html");

/// Answers one request.
///
/// `body` is only read by the upload route, and is capped by the caller.
pub fn handle<T: FtpTransport>(
    state: &AppState<T>,
    request: &Request,
    body: &mut dyn Read,
) -> Response {
    if !is_allowed_host(request.host.as_deref(), state.config.bind.port()) {
        /* A name that resolves to this frame but belongs to somebody else is how a page on the
         * internet turns itself into this origin and reads the album */
        return Response::error(421, "This frame does not answer to that name");
    }
    if !authorize(&state.config, request.authorization.as_deref()) {
        /* On a single-threaded accept loop this throttles guessing by construction */
        sleep(FAILED_LOGIN_DELAY);
        return Response::unauthorized();
    }

    let Some(url) = parse_target(&request.target) else {
        return Response::error(400, "Malformed request");
    };
    let parameter = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };

    match (request.method, url.path()) {
        (Some(Method::Get), "/") => Response::page(INDEX_HTML),

        (Some(Method::Get), "/api/list") => match state.files.list(&raw(&url, "path")) {
            Ok(listing) => Response::json(
                200,
                &json!({
                    "path": parameter("path").unwrap_or_default(),
                    "directories": listing
                        .directories
                        .iter()
                        .map(|name| json!({ "name": name }))
                        .collect::<Vec<_>>(),
                    "photos": listing
                        .photos
                        .iter()
                        .map(|photo| json!({
                            "name": photo.name,
                            "modified": photo.modified.map(|at| at.to_rfc3339()),
                        }))
                        .collect::<Vec<_>>(),
                }),
            ),
            Err(error) => failed(error),
        },

        (Some(Method::Get), "/api/thumbnail") => {
            let path = raw(&url, "path");
            /* From the card when the album is mirrored there, from the server when it is not.
             * Reading the beginning of a local file costs nothing and cannot half-fail, where the
             * same thing over FTP needs a partial transfer -- which on this project's own server
             * means an abort that leaves the session unusable. */
            match state.thumbnails.get(
                &path,
                || {
                    state
                        .mirrored_head(&path, PREVIEW_HEAD_BYTES)
                        .map_or_else(|| state.files.read_head(&path, PREVIEW_HEAD_BYTES), Ok)
                },
                || {
                    state
                        .mirrored_whole(&path)
                        .map_or_else(|| state.files.read(&path), Ok)
                },
            ) {
                Ok(bytes) => Response::thumbnail(bytes.to_vec()),
                Err(error) => failed(error),
            }
        }

        (Some(Method::Get), "/api/status") => {
            /* Deliberately reads nothing but values already in memory. A status route that had to
             * ask the FTP server anything would be stuck in exactly the situation somebody is
             * loading it to understand. */
            Response::json(200, &status_json(&state.diagnostics.snapshot()))
        }

        (Some(Method::Get), "/api/photo") => {
            let path = raw(&url, "path");
            match state.files.read(&path) {
                Ok(bytes) => Response::photo(bytes.to_vec(), content_type_of(&path)),
                Err(error) => failed(error),
            }
        }

        (Some(Method::Post), "/api/upload") => guarded(request, || {
            let Some(announced_length) = request.announced_length else {
                /* Without it a transfer that stops early is indistinguishable from one that
                 * finished, and a truncated photo would reach the album */
                return Response::error(411, "The upload must announce its size");
            };
            match state.files.upload(
                &raw(&url, "path"),
                &raw(&url, "name"),
                announced_length,
                body,
            ) {
                Ok(name) => Response::json(201, &json!({ "name": name })),
                Err(error) => failed(error),
            }
        }),

        (Some(Method::Post), "/api/delete") => guarded(request, || {
            let path = raw(&url, "path");
            match state.files.delete_photo(&path) {
                Ok(()) => {
                    state.thumbnails.forget(&path);
                    Response::no_content()
                }
                Err(error) => failed(error),
            }
        }),

        (Some(Method::Post), "/api/mkdir") => guarded(request, || {
            match state
                .files
                .create_directory(&raw(&url, "path"), &raw(&url, "name"))
            {
                Ok(name) => Response::json(201, &json!({ "name": name })),
                Err(error) => failed(error),
            }
        }),

        (Some(Method::Post), "/api/rmdir") => guarded(request, || {
            let path = raw(&url, "path");
            match state.files.delete_directory(&path) {
                Ok(()) => {
                    /* The directory was empty, but its photos' previews may still be cached from
                     * before they were deleted, and the name can come back */
                    state.thumbnails.forget_under(&path);
                    Response::no_content()
                }
                Err(error) => failed(error),
            }
        }),

        /* A known route reached with the wrong verb, which for the mutating ones is what an <img>
         * pointed at the delete route would look like */
        (_, "/" | "/api/list" | "/api/thumbnail" | "/api/photo" | "/api/status") => {
            Response::error(405, "That address does not accept this kind of request")
        }
        (_, "/api/upload" | "/api/delete" | "/api/mkdir" | "/api/rmdir") => {
            Response::error(405, "That address only accepts POST")
        }
        _ => Response::error(404, "No such address"),
    }
}

/// The status as the page and a soak test both read it.
///
/// Ages rather than timestamps: the question being asked is always "has this been stuck", and an
/// age answers it without anyone doing arithmetic against a clock that may not even agree.
fn status_json(snapshot: &Snapshot) -> serde_json::Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "features": {
            "web": true,
            "ftps": cfg!(feature = "ftps"),
            "motion_sensor": cfg!(feature = "motion-sensor"),
        },
        "uptime_seconds": snapshot.uptime.as_secs(),
        "threads": snapshot.threads.iter().map(|thread| json!({
            "name": thread.name,
            "doing": thread.doing,
            "for_seconds": thread.for_.as_secs(),
        })).collect::<Vec<_>>(),
        "last_photo_shown_seconds_ago": snapshot
            .last_photo_shown.as_ref().map(|event| event.ago.as_secs()),
        "last_photo_fetched_seconds_ago": snapshot
            .last_photo_fetched.as_ref().map(|event| event.ago.as_secs()),
        "album_photos": snapshot.album_photos,
        "waiting_for_a_photo": snapshot.waiting_for_a_photo,
        "mirror": snapshot.mirror.as_ref().map(|mirror| json!({
            "photos_held": mirror.held,
            "photos_rendered": mirror.rendered,
            "photos_listed": mirror.listed,
            "bytes": mirror.bytes,
            "quarantined": mirror.quarantined,
            "last_sync_seconds_ago": mirror.last_sync_seconds_ago,
            "bulk_guard_tripped": mirror.bulk_guard_tripped,
            "out_of_space": mirror.out_of_space,
        })),
        /* Whether anybody is there and what the display is doing, so that standby and a paused
         * slideshow can be told from a stall here as well as in Home Assistant */
        "motion": snapshot.frame.as_ref().and_then(|frame| frame.motion).map(|motion| match motion {
            Motion::Detected => "detected",
            Motion::Clear { .. } => "clear",
            Motion::Unreadable => "unreadable",
        }),
        "display_on": snapshot.frame.as_ref().map(|frame| frame.display_on),
        "display_mode": snapshot.frame.as_ref().map(|frame| frame.display_mode.name()),
        "paused": snapshot.frame.as_ref().map(|frame| frame.paused),
    })
}

/// Which of the two formats a photo is in.
///
/// `files` has already refused anything that is not one of them, so the choice is only between
/// these two and the extension is all it takes.
fn content_type_of(path: &str) -> &'static str {
    if path.to_ascii_lowercase().ends_with(".png") {
        "image/png"
    } else {
        "image/jpeg"
    }
}

/// Slows down guessing without making an honest login feel broken
const FAILED_LOGIN_DELAY: Duration = Duration::from_millis(500);

/// Runs a handler that changes something, once it is clear the request came from the page this
/// server serves rather than from another site the browser happened to have open
fn guarded(request: &Request, handler: impl FnOnce() -> Response) -> Response {
    if request.custom_header.is_none() {
        return Response::error(
            403,
            "Requests that change something must come from this page",
        );
    }
    if let Some(origin) = &request.origin
        && !is_own_origin(origin, request.host.as_deref())
    {
        return Response::error(403, "Requests from another site are not accepted");
    }
    handler()
}

/// Checks the credentials, in constant time so that neither the user name nor the password can be
/// guessed a character at a time
fn authorize(config: &WebConfig, authorization: Option<&str>) -> bool {
    let Some(encoded) = authorization.and_then(|value| value.strip_prefix("Basic ")) else {
        return false;
    };
    let Ok(decoded) = BASE64.decode(encoded.trim()) else {
        return false;
    };
    let Ok(decoded) = String::from_utf8(decoded) else {
        return false;
    };
    let Some((user, password)) = decoded.split_once(':') else {
        return false;
    };
    let matches = user.as_bytes().ct_eq(config.user.as_bytes())
        & password.as_bytes().ct_eq(config.password.as_bytes());
    matches.into()
}

/// Whether the name the browser used may reach this frame.
///
/// Only addresses and names that nobody on the internet can claim: an attacker can point
/// `evil.example` at this frame's address, but cannot make it be an IP literal, `localhost`, or an
/// mDNS name, which is how a phone on the same network finds a Raspberry Pi.
fn is_allowed_host(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        /* HTTP/1.1 requires it, so its absence is not a browser */
        return false;
    };
    /* An IPv6 literal is bracketed, so only a colon after the closing bracket separates the port */
    let (name, given_port) = match host.rfind(']') {
        Some(bracket) => match host[bracket + 1..].strip_prefix(':') {
            Some(given) => (&host[..=bracket], Some(given)),
            None => (host, None),
        },
        None => match host.rsplit_once(':') {
            Some((name, given)) => (name, Some(given)),
            None => (host, None),
        },
    };
    if let Some(given) = given_port
        && given.parse::<u16>() != Ok(port)
    {
        return false;
    }
    let name = name.trim_start_matches('[').trim_end_matches(']');
    /* A browser may spell a name in its fully qualified form, with the root label at the end */
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name.parse::<std::net::IpAddr>().is_ok() || name == "localhost" || name.ends_with(".local")
}

/// Whether an `Origin` names this very server
fn is_own_origin(origin: &str, host: Option<&str>) -> bool {
    match (Url::parse(origin).ok(), host) {
        (Some(origin), Some(host)) => {
            let authority = match origin.port() {
                Some(port) => format!("{}:{port}", origin.host_str().unwrap_or_default()),
                None => origin.host_str().unwrap_or_default().to_string(),
            };
            authority.eq_ignore_ascii_case(host)
        }
        _ => false,
    }
}

/// Parses the request target against a placeholder origin, since it carries only a path and a
/// query. Writing a query parser by hand is how `+` and percent-encoding get mishandled.
fn parse_target(target: &str) -> Option<Url> {
    if !target.starts_with('/') {
        return None;
    }
    Url::parse(&format!("http://frame.invalid{target}")).ok()
}

/// A query parameter still percent-encoded.
///
/// [crate::web::files] decodes exactly once, on the far side of its checks, so handing it a value
/// that has already been decoded would let `%252e%252e` through as `..`.
fn raw(url: &Url, name: &str) -> String {
    url.query()
        .unwrap_or_default()
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.replace('+', "%20"))
        .unwrap_or_default()
}

/// Turns a failure into the status that describes it, so the page can tell the user something
/// better than "it did not work"
fn failed(error: anyhow::Error) -> Response {
    if error.is::<PathRejected>() {
        Response::error(400, &error.to_string())
    } else if error.is::<Conflict>() {
        Response::error(409, &error.to_string())
    } else {
        /* The server's own wording is more useful than anything invented here, and the full chain
         * belongs in the log rather than in a browser */
        log::error!("{error:#}");
        Response::error(502, &format!("The FTP server refused: {error}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::empty;

    use bytes::Bytes;
    use mockall::predicate::eq;

    use crate::{
        ftp::{Credentials, DirEntry, FtpAddress, FtpSession, MockFtpTransport},
        web::Refresh,
    };

    const USER: &str = "frame";
    const PASSWORD: &str = "hunter2hunter2";
    const HOST: &str = "192.168.1.50:8080";

    fn config() -> WebConfig {
        WebConfig {
            user: USER.to_string(),
            password: PASSWORD.to_string(),
            bind: "0.0.0.0:8080".parse().unwrap(),
        }
    }

    fn state(transport: MockFtpTransport) -> AppState<MockFtpTransport> {
        AppState {
            config: config(),
            files: FtpFiles::new(
                FtpSession {
                    address: FtpAddress {
                        host: "fake.ftp.addr".to_string(),
                        port: 21,
                        tls: false,
                    },
                    credentials: Credentials {
                        user: "joe".to_string(),
                        password: "secret".to_string(),
                    },
                    root: "/Photos".to_string(),
                },
                transport,
                Refresh::default(),
            ),
            thumbnails: Thumbnails::new(1024 * 1024),
            diagnostics: Arc::new(Diagnostics::new()),
            mirror: None,
        }
    }

    fn credentials(user: &str, password: &str) -> String {
        format!("Basic {}", BASE64.encode(format!("{user}:{password}")))
    }

    /// A request the way the page sends it: logged in, from this frame, with the header that says
    /// it did not come from another site
    fn request(method: Method, target: &str) -> Request {
        Request {
            method: Some(method),
            target: target.to_string(),
            authorization: Some(credentials(USER, PASSWORD)),
            origin: Some(format!("http://{HOST}")),
            host: Some(HOST.to_string()),
            custom_header: Some("1".to_string()),
            announced_length: None,
        }
    }

    fn answer(state: &AppState<MockFtpTransport>, request: &Request) -> Response {
        handle(state, request, &mut empty())
    }

    fn body(response: &Response) -> serde_json::Value {
        serde_json::from_slice(&response.body).expect("responses carry JSON")
    }

    /* Authorization */

    #[test]
    fn authorize_accepts_the_configured_credentials() {
        assert!(authorize(&config(), Some(&credentials(USER, PASSWORD))));
    }

    #[test]
    fn authorize_rejects_wrong_credentials() {
        for (user, password) in [(USER, "wrong"), ("wrong", PASSWORD), ("", "")] {
            assert!(
                !authorize(&config(), Some(&credentials(user, password))),
                "credentials were {user}:{password}"
            );
        }
    }

    #[test]
    fn authorize_rejects_a_malformed_or_missing_header() {
        for header in [
            None,
            Some("Basic"),
            Some("Bearer abc"),
            Some("Basic !!!not base64!!!"),
            /* Valid base64, but no colon separating user and password */
            Some("Basic ZnJhbWU="),
        ] {
            assert!(!authorize(&config(), header), "header was {header:?}");
        }
    }

    #[test]
    fn handle_rejects_every_route_without_credentials() {
        for (method, target) in [
            (Method::Get, "/"),
            (Method::Get, "/api/list"),
            (Method::Get, "/api/thumbnail?path=a.jpg"),
            (Method::Post, "/api/upload?path=&name=a.jpg"),
            (Method::Post, "/api/delete?path=a.jpg"),
            (Method::Post, "/api/mkdir?path=&name=a"),
            (Method::Post, "/api/rmdir?path=a"),
        ] {
            let mut without = request(method, target);
            without.authorization = None;

            let response = answer(&state(MockFtpTransport::new()), &without);

            assert_eq!(response.status, 401, "route was {target}");
            assert!(
                response
                    .headers
                    .iter()
                    .any(|(name, _)| *name == "WWW-Authenticate")
            );
        }
    }

    /* Cross-site protection */

    #[test]
    fn handle_rejects_a_mutating_request_without_the_custom_header() {
        /* This is the whole defence against another site having the browser delete photos: Basic
         * credentials ride along on a cross-site form submission, and a form cannot set a header */
        for target in [
            "/api/upload?path=&name=a.jpg",
            "/api/delete?path=a.jpg",
            "/api/mkdir?path=&name=a",
            "/api/rmdir?path=a",
        ] {
            let mut forged = request(Method::Post, target);
            forged.custom_header = None;
            let mut transport = MockFtpTransport::new();
            transport.expect_delete_file().never();
            transport.expect_store().never();
            transport.expect_create_directory().never();
            transport.expect_delete_directory().never();

            let response = answer(&state(transport), &forged);

            assert_eq!(response.status, 403, "route was {target}");
        }
    }

    #[test]
    fn handle_rejects_a_mutating_request_from_a_foreign_origin() {
        let mut forged = request(Method::Post, "/api/delete?path=a.jpg");
        forged.origin = Some("http://evil.example".to_string());
        let mut transport = MockFtpTransport::new();
        transport.expect_delete_file().never();

        assert_eq!(answer(&state(transport), &forged).status, 403);
    }

    #[test]
    fn handle_accepts_a_mutating_request_that_states_this_frame_as_its_origin() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_delete_file().return_once(|_| Ok(()));

        let response = answer(
            &state(transport),
            &request(Method::Post, "/api/delete?path=a.jpg"),
        );

        assert_eq!(response.status, 204);
    }

    #[test]
    fn handle_rejects_a_request_with_an_unexpected_host() {
        /* A name somebody else controls, pointed at this frame, would otherwise become this origin
         * and be able to read the album */
        let mut foreign = request(Method::Get, "/api/list");
        foreign.host = Some("evil.example:8080".to_string());

        assert_eq!(
            answer(&state(MockFtpTransport::new()), &foreign).status,
            421
        );
    }

    #[test]
    fn is_allowed_host_accepts_the_ways_a_phone_reaches_the_frame() {
        for host in [
            "192.168.1.50:8080",
            "localhost:8080",
            "photoframe.local:8080",
            "PhotoFrame.Local:8080",
            /* The fully qualified spelling of the same name */
            "photoframe.local.:8080",
            "[fe80::1]:8080",
            "[fe80::1]",
        ] {
            assert!(is_allowed_host(Some(host), 8080), "host was {host}");
        }
    }

    #[test]
    fn is_allowed_host_rejects_a_registered_name_or_another_port() {
        for host in [
            "evil.example:8080",
            "frame.example.com:8080",
            /* A name that merely starts with an address, which is how a careless check is fooled */
            "192.168.1.50.evil.example:8080",
            "192.168.1.50:9999",
            "[fe80::1]:9999",
        ] {
            assert!(!is_allowed_host(Some(host), 8080), "host was {host}");
        }
        assert!(!is_allowed_host(None, 8080));
    }

    /* Routing */

    #[test]
    fn handle_serves_the_page_at_the_root() {
        let response = answer(&state(MockFtpTransport::new()), &request(Method::Get, "/"));

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "text/html; charset=utf-8");
        assert!(
            response
                .headers
                .iter()
                .any(|(name, _)| *name == "Content-Security-Policy")
        );
    }

    fn page() -> String {
        let response = answer(&state(MockFtpTransport::new()), &request(Method::Get, "/"));
        String::from_utf8(response.body).expect("the page is text")
    }

    /// The policy is what keeps the page to one file loading nothing from elsewhere, and what
    /// contains a file name crafted to look like markup. Restyling the page is no reason to touch
    /// it; a change that has one says so in its commit and updates this.
    #[test]
    fn handle_serves_the_page_under_a_policy_that_forbids_every_other_source() {
        let response = answer(&state(MockFtpTransport::new()), &request(Method::Get, "/"));

        let policy = response
            .headers
            .iter()
            .find(|(name, _)| *name == "Content-Security-Policy")
            .map(|(_, value)| value.as_str());
        assert_eq!(
            policy,
            Some(
                "default-src 'none'; connect-src 'self'; img-src 'self'; \
                 style-src 'unsafe-inline'; script-src 'unsafe-inline'; form-action 'none'; \
                 frame-ancestors 'none'"
            )
        );
    }

    /// The policy would block an outside font or script, but silently: the page would just look
    /// or work wrong on the phone. This says which line did it.
    #[test]
    fn the_page_asks_for_nothing_from_another_origin() {
        let page = page();

        for tag in ["<link", "<script src", "<iframe", "@import"] {
            assert!(!page.contains(tag), "the page contains {tag}");
        }
        for scheme in ["http://", "https://", "src=\"//", "href=\"//"] {
            assert!(!page.contains(scheme), "the page refers to {scheme}");
        }
    }

    #[test]
    fn the_page_follows_the_system_light_or_dark_setting() {
        let page = page();

        assert!(page.contains("@media (prefers-color-scheme: light)"));
        assert!(page.contains(r#"<meta name="color-scheme" content="dark light">"#));
    }

    /// Frame first, because controlling the frame is what the page is opened for most; the album
    /// is a tap away
    #[test]
    fn the_page_opens_on_the_frame_tab_with_the_album_beside_it() {
        let page = page();

        assert!(page.contains(r#"role="tablist""#));
        assert!(page.contains(
            r#"<button role="tab" id="tab-frame" aria-controls="frame" aria-selected="true">"#
        ));
        assert!(page.contains(
            r#"<button role="tab" id="tab-album" aria-controls="album" aria-selected="false">"#
        ));
    }

    #[test]
    fn handle_reports_an_unknown_route_as_not_found() {
        let response = answer(
            &state(MockFtpTransport::new()),
            &request(Method::Get, "/wp-admin"),
        );

        assert_eq!(response.status, 404);
    }

    #[test]
    fn handle_reports_a_get_on_a_mutating_route_as_method_not_allowed() {
        /* What an <img src="/api/delete?path=..."> would be */
        let mut transport = MockFtpTransport::new();
        transport.expect_delete_file().never();

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/delete?path=a.jpg"),
        );

        assert_eq!(response.status, 405);
    }

    #[test]
    fn handle_lists_a_directory_as_json() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_list_dir()
            .with(eq("/Photos/summer"))
            .return_once(|_| {
                Ok(vec![
                    DirEntry::directory("beach"),
                    DirEntry::file("IMG_1234.jpg"),
                ])
            });

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/list?path=summer"),
        );

        assert_eq!(response.status, 200);
        assert_eq!(
            body(&response),
            json!({
                "path": "summer",
                "directories": [{ "name": "beach" }],
                "photos": [{ "name": "IMG_1234.jpg", "modified": null }],
            })
        );
    }

    #[test]
    fn handle_reports_a_rejected_path_as_a_bad_request() {
        let mut transport = MockFtpTransport::new();
        transport.expect_list_dir().never();

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/list?path=..%2F..%2Fetc"),
        );

        assert_eq!(response.status, 400);
    }

    #[test]
    fn handle_decodes_a_parameter_exactly_once() {
        /* Decoding here as well as in files would turn "%252e%252e" into "..", so what has to
         * arrive at the server is a directory literally named "%2e%2e" */
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_list_dir()
            .with(eq("/Photos/%2e%2e"))
            .times(1)
            .return_once(|_| Ok(vec![]));

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/list?path=%252e%252e"),
        );

        assert_eq!(response.status, 200);
    }

    #[test]
    fn handle_reports_an_ftp_failure_as_a_bad_gateway() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_list_dir()
            .return_once(|_| Err(anyhow::anyhow!("550 Permission denied")));

        let response = answer(&state(transport), &request(Method::Get, "/api/list"));

        assert_eq!(response.status, 502);
    }

    #[test]
    fn handle_reports_an_upload_without_a_content_length_as_length_required() {
        let mut transport = MockFtpTransport::new();
        transport.expect_store().never();

        let response = answer(
            &state(transport),
            &request(Method::Post, "/api/upload?path=&name=a.jpg"),
        );

        assert_eq!(response.status, 411);
    }

    #[test]
    fn handle_returns_the_uploaded_name_when_the_file_was_renamed() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_list_dir()
            .return_once(|_| Ok(vec![DirEntry::file("a.jpg")]));
        transport.expect_store().return_once(|_, source| {
            let mut buffer = vec![];
            source.read_to_end(&mut buffer).unwrap();
            Ok(buffer.len() as u64)
        });
        transport.expect_rename().return_once(|_, _| Ok(()));
        let mut upload = request(Method::Post, "/api/upload?path=&name=a.jpg");
        upload.announced_length = Some(5);

        let response = handle(
            &state(transport),
            &upload,
            &mut std::io::Cursor::new(b"photo"),
        );

        assert_eq!(response.status, 201);
        assert_eq!(body(&response), json!({ "name": "a (2).jpg" }));
    }

    #[test]
    fn handle_reports_a_taken_directory_name_as_a_conflict() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport.expect_create_directory().return_once(|_| {
            Err(anyhow::anyhow!(crate::ftp::InvalidFtpResponse {
                status: suppaftp::Status::FileUnavailable,
                message: "File exists".to_string(),
            }))
        });

        let response = answer(
            &state(transport),
            &request(Method::Post, "/api/mkdir?path=&name=summer"),
        );

        assert_eq!(response.status, 409);
    }

    /// The whole value of the route is that it answers when the FTP side cannot, so the mock is
    /// given no expectations at all: any FTP call would panic the test rather than hang it
    #[test]
    fn handle_serves_the_status_without_touching_ftp() {
        let state = state(MockFtpTransport::new());
        state
            .diagnostics
            .doing(crate::diagnostics::FETCHER, "downloading a photo");
        state.diagnostics.album(42, false);

        let response = answer(&state, &request(Method::Get, "/api/status"));

        assert_eq!(response.status, 200);
        let body = body(&response);
        assert_eq!(body["album_photos"], 42);
        assert_eq!(body["waiting_for_a_photo"], false);
        assert_eq!(body["threads"][0]["name"], "photo-fetcher");
        assert_eq!(body["threads"][0]["doing"], "downloading a photo");
        assert!(
            body["threads"][0]["for_seconds"].is_number(),
            "an age is the field the whole status exists for"
        );
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["features"]["web"], true);
    }

    #[test]
    fn handle_serves_the_status_before_anything_has_been_reported() {
        let response = answer(
            &state(MockFtpTransport::new()),
            &request(Method::Get, "/api/status"),
        );

        assert_eq!(response.status, 200, "an empty reading is still a reading");
        assert_eq!(body(&response)["album_photos"], serde_json::Value::Null);
        assert_eq!(body(&response)["motion"], serde_json::Value::Null);
    }

    #[test]
    fn handle_serves_motion_and_what_the_display_is_doing() {
        use crate::frame_state::{DisplayMode, FrameState, Settings};
        let state = state(MockFtpTransport::new());
        let frame_state = Arc::new(FrameState::new(Settings {
            motion_hold: Duration::ZERO,
            standby_timeout: Duration::from_secs(300),
            photo_change_interval: Duration::from_secs(30),
        }));
        frame_state.set_motion(Motion::Detected);
        frame_state.set_display_mode(DisplayMode::Off);
        frame_state.set_display_on(false);
        frame_state.set_paused(true);
        state.diagnostics.watch_frame(frame_state);

        let body = body(&answer(&state, &request(Method::Get, "/api/status")));

        assert_eq!(body["motion"], "detected");
        assert_eq!(body["display_on"], false);
        assert_eq!(body["display_mode"], "Off");
        assert_eq!(body["paused"], true);
    }

    #[test]
    fn handle_serves_the_photo_itself_untouched() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_retrieve()
            .return_once(|_| Ok(Bytes::from_static(crate::web::thumbnails::TEST_JPEG)));

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/photo?path=a.jpg"),
        );

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/jpeg");
        assert_eq!(
            response.body,
            crate::web::thumbnails::TEST_JPEG,
            "the photo has to arrive as it is stored, not re-encoded"
        );
    }

    #[test]
    fn handle_serves_a_png_as_a_png() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_retrieve()
            .return_once(|_| Ok(Bytes::from_static(b"not really a png")));

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/photo?path=Holiday%2Fa.PNG"),
        );

        assert_eq!(
            response.content_type, "image/png",
            "the extension decides, and it is matched without regard to case"
        );
    }

    #[test]
    fn handle_serves_a_thumbnail_as_jpeg_that_the_browser_may_keep() {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        /* The start of the file is asked for first, every time. This test photo carries no
         * embedded preview, so the whole of it is fetched after that; a photo that has one never
         * reaches the second call, which is the point of the arrangement. */
        transport
            .expect_retrieve_head()
            .withf(|_, max| *max == PREVIEW_HEAD_BYTES)
            .return_once(|_, _| Ok(Bytes::from_static(crate::web::thumbnails::TEST_JPEG)));
        transport
            .expect_retrieve()
            .return_once(|_| Ok(Bytes::from_static(crate::web::thumbnails::TEST_JPEG)));

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/thumbnail?path=a.jpg"),
        );

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/jpeg");
        assert!(
            response
                .headers
                .iter()
                .any(|(name, value)| *name == "Cache-Control" && value.contains("max-age"))
        );
    }

    /* Previews made from the mirrored album */

    use anyhow::anyhow;
    use std::{fs, path::Path};

    fn with_mirrored(
        state: AppState<MockFtpTransport>,
        photos: &Path,
    ) -> AppState<MockFtpTransport> {
        AppState {
            mirror: Some(crate::mirror::Album {
                photos: photos.to_path_buf(),
                /* No screen-sized copies, so previews come from the originals */
                renders: photos.join("none-here"),
            }),
            ..state
        }
    }

    fn a_mirror_holding(name: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "syno-photo-frame-web-mirror-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join(name), crate::web::thumbnails::TEST_JPEG).unwrap();
        directory
    }

    /// The gallery's whole reason for touching the server was to make previews. With the album on
    /// the card it does not need to, which is what lets the gallery work while the server is away.
    #[test]
    fn a_preview_is_made_from_the_mirrored_album_without_asking_the_server() {
        let photos = a_mirror_holding("a.jpg");
        /* A transport that fails anything it is asked, standing in for a server that is not there */
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(false);
        transport
            .expect_connect()
            .returning(|_, _| Err(anyhow!("the server is not answering")));

        let response = answer(
            &with_mirrored(state(transport), &photos),
            &request(Method::Get, "/api/thumbnail?path=a.jpg"),
        );

        assert_eq!(
            response.status, 200,
            "the photo is on the card, so there was nothing to ask the server for"
        );
        assert_eq!(response.content_type, "image/jpeg");
        assert!(!response.body.is_empty());
        let _ = fs::remove_dir_all(&photos);
    }

    /// About two photos in five on this album carry no embedded preview, so making their preview
    /// means decoding the whole thing. Decoding the screen-sized copy instead of the original is
    /// the difference between a tile appearing at once and a tile taking a second and a half.
    #[test]
    fn a_preview_is_made_from_the_screen_sized_copy_when_there_is_one() {
        let photos = a_mirror_holding("a.jpg");
        let renders = photos.join("renders");
        fs::create_dir_all(&renders).unwrap();
        /* Something only the renders directory could have supplied */
        let marker = {
            let image = crate::img::load_from_memory(crate::web::thumbnails::TEST_JPEG).unwrap();
            let small = crate::img::Framed::resize(&image, image.width() / 2, image.height() / 2);
            let mut bytes = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 80)
                .encode_image(&small.to_rgb8())
                .unwrap();
            bytes
        };
        fs::write(renders.join("a.jpg"), &marker).unwrap();

        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(false);
        let state = AppState {
            mirror: Some(crate::mirror::Album {
                photos: photos.clone(),
                renders: renders.clone(),
            }),
            ..state(transport)
        };

        let response = answer(&state, &request(Method::Get, "/api/thumbnail?path=a.jpg"));

        assert_eq!(response.status, 200, "no server was needed");
        assert!(!response.body.is_empty());
        let _ = fs::remove_dir_all(&photos);
    }

    /// A photo the mirror has not got yet still has to get a preview, the old way.
    #[test]
    fn a_photo_that_is_not_mirrored_still_falls_back_to_the_server() {
        let photos = a_mirror_holding("a.jpg");
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_retrieve_head()
            .return_once(|_, _| Ok(Bytes::from_static(crate::web::thumbnails::TEST_JPEG)));
        transport
            .expect_retrieve()
            .return_once(|_| Ok(Bytes::from_static(crate::web::thumbnails::TEST_JPEG)));

        let response = answer(
            &with_mirrored(state(transport), &photos),
            &request(Method::Get, "/api/thumbnail?path=not-mirrored.jpg"),
        );

        assert_eq!(response.status, 200);
        let _ = fs::remove_dir_all(&photos);
    }
}
