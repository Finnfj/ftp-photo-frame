//! # syno-photo-frame
//!
//! syno_photo_frame is a full-screen slideshow app for Synology Photos and Immich albums, and
//! for photos on an FTP server

pub use {api_client::LoginError, rand::RandomImpl};

use std::{
    error::Error,
    fmt::{Display, Formatter},
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, Scope, ScopedJoinHandle},
    time::Duration,
};

#[cfg(not(test))]
use std::{thread::sleep as thread_sleep, time::Instant};
#[cfg(test)]
use {mock_instant::thread_local::Instant, test_helpers::fake_sleep as thread_sleep};

use anyhow::{Result, anyhow, bail};
use chrono::Locale;

use crate::{
    album_changes::AlbumChanges,
    api_client::{
        ApiClient, ftp_client::FtpApiClient, immich_client::ImmichApiClient,
        syno_client::SynoApiClient,
    },
    cli::{Backend, Cli},
    diagnostics::{DISPLAY, Diagnostics, FETCHER},
    env::Env,
    frame_state::{Command, Commands, Control, CurrentPhoto, DisplayMode, FrameState, Settings},
    ftp::SuppaFtpTransport,
    http::{CookieStore, HttpClient},
    img::{DynamicImage, Framed},
    metadata::FromEnv,
    rand::Random,
    sdl::{Sdl, TextureIndex},
    slideshow::Slideshow,
    standby::{DisplayState, Standby, StandbySwitch},
    update::UpdateNotification,
};

pub mod cli;
pub mod diagnostics;
pub mod env;
pub mod error;
pub mod frame_state;
pub mod ftp;
pub mod http;
pub mod logging;
pub mod sdl;
pub mod standby;

mod album_changes;
mod api_client;
mod api_crates;
mod asset;
mod img;
mod info_box;
mod metadata;
pub mod mirror;
#[cfg(feature = "mqtt")]
mod mqtt;
mod rand;
mod slideshow;
mod transition;
mod update;
#[cfg(feature = "web")]
mod web;

#[cfg(test)]
mod test_helpers;

/// How long the slideshow loop waits before looking for something to do again
const LOOP_SLEEP_DURATION: Duration = Duration::from_millis(100);

/// Slideshow loop
///
/// The arguments are the frame's outside world, each its own seam for the tests; grouping them
/// would only rename the list.
#[allow(clippy::too_many_arguments)]
pub fn run<H, R>(
    cli: &Cli,
    (http_client, cookie_store): (&H, &impl CookieStore),
    sdl: &mut impl Sdl,
    random: R,
    this_crate_version: &str,
    env: &impl Env,
    standby: Standby,
    commands: Commands,
) -> Result<()>
where
    H: HttpClient + Sync,
    R: Random + Send,
{
    let current_image = show_welcome_screen(cli, sdl)?;
    let diagnostics = Arc::new(Diagnostics::new());
    let frame_state = Arc::new(FrameState::new(Settings::from_cli(cli)));
    let has_motion_sensor = standby.has_sensor();
    /* For the web app, which is started once the backend is known */
    let control = Control {
        state: Arc::clone(&frame_state),
        commands: commands.sender(),
        has_motion_sensor,
    };
    let command_sender = commands.sender();
    let commands = commands.into_receiver();
    let standby = standby.start(&frame_state)?;
    /* Held until the slideshow ends, so that the frame says goodbye to Home Assistant on the way
     * out */
    let _mqtt = start_mqtt(
        cli,
        env,
        this_crate_version,
        has_motion_sensor,
        &frame_state,
        &diagnostics,
        command_sender,
    )?;

    thread::scope::<'_, _, Result<()>>(|thread_scope| {
        let (update_check_sender, update_check_receiver) = mpsc::sync_channel(1);
        if !cli.disable_update_check {
            update::check_for_updates_thread(
                http_client,
                this_crate_version,
                thread_scope,
                update_check_sender,
            );
        }

        select_backend_and_start_slideshow(
            cli,
            (http_client, cookie_store),
            sdl,
            random,
            update_check_receiver,
            current_image,
            env,
            standby,
            control,
            commands,
            diagnostics,
        )
    })
}

fn show_welcome_screen(cli: &Cli, sdl: &mut impl Sdl) -> Result<DynamicImage> {
    let welcome_img = if let Some(path) = &cli.splash {
        let (w, h) = sdl.size();
        match img::open(path) {
            Ok(image) => image.resize_exact(w, h, image::imageops::FilterType::Nearest),
            Err(error) => {
                log::error!("Splashscreen {}: {error}", path.to_string_lossy());
                asset::welcome_screen(sdl.size(), cli.rotation)?
            }
        }
    } else {
        asset::welcome_screen(sdl.size(), cli.rotation)?
    };
    sdl.update_texture(welcome_img.as_bytes(), TextureIndex::Current)?;
    sdl.copy_texture_to_canvas(TextureIndex::Current)?;
    sdl.present_canvas();
    Ok(welcome_img)
}

/* Grouping the arguments into a struct would obscure more than it would help here, as they have
 * nothing in common besides being needed further down */
#[allow(clippy::too_many_arguments)]
fn select_backend_and_start_slideshow<H, R>(
    cli: &Cli,
    (http_client, cookie_store): (&H, &impl CookieStore),
    sdl: &mut impl Sdl,
    random: R,
    update_check_receiver: Receiver<bool>,
    current_image: DynamicImage,
    env: &impl Env,
    standby: StandbySwitch,
    control: Control,
    commands: Receiver<Command>,
    diagnostics: Arc<Diagnostics>,
) -> Result<()>
where
    H: HttpClient + Sync,
    R: Random + Send,
{
    let frame_state = Arc::clone(&control.state);
    /* Asked once, here, because the mirror scales photos for this screen and has to know how
     * big it is before any of them arrive. */
    let screen_size = sdl.size();
    let mirror_directory = chosen_mirror_directory(cli)?;
    let backend = if matches!(cli.backend, Backend::Auto) {
        api_client::detect_backend(&cli.share_link)?
    } else {
        cli.backend
    };
    if !matches!(backend, Backend::Ftp) {
        /* The frame's controls only: a Synology or Immich share link gives no way to change what
         * is in the album, and nothing the web app does needs to reach the slideshow */
        start_web_app(
            cli,
            screen_size,
            None,
            control.clone(),
            Arc::clone(&diagnostics),
        )?;
    }
    match backend {
        Backend::Synology => slideshow_loop(
            cli,
            mirrored(
                cli,
                SynoApiClient::build(http_client, cookie_store, &cli.share_link)?
                    .with_password(&cli.password),
                &diagnostics,
                screen_size,
                &mirror_directory,
                None,
            )?,
            sdl,
            random,
            update_check_receiver,
            current_image,
            env,
            standby,
            frame_state,
            commands,
            None,
            diagnostics,
        ),
        Backend::Immich => slideshow_loop(
            cli,
            mirrored(
                cli,
                ImmichApiClient::build(http_client, &cli.share_link)?.with_password(&cli.password),
                &diagnostics,
                screen_size,
                &mirror_directory,
                None,
            )?,
            sdl,
            random,
            update_check_receiver,
            current_image,
            env,
            standby,
            frame_state,
            commands,
            None,
            diagnostics,
        ),
        Backend::Ftp => {
            let api_client = FtpApiClient::build(
                SuppaFtpTransport::new(Duration::from_secs(cli.timeout_seconds.into())),
                &cli.share_link,
            )?
            .with_password(&cli.password);
            let album_changes = start_web_app(
                cli,
                screen_size,
                Some(FtpAlbum {
                    client: &api_client,
                    mirror: mirror::Album::in_directory(&mirror_directory),
                }),
                control,
                Arc::clone(&diagnostics),
            )?;
            /* The web app keeps talking to the server: it exists to change what is in the album,
             * which the mirror cannot do. Only the slideshow is moved onto the mirror, which hears
             * of every change the web app makes and lists the server for it straight away. */
            slideshow_loop(
                cli,
                mirrored(
                    cli,
                    api_client,
                    &diagnostics,
                    screen_size,
                    &mirror_directory,
                    album_changes.clone(),
                )?,
                sdl,
                random,
                update_check_receiver,
                current_image,
                env,
                standby,
                frame_state,
                commands,
                album_changes,
                diagnostics,
            )
        }
        Backend::Auto => unreachable!(),
    }
}

