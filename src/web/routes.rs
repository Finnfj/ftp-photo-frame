//! What a request means, and what to answer.
//!
//! Everything here works on plain values rather than on [tiny_http] types, so that the whole route
//! table can be exercised without opening a socket.

use std::{
    io::Read,
    net::SocketAddr,
    sync::Arc,
    thread::sleep,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use serde_json::json;
use subtle::ConstantTimeEq;

use crate::{
    api_client::ftp_client,
    diagnostics::{Diagnostics, Snapshot},
    frame_state::{Command, Control, DisplayMode, Setting, Snapshot as FrameSnapshot},
    ftp::FtpTransport,
    http::Url,
    mirror::MirroredCopy,
    standby::Motion,
    web::{
        edit::{self, Crop, Edit, EditRefused},
        files::{Conflict, FtpFiles, PathRejected},
        thumbnails::{self, Thumbnails},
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
        /* The page asks with the photo's modified time in the address, and an edit, the one
         * thing that overwrites a photo, changes it. An upload picks a free name. So what the
         * browser kept under an address stays right, and it may keep it. */
        response.headers = vec![("Cache-Control", "private, max-age=86400".to_string())];
        response
    }

    /// The photo itself, as it is stored. Nothing is re-encoded: the frame is on the same network
    /// as whatever is asking, and rendering a second size would mean a second cache and a second
    /// chance to get EXIF orientation wrong.
    fn photo(body: Vec<u8>, content_type: &'static str) -> Self {
        let mut response = Self::new(200, content_type, body);
        /* Same reasoning as a preview: the address carries the modified time */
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
    /// The shape a photo has to be to fill the frame's screen, the frame's rotation allowed for:
    /// what the editor's "fit the screen" crops to
    pub screen: (u32, u32),
}

/// Everything a request may need
pub struct AppState<T> {
    pub config: WebConfig,
    /// The FTP server an FTP album is on. [None] for a Synology or Immich album, which offers no
    /// way to change what is in it and is not browsed from here.
    pub files: Option<FtpFiles<T>>,
    pub thumbnails: Thumbnails,
    pub diagnostics: Arc<Diagnostics>,
    /// The mirrored album, when there is one. Previews are made from it rather than fetched,
    /// which is why the gallery keeps working with the server away -- and why making one no
    /// longer depends on an FTP partial transfer. A preview made from the screen-sized copy
    /// decodes a couple of megapixels instead of twelve.
    pub mirror: Option<crate::mirror::Album>,
    /// The frame itself, controlled the way Home Assistant controls it
    pub frame: Control,
}

impl<T> AppState<T> {
    /// The mirror's copy of a photo, where the album is on the card and the copy is of the
    /// version the page asked for: the one listed as `modified`. `key` is the photo's path as the
    /// album has it; see [FtpFiles::album_key].
    ///
    /// After an edit, or a change made on the server, the mirror holds the photo as it was until
    /// its next pass. A preview made from that copy would be kept as the new version's for good.
    /// Without a modified time there is no version to tell apart, and the copy is all there is.
    fn mirrored_copy(&self, key: &str, modified: Option<&str>) -> Option<MirroredCopy> {
        let copy = self.mirror.as_ref()?.copy_of(key)?;
        let current = modified.is_none_or(|modified| {
            copy.fingerprint
                .as_deref()
                .is_some_and(|fingerprint| ftp_client::is_fingerprint_of(fingerprint, modified))
        });
        current.then_some(copy)
    }
}

/// The first `max_bytes` of a mirrored photo
fn head_of(copy: &MirroredCopy, max_bytes: usize) -> Option<Bytes> {
    let mut head = Vec::new();
    std::fs::File::open(&copy.photo)
        .ok()?
        .take(max_bytes as u64)
        .read_to_end(&mut head)
        .ok()?;
    (!head.is_empty()).then(|| Bytes::from(head))
}

/// The whole photo to make a preview from: the screen-sized copy where there is one, otherwise the
/// original.
///
/// Only reached for photos with no preview embedded in them, which on this album is about two in
/// five -- and those are exactly the ones that used to cost a full download and a full decode. The
/// screen-sized copy is already a quarter of the pixels.
fn whole_of(copy: &MirroredCopy) -> Option<Bytes> {
    let from = |file: &std::path::Path| -> Option<Bytes> {
        let bytes = std::fs::read(file).ok()?;
        (!bytes.is_empty()).then(|| Bytes::from(bytes))
    };
    copy.rendering
        .as_deref()
        .and_then(from)
        .or_else(|| from(&copy.photo))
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

        (Some(Method::Get), "/api/status") => {
            /* Deliberately reads nothing but values already in memory. A status route that had to
             * ask the FTP server anything would be stuck in exactly the situation somebody is
             * loading it to understand. */
            status(state, state.frame.state.snapshot())
        }

        (Some(Method::Get), "/api/frame/photo") => {
            /* The copy the frame scaled for its screen, already the right way up: a couple of
             * hundred kilobytes read from the card, where the original might be on a server that
             * is away */
            let file = state
                .frame
                .state
                .snapshot()
                .current_photo
                .and_then(|photo| photo.file);
            match file.map(std::fs::read) {
                Some(Ok(bytes)) => Response::new(200, content_type_of(&bytes), bytes),
                _ => Response::error(404, "There is no photo on screen"),
            }
        }

        (Some(Method::Post), "/api/frame/display-mode") => guarded(request, || {
            let mode = parameter("mode").unwrap_or_default();
            command(
                state,
                DisplayMode::from_name(&mode).ok_or_else(|| {
                    format!("There is no display mode {mode:?}: it is Automatic, On or Off")
                }),
                Command::SetDisplayMode,
            )
        }),

        (Some(Method::Post), "/api/frame/paused") => guarded(request, || {
            command(
                state,
                match parameter("paused").as_deref() {
                    Some("true") => Ok(true),
                    Some("false") => Ok(false),
                    _ => Err("Paused is true or false".to_string()),
                },
                Command::SetPaused,
            )
        }),

        (Some(Method::Post), "/api/frame/next-photo") => {
            guarded(request, || command(state, Ok(()), |()| Command::NextPhoto))
        }

        (Some(Method::Post), "/api/frame/setting") => guarded(request, || {
            command(
                state,
                setting(
                    state.frame.has_motion_sensor,
                    &parameter("name").unwrap_or_default(),
                    &parameter("seconds").unwrap_or_default(),
                ),
                |(setting, value)| Command::Set(setting, value),
            )
        }),

        (method, path) if ALBUM_ROUTES.contains(&path) => match &state.files {
            Some(files) => album(state, files, request, method, &url, body),
            None => Response::error(
                501,
                "Only an FTP album can be browsed or changed from the web app",
            ),
        },

        /* A known route reached with the wrong verb, which for the mutating ones is what an <img>
         * pointed at the delete route would look like */
        (_, "/" | "/api/status" | "/api/frame/photo") => {
            Response::error(405, "That address does not accept this kind of request")
        }
        (
            _,
            "/api/frame/display-mode"
            | "/api/frame/paused"
            | "/api/frame/next-photo"
            | "/api/frame/setting",
        ) => Response::error(405, "That address only accepts POST"),
        _ => Response::error(404, "No such address"),
    }
}

/// The routes that work on the album itself, which only an FTP album has
const ALBUM_ROUTES: [&str; 8] = [
    "/api/list",
    "/api/thumbnail",
    "/api/photo",
    "/api/upload",
    "/api/delete",
    "/api/mkdir",
    "/api/rmdir",
    "/api/edit",
];

/// Answers a request to one of the [ALBUM_ROUTES]
fn album<T: FtpTransport>(
    state: &AppState<T>,
    files: &FtpFiles<T>,
    request: &Request,
    method: Option<Method>,
    url: &Url,
    body: &mut dyn Read,
) -> Response {
    let parameter = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    match (method, url.path()) {
        (Some(Method::Get), "/api/list") => match files.list(&raw(url, "path")) {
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
            let path = raw(url, "path");
            /* Kept apart by the modified time the listing gave, which an edit changes */
            let modified = parameter("modified").filter(|modified| !modified.is_empty());
            /* From the card when the album is mirrored there, from the server when it is not.
             * Reading the beginning of a local file costs nothing and cannot half-fail, where the
             * same thing over FTP needs a partial transfer -- which on this project's own server
             * means an abort that leaves the session unusable. */
            /* Looked up only once the cache has missed, as it reads the mirror's index. The
             * mirror knows the photo by its path decoded, where the request carries it encoded;
             * a path that does not resolve is left for the server to refuse. */
            let copy = std::cell::OnceCell::new();
            let copy = || {
                copy.get_or_init(|| {
                    files
                        .album_key(&path)
                        .ok()
                        .and_then(|key| state.mirrored_copy(&key, modified.as_deref()))
                })
                .as_ref()
            };
            match state.thumbnails.get(
                &thumbnails::key(&path, modified.as_deref()),
                || {
                    copy()
                        .and_then(|copy| head_of(copy, PREVIEW_HEAD_BYTES))
                        .map_or_else(|| files.read_head(&path, PREVIEW_HEAD_BYTES), Ok)
                },
                || {
                    copy()
                        .and_then(whole_of)
                        .map_or_else(|| files.read(&path), Ok)
                },
            ) {
                Ok(bytes) => Response::thumbnail(bytes.to_vec()),
                Err(error) => failed(error),
            }
        }

        (Some(Method::Get), "/api/photo") => {
            let path = raw(url, "path");
            match files.read(&path) {
                Ok(bytes) => Response::photo(bytes.to_vec(), content_type_of(&bytes)),
                Err(error) => failed(error),
            }
        }

        (Some(Method::Post), "/api/upload") => guarded(request, || {
            let Some(announced_length) = request.announced_length else {
                /* Without it a transfer that stops early is indistinguishable from one that
                 * finished, and a truncated photo would reach the album */
                return Response::error(411, "The upload must announce its size");
            };
            match files.upload(&raw(url, "path"), &raw(url, "name"), announced_length, body) {
                Ok(name) => Response::json(201, &json!({ "name": name })),
                Err(error) => failed(error),
            }
        }),

        (Some(Method::Post), "/api/delete") => guarded(request, || {
            let path = raw(url, "path");
            match files.delete_photo(&path) {
                Ok(()) => {
                    state.thumbnails.forget(&path);
                    Response::no_content()
                }
                Err(error) => failed(error),
            }
        }),

        (Some(Method::Post), "/api/edit") => guarded(request, || {
            let edit = match edit_of(parameter("turns").as_deref(), parameter("crop").as_deref()) {
                Ok(edit) => edit,
                Err(message) => return Response::error(400, &message),
            };
            let path = raw(url, "path");
            let edited = match files
                .read(&path)
                .and_then(|photo| edit::apply(&photo, &edit))
            {
                Ok(edited) => Bytes::from(edited),
                Err(error) => return failed(error),
            };
            match files.replace(&path, &edited) {
                Ok(modified) => {
                    let modified = modified.map(|at| at.to_rfc3339());
                    state.thumbnails.forget(&path);
                    /* Made here, from the edit itself: the mirror holds the photo as it was until
                     * its next pass has fetched it again, and the gallery asks for the new
                     * preview the moment this answer arrives */
                    let key = thumbnails::key(&path, modified.as_deref());
                    if let Err(error) =
                        state
                            .thumbnails
                            .get(&key, || Ok(edited.clone()), || Ok(edited.clone()))
                    {
                        log::warn!("Could not make the preview of the edited photo: {error:#}");
                    }
                    Response::json(200, &json!({ "modified": modified }))
                }
                Err(error) => failed(error),
            }
        }),

        (Some(Method::Post), "/api/mkdir") => guarded(request, || {
            match files.create_directory(&raw(url, "path"), &raw(url, "name")) {
                Ok(name) => Response::json(201, &json!({ "name": name })),
                Err(error) => failed(error),
            }
        }),

        (Some(Method::Post), "/api/rmdir") => guarded(request, || {
            let path = raw(url, "path");
            match files.delete_directory(&path) {
                Ok(()) => {
                    /* The directory was empty, but its photos' previews may still be cached from
                     * before they were deleted, and the name can come back */
                    state.thumbnails.forget_under(&path);
                    Response::no_content()
                }
                Err(error) => failed(error),
            }
        }),

        (_, "/api/list" | "/api/thumbnail" | "/api/photo") => {
            Response::error(405, "That address does not accept this kind of request")
        }
        _ => Response::error(405, "That address only accepts POST"),
    }
}

/// Hands a command to the slideshow loop, the way MQTT does, and answers with the frame as it was
/// asked to be: the loop carries the command out within a tenth of a second, after this answer has
/// gone, and the page's next look confirms it
fn command<T, V>(
    state: &AppState<T>,
    asked: Result<V, String>,
    into: impl FnOnce(V) -> Command,
) -> Response {
    let command = match asked {
        Ok(value) => into(value),
        Err(message) => return Response::error(400, &message),
    };
    if state.frame.commands.send(command).is_err() {
        return Response::error(503, "The slideshow is not running");
    }
    log::info!("{command:?} from the web app");
    let mut frame = state.frame.state.snapshot();
    match command {
        Command::SetDisplayMode(mode) => frame.display_mode = mode,
        Command::SetPaused(paused) => frame.paused = paused,
        Command::Set(setting, value) => frame.settings = frame.settings.with(setting, value),
        Command::NextPhoto => {}
    }
    status(state, frame)
}

/// A setting the page sent, by its key and in seconds, held to the same ranges as the command line
/// and Home Assistant
fn setting(
    has_motion_sensor: bool,
    key: &str,
    seconds: &str,
) -> Result<(Setting, Duration), String> {
    let setting = Setting::from_key(key)
        .filter(|setting| Setting::offered(has_motion_sensor).any(|offered| offered == *setting))
        .ok_or_else(|| format!("This frame has no setting {key:?}"))?;
    let range = setting.seconds();
    let value = setting.seconds_from(seconds).ok_or_else(|| {
        format!(
            "{} is a whole number of seconds from {} to {}",
            key,
            range.start(),
            range.end()
        )
    })?;
    Ok((setting, value))
}

fn status<T>(state: &AppState<T>, frame: FrameSnapshot) -> Response {
    Response::json(
        200,
        &status_json(
            &state.diagnostics.snapshot(),
            &frame,
            state.frame.has_motion_sensor,
            state.files.is_some(),
            state.config.screen,
        ),
    )
}

/// The status as the page and a soak test both read it.
///
/// Ages rather than timestamps: the question being asked is always "has this been stuck", and an
/// age answers it without anyone doing arithmetic against a clock that may not even agree.
fn status_json(
    snapshot: &Snapshot,
    frame: &FrameSnapshot,
    has_motion_sensor: bool,
    album_can_be_changed: bool,
    (screen_width, screen_height): (u32, u32),
) -> serde_json::Value {
    let last_photo_shown_ago = snapshot.last_photo_shown.as_ref().map(|event| event.ago);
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
         * slideshow can be told from a stall here as well as in Home Assistant. Motion means
         * something only with a sensor, which a build with the feature may still not have. */
        "has_motion_sensor": has_motion_sensor,
        "motion": frame.motion.map(|motion| match motion {
            Motion::Detected => "detected",
            Motion::Clear { .. } => "clear",
            Motion::Unreadable => "unreadable",
        }),
        "display_on": frame.display_on,
        "display_mode": frame.display_mode.name(),
        "paused": frame.paused,
        "stalled": frame.is_stalled(Instant::now(), last_photo_shown_ago),
        /* What the page may change, with the ranges it may change them in. The motion sensor's
         * settings only with a motion sensor, as in Home Assistant. */
        "settings": Setting::offered(has_motion_sensor)
            .map(|setting| {
                let range = setting.seconds();
                (setting.key().to_string(), json!({
                    "seconds": frame.settings.get(setting).as_secs(),
                    "min": range.start(),
                    "max": range.end(),
                }))
            })
            .collect::<serde_json::Map<_, _>>(),
        /* The file name and the whole key, as Home Assistant has them. A Synology or Immich key is
         * an ID, which is then both. */
        "current_photo": frame.current_photo.as_ref().map(|photo| json!({
            "name": photo.key.rsplit('/').next().unwrap_or(&photo.key),
            "path": photo.key,
        })),
        "album_can_be_changed": album_can_be_changed,
        /* The shape a photo has to be to fill the screen, which the editor offers to crop to */
        "screen": { "width": screen_width, "height": screen_height },
    })
}

