//! Carries a change made through the web app to the mirror, and from the mirror to the slideshow.
//!
//! The mirror lists the album only every few hours, and the slideshow rebuilds its display
//! sequence only once a round has run out, so on their own a photo uploaded through the web app
//! would reach the frame hours later. The web app does not write into the mirror: the server stays
//! the source of truth ([ADR 0002](../docs/adr/0002-mirror-the-album-locally.md)), so all it does
//! is say that the album has changed. The mirror then lists the server ahead of its schedule,
//! fetches what changed, and only then tells the slideshow to rebuild its sequence, so that the
//! rebuilt sequence already holds the new photo.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

#[cfg(test)]
use mock_instant::thread_local::Instant;
#[cfg(not(test))]
use std::time::Instant;

#[derive(Clone, Debug, Default)]
pub struct AlbumChanges(Arc<Mutex<Changes>>);

#[derive(Debug, Default)]
struct Changes {
    /// A change has been made that no listing has seen yet
    unlisted: bool,
    /// Changes still under way, such as an upload whose bytes are still arriving
    under_way: usize,
    /// When a change last started or ended
    last_activity: Option<Instant>,
    /// The mirror has caught up with a change that the slideshow has not rebuilt for yet
    mirrored: bool,
}

impl AlbumChanges {
    fn lock(&self) -> MutexGuard<'_, Changes> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Says that a change to the album has begun. It counts as made only once
    /// [Change::made] is called; dropped without that, it was abandoned and nothing is listed.
    ///
    /// Only the web app changes the album, so without it there is nothing to say.
    #[cfg(any(feature = "web", test))]
    pub fn change(&self) -> Change {
        let mut changes = self.lock();
        changes.under_way += 1;
        changes.last_activity = Some(Instant::now());
        Change {
            album_changes: self.clone(),
            made: false,
        }
    }

    /// Whether the mirror should start a pass now, ahead of its schedule. True at most once per
    /// spell of changes.
    ///
    /// A spell is over once nothing has been under way for `quiet`. The web page uploads a batch
    /// one photo after another, so without waiting for the spell to end every photo of the batch
    /// would cost a listing of the whole album.
    pub fn take_pass(&self, quiet: Duration) -> bool {
        let mut changes = self.lock();
        let settled = changes.under_way == 0
            && changes
                .last_activity
                .is_none_or(|at| Instant::now().saturating_duration_since(at) >= quiet);
        if changes.unlisted && settled {
            changes.unlisted = false;
            true
        } else {
            false
        }
    }

    /// Said by the mirror once it has listed and fetched a change, so that the slideshow's next
    /// sequence holds it.
    pub fn mirrored(&self) {
        self.lock().mirrored = true;
    }

    /// Whether the slideshow should rebuild its display sequence. True at most once per
    /// [AlbumChanges::mirrored], so that one change rebuilds the sequence once.
    pub fn take_rebuild(&self) -> bool {
        std::mem::take(&mut self.lock().mirrored)
    }
}

/// A change to the album that is under way. See [AlbumChanges::change].
#[cfg(any(feature = "web", test))]
#[must_use = "a change that is dropped straight away is not under way while it is being made"]
pub struct Change {
    album_changes: AlbumChanges,
    made: bool,
}

#[cfg(any(feature = "web", test))]
impl Change {
    /// The change went through, so the album is now different
    pub fn made(mut self) {
        self.made = true;
    }
}

#[cfg(any(feature = "web", test))]
impl Drop for Change {
    fn drop(&mut self) {
        let mut changes = self.album_changes.lock();
        changes.under_way = changes.under_way.saturating_sub(1);
        changes.last_activity = Some(Instant::now());
        changes.unlisted |= self.made;
    }
}