/// An FTP album as the web app is handed it
/* Read only by the web app, which a build without it does not have */
#[cfg_attr(not(feature = "web"), allow(dead_code))]
struct FtpAlbum<'a> {
    /// The slideshow's client, which the web app takes the parameters of its own session from: an
    /// FTP session is stateful, and this client is about to be moved into the photo fetching thread
    client: &'a FtpApiClient<SuppaFtpTransport>,
    /// The album as mirrored on the card, which the gallery makes its previews from
    mirror: mirror::Album,
}

/// Starts serving the web app. For an FTP `album`, hands back the handle the mirror and the
/// slideshow watch for changes made through it. [None] when no `--web-password` was given, which is
/// what switches the web app off, and for any other album.
#[cfg(feature = "web")]
fn start_web_app(
    cli: &Cli,
    screen_size: (u32, u32),
    album: Option<FtpAlbum<'_>>,
    control: Control,
    diagnostics: Arc<Diagnostics>,
) -> Result<Option<AlbumChanges>> {
    let Some(password) = &cli.web_password else {
        return Ok(None);
    };
    let server = web::bind(cli.web_bind)?;
    let config = web::routes::WebConfig {
        user: cli.web_user.clone(),
        password: password.clone(),
        bind: cli.web_bind,
        screen: filling(screen_size, cli.rotation),
    };
    let album = album.map(|album| web::FtpAlbum {
        session: album.client.session(),
        timeout: Duration::from_secs(cli.timeout_seconds.into()),
        album_changes: AlbumChanges::default(),
        mirror: Some(album.mirror),
    });
    let album_changes = album.as_ref().map(|album| album.album_changes.clone());
    let state = web::state(
        config,
        album,
        control,
        diagnostics,
        thumbnail_cache_directory(),
    );
    thread::Builder::new()
        .name("web".to_string())
        .spawn(move || web::serve(server, state))?;
    Ok(album_changes)
}

/// Where rendered previews are kept between runs, or [None] when there is nowhere to put them.
///
/// The usual cache location, so that it is somewhere a person would think to look and somewhere a
/// system is willing to throw away. Nothing here is worth keeping if the machine would rather have
/// the space: every file in it can be made again from the album.
#[cfg(feature = "web")]
fn thumbnail_cache_directory() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".cache"))
        })?;
    Some(base.join("syno-photo-frame").join("thumbnails"))
}

/// Where the mirrored album lives when `--mirror-dir` was not given.
///
/// The data directory rather than the cache directory, on purpose: the mirror is the copy that
/// keeps the frame working when the server is away, and the XDG specification lets anything delete
/// a cache at any time. The thumbnails above are cache; this is not.
fn mirror_directory() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| std::path::PathBuf::from(home).join(".local").join("share"))
        })?;
    Some(base.join("syno-photo-frame").join("album"))
}

/// Wraps a backend in the local mirror, so that the slideshow reads photos from disk and has no
/// route to the server at all. See [mirror] and ADR 0002.
/// Where the album is mirrored: what was asked for, or the usual place.
///
/// Worked out once per run, because both the slideshow and the web app have to agree on it -- the
/// gallery makes its previews from the very files the slideshow shows.
fn chosen_mirror_directory(cli: &Cli) -> Result<std::path::PathBuf> {
    cli.mirror_directory
        .clone()
        .or_else(mirror_directory)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Nowhere to keep the mirrored album: neither --mirror-dir nor XDG_DATA_HOME nor                  HOME is set."
            )
        })
}

fn mirrored<A: api_client::ApiClient>(
    cli: &Cli,
    api_client: A,
    diagnostics: &Arc<Diagnostics>,
    screen_size: (u32, u32),
    directory: &std::path::Path,
    album_changes: Option<AlbumChanges>,
) -> Result<mirror::Mirror<A>> {
    let policy = mirror::Policy {
        sync_interval: Duration::from_secs(u64::from(cli.sync_interval_minutes) * 60),
        ..mirror::Policy::default()
    };
    Ok(mirror::Mirror::open(api_client, directory, policy)?
        .with_diagnostics(Some(Arc::clone(diagnostics)))
        .with_renderer(Some(mirror::Renderer::for_screen(screen_size)))
        .with_album_changes(album_changes))
}

/// Starts publishing the frame to Home Assistant. [None] when no `--mqtt-broker` was given.
#[cfg(feature = "mqtt")]
fn start_mqtt(
    cli: &Cli,
    env: &impl Env,
    version: &str,
    has_motion_sensor: bool,
    frame_state: &Arc<FrameState>,
    diagnostics: &Arc<Diagnostics>,
    commands: mpsc::Sender<Command>,
) -> Result<Option<mqtt::Mqtt>> {
    let Some(broker) = &cli.mqtt_broker else {
        return Ok(None);
    };
    let (host, port) =
        mqtt::parse_broker(broker).map_err(|error| anyhow!("--mqtt-broker {broker} {error}"))?;
    let password = env.var(mqtt::PASSWORD_VARIABLE).ok();
    if cli.mqtt_user.is_some() && password.is_none() {
        log::warn!(
            "--mqtt-user is given but {} is not set, so the broker is asked with an empty password",
            mqtt::PASSWORD_VARIABLE
        );
    }
    let id = cli
        .mqtt_device_id
        .clone()
        .unwrap_or_else(mqtt::default_device_id);
    let config = mqtt::Config {
        host,
        port,
        user: cli.mqtt_user.clone(),
        password,
        discovery_prefix: cli.mqtt_discovery_prefix.clone(),
        device: mqtt::Device {
            name: format!("Photo frame ({id})"),
            id,
            version: version.to_string(),
        },
        has_motion_sensor,
        publish_photo: cli.mqtt_publish_photo,
    };
    Ok(Some(mqtt::start(
        config,
        Arc::clone(frame_state),
        Arc::clone(diagnostics),
        commands,
    )?))
}

#[cfg(not(feature = "mqtt"))]
fn start_mqtt(
    cli: &Cli,
    _: &impl Env,
    _: &str,
    _: bool,
    _: &Arc<FrameState>,
    _: &Arc<Diagnostics>,
    _: mpsc::Sender<Command>,
) -> Result<Option<()>> {
    if cli.mqtt_broker.is_some() {
        bail!(
            "--mqtt-broker requires a build with MQTT support. Reinstall with \
             `cargo install syno-photo-frame --features mqtt`."
        )
    }
    Ok(None)
}

