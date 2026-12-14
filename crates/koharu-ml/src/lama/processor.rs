//! IOPaint-compatible LaMa preprocessing, crop orchestration, and postprocessing.
//!
//! Original implementations:
//! https://github.com/Sanster/IOPaint/blob/61a759fb3f332bacdce8b2813f4837495c9b86e0/iopaint/model/base.py#L57-L192
//! https://github.com/Sanster/IOPaint/blob/61a759fb3f332bacdce8b2813f4837495c9b86e0/iopaint/helper.py#L187-L267

use anyhow::{Context, Result, anyhow, ensure};
use fast_image_resize::{FilterType, ResizeAlg, ResizeOptions, Resizer};
use image::{DynamicImage, GrayImage, RgbImage};
use imageproc::contours::{BorderType, find_contours_with_threshold};
use koharu_torch::{Device, Kind, Tensor};

use super::{
    config::{HDStrategy, InpaintRequest},
    model::Model,
};

#[derive(Debug)]
pub(super) struct InpaintModel {
    device: Device,
}

impl InpaintModel {
    pub(super) fn new(device: Device) -> Self {
        Self { device }
    }

    pub(super) fn call(
        &self,
        model: &Model,
        image: &DynamicImage,
        mask: &GrayImage,
        config: &InpaintRequest,
    ) -> Result<RgbImage> {
        let image = image.to_rgb8();
        ensure!(
            image.dimensions() == mask.dimensions(),
            "image and mask dimensions differ: image={:?}, mask={:?}",
            image.dimensions(),
            mask.dimensions()
        );
        ensure!(
            image.width() > 0 && image.height() > 0,
            "image dimensions must be non-zero"
        );

        match config.hd_strategy {
            HDStrategy::Crop
                if image.width().max(image.height()) > config.hd_strategy_crop_trigger_size =>
            {
                let boxes = boxes_from_mask(mask);
                let mut crop_results = Vec::with_capacity(boxes.len());
                for bounding_box in boxes {
                    let crop_box = crop_box(
                        image.width(),
                        image.height(),
                        bounding_box,
                        config.hd_strategy_crop_margin,
                    );
                    let [left, top, right, bottom] = crop_box;
                    let crop_image =
                        image::imageops::crop_imm(&image, left, top, right - left, bottom - top)
                            .to_image();
                    let crop_mask =
                        image::imageops::crop_imm(mask, left, top, right - left, bottom - top)
                            .to_image();
                    crop_results.push((
                        self.pad_forward(model, &crop_image, &crop_mask, config)?,
                        crop_box,
                    ));
                }

                let mut result = image;
                for (crop_result, [left, top, _, _]) in crop_results {
                    image::imageops::replace(&mut result, &crop_result, left.into(), top.into());
                }
                Ok(result)
            }
            HDStrategy::Resize
                if image.width().max(image.height()) > config.hd_strategy_resize_limit =>
            {
                let (width, height) = resize_dimensions(
                    image.width(),
                    image.height(),
                    config.hd_strategy_resize_limit,
                );
                let resized_image = resize_rgb(&image, width, height)?;
                let resized_mask = resize_gray(mask, width, height)?;
                let resized_result =
                    self.pad_forward(model, &resized_image, &resized_mask, config)?;
                let mut result = resize_rgb(&resized_result, image.width(), image.height())?;
                for (index, value) in mask.as_raw().iter().enumerate() {
                    if *value < 127 {
                        let offset = index * 3;
                        result.as_flat_samples_mut().samples[offset..offset + 3]
                            .copy_from_slice(&image.as_raw()[offset..offset + 3]);
                    }
                }
                Ok(result)
            }
            _ => self.pad_forward(model, &image, mask, config),
        }
    }

    fn pad_forward(
        &self,
        model: &Model,
        image: &RgbImage,
        mask: &GrayImage,
        config: &InpaintRequest,
    ) -> Result<RgbImage> {
        let width = image.width();
        let height = image.height();
        let image_tensor = Tensor::from_slice(image.as_raw())
            .view([i64::from(height), i64::from(width), 3])
            .to_device(self.device)
            .permute([2, 0, 1])
            .unsqueeze(0)
            .contiguous();
        let mask_tensor = Tensor::from_slice(mask.as_raw())
            .view([i64::from(height), i64::from(width)])
            .to_device(self.device)
            .unsqueeze(0)
            .unsqueeze(0)
            .contiguous();
        let model_image = pad_img_to_modulo(image_tensor.to_kind(Kind::Float) / 255.0, 8);
        let model_mask = pad_img_to_modulo(mask_tensor.gt(0.0).to_kind(Kind::Float), 8);
        let output = model
            .forward(&model_image, &model_mask)
            .narrow(2, 0, i64::from(height))
            .narrow(3, 0, i64::from(width))
            .clamp(0.0, 1.0)
            * 255.0;
        let output = output.to_kind(Kind::Uint8);
        let output = if config.sd_keep_unmasked_area {
            let alpha = mask_tensor.to_kind(Kind::Float) / 255.0;
            (output.to_kind(Kind::Float) * &alpha
                + image_tensor.to_kind(Kind::Float) * (alpha.ones_like() - alpha))
                .to_kind(Kind::Uint8)
        } else {
            output
        };
        post_process(&output, width, height)
    }
}

