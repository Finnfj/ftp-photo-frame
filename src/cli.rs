//! CLI options

pub use clap::Parser;

use std::{net::SocketAddr, path::PathBuf, time::Duration};

use anyhow::{Result, bail};
use clap::{ValueEnum, builder::TypedValueParser as _};

use crate::{frame_state::Setting, http::Url};

/// Synology Photos, Immich or FTP album fullscreen slideshow
///
/// Project website: <https://github.com/caleb9/syno-photo-frame>
#[derive(Debug, Parser)]
#[command(author, version, about)]
pub struct Cli {
    /// Backend service hosting a shared photo album
    #[arg(long = "backend", value_enum, default_value_t = Backend::Auto)]
    pub backend: Backend,

    /// Link to a publicly shared album on Synology Photos or Immich, or an ftp://user@host/path
    /// link to a directory of photos on an FTP server (ftps:// requires a build with the "ftps"
    /// feature)
    ///
    /// Note that the album's privacy settings must be set to Public. For an FTP link, the user name
    /// is taken from the link, and an anonymous login is used when it is omitted
    pub share_link: Url,

    /// Link protection password if set in the album sharing settings, or the FTP account's password
    ///
    /// Prefer the environment variable, for the same reason --web-password already advises it: a
    /// password given on the command line is visible to every other user of the machine in the
    /// process list. The systemd unit passes it this way.
    #[arg(
        short = 'p',
        long = "password",
        env = "SYNO_PHOTO_FRAME_PASSWORD",
        hide_env_values = true
    )]
    pub password: Option<String>,

    /// Photo change interval in seconds
    ///
    /// Between 5 and 3600. Note that it is only guaranteed that the display time will
    /// not be shorter than specified value, but it may exceed this value if next photo fetching and
    /// processing takes longer time
    #[arg(
        short = 'i',
        long = "interval",
        default_value = "30",
        value_parser = try_parse_duration)]
    pub photo_change_interval: Duration,

    /// Slideshow ordering
    #[arg(short = 'o', long, value_enum, default_value_t = Order::ByDate)]
    pub order: Order,

    /// Start at randomly selected photo, then continue according to --order
    #[arg(long, default_value_t = false)]
    pub random_start: bool,

    /// Transition effect
    #[arg(short = 't', long, value_enum, default_value_t = Transition::Crossfade)]
    pub transition: Transition,

    /// Background fill effect
    #[arg(long, value_enum, default_value_t = Background::Blur)]
    pub background: Background,

    /// Rotate display to match screen orientation
    #[arg(
        long = "rotate",
        default_value = "0",
        value_parser =
            clap::builder::PossibleValuesParser::new(ROTATIONS).map(Rotation::from)
    )]
    pub rotation: Rotation,

    /// BCM number of a GPIO pin a motion sensor is connected to
    ///
    /// When set, the display is switched to standby after --motion-sensor-timeout without detected
    /// motion, and switched back on as soon as motion is detected again. Pin 23 is a common choice.
    /// Requires a Linux build with the "motion-sensor" feature enabled
    #[arg(long = "motion-sensor-gpio", value_name = "PIN")]
    pub motion_sensor_gpio: Option<u8>,

    /// Time motion has to be clear before the display is switched to standby, in seconds
    ///
    /// Counted from the moment motion clears, i.e. after --motion-hold. Between 5 and 3600.
    /// Requires --motion-sensor-gpio
    #[arg(
        long = "motion-sensor-timeout",
        value_name = "SECONDS",
        default_value = "300",
        value_parser = try_parse_duration)]
    pub motion_sensor_timeout: Duration,

    /// Time motion stays on after the last movement the sensor saw, in seconds
    ///
    /// The sensor board usually has a hold time of its own, set with a trimpot; turn that to its
    /// shortest setting, because this can only lengthen it. Between 0 and 600. Requires
    /// --motion-sensor-gpio
    #[arg(
        long = "motion-hold",
        value_name = "SECONDS",
        default_value = "0",
        value_parser = try_parse_motion_hold)]
    pub motion_hold: Duration,

    /// Command switching the display on and off. Requires --motion-sensor-gpio, --mqtt-broker or
    /// --web-password
    ///
    /// The {state} placeholder is replaced with 1 to switch the display on, and with 0 to switch it
    /// to standby. The command is executed directly rather than through a shell, so anything more
    /// elaborate has to be wrapped in a script
    #[arg(long, default_value = DEFAULT_DISPLAY_POWER_COMMAND, value_name = "COMMAND")]
    pub display_power_command: String,

    /// Path to a JPEG file to display during startup, replacing the default splash-screen
    #[arg(long)]
    pub splash: Option<PathBuf>,

    /// Enable display of photo shooting datetime and location (if available)
    ///
    /// Date format is determined by the --datetime-format option, and system's locale.
    #[arg(long, default_value_t = false)]
    pub display_photo_info: bool,

    /// Format for datetime display. Requires --display-photo-info.
    ///
    /// See https://docs.rs/chrono/latest/chrono/format/strftime/ for possible formatting syntax.
    /// Default is "%x" (date only, according to system's locale). Adjust LC_ALL, LC_TIME or LANG
    /// environment variables to control the format (see https://wiki.debian.org/Locale).
    /// Fallback locale: POSIX
    #[arg(long)]
    pub datetime_format: Option<String>,

    /// Color of datetime and location text
    ///
    /// Useful only with `--display-photo-info`. Accepts hexadecimal RGB color code (e.g. "FFAA00").
    /// Orange by default.
    #[arg(long, default_value = "FFAA00")]
    pub text_color: String,

    /// Network request timeout in seconds
    ///
    /// Must be greater or equal to 5. When server does not respond within the timeout, an
    /// error is displayed. Try to increase the value for slow connections
    #[arg(
        long = "timeout",
        default_value_t = 30,
        value_parser = clap::value_parser!(u16).range(5..))]
    pub timeout_seconds: u16,

    /// Where to keep the local copy of the album
    ///
    /// The frame shows photos from this copy and never from the server, so an album that is slow,
    /// busy or unreachable makes no difference to what is on screen. Defaults to
    /// syno-photo-frame/ under the user's data directory -- deliberately not the cache directory,
    /// because this copy is the last one standing when the server is away and a cleaner must not
    /// treat it as scratch.
    #[arg(long = "mirror-dir", value_name = "DIRECTORY")]
    pub mirror_directory: Option<std::path::PathBuf>,

    /// How often to look for photos added to or removed from the album, in minutes
    ///
    /// Only listings and changed photos cost anything; an album that has not changed costs one
    /// listing. Lower this to notice changes sooner, raise it to be gentler on a busy server
    #[arg(
        long = "sync-interval",
        default_value_t = 360,
        value_parser = clap::value_parser!(u32).range(1..))]
    pub sync_interval_minutes: u32,

    /// How many hours out of date the album may be before the frame says so, or 0 to never say
    ///
    /// The frame shows the album from its own copy, so being somewhat out of date is normal and
    /// perfectly good -- an hour of the server being busy is nobody's business. Past a day it is
    /// worth knowing, so a small line appears in the corner saying how long ago the album last
    /// reached the server. It never covers the photo and never shouts
    #[arg(long = "stale-notice-after", default_value_t = 24)]
    pub stale_notice_after_hours: u32,

    /// Requested size of the photo as fetched from the Synology Photos. Can reduce network and CPU
    /// utilization at the cost of image quality. Note: photos are still scaled to full-screen
    /// size. Ignored when using the Immich or FTP backends.
    #[arg(long, value_enum, default_value_t = SourceSize::L)]
    pub source_size: SourceSize,

    /// Disable checking for updates during startup
    #[arg(long, default_value_t = false)]
    pub disable_update_check: bool,

    /// Enable the web app for controlling the frame and managing the photos, protected by this
    /// password
    ///
    /// The frame then serves a page that can be opened from a phone or a laptop on the same
    /// network to control the frame as Home Assistant can, and for an FTP album to browse, upload
    /// and delete photos. Log in with the user name set by --web-user. A Synology or Immich album
    /// gets the controls only, as its share link offers no way to change what is in the album.
    /// The connection is not encrypted, so only use it on a network
    /// you trust. Prefer the environment variable: a password given on the command line is visible
    /// to other users of this machine in the process list. Requires a build with the "web" feature
    /// enabled, which the Debian package does not have
    #[arg(
        long = "web-password",
        value_name = "PASSWORD",
        env = "SYNO_PHOTO_FRAME_WEB_PASSWORD",
        hide_env_values = true,
        value_parser = try_parse_web_password)]
    pub web_password: Option<String>,

    /// User name for logging into the web app. Requires --web-password
    #[arg(
        long = "web-user",
        value_name = "USER",
        default_value = "frame",
        requires = "web_password"
    )]
    pub web_user: String,

    /// Address and port the web app listens on. Requires --web-password
    ///
    /// Defaults to every network interface of this machine, which is what makes the frame
    /// reachable from a phone. Use 127.0.0.1:8080 to restrict it to this machine
    #[arg(
        long = "web-bind",
        value_name = "ADDRESS:PORT",
        default_value = "0.0.0.0:8080",
        requires = "web_password"
    )]
    pub web_bind: SocketAddr,

    /// MQTT broker to publish the frame to Home Assistant through, e.g. mqtt://homeassistant.local
    ///
    /// The frame announces itself through Home Assistant's MQTT discovery, as a device with its
    /// motion sensor, display state and diagnostics. The broker password is read from the
    /// SYNO_PHOTO_FRAME_MQTT_PASSWORD environment variable only, never from the command line.
    /// Plain MQTT, port 1883 unless given. Requires a build with the "mqtt" feature
    #[arg(long = "mqtt-broker", value_name = "URL")]
    pub mqtt_broker: Option<Url>,

    /// User name for the MQTT broker. Requires --mqtt-broker
    #[arg(long = "mqtt-user", value_name = "USER", requires = "mqtt_broker")]
    pub mqtt_user: Option<String>,

    /// The frame's ID in MQTT topics and Home Assistant. Requires --mqtt-broker
    ///
    /// Defaults to this machine's host name. Lower-case letters, digits, '-' and '_' only. Changing
    /// it makes the frame a new device in Home Assistant
    #[arg(
        long = "mqtt-device-id",
        value_name = "ID",
        requires = "mqtt_broker",
        value_parser = try_parse_device_id)]
    pub mqtt_device_id: Option<String>,

    /// Topic prefix Home Assistant listens on for MQTT discovery. Requires --mqtt-broker
    #[arg(
        long = "mqtt-discovery-prefix",
        value_name = "PREFIX",
        default_value = "homeassistant",
        requires = "mqtt_broker"
    )]
    pub mqtt_discovery_prefix: String,

    /// Also send the photo on screen to Home Assistant, not only its name. Requires --mqtt-broker
    ///
    /// Off by default, because every photo shown then ends up on the broker and in Home
    /// Assistant's history and backups. Sent only when the photo changes while the display is on,
    /// and only as the screen-sized copy -- or the original, if it is small enough to need none
    #[arg(long = "mqtt-publish-photo", requires = "mqtt_broker")]
    pub mqtt_publish_photo: bool,
}