/// The shape a photo has to be to fill the screen, once the frame has turned it by `rotation` to
/// suit a screen hung on its side
#[cfg(feature = "web")]
fn filling((width, height): (u32, u32), rotation: cli::Rotation) -> (u32, u32) {
    match rotation {
        cli::Rotation::D90 | cli::Rotation::D270 => (height, width),
        cli::Rotation::D0 | cli::Rotation::D180 => (width, height),
    }
}

#[cfg(not(feature = "web"))]
fn start_web_app(
    cli: &Cli,
    _: (u32, u32),
    _: Option<FtpAlbum<'_>>,
    _: Control,
    _: Arc<Diagnostics>,
) -> Result<Option<AlbumChanges>> {
    if cli.web_password.is_some() {
        bail!(
            "--web-password requires a build with web app support. Reinstall with \
             `cargo install syno-photo-frame --features web`."
        )
    }
    Ok(None)
}

/// How long the fetcher waits before looking again, when it is holding a photo the display has
/// not taken and the backend has nothing it wants to do. Short enough to be invisible when the
/// display wakes, long enough to cost nothing.
const IDLE_POLL: Duration = Duration::from_millis(250);

#[allow(clippy::too_many_arguments)]
fn slideshow_loop<A, R>(
    cli: &Cli,
    api_client: A,
    sdl: &mut impl Sdl,
    random: R,
    update_check_receiver: Receiver<bool>,
    mut current_image: DynamicImage,
    env: &impl Env,
    mut standby: StandbySwitch,
    frame_state: Arc<FrameState>,
    commands: Receiver<Command>,
    album_changes: Option<AlbumChanges>,
    diagnostics: Arc<Diagnostics>,
) -> Result<()>
where
    A: ApiClient + Send,
    R: Random + Send,
{
    /* Load the first photo as soon as it's ready. */
    let mut last_change = Instant::now() - frame_state.snapshot().settings.photo_change_interval;
    let screen_size = sdl.size();
    let mut update_notification = UpdateNotification::new(screen_size, cli.rotation)?;
    let (photo_sender, photo_receiver) = mpsc::sync_channel(1);

    thread::scope::<'_, _, Result<()>>(|thread_scope| {
        photo_fetcher_thread(
            cli,
            api_client,
            screen_size,
            random,
            thread_scope,
            photo_sender,
            env,
            album_changes,
            Arc::clone(&diagnostics),
        )?;

        /* Set by a request for the next photo, and cleared once one is on screen */
        let mut next_photo_requested = false;

        let loop_result = loop {
            sdl.handle_quit_event()?;

            /* Carried out before the display is switched, so that a new display mode takes effect
             * in this very iteration */
            for command in commands.try_iter() {
                log::debug!("Carrying out {command:?}");
                match command {
                    Command::SetDisplayMode(mode) => frame_state.set_display_mode(mode),
                    Command::SetPaused(paused) => frame_state.set_paused(paused),
                    Command::NextPhoto => next_photo_requested = true,
                    Command::Set(setting, value) => frame_state.set(setting, value),
                }
            }

            if standby.update() == DisplayState::Asleep {
                if next_photo_requested {
                    log::info!("Not showing the next photo: the display is off");
                    next_photo_requested = false;
                }
                let doing = match frame_state.snapshot().display_mode {
                    DisplayMode::Off => "display switched off on request",
                    _ => "display asleep, nobody is watching",
                };
                diagnostics.doing(DISPLAY, doing);
                /* Nobody is watching, so the slideshow pauses along with the display. The photo
                 * fetching thread blocks on its own once it has filled the channel. last_change is
                 * deliberately left alone: by the time somebody shows up again its interval has
                 * long passed, so a fresh photo appears immediately. */
                thread_sleep(LOOP_SLEEP_DURATION);
                continue;
            }

            if let Ok(true) = update_check_receiver.try_recv() {
                /* Overlay a notification on the currently displayed image when an update was
                 * detected */
                update_notification.is_visible = true;
                update_notification.show_on_current_image(&mut current_image, sdl)?;
            }

            let snapshot = frame_state.snapshot();
            if snapshot.paused && !next_photo_requested {
                /* Said in so many words, so that the status page does not mistake a paused frame
                 * for one waiting on its interval -- or for a stall */
                diagnostics.doing(DISPLAY, "paused on request");
                thread_sleep(LOOP_SLEEP_DURATION);
                continue;
            }

            let elapsed_display_duration = Instant::now() - last_change;
            if !next_photo_requested
                && elapsed_display_duration < snapshot.settings.photo_change_interval
            {
                /* Reported so that the activity changes between photos. Without it the thread
                 * stays on "showing a photo" from the first one onwards, and its age -- the whole
                 * point of reporting it -- grows for ever on a perfectly healthy frame. */
                diagnostics.doing(DISPLAY, "waiting for the interval to pass");
                thread_sleep(LOOP_SLEEP_DURATION);
                continue;
            }

            let received = match photo_receiver.try_recv() {
                Ok(next_photo_result) => next_photo_result,
                Err(TryRecvError::Empty) => {
                    /* next photo is still being fetched and processed, we have to wait for it */
                    diagnostics.doing(DISPLAY, "waiting for the next photo to be ready");
                    thread_sleep(LOOP_SLEEP_DURATION);
                    continue;
                }
                Err(TryRecvError::Disconnected) => {
                    /* The photo fetching thread is gone, which at this point can only mean it
                     * panicked: it loops until its send fails, and the only way the send fails is
                     * the receiver being dropped, which happens on the way out of this loop.
                     *
                     * This used to be indistinguishable from "no photo ready yet", so the frame
                     * waited for a photo that could never arrive and kept the last one on screen
                     * for good, which is the failure mode this arm exists to end.
                     *
                     * In practice the error below is rarely what the caller sees: leaving the loop
                     * ends the surrounding thread::scope, which joins the panicked thread and
                     * resumes its panic, and that panic wins. Both outcomes end the process, which
                     * is the point; the arm stays because it is what makes the loop stop, and
                     * because a fetching thread that ever ends without panicking would otherwise
                     * freeze the frame again. The panic itself is logged by the hook in main. */
                    break Err(anyhow!(
                        "The photo fetching thread has died, so no further photo can be shown"
                    ));
                }
            };
            {
                let mut next_photo = match received {
                    Ok(photo) => photo,
                    Err(error) if error.is::<LoginError>() => {
                        /* Login error terminates the main thread loop */
                        break Err(error);
                    }
                    Err(error) => {
                        /* Any non-login error gets logged and an error screen is displayed. */
                        log::error!("{error}");
                        DynamicImagePhoto::error(screen_size, cli.rotation)?
                    }
                };
                if update_notification.is_visible {
                    update_notification.overlay(&mut next_photo.image);
                }
                sdl.update_texture(next_photo.image.as_bytes(), TextureIndex::Next)?;
                cli.transition.play(sdl)?;
                overlay_info_box(sdl, &next_photo, cli)?;
                overlay_staleness(sdl, cli, &diagnostics)?;

                last_change = Instant::now();
                next_photo_requested = false;

                sdl.swap_textures();
                current_image = next_photo.image;
                diagnostics.doing(DISPLAY, "showing a photo");
                diagnostics.photo_shown(
                    next_photo
                        .shown
                        .as_ref()
                        .map_or("an error screen", |photo| photo.key.as_str()),
                );
                frame_state.set_current_photo(next_photo.shown);
            }
        };
        if loop_result.is_err() {
            /* Dropping the receiver terminates photo_fetcher_thread loop */
            drop(photo_receiver);
        }
        loop_result
    })
}

