# Syno Photo Frame

[![Crates.io
Version](https://img.shields.io/crates/v/syno-photo-frame)](https://crates.io/crates/syno-photo-frame)

[Synology
Photos](https://www.synology.com/en-global/dsm/feature/photos),
[Immich](https://immich.app/) and FTP full-screen slideshow for
Raspberry Pi.

<img src="doc/syno-photo-frame.png" width=600 />

Features include speed control, transition effects, blurry background
fill, and date and location display.

<img src="doc/Slideshow.png" width=600 alt="Extra space gets blurry background" />

__If you like the project, give it a star ⭐, or consider becoming a__
[![](https://img.shields.io/static/v1?label=Sponsor&message=%E2%9D%A4&logo=GitHub&color=%23fe8e86)](https://github.com/sponsors/caleb9)
:)

- [Syno Photo Frame](#syno-photo-frame)
  - [Why?](#why)
  - [Setup](#setup)
    - [Synology Photos (NAS)](#synology-photos-nas)
        - [Limitations](#limitations)
    - [Alternative: Immich](#alternative-immich)
        - [Limitations](#limitations-1)
    - [Alternative: FTP Server](#alternative-ftp-server)
        - [Limitations](#limitations-2)
      - [Web App](#web-app)
        - [Limitations](#limitations-3)
    - [Raspberry Pi](#raspberry-pi)
      - [Option 1: Install From Debian Package](#option-1-install-from-debian-package)
      - [Option 2: Build From Source](#option-2-build-from-source)
        - [Alternative: Build With Docker](#alternative-build-with-docker)
  - [Run](#run)
  - [Optional Stuff](#optional-stuff)
    - [Increase the Swap Size on Raspberry Pi Zero](#increase-the-swap-size-on-raspberry-pi-zero)
    - [Auto-start](#auto-start)
    - [Startup-Shutdown Schedule](#startup-shutdown-schedule)
    - [Auto Brightness](#auto-brightness)
    - [Motion Sensor](#motion-sensor)
    - [Start from a Random Photo and in Random Order](#start-from-a-random-photo-and-in-random-order)
    - [Change the Transition Effect](#change-the-transition-effect)
    - [Display Shooting Date and Location](#display-shooting-date-and-location)
    - [Customize the Splash-Screen](#customize-the-splash-screen)
  - [Disclaimer](#disclaimer)

## Why?

I developed this app for a DIY digital photo frame project using a
[Raspberry Pi](https://www.raspberrypi.com/) connected to a monitor
(it runs great on Pi Zero 2). The goal was to fetch photos directly
from my Synology NAS over LAN.

Why not use Synology Photos in a web browser directly? There are two
reasons. First, the current version of Synology Photos web app (1.9.x
at the time of writing) does not allow slideshow speed adjustments and
changes photos every 3 or 4 seconds - way too fast for a photo
frame. Second, running a full web browser is more resource-demanding
than a simple static image app, which matters when using a Raspberry
Pi, especially in the Zero variant.

## Setup

### Synology Photos (NAS)

Assuming the Synology Photos package is installed on DSM:

0. Create an __album__ in Synology Photos and add photos to it (note
   the distinction between an "album" and a "folder").
1. Click the "Share" button in the album.
2. Check the "Enable share link" option.
3. Copy/write down the Share Link - you'll need it when setting up the
   app on Raspberry Pi later on.
4. Set Privacy Settings to one of the "Public" options.
5. Optionally, enable Link Protection. If a password is set, you will
   need to provide it using the `--password` option when running the
   app on Raspberry Pi. In the case of accessing Synology Photos over
   the internet or an untrusted LAN, I recommend making sure your
   share link uses the HTTPS (not HTTP) scheme to prevent exposing the
   password.
6. Click Save.

<img src="doc/ShareLink.png" alt="Album Sharing" />

##### Limitations

* Accessing Synology Photos via a **Quick Connect** link is not
  currently supported.
* Upper limit on number of photos in an album is set to 5000.
* [Video playback is not
  supported](https://github.com/Caleb9/syno-photo-frame/issues/15)

### Alternative: Immich

Alternatively, instead of using Synology Photos, photos can also be
hosted on Immich server. Create an __album__ in Immich, add photos to
it, and create a share link (click the "Share" button in the
album). Optionally set a password (the same recommendation as with
Synology Photos about using HTTPS scheme when accessing the server
over the internet applies). Copy/write down the link - you'll need it
when setting up the app on Raspberry Pi later on.

##### Limitations

* Video playback is not supported

### Alternative: FTP Server

Photos can also be read straight from a directory on an FTP server,
which is useful when the server hosting them has no photo album
service - for example a NAS with FTP enabled and nothing else. Enable
FTP on the server, note the address of the directory holding the
photos, and write down an `ftp://` link to it in the form
`ftp://user@server/path/to/photos`. An `@` in the user name has to be
percent-encoded as `%40`, and the password is passed separately with
the `--password` option. Leaving the user out of the link logs in
anonymously.

The directory is searched recursively, so photos may be organized in
subdirectories. Files with a `.jpg`, `.jpeg` or `.png` extension are
displayed, everything else is ignored, as are hidden entries and
Synology's `@eaDir` thumbnail directories.

The date shown by
[--display-photo-info](#display-shooting-date-and-location) is taken
from the photo's own EXIF metadata, falling back to the modification
time reported by the server for photos that have none. `--order
by-date` uses the same information. No location is displayed, since an
FTP server exposes none.

To protect the password and the photos on their way over the network,
use an `ftps://` link instead, which secures the connection with TLS
before logging in. This requires the app to be built with the `ftps`
feature (see [Option 2: Build From
Source](#option-2-build-from-source)), and the server certificate to
be trusted by the system - a self-signed certificate has to be
installed in the system's trust store first.

##### Limitations

* Video playback is not supported
* Plain FTP transmits the password and the photos unencrypted; prefer
  `ftps://` or a network you trust
* Only passive mode is supported, and only explicit FTPS (`AUTH TLS`),
  not implicit FTPS on port 990
* `--source-size` has no effect, as an FTP server holds no scaled down
  versions of a photo
* Servers too old to support the `MLSD` command report no usable
  modification times, in which case `--order by-date` falls back to
  ordering by path for photos without EXIF metadata

#### Web App

The frame can serve a small page on the local network for controlling
it from a phone or a laptop, with the same controls Home Assistant has.
With the FTP backend the page also manages the photos: browse the
folders, look at previews, upload photos into a folder of your choice,
crop and turn photos, delete photos, and create or remove folders. A Synology Photos or Immich
share link offers no way to change what is in the album, so with those
the page has the controls only. It requires a build with the `web`
feature (see [Option 2: Build From Source](#option-2-build-from-source))
and a password:

```bash
SYNO_PHOTO_FRAME_WEB_PASSWORD=<password> \
  syno-photo-frame ftp://user@server/path/to/photos --password <ftp-password>
```

Then open `http://<frame-address>:8080/` and log in with the user name
`frame` (change it with `--web-user`) and that password. Pass the
password with `--web-password` instead of the environment variable only
if you do not mind it being visible to other users of the machine in
the process list; when the frame is started by systemd, an
`Environment=` line in the unit file is the better place for it. Use
`--web-bind` to change the address and port.

The page opens on **Frame**, which shows the photo on screen and what
the frame is doing: whether the display is on or in standby, whether the
slideshow is playing, paused or stalled, and what the motion sensor
sees. It has the controls Home Assistant has: the display mode
(Automatic, On or Off), pause, next photo, and the interval -- with a
motion sensor also the standby timeout and the hold time. A change made
in Home Assistant or by the motion sensor shows up on the open page
within three seconds. Without a motion sensor, setting the display mode
to Off switches the display with `--display-power-command`. The photos
are under **Album**, for an FTP album. The page follows the light or
dark setting of the phone or computer it is opened on.

A photo uploaded this way does not wait for `--sync-interval` or for
the current round through the album to finish. Once the web app has
been left alone for five seconds, the frame lists the album, downloads
what changed, and rebuilds the display sequence from that listing, so a
batch of uploads costs one listing rather than one per photo. A photo
deleted through the web app leaves the slideshow the same way, although
its copy on the frame is kept for the usual grace period. One photo has
usually already been fetched ahead of the one on screen, so the new
photo appears within two `--interval`s rather than one. Note that rebuilding restarts the round,
so with `--order by-date` the slideshow returns to the oldest photo,
and with `--order random` the photos are shuffled again.

Tap a photo and then **Edit** to crop it or turn it a quarter at a time.
**Fit screen** starts the crop at the shape of the frame's screen, and
the corners can be dragged from there. **Save** replaces the photo on
the FTP server under its own name, after one confirmation: there is no
undo and no backup. A photo that is only turned keeps every pixel, as
only its orientation (the EXIF tag cameras use for this) changes. A
cropped photo is encoded once more as a JPEG at high quality, keeping
the date taken and the rest of the camera's details but not the small
preview embedded in the file. The change reaches the slideshow the same
way an upload does.

##### Diagnosing a frame that has stopped

The **Frame** tab shows what each of the frame's threads
is doing and, more usefully, for how long. A frame that has stopped
changing photos says so plainly: the photo fetcher sits on one activity
and its age keeps climbing. The same reading is available as JSON at
`/api/status` for scripting.

It deliberately reads nothing but values already in memory, so it still
answers while the connection to the photo server is stuck, which is the
only time anyone asks it. For the file names behind an activity, run the
frame with `RUST_LOG=debug`: every download, listing and upload is
logged before it starts and after it finishes, so a transfer that began
and never ended is visible as an unpaired line.

##### Limitations

* The connection is **not encrypted**. The password is sent, readable
  by anyone on the network, with every single request, and so are the
  photos. Only use this on a network you trust, and pick a password you
  use nowhere else
* Only `.jpg`, `.jpeg` and `.png` files can be uploaded. Photos a phone
  stores as HEIC have to be converted first, which the sharing dialog
  usually offers to do
* The frame opens a second FTP session for the web app. A server
  configured to allow only one session per account will refuse it, and
  the page then reports what the server said
* Only empty folders can be deleted, and never the folder the share
  link points at
* Previews are rendered on the frame, from its own copy of the album.
  The first visit to a large folder is slow, as every preview has to be
  made once, and a photo the frame has not copied yet, or has not yet
  copied since it changed, is downloaded for its preview. Previews are
  kept in `~/.cache/syno-photo-frame/thumbnails` and survive a restart
* A photo deleted while it is on screen stays there until the next one
  is due. The rest of the round is rebuilt immediately, so it does not
  come round again
* A single upload is limited to 64 MB
* Only JPEG and PNG photos can be edited. Turning a photo by its
  orientation relies on the server reporting modification times (MLSD):
  on a server that lists with LIST only, the frame may not notice a turn,
  which usually leaves the file's size unchanged, until the photo changes
  again
* Saving an edit uploads the edited photo under a hidden name and then
  renames it over the original. Whether a rename may replace a file that
  is already there is up to the FTP server: most allow it, but a server
  that refuses makes every edit fail. The page then reports what the
  server said, and the photo stays as it was
* Deleting the last photo leaves the frame showing whatever was on
  screen until a photo is uploaded again, which it checks for every ten
  seconds. Without the web app running an empty album is still a fatal
  error, as nothing could fill it
* The page is only reachable by IP address, by `localhost`, or by a
  `.local` name, and only on the port the frame listens on. Reaching it
  under any other name -- a DNS name you registered for it, or a
  reverse proxy on a different port -- is refused with status 421. This
  is deliberate: it is what stops a page you happen to be visiting
  elsewhere from quietly making requests to the frame on your network

### Raspberry Pi

Let's assume that you're starting with a fresh installation of
Raspberry Pi OS Lite, the network has been set up (so you can access
Synology Photos or Immich server), and you can access the command line
on your Pi.

#### Option 1: Install From Debian Package

[Releases](https://github.com/Caleb9/syno-photo-frame/releases)
contains pre-built .deb packages for arm64 Linux architecture, which
should work on Raspberry Pi 3 and up, as well as Zero 2 (assuming the
64bit version of Raspbian OS *Bookworm* or newer is installed).

- Check the architecture with `dpkg --print-architecture`; it should
  print "arm64".
- Check the installed version of Debian with `lsb_release -c` and make
  sure it says "bookworm" or "trixie".

**For other platforms (including older versions of Debian, such as
"bullseye"), you must build the project from source - see [Option 2:
Build From Source](#option-2-build-from-source).**

1. Download the `syno-photo-frame_X.Y.Z_arm64.deb` package from
   Releases.
2. Update the system:

   ```bash
   sudo -- sh -c ' \
   apt update && \
   apt upgrade -y'
   ```

3. `cd` to the directory where the package has been downloaded and
   install the app:

   ```bash
   sudo apt install ./syno-photo-frame_*_arm64.deb
   ```

#### Option 2: Build From Source

Note: These instructions assume a Debian-based Linux distribution, but
adjusting them should make it possible to build the app for almost any
platform where Rust and [SDL](https://www.libsdl.org/) are available.

1. [Install Rust](https://www.rust-lang.org/tools/install) if you have
   not already (or use the [Alternative: Build With
   Docker](#alternative-build-with-docker) approach).

2. Install build dependencies:

   ```bash
   sudo -- sh -c ' \
   apt update && \
   apt upgrade -y && \
   apt install -y \
       libsdl2-dev \
       libsdl2-gfx-dev \
       libsdl2-ttf-dev \
       libssl-dev'
   ```

3. Install the app from
   [crates.io](https://crates.io/crates/syno-photo-frame) (you can use
   the same command to update the app when a new version gets
   published):

   ```bash
   cargo install syno-photo-frame
   ```

When building is finished, the binary is then located at
`$HOME/.cargo/bin/syno-photo-frame` and should be available on your
`$PATH`.

Alternatively, clone the git repository and build the project with (in
the cloned directory):

```bash
cargo build --release
```

The binary is then located at `target/release/syno-photo-frame`.

Four optional features are not built by default, because most setups
do not need them: `ftps` for reading photos over FTPS (see
[Alternative: FTP Server](#alternative-ftp-server)), `web` for
managing the photos from a phone or a laptop (see [Web
App](#web-app)), `motion-sensor` for switching the display off while
nobody is around (see [Motion Sensor](#motion-sensor)), and `mqtt` for
showing the frame in Home Assistant (see [Home
Assistant](#home-assistant)). Enable any combination of them:

```bash
cargo install syno-photo-frame --features ftps,web,motion-sensor,mqtt
```

##### Alternative: Build With Docker

If you don't want to install Rust or the build dependencies for some
reason but have Docker available, you can build the binary and/or
Debian package in a container using the provided
[Dockerfile](Dockerfile). See instructions in the file to build the
app this way.

## Run

Display the help message to see various available options:

```bash
syno-photo-frame --help
```

Run the app:

```bash
syno-photo-frame {sharing link to Synology Photos or Immich album}
```

or, when reading photos from an FTP server:

```bash
syno-photo-frame ftp://user@server/path/to/photos --password {password}
```

If everything works as expected, press Ctrl-C to kill the app.

## Optional Stuff

### Increase the Swap Size on Raspberry Pi Zero

A 100 MB swap file may be too small when running on low-memory systems
such as Pi Zero. See [Increasing Swap on a Raspberry
Pi](https://pimylifeup.com/raspberry-pi-swap-file/).

### Auto-start

#### With systemd (recommended when installed from the Debian package)

The package installs a service, but deliberately leaves it switched off:
the frame cannot start without a share link, and an enabled service
without one would restart every ten seconds until somebody noticed. So
configure it first:

```bash
sudo nano /etc/default/syno-photo-frame
```

Put the share link and any options on the `SYNO_PHOTO_FRAME_ARGS` line,
and passwords on the variables below it rather than in options, so they
do not appear in the process list. Then:

```bash
sudo systemctl enable --now syno-photo-frame
journalctl -u syno-photo-frame -f
```

The service runs as the `pi` user; change that with `sudo systemctl edit
syno-photo-frame` if yours is called something else. It restarts on
failure but not after a clean exit, and it deliberately has no watchdog:
restarting a frame that has frozen also throws away the evidence of why
it froze.

If you installed by copying the binary rather than from the package, the
unit and its configuration file are in the repository under `dpkg/`:

```bash
sudo cp dpkg/syno-photo-frame.service /etc/systemd/system/
sudo cp dpkg/syno-photo-frame.default /etc/default/syno-photo-frame
sudo systemctl daemon-reload
```

#### With crontab

To start the slideshow automatically on boot, you can instead add it to
crontab:

```bash
crontab -e
```

Add something like this at the end of crontab:

```bash
@reboot    sleep 5 && /bin/syno-photo-frame https://{share_link} >> /tmp/syno-photo-frame.log 2>&1
```

Remember to replace your share link with a real one and adjust the
binary path depending on the installation method (dpkg or from
crates.io). A short `sleep` is required to not start before some
services (network) are up - try to increase it if errors occur. The
above command redirects error messages to a log file
`/tmp/syno-photo-frame.log`.

For other (untested) alternatives, see e.g. [this
article](https://www.dexterindustries.com/howto/run-a-program-on-your-raspberry-pi-at-startup/).

### Startup-Shutdown Schedule

A proper digital photo frame doesn't run 24/7. Shutdown can be
scheduled in software only, but for startup, you'll need a hardware
solution, e.g. for Raspberry Pi Zero, I'm using [Witty Pi 4
Mini](https://www.uugear.com/product/witty-pi-4-mini/).

### Auto Brightness

For my digital photo frame project, I attached a light sensor to Pi's
GPIO to adjust the monitor's brightness automatically depending on
ambient light. [TSL2591](https://www.adafruit.com/product/1980) is an
example of such sensor. Check out my
[auto-brightness-rpi-tsl2591](https://github.com/Caleb9/auto-brightness-rpi-tsl2591)
project to add automatic brightness control to your digital photo
frame.

### Motion Sensor

A motion sensor attached to a GPIO pin can switch the display off while
nobody is in the room, and back on as soon as somebody shows up. This
saves power and spares the panel, and complements the
[Startup-Shutdown Schedule](#startup-shutdown-schedule) for periods
when the frame is supposed to be running but nobody is watching.

The [HC-SR501](https://www.adafruit.com/product/189) is a common,
inexpensive choice. Connect its VCC to a 5V pin, GND to a ground pin,
and its output to a GPIO pin - for example pin 23 (BCM numbering).

Support for it is optional, so the app has to be built with the
`motion-sensor` feature (see [Option 2: Build From
Source](#option-2-build-from-source)):

```bash
cargo install syno-photo-frame --features motion-sensor
```

Then point the app at the pin, and optionally adjust how long it waits
before switching the display off:

```bash
syno-photo-frame {share link} --motion-sensor-gpio 23 --motion-sensor-timeout 300
```

The user running the app has to be a member of the `gpio` group.

The HC-SR501 keeps its output high for a while after it last saw
movement, set with the trimpot marked TIME. Turn that trimpot to its
shortest setting (about 3 seconds) and set the hold time in the app
instead, with `--motion-hold`: the app can lengthen the sensor's hold
but never shorten it. Motion counts as on from the first movement until
nothing has moved for the hold time, and the standby timeout starts only
once motion has cleared. With `--motion-hold 60 --motion-sensor-timeout
300`, the display goes off six minutes after the last movement:

```bash
syno-photo-frame {share link} --motion-sensor-gpio 23 --motion-hold 60 --motion-sensor-timeout 300
```

The hold time defaults to 0, which leaves the sensor's own hold in
charge, as before.

The display is switched with `vcgencmd display_power {state}` by
default, which works on Raspberry Pi OS with the KMS/FKMS driver. On
other setups, use `--display-power-command` to provide something else,
where `{state}` is replaced with 1 to switch the display on and 0 to
switch it to standby. The command is run directly rather than through a
shell, so anything needing more than one argument has to go into a
script:

```bash
#!/bin/sh
# /usr/local/bin/display-power.sh
case "$1" in
    1) wlr-randr --output HDMI-A-1 --on ;;
    0) wlr-randr --output HDMI-A-1 --off ;;
esac
```

```bash
syno-photo-frame {share link} --motion-sensor-gpio 23     --display-power-command '/usr/local/bin/display-power.sh {state}'
```

The display is always switched back on when the app exits, so quitting
it never leaves a dark screen behind.

### Home Assistant

The frame can show up in [Home Assistant](https://www.home-assistant.io/)
as a device of its own, through an MQTT broker. Home Assistant finds it
by itself (MQTT discovery), so nothing has to be configured on the Home
Assistant side beyond the broker. The device has:

- **Motion**: the motion sensor, if there is one (see [Motion
  Sensor](#motion-sensor)), including the frame's hold time. It shows as
  unavailable while the sensor cannot be read.
- **Display**: whether the frame has the display switched on.
- **Stalled**: a problem sensor that comes on when the photo has not
  changed for three intervals while the display is on.
- **Current photo**: the file name of the photo on screen, with its
  whole path as an attribute. For a Synology or Immich album this is the
  photo's ID, since that is all the frame knows it by.
- With `--mqtt-publish-photo`, also **the photo itself**, as an image
  entity. It is off by default, because every photo shown then ends up
  on the broker and in Home Assistant's history and backups. The frame
  sends the copy it keeps scaled for the screen, or the original if that
  is small enough to need none, and only when the photo changes while
  the display is on. Leaving the option out again removes the entity and
  the last photo from the broker.
- Diagnostics: time since the last photo change, how long ago the album
  last reached the server, and the size of the album and of the frame's
  copy of it. These are ages rather than dates on purpose: a Raspberry
  Pi has no clock that survives a power cut.

It can also be controlled from there:

- **Display mode**: *Automatic* follows the motion sensor (and keeps the
  display on without one), *On* and *Off* hold the display on or off
  whatever the sensor says. Off pauses the slideshow, the same as when
  nobody is around. The frame always starts in Automatic, so a
  forgotten Off cannot leave it dark after a restart. Switching uses
  `--display-power-command` (see [Motion Sensor](#motion-sensor)), which
  works without a sensor too.
- **Paused**: keeps the current photo on screen with the display on.
  Off again after a restart.
- **Next photo**: shows the next photo now; while paused, it shows one
  and stays paused. Ignored while the display is off.
- **Interval**, and with a motion sensor **Hold time** and **Standby
  timeout**: the same settings as `--interval`, `--motion-hold` and
  `--motion-sensor-timeout`, within the same limits. A value set in Home
  Assistant is kept by the broker and wins over the command line, also
  after a restart. The frame logs it when it starts, so to go back to
  the command line's value, set it in Home Assistant.

The whole device shows as unavailable when the frame crashes or loses
its network, within about 45 seconds.

1. Install the Mosquitto broker add-on in Home Assistant, create a Home
   Assistant user for the frame, and add the MQTT integration if Home
   Assistant does not offer it by itself.
2. Build the app with the `mqtt` feature (see [Option 2: Build From
   Source](#option-2-build-from-source)):

   ```bash
   cargo install syno-photo-frame --features mqtt
   ```

3. Point the app at the broker. The password is read only from the
   `SYNO_PHOTO_FRAME_MQTT_PASSWORD` environment variable, never from the
   command line, where every user of the machine could read it:

   ```bash
   SYNO_PHOTO_FRAME_MQTT_PASSWORD='secret' syno-photo-frame {share link} \
       --mqtt-broker mqtt://homeassistant.local --mqtt-user frame
   ```

The device is named after the machine's host name; `--mqtt-device-id`
picks another ID, and `--mqtt-discovery-prefix` is there for a Home
Assistant that does not use the default `homeassistant`. The connection
is plain MQTT without TLS. The frame keeps running when the broker is
away and reconnects by itself; the web app's **Frame** tab shows what the
connection is doing, under what the frame is doing.

### Start from a Random Photo and in Random Order

By default, photos are displayed in the order of the shooting date. If
the album is very large, and the startup-shutdown schedule is short,
potentially the slideshow might never reach some of the later photos
in the album. The `--random-start` option solves this problem by
starting the slideshow at a randomly selected photo, then continuing
normally (in the order of the shooting date). Adding this option to
the startup schedule will start at a different photo every time.

Alternatively, use `--order random` to display photos in a completely
random order.

### Change the Transition Effect

Use the `--transition` (or `-t`) option to select the type of
transition effect for changing photos. Use `--help` option to display
valid values.

### Display Shooting Date and Location

Use the `--display-photo-info` to show shooting date and location (if
available) on screen. This setting is **off by default**.

Formatting of the date and time can be specified using the
`--datetime-format` option and operating system's locale. See
[here](https://docs.rs/chrono/latest/chrono/format/strftime/) for
formatting syntax. Set `LC_ALL`, `LC_TIME`, or `LANG` environment
variable, in order of descending priority. You can prepend
`syno-photo-frame` command with the variable, e.g.

```bash
LC_ALL="en_GB.UTF-8" syno-photo-frame ...
```

Find out list of installed locales with `locale -a`.

### Customize the Splash-Screen

You can replace the default image displayed during loading of the
first photo. Use the `--splash` option to point the app to a .jpeg
file location.

## Disclaimer

This project is an independent, open-source application and is not
affiliated, associated, authorized, endorsed by, or in any way
officially connected with Synology Inc. "Synology" and any related
product names, logos, and trademarks are the property of Synology Inc.

The use of Synology Photos in this project is solely for
interoperability purposes, and the project does not provide any
official support from Synology. All trademarks, product names, and
company names mentioned in this repository belong to their respective
owners.