fn resize_dimensions(width: u32, height: u32, size_limit: u32) -> (u32, u32) {
    let ratio = size_limit as f64 / width.max(height) as f64;
    // A page whose short side is under a pixel of the limit rounds to zero,
    // which leaves nothing to resize or convolve.
    (
        ((width as f64 * ratio + 0.5) as u32).max(1),
        ((height as f64 * ratio + 0.5) as u32).max(1),
    )
}

fn resize_rgb(image: &RgbImage, width: u32, height: u32) -> Result<RgbImage> {
    let mut output = RgbImage::new(width, height);
    Resizer::new()
        .resize(
            image,
            &mut output,
            &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom)),
        )
        .map_err(|error| anyhow!("failed to resize LaMa RGB image: {error}"))?;
    Ok(output)
}

fn resize_gray(image: &GrayImage, width: u32, height: u32) -> Result<GrayImage> {
    let mut output = GrayImage::new(width, height);
    Resizer::new()
        .resize(
            image,
            &mut output,
            &ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::CatmullRom)),
        )
        .map_err(|error| anyhow!("failed to resize LaMa mask: {error}"))?;
    Ok(output)
}

fn boxes_from_mask(mask: &GrayImage) -> Vec<[u32; 4]> {
    let width = mask.width();
    let mut left = width;
    let mut top = mask.height();
    let mut right = 0;
    let mut bottom = 0;
    for y in 0..mask.height() {
        let row = &mask.as_raw()[y as usize * width as usize..(y + 1) as usize * width as usize];
        let Some(row_left) = row.iter().position(|value| *value > 127) else {
            continue;
        };
        let row_right = row
            .iter()
            .rposition(|value| *value > 127)
            .expect("masked row must have a right edge");
        left = left.min(row_left as u32);
        top = top.min(y);
        right = right.max(row_right as u32 + 1);
        bottom = y + 1;
    }
    if right <= left || bottom <= top {
        return Vec::new();
    }

    let cropped_width = right - left;
    let cropped_height = bottom - top;
    let padded_width = cropped_width + 2;
    let mut padded = GrayImage::new(padded_width, cropped_height + 2);
    for y in 0..cropped_height as usize {
        let source_start = (top as usize + y) * width as usize + left as usize;
        let target_start = (y + 1) * padded_width as usize + 1;
        padded.as_flat_samples_mut().samples[target_start..target_start + cropped_width as usize]
            .copy_from_slice(&mask.as_raw()[source_start..source_start + cropped_width as usize]);
    }

    find_contours_with_threshold::<u32>(&padded, 127)
        .into_iter()
        .filter(|contour| contour.border_type == BorderType::Outer && contour.parent.is_none())
        .filter_map(|contour| {
            let mut points = contour.points.into_iter();
            let first = points.next()?;
            let mut contour_left = first.x;
            let mut contour_top = first.y;
            let mut contour_right = first.x;
            let mut contour_bottom = first.y;
            for point in points {
                contour_left = contour_left.min(point.x);
                contour_top = contour_top.min(point.y);
                contour_right = contour_right.max(point.x);
                contour_bottom = contour_bottom.max(point.y);
            }
            Some([
                left + contour_left.saturating_sub(1),
                top + contour_top.saturating_sub(1),
                (left + contour_right).min(mask.width()),
                (top + contour_bottom).min(mask.height()),
            ])
        })
        .filter(|[left, top, right, bottom]| right > left && bottom > top)
        .collect()
}

fn crop_box(
    image_width: u32,
    image_height: u32,
    [left, top, right, bottom]: [u32; 4],
    margin: u32,
) -> [u32; 4] {
    let image_width = i64::from(image_width);
    let image_height = i64::from(image_height);
    let crop_width = i64::from(right - left) + i64::from(margin) * 2;
    let crop_height = i64::from(bottom - top) + i64::from(margin) * 2;
    let center_x = (i64::from(left) + i64::from(right)) / 2;
    let center_y = (i64::from(top) + i64::from(bottom)) / 2;

    // The far edges follow from the near ones, so the crop is exactly
    // `crop_width` wide and `crop_height` tall. Centring both edges
    // independently halves an odd size twice, which drops the last column or
    // row and collapses a one-pixel box with no margin to an empty crop.
    let raw_left = center_x - crop_width / 2;
    let raw_right = raw_left + crop_width;
    let raw_top = center_y - crop_height / 2;
    let raw_bottom = raw_top + crop_height;

    let mut left = raw_left.max(0);
    let mut right = raw_right.min(image_width);
    let mut top = raw_top.max(0);
    let mut bottom = raw_bottom.min(image_height);

    if raw_left < 0 {
        right += -raw_left;
    }
    if raw_right > image_width {
        left -= raw_right - image_width;
    }
    if raw_top < 0 {
        bottom += -raw_top;
    }
    if raw_bottom > image_height {
        top -= raw_bottom - image_height;
    }

    [
        left.clamp(0, image_width) as u32,
        top.clamp(0, image_height) as u32,
        right.clamp(0, image_width) as u32,
        bottom.clamp(0, image_height) as u32,
    ]
}