#[allow(clippy::too_many_arguments)]
fn photo_fetcher_thread<'a, A, R>(
    cli: &'a Cli,
    api_client: A,
    screen_size: (u32, u32),
    random: R,
    thread_scope: &'a Scope<'a, '_>,
    photo_sender: SyncSender<Result<DynamicImagePhoto>>,
    env: &impl Env,
    album_changes: Option<AlbumChanges>,
    diagnostics: Arc<Diagnostics>,
) -> Result<ScopedJoinHandle<'a, ()>>
where
    A: ApiClient + Send + 'a,
    R: Random + Send + 'a,
{
    if !api_client.is_logged_in() {
        api_client.login()?;
    }
    let mut slideshow = Slideshow::new(
        api_client,
        random,
        Locale::from_env(env),
        cli.datetime_format.as_deref(),
    )
    .with_ordering(cli.order)
    .with_random_start(cli.random_start)
    .with_source_size(cli.source_size)
    .with_album_changes(album_changes)
    .with_diagnostics(Some(Arc::clone(&diagnostics)));
    Ok(thread::Builder::new()
        .name("photo-fetcher".to_string())
        .spawn_scoped(thread_scope, move || {
            loop {
                diagnostics.doing(FETCHER, "fetching the next photo");
                let photo_result = slideshow.get_next_photo().and_then(|photo| {
                    diagnostics.photo_fetched(photo.key.as_str());
                    diagnostics.doing(FETCHER, "decoding and scaling the photo");
                    load_image_from_memory(&photo.bytes).map(|image| {
                        DynamicImagePhoto::new(
                            image.fit_to_screen_and_add_background(
                                screen_size,
                                cli.rotation,
                                cli.background,
                            ),
                            photo.info,
                            CurrentPhoto {
                                key: photo.key,
                                file: photo.file,
                            },
                        )
                    })
                });
                /* Waits for the main thread to take the photo. A perfectly healthy place to
                 * sit for a whole interval -- and for the whole night once the display goes to
                 * standby -- so it is reported, and the waiting is handed to the backend rather
                 * than merely slept through. The mirror fills during it; every other backend
                 * does nothing and this is an ordinary blocking send. */
                diagnostics.doing(FETCHER, "waiting for the display to take the photo");
                let mut waiting = photo_result;
                let disconnected = loop {
                    match photo_sender.try_send(waiting) {
                        Ok(()) => break false,
                        Err(mpsc::TrySendError::Disconnected(_)) => break true,
                        Err(mpsc::TrySendError::Full(returned)) => {
                            waiting = returned;
                            /* A backend with nothing to do would turn this into a spin, which on
                             * this hardware is a whole core for the whole night. */
                            if !slideshow.work_while_idle() {
                                thread_sleep(IDLE_POLL);
                            }
                        }
                    }
                };
                if disconnected {
                    break;
                }
            }
        })?)
}

fn load_image_from_memory(bytes: &[u8]) -> Result<DynamicImage> {
    img::load_from_memory(bytes)
        /* Synology Photos API may respond with an http OK code and a JSON containing an
         * error instead of image bytes in the response body. Log such responses for
         * debugging. */
        .or_else(|e| {
            let is_json = serde_json::from_slice::<serde::de::IgnoredAny>(bytes).is_ok();
            if !is_json {
                return Err(e);
            }
            let json = String::from_utf8_lossy(bytes);
            bail!("Failed to decode image bytes. Received the following data: {json}");
        })
}

struct DynamicImagePhoto {
    image: DynamicImage,
    info: String,
    /// Which photo this is, or [None] for the error screen
    shown: Option<CurrentPhoto>,
}

impl DynamicImagePhoto {
    fn new(image: DynamicImage, info: String, shown: CurrentPhoto) -> Self {
        Self {
            image,
            info,
            shown: Some(shown),
        }
    }

    fn error(screen_size: (u32, u32), rotation: cli::Rotation) -> Result<Self> {
        Ok(Self {
            image: asset::error_screen(screen_size, rotation)?,
            info: "".to_string(),
            shown: None,
        })
    }
}

fn overlay_info_box(sdl: &mut impl Sdl, photo: &DynamicImagePhoto, cli: &Cli) -> Result<()> {
    if cli.display_photo_info {
        sdl.render_info_box(&photo.info, cli.rotation, &cli.text_color)?;
        sdl.present_canvas();
    }
    Ok(())
}

/// Puts a line in the corner when the album has not reached the server for a while.
///
/// Drawn after the photo info and in the opposite corner, so the two never collide, and skipped
/// entirely when there is nothing to say -- which is the normal state.
fn overlay_staleness(sdl: &mut impl Sdl, cli: &Cli, diagnostics: &Diagnostics) -> Result<()> {
    let threshold = (cli.stale_notice_after_hours > 0)
        .then(|| Duration::from_secs(u64::from(cli.stale_notice_after_hours) * 60 * 60));
    let snapshot = diagnostics.snapshot();
    let Some(notice) = snapshot
        .mirror
        .as_ref()
        .and_then(|mirror| mirror.staleness(snapshot.uptime, threshold))
    else {
        return Ok(());
    };
    sdl.render_notice(&notice, cli.rotation, &cli.text_color)?;
    sdl.present_canvas();
    Ok(())
}

#[derive(Clone, Debug)]
pub struct QuitEvent;

impl Display for QuitEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "Quit")
    }
}