fn try_parse_device_id(arg: &str) -> Result<String> {
    if arg.is_empty()
        || !arg
            .chars()
            .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '-' | '_'))
    {
        bail!("must be lower-case letters, digits, '-' and '_' only")
    }
    Ok(arg.to_string())
}

fn try_parse_web_password(arg: &str) -> Result<String> {
    /* Refused rather than warned about: a typo must not be able to leave the web app open to
     * everybody on the network */
    if arg.is_empty() {
        bail!("must not be empty")
    }
    if arg.chars().count() < MIN_SENSIBLE_PASSWORD_LENGTH {
        /* Only a warning, because it is the user's frame on the user's network */
        log::warn!(
            "The web app password is shorter than {MIN_SENSIBLE_PASSWORD_LENGTH} characters"
        );
    }
    Ok(arg.to_string())
}

const MIN_SENSIBLE_PASSWORD_LENGTH: usize = 8;

fn try_parse_duration(arg: &str) -> Result<Duration> {
    try_parse_seconds(arg, Setting::PhotoChangeInterval.seconds())
}

fn try_parse_motion_hold(arg: &str) -> Result<Duration> {
    try_parse_seconds(arg, Setting::MotionHold.seconds())
}

fn try_parse_seconds(arg: &str, range: std::ops::RangeInclusive<u64>) -> Result<Duration> {
    let seconds = arg.parse()?;
    if !range.contains(&seconds) {
        bail!("must be between {} and {}", range.start(), range.end())
    }
    Ok(Duration::from_secs(seconds))
}

