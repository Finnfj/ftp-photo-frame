# Photo Frame

A full-screen slideshow that shows photos from a shared album on a server, typically on a
Raspberry Pi wired to a display and left running unattended.

## Language

**Album**:
The set of photos a share link points at, including everything in directories below it.
_Avoid_: Gallery, library, folder

**Share link**:
The address of an album, which also says which backend serves it (`https://` for Synology Photos
or Immich, `ftp://` for an FTP server).
_Avoid_: URL, album link, source

**Display sequence**:
The order the album's photos will be shown in, built from a listing and consumed one photo at a
time. Rebuilt from a fresh listing when the album changes.
_Avoid_: Playlist, queue, slideshow order

**Round**:
One trip through the display sequence, from the first photo to the last. On a large album a round
lasts hours, which is why a photo added part way through needs the sequence rebuilt rather than
waiting for the next one.
_Avoid_: Cycle, loop, iteration, pass

**Mirror**:
The copy of the album kept on the frame, and the only place the slideshow shows photos from. It
is kept in step with the server in the background, so a server that is away changes nothing on
screen.
_Avoid_: Cache, offline copy, local album

**Pass**:
One listing of the album and the downloads it calls for, bringing the mirror in step with the
server. About fetching photos, where a round is about showing them.
_Avoid_: Refresh, cycle, round

**Album change**:
A change made to the album through the web app: an upload, a deletion, an edit, a folder made or
removed. It wants a pass ahead of the schedule, and once that pass has fetched it, a display
sequence rebuilt from the new listing.
_Avoid_: Refresh, update, sync

**Quarantine**:
What a photo is in once it has failed to arrive whole in three passes running: left alone for a
day, unless the server reports that it changed. It keeps one broken file from costing bandwidth
every pass.
_Avoid_: Blacklist, skip list

**Stall**:
The frame has stopped changing photos while the process is still alive and still answering
requests, without anybody having asked it to. Distinct from a crash, where the process is gone,
from standby, where the display is deliberately off, and from paused, where somebody asked for the
photo to stay. Worth its own word because they all look alike from across the room and want
completely different responses.
_Avoid_: Hang, freeze, lock-up

**Motion**:
The motion sensor has seen movement within the hold time: on as soon as movement is seen, and
clear once nothing has moved for the hold time. The hold time belongs to the frame, not to the
sensor hardware, which is set to its shortest hold.
_Avoid_: Presence, occupancy, activity

**Standby**:
The display switched off because motion has been clear for the standby timeout, with the slideshow
paused alongside it. A frame in standby is working, not stalled.
_Avoid_: Sleep, idle, off

**Display mode**:
Whether the display follows motion (automatic, the default) or somebody has set it to stay on or
off regardless of motion. A display that is off because of the display mode is not in standby.
_Avoid_: Override, display switch, power mode

**Paused**:
The slideshow keeps showing the current photo because somebody asked it to, with the display left
on. Distinct from standby, where nobody is there, and from a stall, where nobody asked.
_Avoid_: Frozen, held, stopped

**Web app**:
The page the frame serves on the local network for controlling the frame and managing the album
it is showing. The controls work with any album; changing what is in the album (uploading,
deleting, cropping, rotating) only works with an FTP album, since a Synology or Immich share link
offers no way to change it.
_Avoid_: Admin panel, UI, dashboard, gallery

**Orientation**:
Which way up a photo is meant to be shown, recorded alongside the photo by the camera rather than
baked into its pixels. Everything that shows a photo honours it; rotating a photo changes its
orientation and leaves its pixels alone.
_Avoid_: Rotation (for the stored fact), EXIF rotation