impl Error for QuitEvent {}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use mock_instant::thread_local::MockClock;
    use syno_api::dto::{ApiResponse, Error, List};

    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use mockall::{Sequence, predicate::eq};

    use super::*;
    use crate::{
        api_client::syno_client::Login,
        cli::Parser,
        env::MockEnv,
        frame_state::{DisplayMode, Setting},
        http::{Jar, MockHttpResponse, StatusCode},
        sdl::MockSdl,
        standby::{MockDisplayPower, MockMotionSensor, PowerState},
        test_helpers::{MockHttpClient, rand::FakeRandom},
    };

    /// Where the fake clock starts, chosen so that subtracting the display interval from it when
    /// setting the initial last_change does not underflow
    const START_TIME: Duration = Duration::from_secs(30);

    /// A mirror directory of this test's own.
    ///
    /// Without one, [run] would mirror the album into the real `XDG_DATA_HOME`, which is both a
    /// surprise for whoever runs the tests and a way for one test to see another's photos -- a
    /// login-failure test passed or failed depending on what an earlier run had left behind.
    fn with_own_mirror(cli_command: &str) -> String {
        let directory = std::env::temp_dir().join(format!(
            "syno-photo-frame-run-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&directory);
        format!("{cli_command} --mirror-dir {}", directory.display())
    }

    #[test]
    fn when_login_fails_with_api_error_then_loop_terminates() {
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        const EXPECTED_API_URL: &str = "http://fake.dsm.addr/aa/sharing/webapi/entry.cgi";

        let mut client_stub = MockHttpClient::new();
        client_stub
            .expect_post()
            .withf(|url, form, query, _| {
                url == EXPECTED_API_URL
                    && test_helpers::is_login_form(form, "FakeSharingId")
                    && query.is_empty()
            })
            .returning(|_, _, _, _| {
                let mut error_response = test_helpers::new_ok_response();
                error_response
                    .expect_json::<ApiResponse<Login>>()
                    .return_once(|| {
                        Ok(ApiResponse {
                            success: false,
                            error: Some(Error { code: 42 }),
                            data: None,
                        })
                    });
                Ok(error_response)
            });
        /* Avoid overflow when setting initial last_change */
        const DISPLAY_INTERVAL: u64 = 30;
        MockClock::set_time(Duration::from_secs(DISPLAY_INTERVAL));
        let mut sdl_stub = MockSdl::new().with_default_expectations();
        /* Hack: Break the loop eventually in case of assertion failure */
        sdl_stub
            .expect_handle_quit_event()
            .times(..5000)
            .returning(|| Ok(()));
        let cli_command = format!(
            "syno-photo-frame {SHARE_LINK} \
             --interval {DISPLAY_INTERVAL} \
             --disable-update-check \
             --splash assets/test_loading.jpeg"
        );

        let result = run(
            &Cli::parse_from(with_own_mirror(&cli_command).split(' ')),
            (&client_stub, &Jar::default()),
            &mut sdl_stub,
            FakeRandom::default(),
            "1.2.3",
            &MockEnv::default(),
            Standby::disabled(),
            Commands::new(),
        );

        assert!(result.is_err_and(|e| e.is::<LoginError>()));
        client_stub.checkpoint();
    }

    #[test]
    fn when_login_fails_with_http_error_then_loop_terminates() {
        let mut client_stub = MockHttpClient::new();
        client_stub.expect_post().returning(|_, _, _, _| {
            let mut error_response = MockHttpResponse::new();
            error_response
                .expect_status()
                .return_const(StatusCode::FORBIDDEN);
            Ok(error_response)
        });
        /* Avoid overflow when setting initial last_change */
        const DISPLAY_INTERVAL: u64 = 30;
        MockClock::set_time(Duration::from_secs(DISPLAY_INTERVAL));
        let mut sdl_stub = MockSdl::new().with_default_expectations();
        /* Hack: Break the loop eventually in case of assertion failure */
        sdl_stub
            .expect_handle_quit_event()
            .times(..5000)
            .returning(|| Ok(()));
        let cli_command = format!(
            "syno-photo-frame http://fake.dsm.addr/aa/sharing/FakeSharingId \
            --interval {DISPLAY_INTERVAL} \
            --disable-update-check \
            --splash assets/test_loading.jpeg"
        );

        let result = run(
            &Cli::parse_from(with_own_mirror(&cli_command).split(' ')),
            (&client_stub, &Jar::default()),
            &mut sdl_stub,
            FakeRandom::default(),
            "1.2.3",
            &MockEnv::default(),
            Standby::disabled(),
            Commands::new(),
        );

        assert!(result.is_err_and(|e| e.is::<LoginError>()));
        client_stub.checkpoint();
    }

    #[test]
    fn when_getting_photo_fails_with_http_error_loop_continues() {
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";

        let mut client_stub = MockHttpClient::new();
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_login_form(form, "FakeSharingId"))
            .return_once(|_, _, _, _| Ok(test_helpers::new_success_response_with_json(Login {})));
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_list_form(form))
            .returning(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(1, "missing_photo1"),
                        test_helpers::new_photo_dto(2, "photo2"),
                    ],
                }))
            });
        /* Simulate failing GET photo bytes request */
        client_stub
            .expect_get()
            .withf(|_, form| {
                test_helpers::is_get_photo_form(form, "FakeSharingId", "1", "missing_photo1", "xl")
            })
            .returning(|_, _| {
                let mut error_response = MockHttpResponse::new();
                error_response
                    .expect_status()
                    .return_const(StatusCode::NOT_FOUND);
                Ok(error_response)
            });
        client_stub
            .expect_get()
            .withf(|_, form| {
                test_helpers::is_get_photo_form(form, "FakeSharingId", "2", "photo2", "xl")
            })
            .returning(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[])));
                Ok(get_photo_response)
            });

        /* Avoid overflow when setting initial last_change */
        const DISPLAY_INTERVAL: u64 = 30;
        MockClock::set_time(Duration::from_secs(DISPLAY_INTERVAL));
        let mut sdl_stub = MockSdl::new();
        {
            sdl_stub.expect_size().return_const((198, 102));
            sdl_stub.expect_clear_canvas().return_const(());
            sdl_stub
                .expect_copy_texture_to_canvas()
                .returning(|_| Ok(()));
            sdl_stub.expect_fill_canvas().returning(|_| Ok(()));
            sdl_stub.expect_present_canvas().return_const(());
            sdl_stub.expect_update_texture().returning(|_, _| Ok(()));
        }
        sdl_stub.expect_swap_textures().returning(|| {
            MockClock::advance(Duration::from_secs(1));
        });
        sdl_stub.expect_handle_quit_event().returning(|| {
            /* Until swap_textures is called (with an error image) and advances the time, return
             * Ok. Afterward, break the loop with a simulated Quit event to finish the test */
            if MockClock::time() <= Duration::from_secs(DISPLAY_INTERVAL) {
                Ok(())
            } else {
                Err(QuitEvent)
            }
        });
        let cli_command = format!(
            "syno-photo-frame {SHARE_LINK} \
            --interval {DISPLAY_INTERVAL} \
            --disable-update-check \
            --transition none \
            --splash assets/test_loading.jpeg"
        );

        // let _ = SimpleLogger::new().init(); /* cargo test -- --show-output */
        let result = run(
            &Cli::parse_from(with_own_mirror(&cli_command).split(' ')),
            (&client_stub, &Jar::default()),
            &mut sdl_stub,
            FakeRandom::default(),
            "1.2.3",
            &MockEnv::default().with_default_expectations(),
            Standby::disabled(),
            Commands::new(),
        );

        /* If failed request bubbled up its error and broke the main slideshow loop, we would
         * observe it here as the error type would be different from Quit */
        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        client_stub.checkpoint();
    }

    #[test]
    fn when_getting_photo_fails_with_api_error_loop_continues() {
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";

        let mut client_stub = MockHttpClient::new();
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_login_form(form, "FakeSharingId"))
            .return_once(|_, _, _, _| Ok(test_helpers::new_success_response_with_json(Login {})));
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_list_form(form))
            .returning(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(1, "bad_photo1"),
                        test_helpers::new_photo_dto(2, "photo2"),
                    ],
                }))
            });
        /* Simulate failing GET photo bytes request */
        client_stub
            .expect_get()
            .withf(|_, form| {
                test_helpers::is_get_photo_form(form, "FakeSharingId", "1", "bad_photo1", "xl")
            })
            .returning(|_, _| {
                let mut error_response = MockHttpResponse::new();
                error_response.expect_status().return_const(StatusCode::OK);
                error_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from("{ \"bad\": \"data\" }")));
                Ok(error_response)
            });
        client_stub
            .expect_get()
            .withf(|_, form| {
                test_helpers::is_get_photo_form(form, "FakeSharingId", "2", "photo2", "xl")
            })
            .returning(|_, _| {
                let mut get_photo_response = test_helpers::new_ok_response();
                get_photo_response
                    .expect_bytes()
                    .return_once(|| Ok(Bytes::from_static(&[])));
                Ok(get_photo_response)
            });

        /* Avoid overflow when setting initial last_change */
        const DISPLAY_INTERVAL: u64 = 30;
        MockClock::set_time(Duration::from_secs(DISPLAY_INTERVAL));
        let mut sdl_stub = MockSdl::new();
        {
            sdl_stub.expect_size().return_const((198, 102));
            sdl_stub.expect_clear_canvas().return_const(());
            sdl_stub
                .expect_copy_texture_to_canvas()
                .returning(|_| Ok(()));
            sdl_stub.expect_fill_canvas().returning(|_| Ok(()));
            sdl_stub.expect_present_canvas().return_const(());
            sdl_stub.expect_update_texture().returning(|_, _| Ok(()));
        }
        sdl_stub.expect_swap_textures().returning(|| {
            MockClock::advance(Duration::from_secs(1));
        });
        sdl_stub.expect_handle_quit_event().returning(|| {
            /* Until swap_textures is called (with an error image) and advances the time, return
             * Ok. Afterward, break the loop with a simulated Quit event to finish the test */
            if MockClock::time() <= Duration::from_secs(DISPLAY_INTERVAL) {
                Ok(())
            } else {
                Err(QuitEvent)
            }
        });
        let cli_command = format!(
            "syno-photo-frame {SHARE_LINK} \
            --interval {DISPLAY_INTERVAL} \
            --disable-update-check \
            --transition none \
            --splash assets/test_loading.jpeg"
        );

        // let _ = SimpleLogger::new().init(); /* cargo test -- --show-output */
        let result = run(
            &Cli::parse_from(with_own_mirror(&cli_command).split(' ')),
            (&client_stub, &Jar::default()),
            &mut sdl_stub,
            FakeRandom::default(),
            "1.2.3",
            &MockEnv::default().with_default_expectations(),
            Standby::disabled(),
            Commands::new(),
        );

        /* If failed request bubbled up its error and broke the main slideshow loop, we would
         * observe it here as the error type would be different from Quit */
        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        client_stub.checkpoint();
    }

    /// A Synology or Immich album cannot be changed from the web app, but the frame showing it is
    /// controlled from there like any other
    #[cfg(feature = "web")]
    #[test]
    fn when_the_backend_is_not_ftp_then_the_web_app_serves_the_frame_alone() {
        use std::io::{Read, Write};

        let mut client_stub = MockHttpClient::new();
        /* The login fails, which is what ends the run; the web app is started before it and
         * keeps serving */
        client_stub.expect_post().returning(|_, _, _, _| {
            let mut error_response = test_helpers::new_ok_response();
            error_response
                .expect_json::<ApiResponse<Login>>()
                .return_once(|| {
                    Ok(ApiResponse {
                        success: false,
                        error: Some(Error { code: 42 }),
                        data: None,
                    })
                });
            Ok(error_response)
        });
        MockClock::set_time(START_TIME);
        let mut sdl_stub = MockSdl::new().with_default_expectations();
        sdl_stub
            .expect_handle_quit_event()
            .times(..5000)
            .returning(|| Ok(()));
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("an ephemeral port")
            .port();
        let cli_command = format!(
            "syno-photo-frame http://fake.dsm.addr/aa/sharing/FakeSharingId \
             --disable-update-check \
             --splash assets/test_loading.jpeg \
             --web-password hunter2hunter2 \
             --web-bind 127.0.0.1:{port}"
        );

        let result = run(
            &Cli::parse_from(with_own_mirror(&cli_command).split_whitespace()),
            (&client_stub, &Jar::default()),
            &mut sdl_stub,
            FakeRandom::default(),
            "1.2.3",
            &MockEnv::default(),
            Standby::disabled(),
            Commands::new(),
        );
        assert!(
            result.as_ref().is_err_and(|error| error.is::<LoginError>()),
            "the run ends on the failed login, not on --web-password: {result:?}"
        );

        let mut stream =
            std::net::TcpStream::connect(("127.0.0.1", port)).expect("the web app is listening");
        {
            use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
            write!(
                stream,
                "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
                 Authorization: Basic {}\r\nConnection: close\r\n\r\n",
                BASE64.encode("frame:hunter2hunter2")
            )
            .unwrap();
        }
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "was {answer}");
        assert!(
            answer.contains(r#""album_can_be_changed":false"#),
            "was {answer}"
        );
    }

    /// Standby has to pause the slideshow rather than let it run against a switched off display,
    /// and must leave the display switched on when the application exits
    #[test]
    fn when_no_motion_is_detected_then_the_slideshow_pauses_and_the_display_is_restored_on_exit() {
        const STANDBY_TIMEOUT: Duration = Duration::from_secs(5);
        let mut sequence = Sequence::new();
        let mut display_power = MockDisplayPower::new();
        display_power
            .expect_set()
            .with(eq(PowerState::Standby))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        display_power
            .expect_set()
            .with(eq(PowerState::On))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));

        let mut sdl_stub = MockSdl::new().with_default_expectations();
        let displayed_at = record_displayed_photos(&mut sdl_stub);
        let photos = Arc::clone(&displayed_at);
        let end = START_TIME + Duration::from_secs(60);
        sdl_stub.expect_handle_quit_event().returning(move || {
            match photos.lock().unwrap().len() {
                /* Fetching the first photo takes an unpredictable number of iterations, so the
                 * clock is held still until it is on screen */
                0 => (),
                _ if MockClock::time() >= end => return Err(QuitEvent),
                _ => MockClock::advance(LOOP_SLEEP_DURATION),
            }
            std::thread::yield_now();
            Ok(())
        });

        let result = run_with_standby(&mut sdl_stub, STANDBY_TIMEOUT, || {
            Standby::new(motion_sensor(|| Ok(false)), Box::new(display_power))
        });

        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        /* Without the pause, the display interval would have fitted two more photos into the minute
         * this test covers */
        let displayed_at = displayed_at.lock().unwrap();
        assert!(
            displayed_at
                .iter()
                .all(|at| *at < START_TIME + STANDBY_TIMEOUT * 2),
            "no photo may be displayed once the display is off, was {displayed_at:?}"
        );
    }

    #[test]
    fn when_motion_is_detected_then_the_slideshow_resumes() {
        const STANDBY_TIMEOUT: Duration = Duration::from_secs(5);
        /* Somebody walks in well after the display went to standby */
        const MOTION_AT: Duration = Duration::from_secs(60);
        let mut sequence = Sequence::new();
        let mut display_power = MockDisplayPower::new();
        display_power
            .expect_set()
            .with(eq(PowerState::Standby))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        /* Exactly once, and not again when dropped, because the frame ends up awake */
        let woke_up = Arc::new(AtomicBool::new(false));
        let switched_on = Arc::clone(&woke_up);
        display_power
            .expect_set()
            .with(eq(PowerState::On))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(move |_| {
                switched_on.store(true, Ordering::SeqCst);
                Ok(())
            });

        let mut sdl_stub = MockSdl::new().with_default_expectations();
        let displayed_at = record_displayed_photos(&mut sdl_stub);
        let photos = Arc::clone(&displayed_at);
        sdl_stub.expect_handle_quit_event().returning(move || {
            let displayed = photos.lock().unwrap().len();
            if displayed == 0 {
                /* Fetching a photo takes an unpredictable number of iterations, so the clock is
                 * held still while the test waits for one */
            } else if !woke_up.load(Ordering::SeqCst) {
                /* Let time pass, so that the display first goes to standby and the motion reported
                 * afterwards gets a chance to be confirmed */
                MockClock::advance(LOOP_SLEEP_DURATION);
            } else if displayed >= 2 {
                return Err(QuitEvent);
            }
            std::thread::yield_now();
            Ok(())
        });

        let result = run_with_standby(&mut sdl_stub, STANDBY_TIMEOUT, || {
            Standby::new(
                motion_sensor(|| Ok(MockClock::time() > MOTION_AT)),
                Box::new(display_power),
            )
        });

        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        let displayed_at = displayed_at.lock().unwrap();
        assert!(
            displayed_at.iter().any(|at| *at > MOTION_AT),
            "a photo must be displayed again after waking up, was {displayed_at:?}"
        );
    }

    /* Controls, sent through the command channel while the slideshow runs */

    /// Holds the mock clock still for a moment of real time after each photo appears, so that the
    /// fetcher has the next one decoded before any interval can pass. Without it, a whole test's
    /// worth of mock time can go by while the next photo is still being decoded, and "no photo was
    /// shown" passes whether the slideshow was paused or not.
    struct Settle {
        shown: usize,
        at: std::time::Instant,
    }

    impl Settle {
        fn new() -> Self {
            Self {
                shown: 0,
                at: std::time::Instant::now(),
            }
        }

        fn ready(&mut self, shown: usize) -> bool {
            if shown != self.shown {
                self.shown = shown;
                self.at = std::time::Instant::now();
            }
            self.at.elapsed() >= Duration::from_millis(300)
        }
    }

    /// Long enough to show several photos at the 30 s interval of [run_with_commands]
    const SEVERAL_INTERVALS: Duration = Duration::from_secs(180);
    const NO_STANDBY: Duration = Duration::from_secs(300);

    #[test]
    fn when_paused_the_photo_stays_on_screen() {
        let commands = Commands::new();
        let sender = commands.sender();
        let mut sdl_stub = MockSdl::new().with_default_expectations();
        let displayed_at = record_displayed_photos(&mut sdl_stub);
        let photos = Arc::clone(&displayed_at);
        let end = START_TIME + SEVERAL_INTERVALS;
        let mut paused = false;
        let mut settle = Settle::new();
        sdl_stub.expect_handle_quit_event().returning(move || {
            let shown = photos.lock().unwrap().len();
            match shown {
                0 => (),
                _ if MockClock::time() >= end => return Err(QuitEvent),
                _ if !settle.ready(shown) => (),
                _ => {
                    if !paused {
                        sender.send(Command::SetPaused(true)).unwrap();
                        paused = true;
                    }
                    MockClock::advance(LOOP_SLEEP_DURATION);
                }
            }
            std::thread::yield_now();
            Ok(())
        });

        let result = run_with_commands(&mut sdl_stub, NO_STANDBY, Standby::disabled, commands);

        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        let displayed_at = displayed_at.lock().unwrap();
        assert_eq!(
            displayed_at.len(),
            1,
            "no photo may follow once paused, was {displayed_at:?}"
        );
    }

    #[test]
    fn next_photo_while_paused_shows_one_photo_and_stays_paused() {
        let commands = Commands::new();
        let sender = commands.sender();
        let mut sdl_stub = MockSdl::new().with_default_expectations();
        let displayed_at = record_displayed_photos(&mut sdl_stub);
        let photos = Arc::clone(&displayed_at);
        let next_at = START_TIME + Duration::from_secs(60);
        let end = START_TIME + SEVERAL_INTERVALS;
        let (mut paused, mut asked) = (false, false);
        let mut settle = Settle::new();
        sdl_stub.expect_handle_quit_event().returning(move || {
            let shown = photos.lock().unwrap().len();
            match shown {
                0 => (),
                _ if MockClock::time() >= end => return Err(QuitEvent),
                _ if !settle.ready(shown) => (),
                _ => {
                    if !paused {
                        sender.send(Command::SetPaused(true)).unwrap();
                        paused = true;
                    }
                    if !asked && MockClock::time() >= next_at {
                        sender.send(Command::NextPhoto).unwrap();
                        asked = true;
                    }
                    MockClock::advance(LOOP_SLEEP_DURATION);
                }
            }
            std::thread::yield_now();
            Ok(())
        });

        let result = run_with_commands(&mut sdl_stub, NO_STANDBY, Standby::disabled, commands);

        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        let displayed_at = displayed_at.lock().unwrap();
        assert_eq!(
            displayed_at.len(),
            2,
            "exactly one photo for the one request, was {displayed_at:?}"
        );
        assert!(displayed_at[1] >= next_at);
    }

    #[test]
    fn with_the_display_mode_off_the_slideshow_pauses_and_next_photo_is_ignored() {
        let mut sequence = Sequence::new();
        let mut display_power = MockDisplayPower::new();
        display_power
            .expect_set()
            .with(eq(PowerState::Standby))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        /* When dropped, since the frame ends switched off */
        display_power
            .expect_set()
            .with(eq(PowerState::On))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        let commands = Commands::new();
        let sender = commands.sender();
        let mut sdl_stub = MockSdl::new().with_default_expectations();
        let displayed_at = record_displayed_photos(&mut sdl_stub);
        let photos = Arc::clone(&displayed_at);
        let end = START_TIME + SEVERAL_INTERVALS;
        let mut switched_off = false;
        let mut settle = Settle::new();
        sdl_stub.expect_handle_quit_event().returning(move || {
            let shown = photos.lock().unwrap().len();
            match shown {
                0 => (),
                _ if MockClock::time() >= end => return Err(QuitEvent),
                _ if !settle.ready(shown) => (),
                _ => {
                    if !switched_off {
                        sender
                            .send(Command::SetDisplayMode(DisplayMode::Off))
                            .unwrap();
                        sender.send(Command::NextPhoto).unwrap();
                        switched_off = true;
                    }
                    MockClock::advance(LOOP_SLEEP_DURATION);
                }
            }
            std::thread::yield_now();
            Ok(())
        });

        let result = run_with_commands(
            &mut sdl_stub,
            NO_STANDBY,
            || Standby::display_only(Box::new(display_power)),
            commands,
        );

        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        let displayed_at = displayed_at.lock().unwrap();
        assert_eq!(
            displayed_at.len(),
            1,
            "nothing may be shown on a display switched off, was {displayed_at:?}"
        );
    }

    #[test]
    fn a_changed_interval_paces_the_slideshow_from_then_on() {
        let commands = Commands::new();
        let sender = commands.sender();
        let mut sdl_stub = MockSdl::new().with_default_expectations();
        let displayed_at = record_displayed_photos(&mut sdl_stub);
        let photos = Arc::clone(&displayed_at);
        let end = START_TIME + SEVERAL_INTERVALS;
        let mut changed = false;
        let mut settle = Settle::new();
        sdl_stub.expect_handle_quit_event().returning(move || {
            let shown = photos.lock().unwrap().len();
            match shown {
                0 => (),
                _ if MockClock::time() >= end => return Err(QuitEvent),
                _ if !settle.ready(shown) => (),
                _ => {
                    if !changed {
                        sender
                            .send(Command::Set(
                                Setting::PhotoChangeInterval,
                                Duration::from_secs(100),
                            ))
                            .unwrap();
                        changed = true;
                    }
                    MockClock::advance(LOOP_SLEEP_DURATION);
                }
            }
            std::thread::yield_now();
            Ok(())
        });

        let result = run_with_commands(&mut sdl_stub, NO_STANDBY, Standby::disabled, commands);

        assert!(result.is_err_and(|e| e.is::<QuitEvent>()));
        let displayed_at = displayed_at.lock().unwrap();
        /* At 30 s, 180 s would have fitted six photos; at 100 s it fits two */
        assert_eq!(displayed_at.len(), 2, "was {displayed_at:?}");
    }

    /// Runs the slideshow against a Synology backend that always has photos to offer, so that the
    /// test only observes what standby does to the pacing
    /// A panic in the fetching thread used to leave the main loop waiting for a photo that could
    /// never arrive, with the last one on screen and nothing logged to say why.
    #[test]
    fn a_dead_photo_fetcher_ends_the_slideshow_instead_of_freezing_it() {
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        let mut client_stub = MockHttpClient::new();
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_login_form(form, "FakeSharingId"))
            .return_once(|_, _, _, _| Ok(test_helpers::new_success_response_with_json(Login {})));
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_list_form(form))
            .returning(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![test_helpers::new_photo_dto(1, "photo1")],
                }))
            });
        /* Stands in for any panic on the fetching thread, the blur workers being the real one */
        client_stub
            .expect_get()
            .returning(|_, _| panic!("pretending the fetching thread fell over"));

        let mut sdl_stub = MockSdl::new().with_default_expectations();
        sdl_stub.expect_handle_quit_event().returning(|| {
            MockClock::advance(LOOP_SLEEP_DURATION);
            std::thread::yield_now();
            Ok(())
        });
        MockClock::set_time(START_TIME);
        let cli_command = format!(
            "syno-photo-frame {SHARE_LINK} --interval 30 --disable-update-check --transition none --splash assets/test_loading.jpeg"
        );

        /* thread::scope resumes a scoped thread's panic when it joins, so the loop's own error is
         * overridden by that panic. Catching it here keeps the test about the thing that matters:
         * run returns instead of spinning for ever. */
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run(
                &Cli::parse_from(with_own_mirror(&cli_command).split_whitespace()),
                (&client_stub, &Jar::default()),
                &mut sdl_stub,
                FakeRandom::default(),
                "1.2.3",
                &MockEnv::default().with_default_expectations(),
                Standby::disabled(),
                Commands::new(),
            )
        }));

        assert!(
            result.is_err(),
            "the frame has to end rather than wait for a photo that can never arrive"
        );
    }

    fn run_with_standby(
        sdl: &mut MockSdl,
        standby_timeout: Duration,
        standby: impl FnOnce() -> Standby,
    ) -> Result<()> {
        run_with_commands(sdl, standby_timeout, standby, Commands::new())
    }

    /// Like [run_with_standby], with a command channel the test can send through while it runs
    fn run_with_commands(
        sdl: &mut MockSdl,
        standby_timeout: Duration,
        standby: impl FnOnce() -> Standby,
        commands: Commands,
    ) -> Result<()> {
        const SHARE_LINK: &str = "http://fake.dsm.addr/aa/sharing/FakeSharingId";
        const DISPLAY_INTERVAL: u64 = 30;
        debug_assert_eq!(START_TIME, Duration::from_secs(DISPLAY_INTERVAL));

        let mut client_stub = MockHttpClient::new();
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_login_form(form, "FakeSharingId"))
            .return_once(|_, _, _, _| Ok(test_helpers::new_success_response_with_json(Login {})));
        client_stub
            .expect_post()
            .withf(|_, form, _, _| test_helpers::is_list_form(form))
            .returning(|_, _, _, _| {
                Ok(test_helpers::new_success_response_with_json(List {
                    list: vec![
                        test_helpers::new_photo_dto(1, "photo1"),
                        test_helpers::new_photo_dto(2, "photo2"),
                    ],
                }))
            });
        client_stub.expect_get().returning(|_, _| {
            let mut response = test_helpers::new_ok_response();
            response.expect_bytes().return_once(|| {
                Ok(Bytes::from_static(include_bytes!(
                    "../assets/test_loading.jpeg"
                )))
            });
            Ok(response)
        });

        /* Avoid overflow when setting the initial last_change, and only build the standby afterward
         * so that it starts counting from the same point in time */
        MockClock::set_time(START_TIME);
        let cli_command = format!(
            "syno-photo-frame {SHARE_LINK} --interval {DISPLAY_INTERVAL} --motion-sensor-timeout {} --disable-update-check --transition none --splash assets/test_loading.jpeg",
            standby_timeout.as_secs()
        );

        run(
            &Cli::parse_from(with_own_mirror(&cli_command).split_whitespace()),
            (&client_stub, &Jar::default()),
            sdl,
            FakeRandom::default(),
            "1.2.3",
            &MockEnv::default().with_default_expectations(),
            standby(),
            commands,
        )
    }

    /// Records when each photo was put on screen, which is what the pacing assertions look at
    fn record_displayed_photos(sdl: &mut MockSdl) -> Arc<Mutex<Vec<Duration>>> {
        /* Needed by the transition, which these tests reach unlike those that fail at login */
        sdl.expect_clear_canvas().return_const(());
        let displayed_at = Arc::new(Mutex::new(vec![]));
        let recorder = Arc::clone(&displayed_at);
        sdl.expect_swap_textures().returning(move || {
            recorder.lock().unwrap().push(MockClock::time());
        });
        displayed_at
    }

    fn motion_sensor(
        is_motion_detected: impl Fn() -> Result<bool> + Send + 'static,
    ) -> Box<dyn crate::standby::MotionSensor> {
        let mut sensor = MockMotionSensor::new();
        sensor.expect_is_motion_detected().returning(move || {
            let is_motion_detected = &is_motion_detected;
            is_motion_detected()
        });
        Box::new(sensor)
    }

    impl MockSdl {
        pub fn with_default_expectations(mut self) -> Self {
            self.expect_size().return_const((198, 102));
            self.expect_update_texture().returning(|_, _| Ok(()));
            self.expect_copy_texture_to_canvas().returning(|_| Ok(()));
            self.expect_fill_canvas().returning(|_| Ok(()));
            self.expect_present_canvas().return_const(());
            self
        }
    }

    impl MockEnv {
        pub fn with_default_expectations(mut self) -> Self {
            self.expect_var().returning(|_| Ok("en_GB".to_string()));
            self
        }
    }

    /// What the editor's "fit the screen" crops to. The frame turns every photo by its rotation
    /// before fitting it, so on a screen hung on its side a portrait photo is the one that fills it.
    #[cfg(feature = "web")]
    #[test]
    fn a_photo_fills_a_screen_hung_on_its_side_when_it_is_the_other_way_round() {
        use cli::Rotation::*;
        for (rotation, filling_shape) in [
            (D0, (1920, 1080)),
            (D90, (1080, 1920)),
            (D180, (1920, 1080)),
            (D270, (1080, 1920)),
        ] {
            assert_eq!(
                filling((1920, 1080), rotation),
                filling_shape,
                "{rotation:?}"
            );
        }
    }
}
