//! The one way tests build the web app's state, so that a field added to it is one change here
//! rather than an edit at every test that needs a server.
//!
//! Built the way `src/lib.rs` wires the web app for an FTP album, except that nothing is mirrored:
//! these tests run against a fake FTP transport, so there is nothing on a card to read from. A
//! test that needs a mirror adds one with struct-update syntax.

use std::{
    sync::{Arc, mpsc::Receiver},
    time::Duration,
};

use crate::{
    album_changes::AlbumChanges,
    diagnostics::Diagnostics,
    frame_state::{Command, Commands, Control, FrameState, Settings},
    ftp::{Credentials, FtpAddress, FtpSession, MockFtpTransport},
    web::{
        files::FtpFiles,
        routes::{AppState, WebConfig},
        thumbnails::Thumbnails,
    },
};

pub const USER: &str = "frame";
pub const PASSWORD: &str = "hunter2hunter2";
/// What the FTP album's share link points at
pub const ROOT: &str = "/Photos";

pub const SETTINGS: Settings = Settings {
    motion_hold: Duration::ZERO,
    standby_timeout: Duration::from_secs(300),
    photo_change_interval: Duration::from_secs(30),
};

/// Listening on port 8080, for a portrait screen
pub fn config() -> WebConfig {
    WebConfig {
        user: USER.to_string(),
        password: PASSWORD.to_string(),
        bind: "0.0.0.0:8080".parse().unwrap(),
        screen: (1080, 1920),
    }
}

/// The frame the way `src/lib.rs` hands it over, and the slideshow loop's end of its commands
pub fn frame(has_motion_sensor: bool) -> (Control, Receiver<Command>) {
    let commands = Commands::new();
    let control = Control {
        state: Arc::new(FrameState::new(SETTINGS)),
        commands: commands.sender(),
        has_motion_sensor,
    };
    (control, commands.into_receiver())
}

pub fn session() -> FtpSession {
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
        root: ROOT.to_string(),
    }
}

/// The FTP album's files, telling `changes` about what changes them
pub fn files(transport: MockFtpTransport, changes: AlbumChanges) -> FtpFiles<MockFtpTransport> {
    FtpFiles::new(session(), transport, changes)
}

/// An FTP album on a frame without a motion sensor. The commands sent go nowhere.
pub fn state(transport: MockFtpTransport) -> AppState<MockFtpTransport> {
    AppState {
        config: config(),
        files: Some(files(transport, AlbumChanges::default())),
        thumbnails: Thumbnails::new(1024 * 1024),
        diagnostics: Arc::new(Diagnostics::new()),
        mirror: None,
        frame: frame(false).0,
    }
}
