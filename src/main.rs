use std::{sync::Arc, time::Duration};

use anyhow::{Result, bail};
use log::LevelFilter;
use simple_logger::SimpleLogger;

use syno_photo_frame::{
    self, LoginError, QuitEvent, RandomImpl,
    cli::{Cli, Parser},
    env::EnvImpl,
    error::AnyhowErrorMapper,
    frame_state::Commands,
    http::ClientBuilder,
    logging::LoggingClientDecorator,
    sdl::{self, SdlWrapper},
    standby::{self, CommandDisplayPower, Standby},
};

/// Sends panics through the logger as well as to stderr.
///
/// A panic in a worker thread does not stop the frame, it quietly removes a piece of it, so the
/// evidence has to survive in the same place as every other line the frame writes. The default
/// hook only reaches stderr, which under the documented crontab autostart ends up somewhere
/// different from the log and under systemd carries none of the logger's formatting.
///
/// The default hook is kept and called afterwards, so `RUST_BACKTRACE=1` still prints a
/// backtrace. The cost is that the message itself appears twice, which is a fair trade for a
/// line that only appears when something has already gone wrong.
fn log_panics() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        log::error!(
            "Thread '{}' panicked: {info}",
            thread.name().unwrap_or("unnamed")
        );
        default_hook(info);
    }));
}

fn main() -> Result<()> {
    SimpleLogger::new()
        .with_level(LevelFilter::Info) /* Default */
        .env() /* Allow overwriting default level with RUST_LOG env var */
        .init()?;
    log_panics();

    if let Err(error) = init_and_run() {
        if error.is::<QuitEvent>() {
            return Ok(());
        }
        /* Alternate form, so the advice added further in and the failure it explains are both
         * logged rather than only the outermost one */
        log::error!("{error:#}");
        bail!(error)
    }
    Ok(())
}

/// Setup "real" dependencies and run
fn init_and_run() -> Result<()> {
    let cli = Cli::parse();

    /* Motion sensor. Set up before SDL, so that a missing sensor or an unusable display power
     * command is reported before the screen is taken over by the slideshow. */
    let standby = match cli.motion_sensor_gpio {
        /* Without a sensor the display is still switched when Home Assistant or the web app
         * sets the display mode to off */
        None if cli.mqtt_broker.is_some() || cli.web_password.is_some() => Standby::display_only(
            Box::new(CommandDisplayPower::new(&cli.display_power_command)?),
        ),
        None => Standby::disabled(),
        Some(gpio_pin) => {
            /* The command is validated before the sensor is opened, so that a typo in it is
             * reported even on a machine that has no GPIO */
            let display_power = CommandDisplayPower::new(&cli.display_power_command)?;
            Standby::new(
                standby::new_motion_sensor(gpio_pin)?,
                Box::new(display_power),
            )
        }
    };

    /* HTTP client */
    let cookie_store = Arc::new(reqwest::cookie::Jar::default());
    let http_client = ClientBuilder::new()
        .cookie_provider(Arc::clone(&cookie_store))
        .timeout(Duration::from_secs(cli.timeout_seconds as u64))
        .build()?;

    /* SDL */
    let sdl = sdl::init()?;
    let video = sdl.video().map_err_to_anyhow()?;
    let display_size = sdl::display_size(&video)?;
    let canvas = sdl::create_canvas(&video, display_size)?;
    let texture_creator = canvas.texture_creator();

    let events = sdl.event_pump().map_err_to_anyhow()?;

    let ttf = sdl::init_ttf()?;

    let mut sdl = SdlWrapper::new(canvas, &texture_creator, events, &ttf)?;

    syno_photo_frame::run(
        &cli,
        (
            &LoggingClientDecorator::new(http_client).with_level(log::Level::Trace),
            cookie_store.as_ref(),
        ),
        &mut sdl,
        RandomImpl,
        env!("CARGO_PKG_VERSION"),
        &EnvImpl,
        standby,
        Commands::new(),
    )
    .map_err(|error| explain_login_failure(&cli, error))
}

/// Turns a failed login into advice that fits the backend in use.
///
/// A rejected FTP login has nothing to do with shared albums or link protection, and telling
/// somebody staring at "530 Login incorrect" to check their album's sharing settings sends them
/// looking in the wrong place entirely.
fn explain_login_failure(cli: &Cli, error: anyhow::Error) -> anyhow::Error {
    if !error.is::<LoginError>() {
        return error;
    }
    match cli.share_link.scheme() {
        "ftp" | "ftps" => error.context(
            "Login failed. Check the user name in the share link and the password given with \
             --password; see --help for the ways it can be passed. Leaving the user out of the \
             link logs in anonymously.",
        ),
        _ => error.context(
            "Login failed. Make sure the share link is pointing to a *publicly shared album*. If \
             the album's password link protection is enabled, use the --password option with a \
             valid password.",
        ),
    }
}
