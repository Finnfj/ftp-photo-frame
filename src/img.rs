pub use image::{DynamicImage, open};

use std::{
    io::Cursor,
    thread::{self, JoinHandle},
};

use anyhow::Result;
use fast_image_resize::{FilterType as FirFilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{
    self, GenericImageView, ImageDecoder, ImageReader,
    imageops::{self, FilterType},
    metadata::Orientation,
};

use crate::cli::{Background, Rotation};

pub trait Framed {
    /// Resizes an image while preserving the aspect ratio, and centers it on screen. Returns a new
    /// image that exactly matches the screen size
    fn fit_to_screen(&self, screen_size: (u32, u32), rotation: Rotation) -> Self;

    /// Resizes an image while preserving the aspect ratio, and centers it on screen, filling any
    /// empty space with requested background
    fn fit_to_screen_and_add_background(
        &self,
        screen_size: (u32, u32),
        rotation: Rotation,
        background: Background,
    ) -> Self;

    /// Adds update icon to an image
    fn overlay_update_icon(&mut self, update_icon: &Self, rotation: Rotation);

    fn resize(&self, new_width: u32, new_height: u32) -> Self;

    fn rotate(&self, degrees: Rotation) -> Self;
}

impl Framed for DynamicImage {
    fn fit_to_screen(&self, screen_size: (u32, u32), rotation: Rotation) -> Self {
        let rotated = self.rotate(rotation);
        let resized = resize_to_fit_screen(&rotated, screen_size);
        center_on_screen(&resized, screen_size)
    }

    fn fit_to_screen_and_add_background(
        &self,
        screen_size: (u32, u32),
        rotate: Rotation,
        background: Background,
    ) -> Self {
        let start = std::time::Instant::now();
        let result = internal_fit_to_screen_and_add_background(
            self,
            screen_size,
            rotate,
            background,
            brighten_and_blur_background,
        );
        log::debug!("Fitting photo to screen took {:?}", start.elapsed());
        result
    }

    fn overlay_update_icon(&mut self, update_icon: &Self, rotation: Rotation) {
        let (width, height) = (self.width(), self.height());
        let (x_offset, y_offset) = match rotation {
            Rotation::D0 => (0, 0),
            Rotation::D90 => (width - update_icon.height(), 0),
            Rotation::D180 => (width - update_icon.width(), height - update_icon.height()),
            Rotation::D270 => (0, height - update_icon.width()),
        };
        imageops::overlay(self, update_icon, x_offset as i64, y_offset as i64);
    }

    fn resize(&self, new_width: u32, new_height: u32) -> Self {
        resize_preserving_aspect(
            self,
            (new_width, new_height),
            ResizeAlg::Convolution(FirFilterType::Lanczos3),
            FilterType::Lanczos3,
        )
    }

    fn rotate(&self, degrees: Rotation) -> Self {
        match degrees {
            Rotation::D0 => self.to_owned(),
            Rotation::D90 => self.rotate90(),
            Rotation::D180 => self.rotate180(),
            Rotation::D270 => self.rotate270(),
        }
    }
}

/// Decodes a photo the way up its orientation says (the EXIF Orientation tag), so that nothing
/// after this has to know the tag exists.
///
/// The one place orientation is applied. Whatever is made from the pixels returned here is already
/// upright and must not carry the tag along, or it is turned a second time.
pub fn load_from_memory(buffer: &[u8]) -> Result<DynamicImage> {
    let mut decoder = ImageReader::new(Cursor::new(buffer))
        .with_guessed_format()?
        .into_decoder()?;
    /* A tag that cannot be read says nothing, and the photo is still worth showing */
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// Testable version of [Framed::fit_to_screen_and_add_background]
fn internal_fit_to_screen_and_add_background(
    original: &DynamicImage,
    screen_size: (u32, u32),
    rotate: Rotation,
    background: Background,
    brighten_and_blur: fn(&DynamicImage) -> DynamicImage,
) -> DynamicImage {
    let rotated = original.rotate(rotate);
    if rotated.dimensions() == screen_size {
        return rotated;
    }

    let foreground = resize_to_fit_screen(&rotated, screen_size);
    if foreground.dimensions() == screen_size {
        return foreground;
    }

    let (x_res, y_res) = screen_size;
    let mut final_image = DynamicImage::new_rgb8(x_res, y_res);

    if background == Background::Blur {
        let (bg_thread1, bg_thread2) =
            background_fill_threads(&rotated, screen_size, brighten_and_blur);
        let bg_fill_1 = bg_thread1.join().unwrap();
        imageops::overlay(&mut final_image, &bg_fill_1, 0, 0);

        let bg_fill_2 = bg_thread2.join().unwrap();
        imageops::overlay(
            &mut final_image,
            &bg_fill_2,
            (x_res - bg_fill_2.width()) as i64,
            (y_res - bg_fill_2.height()) as i64,
        );
    }

    let (w_diff, h_diff) = Dimensions::from(screen_size).diff(foreground.dimensions().into());
    imageops::overlay(
        &mut final_image,
        &foreground,
        (w_diff / 2.0).round() as i64,
        (h_diff / 2.0).round() as i64,
    );

    final_image
}

fn resize_to_fit_screen(original: &DynamicImage, (x_res, y_res): (u32, u32)) -> DynamicImage {
    let original_dimensions = Dimensions::from(original.dimensions());
    let screen_dimensions = Dimensions::from((x_res, y_res));
    let foreground_dimensions = original_dimensions.resize(screen_dimensions);

    if foreground_dimensions.is_exact_fit_to(screen_dimensions) {
        /* Image fits perfectly, background not needed. Note that this may still stretch the image
         * by one pixel horizontally or vertically to make a perfect fit when resized dimensions
         * are off by a fraction. */
        return resize_exact_with(
            original,
            (x_res, y_res),
            ResizeAlg::Convolution(FirFilterType::Lanczos3),
            FilterType::Lanczos3,
        );
    }

    Framed::resize(original, x_res, y_res)
}

fn center_on_screen(original: &DynamicImage, (x_res, y_res): (u32, u32)) -> DynamicImage {
    let original_dimensions = Dimensions::from(original.dimensions());
    let screen_dimensions = Dimensions::from((x_res, y_res));
    let foreground_dimensions = original_dimensions.resize(screen_dimensions);

    let mut final_image = DynamicImage::new_rgb8(x_res, y_res);

    let (w_diff, h_diff) = screen_dimensions.diff(foreground_dimensions);
    imageops::overlay(
        &mut final_image,
        original,
        (w_diff / 2.0).round() as i64,
        (h_diff / 2.0).round() as i64,
    );

    final_image
}

fn background_fill_threads(
    image: &DynamicImage,
    (x_res, y_res): (u32, u32),
    brighten_and_blur: fn(&DynamicImage) -> DynamicImage,
) -> (JoinHandle<DynamicImage>, JoinHandle<DynamicImage>) {
    let original_dimensions = Dimensions::from(image.dimensions());
    let screen_dimensions = Dimensions::from((x_res, y_res));
    let (
        Coords {
            x: x1,
            y: y1,
            w: w1,
            h: h1,
        },
        Coords {
            x: x2,
            y: y2,
            w: w2,
            h: h2,
        },
    ) = original_dimensions.background_crops(screen_dimensions);
    let (bg_crop1, bg_crop2) = (
        image.crop_imm(
            x1.floor() as u32,
            y1.floor() as u32,
            w1.ceil() as u32,
            h1.ceil() as u32,
        ),
        image.crop_imm(
            x2.floor() as u32,
            y2.floor() as u32,
            w2.ceil() as u32,
            h2.ceil() as u32,
        ),
    );
    /* Named so that a panic in here says which thread it was. These are joined with unwrap
     * below, which makes the panic the photo fetching thread's; what stops that from being a
     * silent freeze is the disconnect check in the main loop, not anything here. */
    let bg_thread1 = thread::Builder::new()
        .name("blur-upper".to_string())
        .spawn(move || {
            let bg = resize_preserving_aspect(
                &bg_crop1,
                (x_res, y_res),
                ResizeAlg::Nearest,
                FilterType::Nearest,
            );
            brighten_and_blur(&bg)
        })
        .expect("the operating system has to be able to start a thread");
    let bg_thread2 = thread::Builder::new()
        .name("blur-lower".to_string())
        .spawn(move || {
            let bg = resize_preserving_aspect(
                &bg_crop2,
                (x_res, y_res),
                ResizeAlg::Nearest,
                FilterType::Nearest,
            );
            brighten_and_blur(&bg)
        })
        .expect("the operating system has to be able to start a thread");
    (bg_thread1, bg_thread2)
}

/// Resizes an image to the largest size fitting within `bounds`, preserving the aspect ratio.
///
/// Equivalent to [image::DynamicImage::resize], except that the target size is computed here
/// instead of inside the `image` crate, so that the resize implementation can be replaced without
/// affecting the resulting dimensions.
fn resize_preserving_aspect(
    original: &DynamicImage,
    bounds: (u32, u32),
    algorithm: ResizeAlg,
    fallback: FilterType,
) -> DynamicImage {
    if original.dimensions() == bounds {
        return original.clone();
    }

    let target = Dimensions::from(original.dimensions())
        .resize(Dimensions::from(bounds))
        .to_rounded();
    resize_exact_with(original, target, algorithm, fallback)
}

/// Resizes an image to exactly `(new_width, new_height)`, disregarding the aspect ratio.
///
/// Uses [fast_image_resize], which is considerably faster than `image`'s implementation on the
/// low-powered hardware this application typically runs on. `fallback` selects the `image` filter
/// used in the unlikely case that the pixel format is not supported by [fast_image_resize] - all
/// [DynamicImage] variants currently are.
fn resize_exact_with(
    original: &DynamicImage,
    (new_width, new_height): (u32, u32),
    algorithm: ResizeAlg,
    fallback: FilterType,
) -> DynamicImage {
    /* The destination must have the same pixel type as the source. */
    let mut resized = DynamicImage::new(new_width, new_height, original.color());
    /* Alpha is premultiplied around the resize (fast_image_resize does this by default). The only
     * image with an alpha channel here is the update icon, which gets composited onto a photo
     * afterwards, so premultiplying is the correct thing to do. */
    let options = ResizeOptions::new().resize_alg(algorithm);
    match Resizer::new().resize(original, &mut resized, &options) {
        Ok(()) => resized,
        Err(error) => {
            log::warn!("Fast resize failed ({error}), falling back to image's implementation");
            original.resize_exact(new_width, new_height, fallback)
        }
    }
}

fn brighten_and_blur_background(background: &DynamicImage) -> DynamicImage {
    const BRIGHTNESS_OFFSET: i32 = -20;
    const BLUR_SIGMA: f32 = 45.0;
    background.brighten(BRIGHTNESS_OFFSET).fast_blur(BLUR_SIGMA)
}

#[derive(Debug, Clone, Copy)]
struct Dimensions {
    w: f64,
    h: f64,
}

impl From<(u32, u32)> for Dimensions {
    fn from((w, h): (u32, u32)) -> Self {
        Self {
            w: w as f64,
            h: h as f64,
        }
    }
}

impl Dimensions {
    const fn new(w: f64, h: f64) -> Self {
        Self { w, h }
    }

    const fn diff(self, Dimensions { w, h }: Dimensions) -> (f64, f64) {
        (f64::abs(self.w - w), f64::abs(self.h - h))
    }

    /// Rounds to integer dimensions the same way `image`'s internal `resize_dimensions` does, so
    /// that replacing the resize implementation cannot change the result by a pixel.
    ///
    /// Not a `const fn`, unlike its neighbours: [f64::round] is not const-stable in this crate's
    /// minimum supported Rust version.
    fn to_rounded(self) -> (u32, u32) {
        (
            u32::max(self.w.round() as u32, 1),
            u32::max(self.h.round() as u32, 1),
        )
    }

    const fn is_exact_fit_to(self, target: Dimensions) -> bool {
        let (w_diff, h_diff) = self.diff(target);
        w_diff as u32 == 0 && h_diff as u32 == 0
    }

    /// Resize dimensions preserving aspect ratio. The dimensions are scaled to the maximum possible
    /// size that fits within the bounds specified by `new_width` and `new_height`.
    const fn resize(
        self,
        Dimensions {
            w: new_width,
            h: new_height,
        }: Dimensions,
    ) -> Dimensions {
        let w_ratio = new_width / self.w;
        let h_ratio = new_height / self.h;

        let ratio = f64::min(w_ratio, h_ratio);

        let nw = f64::max(self.w * ratio, 1.0);
        let nh = f64::max(self.h * ratio, 1.0);

        Dimensions::new(nw, nh)
    }

    /// Calculates coordinates of parts of the foreground that will form the background fills.
    const fn background_crops(self, screen_size: Dimensions) -> (Coords, Coords) {
        let screen_to_image_projection = screen_size.resize(self);
        let (w_diff, h_diff) = screen_to_image_projection.diff(self);
        let (bg_x, bg_y) = (w_diff / 2.0, h_diff / 2.0);

        let image_to_projected_screen = self.resize(screen_to_image_projection);
        let (w_diff, h_diff) = image_to_projected_screen.diff(screen_to_image_projection);

        let Dimensions {
            w: screen_w,
            h: screen_h,
        } = screen_to_image_projection;

        if w_diff > 0.0 {
            /* Needs background on left and right. */
            let bg_w = w_diff / 2.0;
            (
                Coords::new(bg_x, bg_y, bg_w, screen_h),
                Coords::new(self.w - bg_w, bg_y, bg_w, screen_h),
            )
        } else {
            /* Needs background on top and bottom .*/
            let bg_h = h_diff / 2.0;
            (
                Coords::new(bg_x, bg_y, screen_w, bg_h),
                Coords::new(bg_x, self.h - bg_h, screen_w, bg_h),
            )
        }
    }
}

#[derive(Debug)]
struct Coords {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl Coords {
    const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Coords { x, y, w, h }
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::Rotation;
    use image::{GenericImage, GenericImageView, Rgba};

    use super::*;

    const RED: Rgba<u8> = Rgba([255, 0, 0, 255]);
    const GREEN: Rgba<u8> = Rgba([0, 255, 0, 255]);
    const BLUE: Rgba<u8> = Rgba([0, 0, 255, 255]);

    #[test]
    fn when_smaller_image_fits_perfectly_then_background_is_not_created() {
        let pixel = Rgba([1, 2, 3, 255]);
        let original = create_test_image((60, 40), pixel);
        let screen = (120, 80);

        let result = internal_fit_to_screen_and_add_background(
            &original,
            screen,
            Rotation::D0,
            Background::Blur,
            panicking_brighten_and_blur_stub,
        );

        assert_eq!(result.pixels().count(), 120 * 80);
        assert!(result.pixels().all(|(_, _, p)| p == pixel));
    }

    #[test]
    fn when_larger_image_fits_perfectly_then_background_is_not_created() {
        let pixel = Rgba([1, 2, 3, 255]);
        let original = create_test_image((759, 426), pixel);
        let screen = (640, 360);

        let result = internal_fit_to_screen_and_add_background(
            &original,
            screen,
            Rotation::D0,
            Background::Blur,
            panicking_brighten_and_blur_stub,
        );

        assert_eq!(result.pixels().count(), 640 * 360);
        assert!(result.pixels().all(|(_, _, p)| p == pixel));
    }

    #[test]
    fn when_background_is_none_then_background_is_not_added() {
        let original = create_test_image((50, 40), RED);
        let (x_res, y_res) = (120, 80); /* screen resolution */
        fn brighten_and_blur_stub(img: &DynamicImage) -> DynamicImage {
            img.clone()
        }

        let result = internal_fit_to_screen_and_add_background(
            &original,
            (x_res, y_res),
            Rotation::D0,
            Background::None,
            brighten_and_blur_stub,
        );

        assert_eq!(result.pixels().count(), (x_res * y_res) as usize);
        let expected_bg_w = 10;
        for y in 0..y_res {
            /* Check left background fill is black */
            for x in 0..expected_bg_w {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 0, 0, 255]));
            }
            /* Check right background fill is black */
            for x in x_res - expected_bg_w..x_res {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 0, 0, 255]))
            }
        }
    }

    #[test]
    fn when_smaller_image_fits_vertically_then_background_fills_left_and_right_space() {
        let mut original = create_test_image((50, 40), RED);
        for y in 3..37 {
            /* Color the part that forms left background green */
            for x in 0..6 {
                original.put_pixel(x, y, GREEN);
            }
            /* Color the part that forms right background blue */
            for x in 44..50 {
                original.put_pixel(x, y, BLUE);
            }
        }
        let (x_res, y_res) = (120, 80); /* screen resolution */
        fn brighten_and_blur_stub(img: &DynamicImage) -> DynamicImage {
            /* This will help asserting that the function got applied to the background */
            img.brighten(-55)
        }

        let result = internal_fit_to_screen_and_add_background(
            &original,
            (x_res, y_res),
            Rotation::D0,
            Background::Blur,
            brighten_and_blur_stub,
        );

        assert_eq!(result.pixels().count(), (x_res * y_res) as usize);
        let expected_bg_w = 10;
        for y in 0..y_res {
            /* Check left background fill is green, brightened by -55 */
            for x in 0..expected_bg_w {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 200, 0, 255]));
            }
            /* Check right background fill is blue, brightened by -55 */
            for x in x_res - expected_bg_w..x_res {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 0, 200, 255]))
            }
        }
    }

    #[test]
    fn when_bigger_image_fits_vertically_then_background_fills_left_and_right_space() {
        let mut original = create_test_image((100, 80), RED);
        for y in 6..74 {
            /* Color the part that forms left background green */
            for x in 0..12 {
                original.put_pixel(x, y, GREEN);
            }
            /* Color the part that forms right background blue */
            for x in 88..100 {
                original.put_pixel(x, y, BLUE);
            }
        }
        let (x_res, y_res) = (60, 40); /* screen resolution */
        fn brighten_and_blur_stub(img: &DynamicImage) -> DynamicImage {
            /* This will help asserting that the function got applied to the background */
            img.brighten(-55)
        }

        let result = internal_fit_to_screen_and_add_background(
            &original,
            (x_res, y_res),
            Rotation::D0,
            Background::Blur,
            brighten_and_blur_stub,
        );

        assert_eq!(result.pixels().count(), (x_res * y_res) as usize);
        let expected_bg_w = 5;
        for y in 0..y_res {
            /* Check left background fill is green, brightened by -55 */
            for x in 0..expected_bg_w {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 200, 0, 255]));
            }
            /* Check right background fill is blue, brightened by -55 */
            for x in x_res - expected_bg_w..x_res {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 0, 200, 255]))
            }
        }
    }

    #[test]
    fn when_smaller_image_fits_horizontally_then_background_fills_top_and_bottom_space() {
        let mut original = create_test_image((60, 30), RED);
        for x in 7..53 {
            /* Color the part that forms top background green */
            for y in 0..4 {
                original.put_pixel(x, y, GREEN);
            }
            /* Color the part that forms bottom background blue */
            for y in 26..30 {
                original.put_pixel(x, y, BLUE);
            }
        }
        let (x_res, y_res) = (120, 80); /* screen resolution */
        fn brighten_and_blur_stub(img: &DynamicImage) -> DynamicImage {
            /* This will help asserting that the function got applied to the background */
            img.brighten(-55)
        }

        let result = internal_fit_to_screen_and_add_background(
            &original,
            (x_res, y_res),
            Rotation::D0,
            Background::Blur,
            brighten_and_blur_stub,
        );

        assert_eq!(result.pixels().count(), (x_res * y_res) as usize);
        let expected_bg_h = 10;
        for x in 0..x_res {
            /* Check top background fill is green, brightened by -55 */
            for y in 0..expected_bg_h {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 200, 0, 255]));
            }
            /* Check bottom background fill is blue, brightened by -55 */
            for y in y_res - expected_bg_h..y_res {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 0, 200, 255]))
            }
        }
    }

    #[test]
    fn when_bigger_image_fits_horizontally_then_background_fills_top_and_bottom_space() {
        let mut original = create_test_image((120, 60), RED);
        for x in 14..106 {
            /* Color the part that forms top background green */
            for y in 0..8 {
                original.put_pixel(x, y, GREEN);
            }
            /* Color the part that forms bottom background blue */
            for y in 52..60 {
                original.put_pixel(x, y, BLUE);
            }
        }
        let (x_res, y_res) = (60, 40); /* screen resolution */
        fn brighten_and_blur_stub(img: &DynamicImage) -> DynamicImage {
            /* This will help asserting that the function got applied to the background */
            img.brighten(-55)
        }

        let result = internal_fit_to_screen_and_add_background(
            &original,
            (x_res, y_res),
            Rotation::D0,
            Background::Blur,
            brighten_and_blur_stub,
        );

        assert_eq!(result.pixels().count(), (x_res * y_res) as usize);
        let expected_bg_h = 5;
        for x in 0..x_res {
            /* Check top background fill is green, brightened by -55 */
            for y in 0..expected_bg_h {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 200, 0, 255]));
            }
            /* Check bottom background fill is blue, brightened by -55 */
            for y in y_res - expected_bg_h..y_res {
                assert_eq!(result.get_pixel(x, y), Rgba([0, 0, 200, 255]))
            }
        }
    }

    /// Not an assertion, but a way to confirm that replacing the resize implementation is actually
    /// worth it on a given machine. Run with
    /// `cargo test --release -- --ignored --nocapture compare_resize_implementations`.
    #[test]
    #[ignore = "prints a measurement instead of asserting"]
    fn compare_resize_implementations() {
        let original = create_test_image((4000, 3000), RED);
        let (bound_w, bound_h) = (1920, 1080);

        let start = std::time::Instant::now();
        let fast = resize_preserving_aspect(
            &original,
            (bound_w, bound_h),
            ResizeAlg::Convolution(FirFilterType::Lanczos3),
            FilterType::Lanczos3,
        );
        let fast_duration = start.elapsed();

        let start = std::time::Instant::now();
        let reference = original.resize(bound_w, bound_h, FilterType::Lanczos3);
        let reference_duration = start.elapsed();

        /* Both implementations must at least agree on the result size */
        assert_eq!(fast.dimensions(), reference.dimensions());
        println!(
            "4000x3000 -> {}x{}: fast_image_resize {fast_duration:?}, image {reference_duration:?}",
            fast.width(),
            fast.height()
        );
    }

    /// The table is the EXIF specification's, not this code's: for each value, which side of the
    /// picture the stored rows and columns start at. A photo tagged 3 (the one that first showed
    /// this up was upside down on the frame) has its first stored row at the bottom.
    #[test]
    fn a_photo_is_decoded_the_way_up_its_orientation_says() {
        use crate::test_helpers::oriented::{self, Corner::*, SENSOR};
        let (wide, tall) = (SENSOR, (SENSOR.1, SENSOR.0));
        for (orientation, edges, red) in [
            (None, wide, TopLeft),
            (Some(0), wide, TopLeft),
            (Some(1), wide, TopLeft),
            (Some(2), wide, TopRight),
            (Some(3), wide, BottomRight),
            (Some(4), wide, BottomLeft),
            (Some(5), tall, TopLeft),
            (Some(6), tall, TopRight),
            (Some(7), tall, BottomRight),
            (Some(8), tall, BottomLeft),
        ] {
            let image = load_from_memory(&oriented::jpeg(orientation)).unwrap();

            assert_eq!(
                image.dimensions(),
                edges,
                "orientation {orientation:?} should come out {edges:?}"
            );
            assert_eq!(
                oriented::red_corner(&image),
                red,
                "orientation {orientation:?} should put the first stored pixel {red:?}"
            );
        }
    }

    fn create_test_image((w, h): (u32, u32), pixel: Rgba<u8>) -> DynamicImage {
        let mut image = DynamicImage::new_rgb8(w, h);
        for y in 0..h {
            for x in 0..w {
                image.put_pixel(x, y, pixel);
            }
        }
        image
    }

    fn panicking_brighten_and_blur_stub(_: &DynamicImage) -> DynamicImage {
        panic!("Unexpected creation of background when image fits perfectly");
    }
}
