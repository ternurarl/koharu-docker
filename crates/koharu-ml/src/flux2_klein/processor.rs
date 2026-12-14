//! FLUX.2 image preprocessing.
//!
//! https://github.com/huggingface/diffusers/blob/a37f6f8394ac2a7ee8360c3abea811efe54512b1/src/diffusers/pipelines/flux2/image_processor.py

use anyhow::{Result, ensure};
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, GrayImage, Luma, RgbImage};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flux2KleinOptions {
    pub height: Option<u32>,
    pub width: Option<u32>,
    pub num_inference_steps: i32,
    pub seed: i64,
    pub num_images_per_prompt: i32,
}

impl Default for Flux2KleinOptions {
    fn default() -> Self {
        Self {
            height: None,
            width: None,
            num_inference_steps: 4,
            seed: -1,
            num_images_per_prompt: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Flux2KleinInpaintOptions {
    pub padding_mask_crop: Option<u32>,
    pub strength: f64,
    pub num_inference_steps: usize,
    pub seed: i64,
}

impl Default for Flux2KleinInpaintOptions {
    fn default() -> Self {
        Self {
            padding_mask_crop: None,
            strength: 0.8,
            num_inference_steps: 4,
            seed: -1,
        }
    }
}

pub(super) struct Flux2ImageProcessor;

impl Flux2ImageProcessor {
    pub(super) fn check_image_input(image: &DynamicImage) -> Result<()> {
        ensure!(
            image.width() >= 64 && image.height() >= 64,
            "FLUX.2 reference images must be at least 64x64, got {}x{}",
            image.width(),
            image.height()
        );
        let long = image.width().max(image.height());
        let short = image.width().min(image.height());
        ensure!(
            f64::from(long) / f64::from(short) <= 8.0,
            "FLUX.2 reference image aspect ratio must not exceed 8:1, got {}x{}",
            image.width(),
            image.height()
        );
        Ok(())
    }

    pub(super) fn _resize_to_target_area(image: &DynamicImage, target_area: u32) -> DynamicImage {
        let scale = (f64::from(target_area)
            / (f64::from(image.width()) * f64::from(image.height())))
        .sqrt();
        let width = (f64::from(image.width()) * scale).floor().max(1.0) as u32;
        let height = (f64::from(image.height()) * scale).floor().max(1.0) as u32;
        DynamicImage::ImageRgb8(resize_lanczos(&image.to_rgb8(), width, height))
    }

    // https://github.com/huggingface/diffusers/blob/a37f6f8394ac2a7ee8360c3abea811efe54512b1/src/diffusers/image_processor.py#L288-L375
    pub(super) fn get_crop_region(
        mask_image: &GrayImage,
        width: u32,
        height: u32,
        pad: u32,
    ) -> Option<(u32, u32, u32, u32)> {
        let mut left = mask_image.width();
        let mut top = mask_image.height();
        let mut right = 0;
        let mut bottom = 0;
        for (x, y, pixel) in mask_image.enumerate_pixels() {
            if pixel.0[0] == 0 {
                continue;
            }
            left = left.min(x);
            top = top.min(y);
            right = right.max(x + 1);
            bottom = bottom.max(y + 1);
        }
        if right <= left || bottom <= top {
            return None;
        }

        let mut x1 = i64::from(left.saturating_sub(pad));
        let mut y1 = i64::from(top.saturating_sub(pad));
        let mut x2 = i64::from(right.saturating_add(pad).min(mask_image.width()));
        let mut y2 = i64::from(bottom.saturating_add(pad).min(mask_image.height()));
        let crop_ratio = (x2 - x1) as f64 / (y2 - y1) as f64;
        let processing_ratio = f64::from(width) / f64::from(height);

        if crop_ratio > processing_ratio {
            let desired_height = (x2 - x1) as f64 / processing_ratio;
            let difference = (desired_height - (y2 - y1) as f64) as i64;
            y1 -= difference / 2;
            y2 += difference - difference / 2;
            if y2 >= i64::from(mask_image.height()) {
                let overflow = y2 - i64::from(mask_image.height());
                y2 -= overflow;
                y1 -= overflow;
            }
            if y1 < 0 {
                y2 -= y1;
                y1 = 0;
            }
            if y2 >= i64::from(mask_image.height()) {
                y2 = i64::from(mask_image.height());
            }
        } else {
            let desired_width = (y2 - y1) as f64 * processing_ratio;
            let difference = (desired_width - (x2 - x1) as f64) as i64;
            x1 -= difference / 2;
            x2 += difference - difference / 2;
            if x2 >= i64::from(mask_image.width()) {
                let overflow = x2 - i64::from(mask_image.width());
                x2 -= overflow;
                x1 -= overflow;
            }
            if x1 < 0 {
                x2 -= x1;
                x1 = 0;
            }
            if x2 >= i64::from(mask_image.width()) {
                x2 = i64::from(mask_image.width());
            }
        }

        Some((
            u32::try_from(x1).ok()?,
            u32::try_from(y1).ok()?,
            u32::try_from(x2).ok()?,
            u32::try_from(y2).ok()?,
        ))
    }

    /// Fits `image` inside `width`x`height` and fills the band left over on the
    /// shorter side with the edge row or column it touches.
    ///
    /// https://github.com/huggingface/diffusers/blob/a37f6f8394ac2a7ee8360c3abea811efe54512b1/src/diffusers/image_processor.py#L1088-L1148
    pub(super) fn _resize_and_fill(image: &DynamicImage, width: u32, height: u32) -> DynamicImage {
        let ratio = f64::from(width) / f64::from(height);
        let source_ratio = f64::from(image.width()) / f64::from(image.height());
        // Fitting, rather than covering, keeps both sides of the centring
        // subtraction non-negative. The covering form this replaces could
        // compute a resized side larger than the target, and the unsigned
        // difference then underflowed.
        let (resized_width, resized_height) = if ratio < source_ratio {
            (width, fitted_side(image.height(), width, image.width()))
        } else {
            (fitted_side(image.width(), height, image.height()), height)
        };
        let resized = resize_lanczos(&image.to_rgb8(), resized_width, resized_height);
        let mut output = RgbImage::new(width, height);
        let left = (width - resized_width) / 2;
        let top = (height - resized_height) / 2;
        image::imageops::overlay(&mut output, &resized, i64::from(left), i64::from(top));
        extend_edges(&mut output, left, top, resized_width, resized_height);
        DynamicImage::ImageRgb8(output)
    }

    /// Scales `image` to cover `width`x`height`, keeps the centre, and so
    /// always returns exactly `width`x`height`.
    ///
    /// https://github.com/huggingface/diffusers/blob/a37f6f8394ac2a7ee8360c3abea811efe54512b1/src/diffusers/image_processor.py#L1150-L1204
    pub(super) fn _resize_and_crop(
        image: &DynamicImage,
        width: u32,
        height: u32,
    ) -> Result<DynamicImage> {
        ensure!(width > 0 && height > 0, "cannot crop to an empty size");
        let ratio = f64::from(width) / f64::from(height);
        let source_ratio = f64::from(image.width()) / f64::from(image.height());
        let (resized_width, resized_height) = if ratio > source_ratio {
            (width, fitted_side(image.height(), width, image.width()))
        } else {
            (fitted_side(image.width(), height, image.height()), height)
        };
        let resized = resize_lanczos(&image.to_rgb8(), resized_width, resized_height);
        let mut output = RgbImage::new(width, height);
        image::imageops::overlay(
            &mut output,
            &resized,
            i64::from(width / 2) - i64::from(resized_width / 2),
            i64::from(height / 2) - i64::from(resized_height / 2),
        );
        Ok(DynamicImage::ImageRgb8(output))
    }

    pub(super) fn binarize(image: &mut GrayImage) {
        for pixel in image.pixels_mut() {
            *pixel = Luma([if pixel.0[0] < 128 { 0 } else { 255 }]);
        }
    }

    pub(super) fn apply_overlay(
        mask: &GrayImage,
        init_image: &RgbImage,
        image: RgbImage,
        crop_coords: Option<(u32, u32, u32, u32)>,
    ) -> Result<RgbImage> {
        let image = if let Some((x1, y1, x2, y2)) = crop_coords {
            let crop = Self::_resize_and_crop(&DynamicImage::ImageRgb8(image), x2 - x1, y2 - y1)?
                .to_rgb8();
            let mut output = RgbImage::new(init_image.width(), init_image.height());
            image::imageops::overlay(&mut output, &crop, i64::from(x1), i64::from(y1));
            output
        } else {
            image
        };

        ensure!(image.dimensions() == init_image.dimensions());
        ensure!(mask.dimensions() == init_image.dimensions());
        let mut output = image;
        for (x, y, pixel) in output.enumerate_pixels_mut() {
            let amount = f32::from(mask.get_pixel(x, y).0[0]) / 255.0;
            let original = init_image.get_pixel(x, y).0;
            for (channel, original) in original.iter().enumerate() {
                pixel.0[channel] = (f32::from(pixel.0[channel]) * amount
                    + f32::from(*original) * (1.0 - amount))
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
        }
        Ok(output)
    }
}

/// Resizes an RGB image with the Lanczos3 filter that upstream's
/// `PIL_INTERPOLATION["lanczos"]` selects.
fn resize_lanczos(image: &RgbImage, width: u32, height: u32) -> RgbImage {
    if image.dimensions() == (width, height) {
        return image.clone();
    }
    let mut output = RgbImage::new(width, height);
    Resizer::new()
        .resize(
            image,
            &mut output,
            &ResizeOptions::new()
                .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
                .use_alpha(false),
        )
        .expect("source and destination images have the same pixel type");
    output
}

/// One side of a resized image: `side * target / source`, at least one pixel.
fn fitted_side(side: u32, target: u32, source: u32) -> u32 {
    let fitted = u64::from(side) * u64::from(target) / u64::from(source);
    u32::try_from(fitted).unwrap_or(u32::MAX).max(1)
}

/// Extends the fitted image into the bands around it with the edge row or
/// column it touches, which is what upstream's degenerate-box resize of that
/// row or column produces.
///
/// Divergence: upstream fills only the symmetric bands of a differing aspect
/// ratio, so an odd difference leaves one row or column black. Filling every
/// uncovered row and column keeps that seam out of an inpainted crop.
fn extend_edges(
    output: &mut RgbImage,
    left: u32,
    top: u32,
    resized_width: u32,
    resized_height: u32,
) {
    const CHANNELS: usize = 3;
    let (width, height) = output.dimensions();
    let stride = width as usize * CHANNELS;
    let right = left + resized_width;
    let bottom = top + resized_height;
    let raw: &mut [u8] = output;

    // The bands above and below repeat the fitted edge row.
    let mut row = vec![0_u8; stride];
    if top > 0 {
        row.copy_from_slice(&raw[top as usize * stride..][..stride]);
        for y in 0..top as usize {
            raw[y * stride..][..stride].copy_from_slice(&row);
        }
    }
    if bottom < height {
        row.copy_from_slice(&raw[(bottom - 1) as usize * stride..][..stride]);
        for y in bottom as usize..height as usize {
            raw[y * stride..][..stride].copy_from_slice(&row);
        }
    }

    // The bands on either side repeat the fitted edge column of every row,
    // including the rows just filled.
    for y in 0..height as usize {
        let row = &mut raw[y * stride..][..stride];
        if left > 0 {
            let sample = left as usize * CHANNELS;
            let edge = [row[sample], row[sample + 1], row[sample + 2]];
            for x in 0..left as usize {
                row[x * CHANNELS..][..CHANNELS].copy_from_slice(&edge);
            }
        }
        if right < width {
            let sample = (right as usize - 1) * CHANNELS;
            let edge = [row[sample], row[sample + 1], row[sample + 2]];
            for x in right as usize..width as usize {
                row[x * CHANNELS..][..CHANNELS].copy_from_slice(&edge);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, GrayImage, Luma, Rgb, RgbImage};

    use super::Flux2ImageProcessor;

    #[test]
    fn overlay_without_a_crop_preserves_unmasked_pixels() {
        let initial = RgbImage::from_pixel(2, 1, Rgb([10, 20, 30]));
        let generated = RgbImage::from_pixel(2, 1, Rgb([200, 210, 220]));
        let mut mask = GrayImage::new(2, 1);
        mask.put_pixel(1, 0, Luma([u8::MAX]));

        let output = Flux2ImageProcessor::apply_overlay(&mask, &initial, generated, None).unwrap();

        assert_eq!(output.get_pixel(0, 0), initial.get_pixel(0, 0));
        assert_eq!(output.get_pixel(1, 0), &Rgb([200, 210, 220]));
    }

    fn source(width: u32, height: u32) -> DynamicImage {
        let mut image = RgbImage::new(width, height);
        for (x, y, pixel) in image.enumerate_pixels_mut() {
            *pixel = Rgb([x as u8, y as u8, 7]);
        }
        DynamicImage::ImageRgb8(image)
    }

    #[test]
    fn resize_and_fill_repeats_the_edge_row_above_and_below() {
        // 40x20 into 40x50: the fit touches the width, so the bands repeat the
        // first and last fitted rows. The covering form this replaces resized
        // to 100x50 and underflowed `50 - 100`.
        let output = Flux2ImageProcessor::_resize_and_fill(&source(40, 20), 40, 50).to_rgb8();

        assert_eq!(output.dimensions(), (40, 50));
        for y in 0..15 {
            assert_eq!(output.get_pixel(3, y), &Rgb([3, 0, 7]));
        }
        for y in 35..50 {
            assert_eq!(output.get_pixel(3, y), &Rgb([3, 19, 7]));
        }
        assert_eq!(output.get_pixel(3, 15), &Rgb([3, 0, 7]));
        assert_eq!(output.get_pixel(3, 34), &Rgb([3, 19, 7]));
    }

    #[test]
    fn resize_and_fill_repeats_the_edge_column_on_either_side() {
        // 40x40 into 100x40: the fit touches the height, so the bands repeat
        // the first and last fitted columns.
        let output = Flux2ImageProcessor::_resize_and_fill(&source(40, 40), 100, 40).to_rgb8();

        assert_eq!(output.dimensions(), (100, 40));
        for x in 0..30 {
            assert_eq!(output.get_pixel(x, 5), &Rgb([0, 5, 7]));
        }
        for x in 70..100 {
            assert_eq!(output.get_pixel(x, 5), &Rgb([39, 5, 7]));
        }
    }

    #[test]
    fn resize_and_crop_scales_the_source_to_cover_the_target() {
        // 40x20 into 100x100: the source covers the target only after scaling
        // to 200x100, and the centre 100 pixels are kept.
        let output = Flux2ImageProcessor::_resize_and_crop(&source(40, 20), 100, 100)
            .unwrap()
            .to_rgb8();

        assert_eq!(output.dimensions(), (100, 100));
        assert!(output.pixels().all(|pixel| pixel.0[2] == 7));
    }

    #[test]
    fn overlay_scales_a_generated_image_back_into_the_crop_region() {
        let initial = RgbImage::from_pixel(20, 20, Rgb([1, 2, 3]));
        let generated = RgbImage::from_pixel(40, 40, Rgb([200, 100, 50]));
        // The crop is the 10x10 region at (5, 5), and the generated image is
        // 40x40, so it has to be scaled back to the crop size first.
        let mut mask = GrayImage::new(20, 20);
        for y in 5..15 {
            for x in 5..15 {
                mask.put_pixel(x, y, Luma([u8::MAX]));
            }
        }

        let output =
            Flux2ImageProcessor::apply_overlay(&mask, &initial, generated, Some((5, 5, 15, 15)))
                .unwrap();

        assert_eq!(output.dimensions(), (20, 20));
        assert_eq!(output.get_pixel(10, 10), &Rgb([200, 100, 50]));
        assert_eq!(output.get_pixel(0, 0), &Rgb([1, 2, 3]));
    }
}
