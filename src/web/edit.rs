//! Cropping and turning a photo, for the web app's editor.
//!
//! See [ADR 0004](../../docs/adr/0004-edit-photos-in-place.md). The browser only says what it
//! wants: a number of quarter turns and a crop rectangle. Everything that touches the photo's
//! bytes happens here, on the frame, so that the result does not depend on what a phone's browser
//! does to a JPEG it re-encodes.

use std::fmt::{self, Formatter};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use image::{DynamicImage, ImageFormat, metadata::Orientation};

use crate::img;

/// What the editor asks for. The crop is in the coordinates of the photo as it is shown after the
/// turns: upright, the way its orientation says, then turned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Edit {
    /// Clockwise, from 0 to 3; a turn to the left is three of them
    quarter_turns: u8,
    crop: Option<Crop>,
}

impl Edit {
    /// `turns` quarter turns clockwise, negative ones to the left, and a `crop`. Refused when it
    /// would change nothing, which is the one place that is checked.
    pub fn new(turns: i64, crop: Option<Crop>) -> Result<Self> {
        let quarter_turns = turns.rem_euclid(4) as u8;
        if quarter_turns == 0 && crop.is_none() {
            bail!(refused("There is nothing to change"));
        }
        Ok(Self {
            quarter_turns,
            crop,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// An edit this photo cannot take, as opposed to a failure on the way
#[derive(Debug)]
pub struct EditRefused(pub String);

impl fmt::Display for EditRefused {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for EditRefused {}

fn refused(message: &str) -> anyhow::Error {
    anyhow!(EditRefused(message.to_string()))
}

/// The photo with the edit applied
pub fn apply(photo: &[u8], edit: &Edit) -> Result<Vec<u8>> {
    let quarter_turns = edit.quarter_turns;
    match (image::guess_format(photo).ok(), edit.crop) {
        (Some(ImageFormat::Jpeg), None) => jpeg::turned(photo, quarter_turns),
        (Some(ImageFormat::Jpeg), Some(crop)) => jpeg::cropped(photo, quarter_turns, crop),
        /* PNG is lossless, so there is no loss for turning by the tag to avoid */
        (Some(ImageFormat::Png), crop) => {
            let image = upright_edited(photo, quarter_turns, crop)?;
            let mut bytes = std::io::Cursor::new(vec![]);
            image.write_to(&mut bytes, ImageFormat::Png)?;
            Ok(bytes.into_inner())
        }
        _ => bail!(refused("Only JPEG and PNG photos can be edited")),
    }
}

/// Quality of a cropped JPEG. Encoded once per crop, so high enough that the one generation of
/// loss does not show on the frame's screen.
const JPEG_QUALITY: u8 = 92;

/// The photo decoded the way up it is shown, turned, and cropped
fn upright_edited(photo: &[u8], quarter_turns: u8, crop: Option<Crop>) -> Result<DynamicImage> {
    /* Decoding applies the photo's orientation, once; see CODING_STANDARDS.md */
    let mut image = img::load_from_memory(photo)?;
    /* Pixels that are already upright, turned the way an orientation would turn them */
    image.apply_orientation(turned_orientation(Orientation::NoTransforms, quarter_turns));
    let Some(Crop {
        x,
        y,
        width,
        height,
    }) = crop
    else {
        return Ok(image);
    };
    let inside = |start: u32, length: u32, edge: u32| {
        length > 0 && start.checked_add(length).is_some_and(|end| end <= edge)
    };
    if !(inside(x, width, image.width()) && inside(y, height, image.height())) {
        bail!(refused(&format!(
            "The crop has to lie within the photo, which is {}x{}",
            image.width(),
            image.height()
        )));
    }
    Ok(image.crop_imm(x, y, width, height))
}

/// The orientation a photo has once what it shows is turned `quarter_turns` clockwise.
///
/// Each orientation is a mirror image or not, followed by a number of clockwise quarter turns, and
/// turning the result adds to those. The table is the EXIF specification's, row by row: not
/// mirrored, then mirrored, each by its clockwise quarter turns. Mirrored and turned three times
/// is the tag's 5, mirrored and turned once its 7.
fn turned_orientation(orientation: Orientation, quarter_turns: u8) -> Orientation {
    use Orientation::*;
    const BY_TURNS: [[Orientation; 4]; 2] = [
        [NoTransforms, Rotate90, Rotate180, Rotate270],
        [FlipHorizontal, Rotate270FlipH, FlipVertical, Rotate90FlipH],
    ];
    let (mirrored, turns) = (0..2)
        .flat_map(|mirrored| (0..4).map(move |turns| (mirrored, turns)))
        .find(|&(mirrored, turns)| BY_TURNS[mirrored][turns] == orientation)
        .expect("every orientation is in the table");
    BY_TURNS[mirrored][(turns + usize::from(quarter_turns)) % 4]
}

/// The structure of a JPEG file, as far as finding and replacing its EXIF block goes
mod jpeg {
    use super::*;

    /// The marker of the segment EXIF lives in
    const APP1: u8 = 0xE1;
    /// JFIF's segment, which by its own standard comes first
    const APP0: u8 = 0xE0;
    /// Start of scan: the compressed pixels follow, and the segments end
    const SOS: u8 = 0xDA;
    const EXIF_HEADER: &[u8] = b"Exif\0\0";

    /// One segment before the compressed pixels, from its marker to its end
    struct Segment {
        marker: u8,
        start: usize,
        end: usize,
    }

    /// The photo, its pixels untouched, showing what it showed turned `quarter_turns` clockwise
    pub(super) fn turned(photo: &[u8], quarter_turns: u8) -> Result<Vec<u8>> {
        let segments = segments(photo)?;
        match segments.iter().find_map(|segment| exif(photo, segment)) {
            Some((segment, tiff)) => {
                let orientation =
                    super::tiff::orientation(tiff)?.unwrap_or(Orientation::NoTransforms);
                let tiff = super::tiff::with_orientation(
                    tiff,
                    turned_orientation(orientation, quarter_turns),
                )?;
                Ok([
                    &photo[..segment.start],
                    &app1(&tiff)?,
                    &photo[segment.end..],
                ]
                .concat())
            }
            None => {
                /* After JFIF's segment where there is one, which its standard asks to be first */
                let at = segments
                    .first()
                    .filter(|segment| segment.marker == APP0)
                    .map_or(2, |segment| segment.end);
                let tiff = super::tiff::holding_orientation(turned_orientation(
                    Orientation::NoTransforms,
                    quarter_turns,
                ));
                Ok([&photo[..at], &app1(&tiff)?, &photo[at..]].concat())
            }
        }
    }

    /// The photo cropped, with its turn baked into the pixels: decoded and encoded once. Keeps the
    /// camera's metadata and colour profile, except for what the crop made untrue.
    pub(super) fn cropped(photo: &[u8], quarter_turns: u8, crop: Crop) -> Result<Vec<u8>> {
        use image::{ImageDecoder as _, ImageEncoder as _, codecs::jpeg::JpegEncoder};

        let image = upright_edited(photo, quarter_turns, Some(crop))?;
        let mut bytes = vec![];
        let mut encoder = JpegEncoder::new_with_quality(&mut bytes, JPEG_QUALITY);
        let segments = segments(photo)?;
        if let Some((_, tiff)) = segments.iter().find_map(|segment| exif(photo, segment)) {
            match super::tiff::for_crop(tiff, (image.width(), image.height())) {
                Ok(tiff) => encoder.set_exif_metadata(tiff)?,
                /* The crop is what was asked for. Metadata that cannot be read cannot be kept
                 * either, and is not worth refusing the crop over. */
                Err(error) => log::warn!("Dropping metadata that cannot be read: {error:#}"),
            }
        }
        /* A phone's photo is often in a wider gamut than sRGB, and without its profile it would
         * come out dull */
        let profile = image::codecs::jpeg::JpegDecoder::new(std::io::Cursor::new(photo))
            .and_then(|mut decoder| decoder.icc_profile());
        if let Ok(Some(profile)) = profile {
            encoder.set_icc_profile(profile)?;
        }
        /* JPEG has no alpha channel, and the encoder takes 8-bit pixels */
        encoder.encode_image(&image.to_rgb8())?;
        Ok(bytes)
    }

    /// The segments ahead of the compressed pixels, found by their lengths: the bytes inside a
    /// segment can look like a marker
    fn segments(photo: &[u8]) -> Result<Vec<Segment>> {
        ensure!(photo.starts_with(&[0xFF, 0xD8]), "This is not a JPEG");
        let mut segments = vec![];
        let mut at = 2;
        loop {
            let byte = |offset: usize| {
                photo
                    .get(at + offset)
                    .copied()
                    .ok_or_else(|| anyhow!("The JPEG ends before its pixels"))
            };
            ensure!(byte(0)? == 0xFF, "The JPEG is malformed at byte {at}");
            let marker = byte(1)?;
            match marker {
                /* Padding ahead of a marker, which the standard allows */
                0xFF => at += 1,
                SOS => return Ok(segments),
                /* Markers that stand alone, with no length */
                0x01 | 0xD0..=0xD7 => at += 2,
                _ => {
                    let length = usize::from(u16::from_be_bytes([byte(2)?, byte(3)?]));
                    let end = at + 2 + length;
                    ensure!(length >= 2 && end <= photo.len(), "The JPEG is malformed");
                    segments.push(Segment {
                        marker,
                        start: at,
                        end,
                    });
                    at = end;
                }
            }
        }
    }

    /// The segment holding the EXIF block, and the TIFF structure inside it
    fn exif<'a>(photo: &'a [u8], segment: &'a Segment) -> Option<(&'a Segment, &'a [u8])> {
        let data = &photo[segment.start + 4..segment.end];
        (segment.marker == APP1 && data.starts_with(EXIF_HEADER))
            .then(|| (segment, &data[EXIF_HEADER.len()..]))
    }

    /// A segment holding `tiff` as the photo's EXIF block
    fn app1(tiff: &[u8]) -> Result<Vec<u8>> {
        let length = u16::try_from(2 + EXIF_HEADER.len() + tiff.len())
            .context("The photo's metadata would not fit in a JPEG any more")?;
        Ok([&[0xFF, APP1], &length.to_be_bytes()[..], EXIF_HEADER, tiff].concat())
    }
}

/// Reading and patching the TIFF structure an EXIF block is made of. Only ever in place or by
/// appending, so that every offset already in it stays true: the camera's maker notes, which
/// nothing here understands, are full of them.
mod tiff {
    use super::*;

    const ORIENTATION: u16 = 0x0112;
    /// Where the Exif IFD is, which holds the date taken and the pixel dimensions
    const EXIF_IFD: u16 = 0x8769;
    const PIXEL_X_DIMENSION: u16 = 0xA002;
    const PIXEL_Y_DIMENSION: u16 = 0xA003;
    /// Where in IFD1 the embedded preview is, and how long
    const PREVIEW_OFFSET: u16 = 0x0201;
    const PREVIEW_LENGTH: u16 = 0x0202;
    const SHORT: u16 = 3;
    const LONG: u16 = 4;

    /// One entry of an IFD: a tag, its type and count, and the four bytes holding its value or
    /// where its value is
    struct Entry {
        tag: u16,
        kind: u16,
        count: u32,
        /// Where the entry starts
        at: usize,
    }

    struct Tiff {
        bytes: Vec<u8>,
        big_endian: bool,
    }

    impl Tiff {
        fn parse(bytes: &[u8]) -> Result<Self> {
            let big_endian = match bytes.get(..4) {
                Some(b"MM\x00\x2a") => true,
                Some(b"II\x2a\x00") => false,
                _ => bail!(refused("The photo's metadata cannot be read")),
            };
            Ok(Self {
                bytes: bytes.to_vec(),
                big_endian,
            })
        }

        fn u16(&self, at: usize) -> Result<u16> {
            let bytes: [u8; 2] = self
                .bytes
                .get(at..at + 2)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| refused("The photo's metadata is cut short"))?;
            Ok(if self.big_endian {
                u16::from_be_bytes(bytes)
            } else {
                u16::from_le_bytes(bytes)
            })
        }

        fn u32(&self, at: usize) -> Result<u32> {
            let bytes: [u8; 4] = self
                .bytes
                .get(at..at + 4)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or_else(|| refused("The photo's metadata is cut short"))?;
            Ok(if self.big_endian {
                u32::from_be_bytes(bytes)
            } else {
                u32::from_le_bytes(bytes)
            })
        }

        fn put_u16(&mut self, at: usize, value: u16) {
            let bytes = if self.big_endian {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            };
            self.bytes[at..at + 2].copy_from_slice(&bytes);
        }

        fn put_u32(&mut self, at: usize, value: u32) {
            let bytes = if self.big_endian {
                value.to_be_bytes()
            } else {
                value.to_le_bytes()
            };
            self.bytes[at..at + 4].copy_from_slice(&bytes);
        }

        fn ifd0(&self) -> Result<usize> {
            Ok(self.u32(4)? as usize)
        }

        fn entries(&self, ifd: usize) -> Result<Vec<Entry>> {
            let count = self.u16(ifd)?;
            (0..usize::from(count))
                .map(|index| {
                    let at = ifd + 2 + index * 12;
                    Ok(Entry {
                        tag: self.u16(at)?,
                        kind: self.u16(at + 2)?,
                        count: self.u32(at + 4)?,
                        at,
                    })
                })
                .collect()
        }

        fn find(&self, ifd: usize, tag: u16) -> Result<Option<Entry>> {
            Ok(self
                .entries(ifd)?
                .into_iter()
                .find(|entry| entry.tag == tag))
        }

        /// Writes a whole entry holding a single SHORT
        fn put_short_entry(&mut self, at: usize, tag: u16, value: u16) {
            self.put_u16(at, tag);
            self.put_u16(at + 2, SHORT);
            self.put_u32(at + 4, 1);
            self.put_u16(at + 8, value);
            self.put_u16(at + 10, 0);
        }
    }

    /// The orientation the block records, or [None] when it records none, or a value that is not
    /// an orientation
    pub(super) fn orientation(tiff: &[u8]) -> Result<Option<Orientation>> {
        let tiff = Tiff::parse(tiff)?;
        match tiff.find(tiff.ifd0()?, ORIENTATION)? {
            Some(entry) if entry.kind == SHORT && entry.count == 1 => {
                Ok(u8::try_from(tiff.u16(entry.at + 8)?)
                    .ok()
                    .and_then(Orientation::from_exif))
            }
            _ => Ok(None),
        }
    }

    /// The block with its orientation set to `orientation` and nothing else changed.
    ///
    /// A block that records no orientation gets a copy of its first IFD with the tag added,
    /// appended at the end, because growing the IFD where it is would move everything behind it.
    pub(super) fn with_orientation(tiff: &[u8], orientation: Orientation) -> Result<Vec<u8>> {
        let orientation = u16::from(orientation.to_exif());
        let mut tiff = Tiff::parse(tiff)?;
        let ifd0 = tiff.ifd0()?;
        if let Some(entry) = tiff.find(ifd0, ORIENTATION)? {
            tiff.put_short_entry(entry.at, ORIENTATION, orientation);
            return Ok(tiff.bytes);
        }

        let entries = tiff.entries(ifd0)?;
        let next_ifd = tiff.u32(ifd0 + 2 + entries.len() * 12)?;
        let mut raw: Vec<(u16, Vec<u8>)> = entries
            .iter()
            .map(|entry| (entry.tag, tiff.bytes[entry.at..entry.at + 12].to_vec()))
            .collect();
        /* Written into the bytes to be encoded the right way round, then taken back out */
        let scratch = tiff.bytes.len();
        tiff.bytes.extend_from_slice(&[0; 12]);
        tiff.put_short_entry(scratch, ORIENTATION, orientation);
        raw.push((ORIENTATION, tiff.bytes.split_off(scratch)));
        /* The specification asks for the entries in the order of their tags */
        raw.sort_by_key(|(tag, _)| *tag);

        /* An IFD starts on a word boundary */
        if tiff.bytes.len() % 2 == 1 {
            tiff.bytes.push(0);
        }
        let new_ifd0 = tiff.bytes.len();
        let count = u16::try_from(raw.len()).context("The photo's metadata has too many tags")?;
        tiff.bytes.extend_from_slice(&[0; 2]);
        tiff.put_u16(new_ifd0, count);
        for (_, entry) in raw {
            tiff.bytes.extend_from_slice(&entry);
        }
        let next = tiff.bytes.len();
        tiff.bytes.extend_from_slice(&[0; 4]);
        tiff.put_u32(next, next_ifd);
        let new_ifd0 = u32::try_from(new_ifd0).context("The photo's metadata is too large")?;
        tiff.put_u32(4, new_ifd0);
        Ok(tiff.bytes)
    }

    /// The block of a photo about to be cropped to `width` x `height` with its turn baked in:
    /// upright, with the pixel dimensions of the crop, and without the embedded preview, which
    /// would still show the uncropped photo. Everything else stays where it is.
    pub(super) fn for_crop(tiff: &[u8], (width, height): (u32, u32)) -> Result<Vec<u8>> {
        let mut tiff = Tiff::parse(tiff)?;
        let ifd0 = tiff.ifd0()?;
        /* A block with no orientation already says upright */
        if let Some(entry) = tiff.find(ifd0, ORIENTATION)? {
            let upright = u16::from(Orientation::NoTransforms.to_exif());
            tiff.put_short_entry(entry.at, ORIENTATION, upright);
        }

        if let Some(exif) = tiff.find(ifd0, EXIF_IFD)? {
            let exif = tiff.u32(exif.at + 8)? as usize;
            for (tag, value) in [(PIXEL_X_DIMENSION, width), (PIXEL_Y_DIMENSION, height)] {
                match tiff.find(exif, tag)? {
                    Some(entry) if entry.kind == LONG => tiff.put_u32(entry.at + 8, value),
                    Some(entry) if entry.kind == SHORT => {
                        tiff.put_u16(entry.at + 8, u16::try_from(value).unwrap_or(u16::MAX));
                    }
                    _ => (),
                }
            }
        }

        let next = ifd0 + 2 + tiff.entries(ifd0)?.len() * 12;
        let ifd1 = tiff.u32(next)? as usize;
        if ifd1 != 0 {
            let value = |tag| -> Result<Option<usize>> {
                Ok(match tiff.find(ifd1, tag)? {
                    Some(entry) => Some(tiff.u32(entry.at + 8)? as usize),
                    None => None,
                })
            };
            if let (Some(offset), Some(length)) = (value(PREVIEW_OFFSET)?, value(PREVIEW_LENGTH)?)
                && let Some(end) = offset.checked_add(length)
                && end <= tiff.bytes.len()
            {
                if end == tiff.bytes.len() {
                    tiff.bytes.truncate(offset);
                } else {
                    tiff.bytes[offset..end].fill(0);
                }
            }
            /* Nothing points at IFD1 any more, which is what drops it */
            tiff.put_u32(next, 0);
        }
        Ok(tiff.bytes)
    }

    /// A block recording nothing but an orientation, for a photo that had none
    pub(super) fn holding_orientation(orientation: Orientation) -> Vec<u8> {
        let orientation = u16::from(orientation.to_exif());
        let mut tiff = Tiff {
            bytes: b"MM\x00\x2a".to_vec(),
            big_endian: true,
        };
        tiff.bytes.extend_from_slice(&[0; 2 + 4 + 12 + 4]);
        tiff.put_u32(4, 8);
        tiff.put_u16(8, 1);
        tiff.put_short_entry(10, ORIENTATION, orientation);
        tiff.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use image::{
        DynamicImage, GenericImageView as _, ImageEncoder as _, codecs::jpeg::JpegEncoder,
    };

    use crate::{
        img,
        test_helpers::oriented::{self, red_corner},
    };

    fn turned(quarter_turns: u8) -> Edit {
        Edit::new(quarter_turns.into(), None).unwrap()
    }

    /// Everything from the start of the scan on: the compressed pixels. Found by walking the
    /// segments before it by their lengths, since the bytes of a segment can look like a marker.
    fn scan(jpeg: &[u8]) -> &[u8] {
        let mut at = 2;
        loop {
            assert_eq!(jpeg[at], 0xFF, "a segment starts at {at}");
            if jpeg[at + 1] == 0xDA {
                return &jpeg[at..];
            }
            at += 2 + usize::from(u16::from_be_bytes([jpeg[at + 2], jpeg[at + 3]]));
        }
    }

    /// What the photo shows, turned the way the editor turns it: clockwise
    fn shown_turned(photo: &[u8], quarter_turns: u8) -> DynamicImage {
        let shown = img::load_from_memory(photo).unwrap();
        match quarter_turns {
            1 => shown.rotate90(),
            2 => shown.rotate180(),
            3 => shown.rotate270(),
            _ => shown,
        }
    }

    fn assert_shows(edited: &[u8], expected: &DynamicImage, context: &str) {
        let shown = img::load_from_memory(edited).unwrap();
        assert_eq!(shown.dimensions(), expected.dimensions(), "{context}");
        assert_eq!(red_corner(&shown), red_corner(expected), "{context}");
    }

    fn exif_of(photo: &[u8]) -> exif::Exif {
        exif::Reader::new()
            .read_from_container(&mut std::io::Cursor::new(photo))
            .expect("the photo has to carry readable EXIF")
    }

    fn orientation_of(photo: &[u8]) -> Option<u32> {
        exif_of(photo)
            .get_field(exif::Tag::Orientation, exif::In::PRIMARY)
            .and_then(|field| field.value.get_uint(0))
    }

    #[test]
    fn turning_a_jpeg_turns_what_is_shown_and_leaves_its_pixels_alone() {
        for orientation in 1..=8 {
            for quarter_turns in 1..=3 {
                let photo = oriented::jpeg(Some(orientation));

                let edited = apply(&photo, &turned(quarter_turns)).unwrap();

                let context = format!("orientation {orientation}, {quarter_turns} turns");
                assert_shows(&edited, &shown_turned(&photo, quarter_turns), &context);
                assert_eq!(scan(&edited), scan(&photo), "{context}");
            }
        }
    }

    #[test]
    fn turning_a_jpeg_without_exif_gives_it_an_orientation() {
        let photo = oriented::jpeg(None);

        let edited = apply(&photo, &turned(1)).unwrap();

        assert_eq!(orientation_of(&edited), Some(6), "a quarter turn clockwise");
        assert_shows(&edited, &shown_turned(&photo, 1), "no EXIF before");
        assert_eq!(scan(&edited), scan(&photo));
    }

    #[test]
    fn turning_a_jpeg_whose_exif_records_no_orientation_keeps_the_rest_of_it() {
        let photo = camera_jpeg(None);

        let edited = apply(&photo, &turned(3)).unwrap();

        assert_eq!(
            orientation_of(&edited),
            Some(8),
            "a quarter turn to the left"
        );
        assert_eq!(date_taken(&edited), Some(DATE_TAKEN.to_string()));
        assert!(
            thumbnail_of(&edited).is_some(),
            "only the orientation changes"
        );
        assert_shows(&edited, &shown_turned(&photo, 3), "no orientation before");
        assert_eq!(scan(&edited), scan(&photo));
    }

    fn cropped(quarter_turns: u8, (x, y, width, height): (u32, u32, u32, u32)) -> Edit {
        let crop = Crop {
            x,
            y,
            width,
            height,
        };
        Edit::new(quarter_turns.into(), Some(crop)).unwrap()
    }

    /// Shown upright the photo is 32x64 with the red quarter top right. The rectangle takes the
    /// right three quarters of the width and the top three quarters of the height, so red is
    /// still top right and now fills two thirds of each edge.
    #[test]
    fn a_crop_keeps_the_rectangle_upright_with_the_date_taken_and_no_preview() {
        let photo = camera_jpeg(Some(6));

        let edited = apply(&photo, &cropped(0, (8, 0, 24, 48))).unwrap();

        let shown = img::load_from_memory(&edited).unwrap();
        assert_eq!(shown.dimensions(), (24, 48));
        assert_eq!(red_corner(&shown), oriented::Corner::TopRight);
        assert_eq!(
            orientation_of(&edited),
            Some(1),
            "the turn is in the pixels now"
        );
        assert_eq!(date_taken(&edited), Some(DATE_TAKEN.to_string()));
        assert_eq!(
            thumbnail_of(&edited),
            None,
            "the embedded preview would still show the uncropped photo"
        );
        let exif = exif_of(&edited);
        let dimension = |tag| {
            exif.get_field(tag, exif::In::PRIMARY)
                .and_then(|field| field.value.get_uint(0))
        };
        assert_eq!(dimension(exif::Tag::PixelXDimension), Some(24));
        assert_eq!(dimension(exif::Tag::PixelYDimension), Some(48));
    }

    #[test]
    fn a_crop_is_taken_from_the_photo_as_turned() {
        for quarter_turns in 0..=3 {
            let photo = camera_jpeg(Some(6));
            let turned = shown_turned(&photo, quarter_turns);
            let (width, height) = turned.dimensions();
            let rectangle = (2, 4, width - 6, height - 8);

            let edited = apply(&photo, &cropped(quarter_turns, rectangle)).unwrap();

            let (x, y, width, height) = rectangle;
            assert_shows(
                &edited,
                &turned.crop_imm(x, y, width, height),
                &format!("{quarter_turns} turns"),
            );
        }
    }

    #[test]
    fn a_crop_reaching_outside_the_photo_is_refused() {
        let photo = camera_jpeg(Some(6));

        for rectangle in [
            (0, 0, 33, 10),
            (0, 60, 10, 5),
            (0, 0, 0, 10),
            (u32::MAX, 0, 2, 2),
        ] {
            let result = apply(&photo, &cropped(0, rectangle));

            assert!(
                result.is_err_and(|error| error.is::<EditRefused>()),
                "{rectangle:?}"
            );
        }
    }

    #[test]
    fn a_photo_without_exif_is_cropped_all_the_same() {
        let photo = oriented::jpeg(None);

        let edited = apply(&photo, &cropped(1, (0, 0, 32, 48))).unwrap();

        assert_shows(
            &edited,
            &shown_turned(&photo, 1).crop_imm(0, 0, 32, 48),
            "no EXIF",
        );
    }

    /* PNG */

    fn png() -> Vec<u8> {
        let mut bytes = std::io::Cursor::new(vec![]);
        oriented::as_stored(&oriented::jpeg(None))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn turning_a_png_loses_nothing() {
        let photo = png();

        let edited = apply(&photo, &turned(1)).unwrap();

        assert_eq!(
            image::guess_format(&edited).ok(),
            Some(image::ImageFormat::Png)
        );
        assert_eq!(
            img::load_from_memory(&edited).unwrap().to_rgba8(),
            img::load_from_memory(&photo).unwrap().rotate90().to_rgba8(),
            "every pixel exactly as it was, only turned"
        );
    }

    #[test]
    fn a_png_is_cropped_as_turned() {
        let photo = png();

        let edited = apply(&photo, &cropped(3, (0, 8, 32, 40))).unwrap();

        assert_eq!(
            img::load_from_memory(&edited).unwrap().to_rgba8(),
            shown_turned(&photo, 3).crop_imm(0, 8, 32, 40).to_rgba8()
        );
    }

    #[test]
    fn an_edit_that_changes_nothing_is_refused() {
        for turns in [0, 4, -4] {
            assert!(
                Edit::new(turns, None).is_err_and(|error| error.is::<EditRefused>()),
                "{turns} turns"
            );
        }
    }

    #[test]
    fn a_turn_to_the_left_is_three_to_the_right() {
        assert_eq!(Edit::new(-1, None).unwrap(), turned(3));
        assert_eq!(Edit::new(5, None).unwrap(), turned(1));
    }

    /* A photo the way a camera writes one */

    const DATE_TAKEN: &str = "2024:07:14 18:03:22";

    /// A JPEG of [oriented::SENSOR] pixels whose EXIF block holds what a camera's does: an
    /// orientation, the date taken in the Exif IFD with the pixel dimensions, and a preview in
    /// IFD1. Little-endian, where [oriented::jpeg] is big-endian, so both byte orders are covered.
    fn camera_jpeg(orientation: Option<u16>) -> Vec<u8> {
        let mut bytes = vec![];
        let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 95);
        encoder.set_exif_metadata(camera_exif(orientation)).unwrap();
        encoder
            .encode_image(&oriented::as_stored(&oriented::jpeg(None)).to_rgb8())
            .unwrap();
        bytes
    }

    fn camera_exif(orientation: Option<u16>) -> Vec<u8> {
        let preview = {
            let mut bytes = vec![];
            JpegEncoder::new_with_quality(&mut bytes, 80)
                .encode_image(&DynamicImage::new_rgb8(160, 120).to_rgb8())
                .unwrap();
            bytes
        };
        let (width, height) = oriented::SENSOR;
        let entry = |tag: u16, kind: u16, count: u32, value: u32| {
            let mut entry = vec![];
            entry.extend_from_slice(&tag.to_le_bytes());
            entry.extend_from_slice(&kind.to_le_bytes());
            entry.extend_from_slice(&count.to_le_bytes());
            entry.extend_from_slice(&value.to_le_bytes());
            entry
        };
        let ifd = |entries: Vec<Vec<u8>>, next: u32| {
            let mut ifd = (entries.len() as u16).to_le_bytes().to_vec();
            entries
                .iter()
                .for_each(|entry| ifd.extend_from_slice(entry));
            ifd.extend_from_slice(&next.to_le_bytes());
            ifd
        };
        let ifd0_entries = 1 + u32::from(orientation.is_some());
        let ifd0_at = 8;
        let exif_at = ifd0_at + 2 + 12 * ifd0_entries + 4;
        let date_at = exif_at + 2 + 12 * 3 + 4;
        let ifd1_at = date_at + 20;
        let preview_at = ifd1_at + 2 + 12 * 2 + 4;

        let mut ifd0_list = vec![];
        if let Some(orientation) = orientation {
            ifd0_list.push(entry(0x0112, 3, 1, u32::from(orientation)));
        }
        ifd0_list.push(entry(0x8769, 4, 1, exif_at));
        let mut tiff = b"II\x2a\x00".to_vec();
        tiff.extend_from_slice(&ifd0_at.to_le_bytes());
        tiff.extend(ifd(ifd0_list, ifd1_at));
        tiff.extend(ifd(
            vec![
                entry(0x9003, 2, 20, date_at),
                entry(0xA002, 4, 1, width),
                entry(0xA003, 4, 1, height),
            ],
            0,
        ));
        tiff.extend_from_slice(DATE_TAKEN.as_bytes());
        tiff.push(0);
        tiff.extend(ifd(
            vec![
                entry(0x0201, 4, 1, preview_at),
                entry(0x0202, 4, 1, preview.len() as u32),
            ],
            0,
        ));
        tiff.extend_from_slice(&preview);
        tiff
    }

    fn date_taken(photo: &[u8]) -> Option<String> {
        let exif = exif_of(photo);
        let field = exif.get_field(exif::Tag::DateTimeOriginal, exif::In::PRIMARY)?;
        match &field.value {
            exif::Value::Ascii(values) => Some(String::from_utf8_lossy(values.first()?).into()),
            _ => None,
        }
    }

    fn thumbnail_of(photo: &[u8]) -> Option<u32> {
        exif_of(photo)
            .get_field(exif::Tag::JPEGInterchangeFormatLength, exif::In::THUMBNAIL)
            .and_then(|field| field.value.get_uint(0))
    }

    #[test]
    fn the_camera_fixture_says_what_a_camera_says() {
        let photo = camera_jpeg(Some(6));

        assert_eq!(orientation_of(&photo), Some(6));
        assert_eq!(date_taken(&photo), Some(DATE_TAKEN.to_string()));
        assert!(thumbnail_of(&photo).is_some());
    }
}