fn post_process(tensor: &Tensor, width: u32, height: u32) -> Result<RgbImage> {
    let tensor = tensor
        .squeeze_dim(0)
        .permute([1, 2, 0])
        .contiguous()
        .to_device(Device::Cpu)
        .view([-1]);
    let rgb = Vec::<u8>::try_from(&tensor)?;
    RgbImage::from_raw(width, height, rgb).context("failed to convert LaMa tensor to RGB image")
}

fn pad_img_to_modulo(tensor: Tensor, modulo: u32) -> Tensor {
    let height = tensor.size()[2] as u32;
    let width = tensor.size()[3] as u32;
    let out_height = ceil_modulo(height, modulo);
    let out_width = ceil_modulo(width, modulo);
    let height_indices = symmetric_indices(height, out_height, tensor.device());
    let width_indices = symmetric_indices(width, out_width, tensor.device());
    tensor
        .index_select(2, &height_indices)
        .index_select(3, &width_indices)
}

fn ceil_modulo(value: u32, modulo: u32) -> u32 {
    if value.is_multiple_of(modulo) {
        value
    } else {
        (value / modulo + 1) * modulo
    }
}

fn symmetric_indices(length: u32, output_length: u32, device: Device) -> Tensor {
    if !device.is_cuda() {
        let indices = (0..output_length)
            .map(|index| i64::from(symmetric_index(index, length)))
            .collect::<Vec<_>>();
        return Tensor::from_slice(&indices).to_device(device);
    }
    let length = i64::from(length);
    let period = length * 2;
    let indices = Tensor::arange(i64::from(output_length), (Kind::Int64, device));
    let indices = &indices - indices.floor_divide_scalar(period) * period;
    indices.where_self(&indices.lt(length), &(period - &indices - 1))
}

fn symmetric_index(index: u32, length: u32) -> u32 {
    let index = index % (length * 2);
    if index < length {
        index
    } else {
        length * 2 - index - 1
    }
}

#[cfg(test)]
mod tests {
    use image::{GrayImage, Luma};

    use super::{boxes_from_mask, crop_box, resize_dimensions};

    #[test]
    fn a_one_pixel_mask_yields_a_one_pixel_box() {
        let mut mask = GrayImage::new(8, 8);
        mask.put_pixel(3, 4, Luma([255]));

        assert_eq!(boxes_from_mask(&mask), vec![[3, 4, 4, 5]]);
    }

    #[test]
    fn crop_box_covers_a_one_pixel_box_without_a_margin() {
        // Halving a one-pixel width twice used to collapse both edges onto the
        // same coordinate, which reached the model as an empty crop.
        assert_eq!(crop_box(20, 20, [5, 5, 6, 6], 0), [5, 5, 6, 6]);
        assert_eq!(crop_box(20, 20, [5, 5, 6, 6], 2), [3, 3, 8, 8]);
    }

    #[test]
    fn crop_box_keeps_every_column_of_an_odd_box() {
        // An odd width with the default margin used to lose its last column.
        assert_eq!(crop_box(40, 40, [5, 3, 12, 9], 2), [3, 1, 14, 11]);
        assert_eq!(crop_box(40, 40, [5, 3, 12, 9], 0), [5, 3, 12, 9]);
    }

    #[test]
    fn crop_box_covers_the_mask_and_stays_inside_the_image() {
        for margin in 0..=3 {
            for width in 1..=5 {
                for height in 1..=5 {
                    let [left, top, right, bottom] = [7, 9, 7 + width, 9 + height];
                    let crop = crop_box(32, 32, [left, top, right, bottom], margin);
                    let [crop_left, crop_top, crop_right, crop_bottom] = crop;
                    assert!(crop_right > crop_left && crop_bottom > crop_top);
                    assert!(crop_left <= left && crop_right >= right);
                    assert!(crop_top <= top && crop_bottom >= bottom);
                }
            }
        }
        // Clamping at the image edge keeps the requested size when it fits.
        assert_eq!(crop_box(20, 20, [16, 16, 19, 19], 4), [9, 9, 20, 20]);
    }

    #[test]
    fn resize_dimensions_keeps_both_sides_positive() {
        assert_eq!(resize_dimensions(1, 10_000, 100), (1, 100));
        assert_eq!(resize_dimensions(10_000, 1, 100), (100, 1));
        assert_eq!(resize_dimensions(2_000, 1_000, 1_280), (1_280, 640));
    }
}