/// Backend service hosting a shared photo album
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Backend {
    /// detect the backend type automatically
    Auto,
    /// Synology Photos
    Synology,
    /// Immich
    Immich,
    /// A directory on an FTP server
    Ftp,
}

/// Slideshow ordering
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Order {
    /// by photo shooting date in ascending order (older first)
    ByDate,
    /// by photo file name in ascending order
    ByName,
    /// randomly
    Random,
    /// by photo shooting date in descending order (newer first)
    ByDateDescending,
    /// by photo file name in descending order
    ByNameDescending,
}

/// Transition to next photo effect
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Transition {
    /// Crossfade (or cross dissolve)
    Crossfade,
    /// Fade out to black and in to next photo
    FadeToBlack,
    /// Disable transition effect
    None,
}

/// Background fill effect
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum Background {
    /// Blur the photo
    Blur,
    /// Disable background (black)
    None,
}
const ROTATIONS: [&str; 4] = ["0", "90", "180", "270"];

/// Switches the HDMI output of a Raspberry Pi. Other setups need something like `wlr-randr` or
/// `xset dpms`, which take more than one argument and therefore a wrapper script.
const DEFAULT_DISPLAY_POWER_COMMAND: &str = "vcgencmd display_power {state}";

/// Screen rotation in degrees
#[derive(Debug, Copy, Clone)]
pub enum Rotation {
    /// 0°
    D0,
    /// 90°
    D90,
    /// 180°
    D180,
    /// 270°
    D270,
}

