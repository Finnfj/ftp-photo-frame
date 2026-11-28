# Edit photos in place on the FTP server, rotating by orientation

The web app can crop and rotate photos in an FTP album. An edit replaces the photo on the FTP
server under its own name, after a confirmation, with no undo and no backup: the FTP server stays
the album's only source of truth, and nothing hidden appears next to the photos. A rotation on its
own changes the photo's **orientation** and leaves its pixels alone, so it loses nothing however
often it is done; a photo with no orientation recorded gets one added. A crop decodes, crops and
re-encodes the photo once, with any rotation baked into the pixels and the orientation reset to
upright. It keeps the rest of the camera's metadata but drops the small preview embedded in the
file, which would otherwise still show the uncropped picture.

This only works because everything that shows a photo honours its orientation: the frame, its
screen-sized copies, the gallery previews and the photo sent to Home Assistant. Anything new that
shows a photo has to honour it too, or rotated photos will show the wrong way up there.

## Considered options

- **Keep a backup next to the photo on the FTP server.** Everything below the share link is part of
  the album, so the backup would turn up in the slideshow unless a naming rule hid it, and that
  rule would apply to the user's own files as well.
- **Keep the original on the Pi for one level of undo.** A second copy of the truth that the mirror
  would have to tell apart from the album, for an undo that lasts only until the next edit.
- **Always rotate the pixels.** Simpler to reason about, but every rotation would cost a round of
  JPEG loss, and a photo turned twice to fix a mistake would be worse than one never touched.

## Consequences

The edited photo keeps its name, so the frame notices the change by its modified time; the gallery
previews are keyed by path and modified time for the same reason. Formats other than JPEG and PNG
are not editable. PNG has no loss to avoid, so it is rotated by re-encoding.