/// The edit the page asked for: `turns` quarter turns clockwise, negative ones to the left, and a
/// `crop` of `x,y,width,height` in the photo as it is shown once turned
fn edit_of(turns: Option<&str>, crop: Option<&str>) -> Result<Edit, String> {
    let quarter_turns = match turns.filter(|turns| !turns.is_empty()) {
        None => 0,
        Some(turns) => turns
            .parse::<i64>()
            .map_err(|_| "Turns is a whole number of quarter turns".to_string())?
            .rem_euclid(4) as u8,
    };
    let crop = match crop.filter(|crop| !crop.is_empty()) {
        None => None,
        Some(crop) => {
            let numbers = crop
                .split(',')
                .map(str::parse::<u32>)
                .collect::<Result<Vec<_>, _>>()
                .ok()
                .and_then(|numbers| <[u32; 4]>::try_from(numbers).ok());
            let Some([x, y, width, height]) = numbers else {
                return Err("A crop is x,y,width,height in whole pixels".to_string());
            };
            Some(Crop {
                x,
                y,
                width,
                height,
            })
        }
    };
    if quarter_turns == 0 && crop.is_none() {
        return Err("There is nothing to change".to_string());
    }
    Ok(Edit {
        quarter_turns,
        crop,
    })
}

/// Which of the two formats a photo is in, told from its bytes. Its name can say otherwise: the
/// screen-sized copy of a PNG keeps the PNG's name and is a JPEG.
///
/// `files` has already refused anything that is not one of them, and the frame's own copies are
/// JPEGs, so the choice is only between these two.
fn content_type_of(photo: &[u8]) -> &'static str {
    match image::guess_format(photo) {
        Ok(image::ImageFormat::Png) => "image/png",
        _ => "image/jpeg",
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
    if error.is::<PathRejected>() || error.is::<EditRefused>() {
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
        album_changes::AlbumChanges,
        frame_state::{
            Command, Commands, Control, CurrentPhoto, DisplayMode, FrameState, Setting, Settings,
        },
        ftp::{Credentials, DirEntry, FtpAddress, FtpSession, MockFtpTransport},
    };

    const USER: &str = "frame";
    const PASSWORD: &str = "hunter2hunter2";
    const HOST: &str = "192.168.1.50:8080";

    fn config() -> WebConfig {
        WebConfig {
            user: USER.to_string(),
            password: PASSWORD.to_string(),
            bind: "0.0.0.0:8080".parse().unwrap(),
            screen: (1080, 1920),
        }
    }

    const SETTINGS: Settings = Settings {
        motion_hold: Duration::ZERO,
        standby_timeout: Duration::from_secs(300),
        photo_change_interval: Duration::from_secs(30),
    };

    /// The frame the way `src/lib.rs` hands it over, and the slideshow loop's end of its commands
    fn frame(has_motion_sensor: bool) -> (Control, std::sync::mpsc::Receiver<Command>) {
        let commands = Commands::new();
        let control = Control {
            state: Arc::new(FrameState::new(SETTINGS)),
            commands: commands.sender(),
            has_motion_sensor,
        };
        (control, commands.into_receiver())
    }

    /// An FTP album on a frame without a motion sensor. The commands sent go nowhere; a test that
    /// looks at them uses [with_frame].
    fn state(transport: MockFtpTransport) -> AppState<MockFtpTransport> {
        with_frame(transport, false).0
    }

    fn with_frame(
        transport: MockFtpTransport,
        has_motion_sensor: bool,
    ) -> (
        AppState<MockFtpTransport>,
        std::sync::mpsc::Receiver<Command>,
    ) {
        let (control, commands) = frame(has_motion_sensor);
        let state = AppState {
            config: config(),
            files: Some(FtpFiles::new(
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
                AlbumChanges::default(),
            )),
            thumbnails: Thumbnails::new(1024 * 1024),
            diagnostics: Arc::new(Diagnostics::new()),
            mirror: None,
            frame: control,
        };
        (state, commands)
    }

    /// A Synology or Immich album, which the web app can only show the frame of
    fn without_an_ftp_album() -> AppState<MockFtpTransport> {
        AppState {
            files: None,
            ..state(MockFtpTransport::new())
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
            (Method::Post, "/api/edit?path=a.jpg&turns=1"),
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
            "/api/edit?path=a.jpg&turns=1",
            "/api/frame/display-mode?mode=Off",
            "/api/frame/paused?paused=true",
            "/api/frame/next-photo",
            "/api/frame/setting?name=interval&seconds=60",
        ] {
            let mut forged = request(Method::Post, target);
            forged.custom_header = None;
            let mut transport = MockFtpTransport::new();
            transport.expect_delete_file().never();
            transport.expect_store().never();
            transport.expect_create_directory().never();
            transport.expect_delete_directory().never();
            let (state, commands) = with_frame(transport, true);

            let response = answer(&state, &forged);

            assert_eq!(response.status, 403, "route was {target}");
            assert_eq!(commands.try_recv().ok(), None, "route was {target}");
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
        let state = state(MockFtpTransport::new());
        let frame_state = &state.frame.state;
        frame_state.set_motion(Motion::Detected);
        frame_state.set_display_mode(DisplayMode::Off);
        frame_state.set_display_on(false);
        frame_state.set_paused(true);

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
        let mut png = std::io::Cursor::new(vec![]);
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_retrieve()
            .return_once(move |_| Ok(Bytes::from(png.into_inner())));

        let response = answer(
            &state(transport),
            &request(Method::Get, "/api/photo?path=Holiday%2Fa.PNG"),
        );

        assert_eq!(response.content_type, "image/png");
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

    /* Controlling the frame, the way Home Assistant does */

    fn command_sent(has_motion_sensor: bool, target: &str) -> (Response, Option<Command>) {
        let (state, commands) = with_frame(MockFtpTransport::new(), has_motion_sensor);
        let response = answer(&state, &request(Method::Post, target));
        (response, commands.try_recv().ok())
    }

    #[test]
    fn the_display_mode_is_set_through_the_slideshow_loop() {
        let (response, sent) = command_sent(false, "/api/frame/display-mode?mode=Off");

        assert_eq!(response.status, 200);
        assert_eq!(sent, Some(Command::SetDisplayMode(DisplayMode::Off)));
    }

    /// The loop carries a command out within a tenth of a second, which is after the answer has
    /// gone; the page shows what was asked for at once and its next look confirms it
    #[test]
    fn a_command_is_answered_with_the_frame_as_it_was_asked_to_be() {
        let (response, _) = command_sent(false, "/api/frame/display-mode?mode=On");
        assert_eq!(body(&response)["display_mode"], "On");

        let (response, _) = command_sent(false, "/api/frame/paused?paused=true");
        assert_eq!(body(&response)["paused"], true);

        let (response, _) = command_sent(false, "/api/frame/setting?name=interval&seconds=60");
        assert_eq!(body(&response)["settings"]["interval"]["seconds"], 60);
    }

    #[test]
    fn an_unknown_display_mode_is_refused() {
        let (response, sent) = command_sent(false, "/api/frame/display-mode?mode=Sideways");

        assert_eq!(response.status, 400);
        assert_eq!(sent, None);
    }

    #[test]
    fn the_slideshow_is_paused_and_resumed() {
        assert_eq!(
            command_sent(false, "/api/frame/paused?paused=true").1,
            Some(Command::SetPaused(true))
        );
        assert_eq!(
            command_sent(false, "/api/frame/paused?paused=false").1,
            Some(Command::SetPaused(false))
        );
        assert_eq!(
            command_sent(false, "/api/frame/paused?paused=maybe")
                .0
                .status,
            400
        );
    }

    #[test]
    fn the_next_photo_is_asked_for() {
        let (response, sent) = command_sent(false, "/api/frame/next-photo");

        assert_eq!(response.status, 200);
        assert_eq!(sent, Some(Command::NextPhoto));
    }

    #[test]
    fn a_setting_is_changed_in_seconds() {
        let (response, sent) = command_sent(false, "/api/frame/setting?name=interval&seconds=60");

        assert_eq!(response.status, 200);
        assert_eq!(
            sent,
            Some(Command::Set(
                Setting::PhotoChangeInterval,
                Duration::from_secs(60)
            ))
        );
    }

    /// The same ranges as the command line and Home Assistant, so that none of them can set what
    /// another would refuse
    #[test]
    fn a_setting_out_of_its_range_is_refused() {
        for target in [
            "/api/frame/setting?name=interval&seconds=4",
            "/api/frame/setting?name=interval&seconds=3601",
            "/api/frame/setting?name=interval&seconds=1.5",
            "/api/frame/setting?name=interval",
            "/api/frame/setting?name=motion_hold&seconds=601",
            "/api/frame/setting?name=brightness&seconds=60",
        ] {
            let (response, sent) = command_sent(true, target);

            assert_eq!(response.status, 400, "{target}");
            assert!(body(&response)["error"].is_string(), "{target}");
            assert_eq!(sent, None, "{target}");
        }
    }

    /// As in Home Assistant: the motion settings mean nothing without a sensor
    #[test]
    fn the_motion_settings_are_only_offered_with_a_motion_sensor() {
        let (response, sent) =
            command_sent(false, "/api/frame/setting?name=standby_timeout&seconds=60");
        assert_eq!(response.status, 400);
        assert_eq!(sent, None);

        let (response, sent) =
            command_sent(true, "/api/frame/setting?name=standby_timeout&seconds=60");
        assert_eq!(response.status, 200);
        assert_eq!(
            sent,
            Some(Command::Set(
                Setting::StandbyTimeout,
                Duration::from_secs(60)
            ))
        );
        let settings = &body(&response)["settings"];
        assert_eq!(settings["standby_timeout"]["seconds"], 60);
        assert_eq!(settings["motion_hold"]["seconds"], 0);
    }

    #[test]
    fn the_status_offers_each_setting_with_its_range() {
        let body = body(&answer(
            &state(MockFtpTransport::new()),
            &request(Method::Get, "/api/status"),
        ));

        assert_eq!(
            body["settings"],
            json!({ "interval": { "seconds": 30, "min": 5, "max": 3600 } })
        );
    }

    /// So that the page shows motion only with a motion sensor, as Home Assistant does
    #[test]
    fn the_status_says_whether_the_frame_has_a_motion_sensor() {
        let status = |has_motion_sensor| {
            body(&answer(
                &with_frame(MockFtpTransport::new(), has_motion_sensor).0,
                &request(Method::Get, "/api/status"),
            ))
        };

        assert_eq!(status(true)["has_motion_sensor"], true);
        assert_eq!(status(false)["has_motion_sensor"], false);
    }

    #[test]
    fn a_get_on_a_command_is_not_allowed() {
        let (state, commands) = with_frame(MockFtpTransport::new(), false);

        let response = answer(&state, &request(Method::Get, "/api/frame/next-photo"));

        assert_eq!(response.status, 405);
        assert_eq!(commands.try_recv().ok(), None);
    }

    /// What Home Assistant, the motion sensor or the slideshow changed shows up on the next look
    #[test]
    fn the_status_reflects_a_change_to_the_frame() {
        let state = state(MockFtpTransport::new());
        let before = body(&answer(&state, &request(Method::Get, "/api/status")));
        assert_eq!(before["paused"], false);
        assert_eq!(before["current_photo"], serde_json::Value::Null);

        state.frame.state.set_paused(true);
        state
            .frame
            .state
            .set(Setting::PhotoChangeInterval, Duration::from_secs(90));
        state.frame.state.set_current_photo(Some(CurrentPhoto {
            key: "summer/beach.jpg".to_string(),
            file: None,
        }));
        let after = body(&answer(&state, &request(Method::Get, "/api/status")));

        assert_eq!(after["paused"], true);
        assert_eq!(after["settings"]["interval"]["seconds"], 90);
        assert_eq!(
            after["current_photo"],
            json!({ "name": "beach.jpg", "path": "summer/beach.jpg" })
        );
    }

    #[test]
    fn the_status_says_what_shape_fills_the_screen() {
        let body = body(&answer(
            &state(MockFtpTransport::new()),
            &request(Method::Get, "/api/status"),
        ));

        assert_eq!(body["screen"], json!({ "width": 1080, "height": 1920 }));
    }

    #[test]
    fn the_status_says_whether_the_frame_has_stalled() {
        let body = body(&answer(
            &state(MockFtpTransport::new()),
            &request(Method::Get, "/api/status"),
        ));

        assert_eq!(body["stalled"], false);
    }

    #[test]
    fn the_photo_on_screen_is_served_from_the_copy_it_was_shown_from() {
        let directory = a_directory_holding("shown.jpg");
        let state = state(MockFtpTransport::new());
        state.frame.state.set_current_photo(Some(CurrentPhoto {
            key: "a.jpg".to_string(),
            file: Some(directory.join("shown.jpg")),
        }));

        let response = answer(&state, &request(Method::Get, "/api/frame/photo"));

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/jpeg");
        assert_eq!(response.body, crate::web::thumbnails::TEST_JPEG);
        let _ = fs::remove_dir_all(&directory);
    }

    /// The screen-sized copy of a PNG keeps the PNG's name but is a JPEG
    #[test]
    fn the_photo_on_screen_is_served_as_what_its_copy_is_rather_than_what_its_name_says() {
        let directory = a_directory_holding("screenshot.png");
        let state = state(MockFtpTransport::new());
        state.frame.state.set_current_photo(Some(CurrentPhoto {
            key: "screenshot.png".to_string(),
            file: Some(directory.join("screenshot.png")),
        }));

        let response = answer(&state, &request(Method::Get, "/api/frame/photo"));

        assert_eq!(response.status, 200);
        assert_eq!(response.content_type, "image/jpeg");
        let _ = fs::remove_dir_all(&directory);
    }

    #[test]
    fn without_a_photo_on_screen_there_is_none_to_serve() {
        let response = answer(
            &state(MockFtpTransport::new()),
            &request(Method::Get, "/api/frame/photo"),
        );

        assert_eq!(response.status, 404);
    }

    /* A Synology or Immich album */

    #[test]
    fn a_frame_without_an_ftp_album_is_still_controlled() {
        let (state, commands) = with_frame(MockFtpTransport::new(), false);
        let state = AppState {
            files: None,
            ..state
        };

        let response = answer(&state, &request(Method::Post, "/api/frame/next-photo"));

        assert_eq!(response.status, 200);
        assert_eq!(commands.try_recv().ok(), Some(Command::NextPhoto));
    }

    #[test]
    fn the_status_says_whether_the_album_can_be_changed() {
        let ftp = body(&answer(
            &state(MockFtpTransport::new()),
            &request(Method::Get, "/api/status"),
        ));
        let other = body(&answer(
            &without_an_ftp_album(),
            &request(Method::Get, "/api/status"),
        ));

        assert_eq!(ftp["album_can_be_changed"], true);
        assert_eq!(other["album_can_be_changed"], false);
    }

    #[test]
    fn the_album_routes_refuse_without_an_ftp_album() {
        for (method, target) in [
            (Method::Get, "/api/list"),
            (Method::Get, "/api/thumbnail?path=a.jpg"),
            (Method::Get, "/api/photo?path=a.jpg"),
            (Method::Post, "/api/upload?path=&name=a.jpg"),
            (Method::Post, "/api/delete?path=a.jpg"),
            (Method::Post, "/api/mkdir?path=&name=a"),
            (Method::Post, "/api/rmdir?path=a"),
            (Method::Post, "/api/edit?path=a.jpg&turns=1"),
        ] {
            let mut sent = request(method, target);
            sent.announced_length = Some(0);

            let response = answer(&without_an_ftp_album(), &sent);

            assert_eq!(response.status, 501, "{target}");
            assert!(
                body(&response)["error"]
                    .as_str()
                    .is_some_and(|error| error.contains("FTP")),
                "{target} has to say why"
            );
        }
    }

    /* Previews made from the mirrored album */

    use anyhow::anyhow;
    use std::{fs, path::PathBuf};

    use crate::mirror::Album;

    /// A directory for this test alone, empty
    fn scratch_directory() -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "syno-photo-frame-web-mirror-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    /// A directory holding a photo called `name`
    fn a_directory_holding(name: &str) -> PathBuf {
        let directory = scratch_directory();
        fs::write(directory.join(name), crate::web::thumbnails::TEST_JPEG).unwrap();
        directory
    }

    /// A mirror on the card holding each of `photos`, given as its key, its fingerprint and its
    /// bytes, and where it is to clean up
    fn a_mirror_holding(photos: &[(&str, Option<&str>, &[u8])]) -> (PathBuf, Album) {
        let directory = scratch_directory();
        let album = Album::holding(&directory, photos);
        (directory, album)
    }

    fn with_mirrored(
        state: AppState<MockFtpTransport>,
        album: Album,
    ) -> AppState<MockFtpTransport> {
        AppState {
            mirror: Some(album),
            ..state
        }
    }

    /// A transport that fails anything it is asked, standing in for a server that is not there
    fn a_server_that_is_away() -> MockFtpTransport {
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(false);
        transport
            .expect_connect()
            .returning(|_, _| Err(anyhow!("the server is not answering")));
        transport
    }

    /// When the photo was listed, as the page puts it in an address
    const LISTED_IN_AN_ADDRESS: &str = "2025-11-28T10%3A00%3A00%2B00%3A00";
    /// The fingerprint the mirror keeps for the photo listed then
    const FINGERPRINT: Option<&str> = Some("2025-11-28T10:00:00+00:00 4096 bytes");

    /// The gallery's whole reason for touching the server was to make previews. With the album on
    /// the card it does not need to, which is what lets the gallery work while the server is away.
    #[test]
    fn a_preview_is_made_from_the_mirrored_album_without_asking_the_server() {
        let (directory, album) =
            a_mirror_holding(&[("a.jpg", FINGERPRINT, crate::web::thumbnails::TEST_JPEG)]);

        let response = answer(
            &with_mirrored(state(a_server_that_is_away()), album),
            &request(
                Method::Get,
                &format!("/api/thumbnail?path=a.jpg&modified={LISTED_IN_AN_ADDRESS}"),
            ),
        );

        assert_eq!(
            response.status, 200,
            "the photo is on the card, so there was nothing to ask the server for"
        );
        assert_eq!(response.content_type, "image/jpeg");
        assert!(!response.body.is_empty());
        let _ = fs::remove_dir_all(&directory);
    }

    /// The page sends the path percent-encoded, slashes and spaces included, and the mirror keeps
    /// the photo under its path as the album has it
    #[test]
    fn a_preview_of_a_photo_in_a_folder_with_a_space_in_its_name_is_made_from_the_mirror() {
        let (directory, album) = a_mirror_holding(&[(
            "summer 2025/beach day.jpg",
            FINGERPRINT,
            crate::web::thumbnails::TEST_JPEG,
        )]);

        let response = answer(
            &with_mirrored(state(a_server_that_is_away()), album),
            &request(
                Method::Get,
                "/api/thumbnail?path=summer%202025%2Fbeach%20day.jpg",
            ),
        );

        assert_eq!(response.status, 200, "the photo is on the card");
        let _ = fs::remove_dir_all(&directory);
    }

    /// About two photos in five on this album carry no embedded preview, so making their preview
    /// means decoding the whole thing. Decoding the screen-sized copy instead of the original is
    /// the difference between a tile appearing at once and a tile taking a second and a half.
    #[test]
    fn a_preview_is_made_from_the_screen_sized_copy_when_there_is_one() {
        /* Something only the screen-sized copy could have supplied: the original is not a photo */
        let rendering = {
            let image = crate::img::load_from_memory(crate::web::thumbnails::TEST_JPEG).unwrap();
            let small = crate::img::Framed::resize(&image, image.width() / 2, image.height() / 2);
            let mut bytes = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 80)
                .encode_image(&small.to_rgb8())
                .unwrap();
            bytes
        };
        let (directory, album) = a_mirror_holding(&[("a.jpg", FINGERPRINT, b"not a photo")]);
        let album = album.with_rendering("a.jpg", &rendering);

        let response = answer(
            &with_mirrored(state(a_server_that_is_away()), album),
            &request(Method::Get, "/api/thumbnail?path=a.jpg"),
        );

        assert_eq!(response.status, 200, "no server was needed");
        assert!(!response.body.is_empty());
        let _ = fs::remove_dir_all(&directory);
    }

    /* Editing a photo (ADR 0004) */

    use chrono::{DateTime, TimeZone, Utc};
    use image::{DynamicImage, GenericImageView as _};
    use std::{
        collections::BTreeMap,
        sync::{
            Mutex,
            atomic::{AtomicI64, Ordering},
        },
    };

    use crate::test_helpers::oriented;

    /// An FTP server holding its files in memory, for the routes that change them. Every file
    /// written gets a modified time a second later than the last.
    #[derive(Clone)]
    struct FakeServer {
        files: Arc<Mutex<BTreeMap<String, StoredFile>>>,
        clock: Arc<AtomicI64>,
    }

    /// A file's bytes and its modified time
    type StoredFile = (Vec<u8>, DateTime<Utc>);

    impl FakeServer {
        fn holding(path: &str, bytes: &[u8]) -> Self {
            let server = Self {
                files: Arc::default(),
                clock: Arc::new(AtomicI64::new(1_764_320_000)),
            };
            server.write(path, bytes.to_vec());
            server
        }

        fn write(&self, path: &str, bytes: Vec<u8>) {
            let at = self.clock.fetch_add(1, Ordering::Relaxed);
            let at = Utc.timestamp_opt(at, 0).unwrap();
            self.files
                .lock()
                .unwrap()
                .insert(path.to_string(), (bytes, at));
        }

        fn file(&self, path: &str) -> Option<Vec<u8>> {
            let files = self.files.lock().unwrap();
            files.get(path).map(|(bytes, _)| bytes.clone())
        }

        fn paths(&self) -> Vec<String> {
            self.files.lock().unwrap().keys().cloned().collect()
        }

        /// As the listing reports it, and the page hands it back
        fn modified(&self, path: &str) -> String {
            self.files.lock().unwrap()[path].1.to_rfc3339()
        }

        fn transport(&self) -> MockFtpTransport {
            let mut transport = MockFtpTransport::new();
            transport.expect_is_connected().return_const(true);
            let server = self.clone();
            transport.expect_retrieve().returning(move |path| {
                server
                    .file(path)
                    .map(Bytes::from)
                    .ok_or_else(|| anyhow!("550 {path}: no such file"))
            });
            let server = self.clone();
            transport
                .expect_retrieve_head()
                .returning(move |path, max_bytes| {
                    let mut bytes = server
                        .file(path)
                        .ok_or_else(|| anyhow!("550 {path}: no such file"))?;
                    bytes.truncate(max_bytes);
                    Ok(Bytes::from(bytes))
                });
            let server = self.clone();
            transport.expect_store().returning(move |path, source| {
                let mut bytes = vec![];
                source.read_to_end(&mut bytes)?;
                let stored = bytes.len() as u64;
                server.write(path, bytes);
                Ok(stored)
            });
            let server = self.clone();
            transport.expect_rename().returning(move |from, to| {
                let mut files = server.files.lock().unwrap();
                let file = files
                    .remove(from)
                    .ok_or_else(|| anyhow!("550 {from}: no such file"))?;
                files.insert(to.to_string(), file);
                Ok(())
            });
            let server = self.clone();
            transport.expect_list_dir().returning(move |directory| {
                let files = server.files.lock().unwrap();
                Ok(files
                    .iter()
                    .filter_map(|(path, (_, modified))| {
                        let (parent, name) = path.rsplit_once('/')?;
                        (parent == directory).then(|| DirEntry {
                            modified: Some(*modified),
                            ..DirEntry::file(name)
                        })
                    })
                    .collect())
            });
            let server = self.clone();
            transport.expect_delete_file().returning(move |path| {
                server.files.lock().unwrap().remove(path);
                Ok(())
            });
            transport
        }
    }

    /// The gallery's preview of a photo, as its tile asks for it: encoded, so that the plus of
    /// a time zone does not arrive as a space
    fn preview(state: &AppState<MockFtpTransport>, path: &str, modified: &str) -> DynamicImage {
        let modified =
            percent_encoding::utf8_percent_encode(modified, percent_encoding::NON_ALPHANUMERIC);
        let response = answer(
            state,
            &request(
                Method::Get,
                &format!("/api/thumbnail?path={path}&modified={modified}"),
            ),
        );
        assert_eq!(response.status, 200);
        crate::img::load_from_memory(&response.body).expect("a preview is a JPEG")
    }

    /// The frame shows the album from its mirror, which still holds the photo as it was until its
    /// next pass fetches it again: the preview of the edit cannot be made from there
    #[test]
    fn an_edit_replaces_the_photo_under_its_own_name_and_the_gallery_shows_the_edit() {
        let original = oriented::jpeg(Some(1));
        let server = FakeServer::holding("/Photos/a.jpg", &original);
        let listed = server.modified("/Photos/a.jpg");
        let (photos, album) = a_mirror_holding(&[("a.jpg", Some(&listed), &original)]);
        let state = with_mirrored(state(server.transport()), album);
        let before = preview(&state, "a.jpg", &listed);
        assert!(before.width() > before.height(), "the photo starts wide");

        let response = answer(
            &state,
            &request(Method::Post, "/api/edit?path=a.jpg&turns=1"),
        );

        assert_eq!(response.status, 200, "{:?}", body(&response));
        assert_eq!(
            server.paths(),
            ["/Photos/a.jpg"],
            "replaced under its own name, with nothing left beside it"
        );
        assert_eq!(
            oriented::tag_of(&server.file("/Photos/a.jpg").unwrap()),
            image::metadata::Orientation::Rotate90,
            "a turn alone is a change of orientation"
        );
        let modified = server.modified("/Photos/a.jpg");
        assert_eq!(body(&response), json!({ "modified": modified }));
        let after = preview(&state, "a.jpg", &modified);
        assert!(
            after.width() < after.height(),
            "the gallery shows it turned"
        );
        let _ = fs::remove_dir_all(&photos);
    }

    /// The edit's preview, made from the edit itself, can be gone by the time the page asks for
    /// it, as anything in the cache can once it has had to make room. The mirror holds the photo
    /// as it was until its next pass, so a preview made from there would show the photo unturned,
    /// and be kept as the edit's preview for good.
    #[test]
    fn a_preview_of_a_version_the_mirror_does_not_hold_yet_is_made_from_the_server() {
        let original = oriented::jpeg(Some(1));
        let server = FakeServer::holding("/Photos/a.jpg", &original);
        let listed = server.modified("/Photos/a.jpg");
        let (photos, album) = a_mirror_holding(&[("a.jpg", Some(&listed), &original)]);
        let state = with_mirrored(state(server.transport()), album);
        let response = answer(
            &state,
            &request(Method::Post, "/api/edit?path=a.jpg&turns=1"),
        );
        assert_eq!(response.status, 200, "{:?}", body(&response));

        state.thumbnails.forget("a.jpg");
        let after = preview(&state, "a.jpg", &server.modified("/Photos/a.jpg"));

        assert!(
            after.width() < after.height(),
            "the preview is of the edit, not of the copy on the card"
        );
        let _ = fs::remove_dir_all(&photos);
    }

    #[test]
    fn a_crop_is_sent_as_a_rectangle_in_the_photo_as_turned() {
        let server = FakeServer::holding("/Photos/summer/a.jpg", &oriented::jpeg(Some(1)));

        let response = answer(
            &state(server.transport()),
            &request(
                Method::Post,
                "/api/edit?path=summer%2Fa.jpg&turns=-1&crop=0%2C8%2C32%2C40",
            ),
        );

        assert_eq!(response.status, 200, "{:?}", body(&response));
        let edited =
            crate::img::load_from_memory(&server.file("/Photos/summer/a.jpg").unwrap()).unwrap();
        assert_eq!(edited.dimensions(), (32, 40));
    }

    #[test]
    fn an_edit_that_cannot_be_done_leaves_the_photo_alone() {
        for target in [
            "/api/edit?path=a.jpg",
            "/api/edit?path=a.jpg&turns=4",
            "/api/edit?path=a.jpg&turns=right",
            "/api/edit?path=a.jpg&crop=1,2,3",
            "/api/edit?path=a.jpg&crop=a,b,c,d",
            "/api/edit?path=a.jpg&crop=0,0,65,10",
            "/api/edit?path=notes.txt&turns=1",
        ] {
            let server = FakeServer::holding("/Photos/a.jpg", &oriented::jpeg(Some(1)));
            let before = server.modified("/Photos/a.jpg");

            let response = answer(&state(server.transport()), &request(Method::Post, target));

            assert_eq!(response.status, 400, "{target}");
            assert!(body(&response)["error"].is_string(), "{target}");
            assert_eq!(server.paths(), ["/Photos/a.jpg"], "{target}");
            assert_eq!(server.modified("/Photos/a.jpg"), before, "{target}");
        }
    }

    /// A photo the mirror has not got yet still has to get a preview, the old way.
    #[test]
    fn a_photo_that_is_not_mirrored_still_falls_back_to_the_server() {
        let (photos, album) =
            a_mirror_holding(&[("a.jpg", FINGERPRINT, crate::web::thumbnails::TEST_JPEG)]);
        let mut transport = MockFtpTransport::new();
        transport.expect_is_connected().return_const(true);
        transport
            .expect_retrieve_head()
            .return_once(|_, _| Ok(Bytes::from_static(crate::web::thumbnails::TEST_JPEG)));
        transport
            .expect_retrieve()
            .return_once(|_| Ok(Bytes::from_static(crate::web::thumbnails::TEST_JPEG)));

        let response = answer(
            &with_mirrored(state(transport), album),
            &request(Method::Get, "/api/thumbnail?path=not-mirrored.jpg"),
        );

        assert_eq!(response.status, 200);
        let _ = fs::remove_dir_all(&photos);
    }
}