impl From<String> for Rotation {
    fn from(value: String) -> Self {
        match value.as_str() {
            "0" => Rotation::D0,
            "90" => Rotation::D90,
            "180" => Rotation::D180,
            "270" => Rotation::D270,
            _ => panic!(),
        }
    }
}

/// Requested size of source photo to fetch from Synology Photos
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
pub enum SourceSize {
    /// small (360x240)
    S,
    /// medium (481x320)
    M,
    /// large (1922x1280)
    L,
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHARE_LINK: &str = "ftp://user@host/Photos";

    #[test]
    fn verify_cli() {
        use clap::CommandFactory;
        Cli::command().debug_assert()
    }

    #[test]
    fn the_web_app_is_off_unless_a_password_is_given() {
        let cli = Cli::try_parse_from(["syno-photo-frame", SHARE_LINK]).unwrap();

        assert_eq!(cli.web_password, None);
    }

    #[test]
    fn web_user_and_web_bind_require_a_password() {
        /* Their defaults must not make --web-password mandatory, while stating either of them
         * without one is a mistake worth reporting rather than silently ignoring */
        for argument in ["--web-user=someone", "--web-bind=127.0.0.1:9000"] {
            assert!(
                Cli::try_parse_from(["syno-photo-frame", SHARE_LINK, argument]).is_err(),
                "argument was {argument}"
            );
            assert!(
                Cli::try_parse_from([
                    "syno-photo-frame",
                    SHARE_LINK,
                    argument,
                    "--web-password=hunter2hunter2",
                ])
                .is_ok(),
                "argument was {argument}"
            );
        }
    }

    #[test]
    fn the_motion_hold_defaults_to_none() {
        let cli = Cli::try_parse_from(["syno-photo-frame", SHARE_LINK]).unwrap();

        assert_eq!(cli.motion_hold, Duration::ZERO);
    }

    #[test]
    fn timing_options_accept_the_ends_of_their_ranges() {
        for (option, value) in [
            ("--interval", "5"),
            ("--interval", "3600"),
            ("--motion-sensor-timeout", "5"),
            ("--motion-sensor-timeout", "3600"),
            ("--motion-hold", "0"),
            ("--motion-hold", "600"),
        ] {
            let argument = format!("{option}={value}");
            assert!(
                Cli::try_parse_from(["syno-photo-frame", SHARE_LINK, &argument]).is_ok(),
                "{argument} must be accepted"
            );
        }
    }

    #[test]
    fn timing_options_refuse_values_outside_their_ranges() {
        for (option, value) in [
            ("--interval", "4"),
            ("--interval", "3601"),
            ("--motion-sensor-timeout", "4"),
            ("--motion-sensor-timeout", "3601"),
            ("--motion-hold", "601"),
            ("--motion-hold", "-1"),
        ] {
            let argument = format!("{option}={value}");
            assert!(
                Cli::try_parse_from(["syno-photo-frame", SHARE_LINK, &argument]).is_err(),
                "{argument} must be refused"
            );
        }
    }

    #[test]
    fn mqtt_options_other_than_the_broker_require_it() {
        for argument in [
            "--mqtt-publish-photo",
            "--mqtt-user=frame",
            "--mqtt-device-id=frame",
            "--mqtt-discovery-prefix=ha",
        ] {
            assert!(
                Cli::try_parse_from(["syno-photo-frame", SHARE_LINK, argument]).is_err(),
                "{argument} without --mqtt-broker must be refused"
            );
        }
        assert!(Cli::try_parse_from(["syno-photo-frame", SHARE_LINK]).is_ok());
    }

    #[test]
    fn a_device_id_that_would_not_fit_a_topic_is_refused() {
        for id in ["", "Display", "living room", "a/b", "frame+1"] {
            let argument = format!("--mqtt-device-id={id}");
            assert!(
                Cli::try_parse_from([
                    "syno-photo-frame",
                    SHARE_LINK,
                    "--mqtt-broker=mqtt://broker",
                    &argument
                ])
                .is_err(),
                "{id:?} must be refused"
            );
        }
    }

    #[test]
    fn an_empty_web_password_is_refused() {
        let result = Cli::try_parse_from(["syno-photo-frame", SHARE_LINK, "--web-password="]);

        assert!(result.is_err());
    }
}
