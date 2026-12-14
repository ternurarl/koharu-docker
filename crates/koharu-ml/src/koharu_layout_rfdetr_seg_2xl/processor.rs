//! RF-DETR image preprocessing and instance segmentation postprocessing.
//!
//! https://github.com/roboflow/rf-detr/blob/4ab7c18729de9d02ffd0495795d0831b5630f01b/src/rfdetr/detr.py
//! https://github.com/roboflow/rf-detr/blob/4ab7c18729de9d02ffd0495795d0831b5630f01b/src/rfdetr/models/postprocess.py

use anyhow::{Result, ensure};
use image::DynamicImage;
use koharu_torch::{Device, IndexOp, Kind, Tensor};
use serde::Serialize;

use super::{
    config::{KoharuLayoutRFDetrSeg2XLConfig, KoharuLayoutThresholds},
    model::{CHECKPOINT_RESOLUTION, Output},
    resolution::ResolutionPolicy,
};

#[derive(Debug, Clone)]
pub struct KoharuLayoutRFDetrImageProcessor {
    policy: ResolutionPolicy,
    num_select: i64,
    class_names: Vec<String>,
}

impl KoharuLayoutRFDetrImageProcessor {
    pub fn new(config: &KoharuLayoutRFDetrSeg2XLConfig) -> Result<Self> {
        // The positional embedding table and the mask stride are built for
        // `CHECKPOINT_RESOLUTION`, so a checkpoint whose own resolution differs
        // cannot run on this port. `new` is the public entry to the processor,
        // which makes it the owner of this check; `mod.rs` only adds context.
        ensure!(
            config.resolution == CHECKPOINT_RESOLUTION,
            "the checkpoint's {}-pixel resolution does not match this port's {}",
            config.resolution,
            CHECKPOINT_RESOLUTION
        );
        ensure!(config.num_select > 0, "RF-DETR num_select must be positive");
        Ok(Self {
            policy: ResolutionPolicy::from_env()?,
            num_select: config.num_select,
            class_names: config.class_names(),
        })
    }

    pub(super) fn preprocess(&self, image: &DynamicImage, device: Device) -> Result<Tensor> {
        ensure!(
            image.width() > 0 && image.height() > 0,
            "cannot segment an empty image"
        );
        let image = image.to_rgb8();
        let (target_h, target_w) = self.policy.target_size(image.width(), image.height());
        let mut pixel_values = Tensor::from_slice(image.as_raw())
            .view([1, i64::from(image.height()), i64::from(image.width()), 3])
            .permute([0, 3, 1, 2])
            .to_device(device)
            .to_kind(Kind::Float)
            / 255.0;
        if i64::from(image.width()) != target_w || i64::from(image.height()) != target_h {
            // Latest upstream disables antialiasing to match the bilinear
            // Albumentations resize used during training.
            pixel_values =
                pixel_values.upsample_bilinear2d([target_h, target_w], false, None, None);
        }
        tracing::debug!(target_h, target_w, "RF-DETR input resolution");
        let mean = Tensor::from_slice(&[0.485f32, 0.456, 0.406])
            .view([1, 3, 1, 1])
            .to_device(device);
        let std = Tensor::from_slice(&[0.229f32, 0.224, 0.225])
            .view([1, 3, 1, 1])
            .to_device(device);
        Ok((pixel_values - mean) / std)
    }

    pub(super) fn postprocess(
        &self,
        output: &Output,
        image_width: u32,
        image_height: u32,
        thresholds: KoharuLayoutThresholds,
    ) -> Result<KoharuLayoutDetections> {
        validate_thresholds(thresholds)?;
        let logits_size = output.pred_logits.size();
        ensure!(
            logits_size == [1, 300, 5],
            "unexpected RF-DETR logits shape {logits_size:?}"
        );
        ensure!(
            output.pred_boxes.size() == [1, 300, 4],
            "unexpected RF-DETR box shape {:?}",
            output.pred_boxes.size()
        );
        // The segmentation head projects at a quarter of the input it was fed,
        // so the expected mask shape follows from the same policy that sized
        // the input; `target_size` is pure, so the page size is enough.
        let (target_h, target_w) = self.policy.target_size(image_width, image_height);

        // PostProcess ranks every query/class pair, including the checkpoint's
        // fifth background logit slot, before applying the caller threshold.
        let (scores, indexes) =
            output
                .pred_logits
                .sigmoid()
                .view([1, -1])
                .topk(self.num_select, 1, true, true);
        let scores = scores.i(0);
        let indexes = indexes.i(0);
        let query_indexes = indexes.floor_divide_scalar(5);
        let labels = indexes.remainder(5);
        // Every constant below takes the checkpoint's kind. A BF16 GPU run
        // mixed with FP32 constants would promote each product mid-postprocess,
        // and the tensors that combine these values expect the model's kind.
        let thresholds = Tensor::from_slice(&thresholds.with_background())
            .to_kind(scores.kind())
            .to_device(scores.device())
            .index_select(0, &labels);
        let keep = scores.gt_tensor(&thresholds);
        let selected = keep.nonzero().view([-1]);

        if selected.size()[0] == 0 {
            return Ok(KoharuLayoutDetections {
                image_width,
                image_height,
                detections: Vec::new(),
            });
        }

        let scores = scores.index_select(0, &selected);
        let labels = labels.index_select(0, &selected);
        let query_indexes = query_indexes.index_select(0, &selected);
        let boxes = output.pred_boxes.i(0).index_select(0, &query_indexes);
        let center = boxes.i((.., 0..2));
        let half_size = boxes.i((.., 2..4)) / 2.0;
        let page = Tensor::from_slice(&[
            image_width as f32,
            image_height as f32,
            image_width as f32,
            image_height as f32,
        ])
        .to_kind(output.pred_boxes.kind())
        .to_device(output.pred_boxes.device());
        let boxes = Tensor::cat(&[&center - &half_size, &center + &half_size], 1) * page;

        let floats = Tensor::cat(&[scores.unsqueeze(1), boxes], 1);
        let floats = tensor_to_vec_f32(&floats)?;
        let labels = tensor_to_vec_i64(&labels)?;
        let queries = tensor_to_vec_i64(&query_indexes)?;

        let kept = one_label_per_query(&queries, &labels);
        // `kept` holds positions in the thresholded selection, while the mask
        // projection indexes the checkpoint's 300 queries, so the positions are
        // mapped through `query_indexes` first. Only the kept queries are ever
        // projected: each mask row is its own sum over the hidden dimension, so
        // these are the same rows a full 300-query product would produce. This
        // is the zero-loss form of upstream's project-everything-then-drop, not
        // an approximation of it.
        let kept_queries =
            Tensor::from_slice(&kept.iter().map(|&i| queries[i]).collect::<Vec<_>>())
                .to_device(output.pred_logits.device());
        let projected = output.masks.select(&kept_queries);
        ensure!(
            projected.size() == [kept.len() as i64, target_h / 4, target_w / 4],
            "unexpected RF-DETR mask shape {:?}",
            projected.size()
        );

        let mut detections = Vec::with_capacity(kept.len());
        for (kept_row, index) in kept.into_iter().enumerate() {
            // RF-DETR defines masks by bilinearly projecting each native mask to
            // the source image and thresholding at zero. Resolve one mask at a
            // time to preserve that exact contract without retaining an
            // N-by-page tensor, then keep only its non-zero page-space extent.
            let mask = projected
                .i(kept_row as i64)
                .unsqueeze(0)
                .unsqueeze(0)
                .upsample_bilinear2d(
                    [i64::from(image_height), i64::from(image_width)],
                    false,
                    None,
                    None,
                )
                .gt(0.0)
                .to_kind(Kind::Uint8);
            let rows = mask
                .count_nonzero_dim_intlist(&[0i64, 1, 3][..])
                .gt(0)
                .to_kind(Kind::Int64);
            let columns = mask
                .count_nonzero_dim_intlist(&[0i64, 1, 2][..])
                .gt(0)
                .to_kind(Kind::Int64);
            let occupied = Tensor::stack(
                &[
                    mask.count_nonzero(None),
                    columns.argmax(None, false),
                    rows.argmax(None, false),
                    i64::from(image_width) - columns.flip([0]).argmax(None, false),
                    i64::from(image_height) - rows.flip([0]).argmax(None, false),
                ],
                0,
            );
            let occupied = tensor_to_vec_i64(&occupied)?;
            let area = occupied[0].clamp(0, i64::from(u32::MAX)) as u32;
            let (x, y, right, bottom) = if area == 0 {
                (0, 0, 0, 0)
            } else {
                (
                    occupied[1] as u32,
                    occupied[2] as u32,
                    occupied[3] as u32,
                    occupied[4] as u32,
                )
            };
            let width = right.saturating_sub(x);
            let height = bottom.saturating_sub(y);
            let pixels = if width == 0 || height == 0 {
                Vec::new()
            } else {
                tensor_to_vec_u8(
                    &(mask.i((
                        0,
                        0,
                        i64::from(y)..i64::from(bottom),
                        i64::from(x)..i64::from(right),
                    )) * 255),
                )?
            };
            let label_id = labels[index] as usize;
            detections.push(KoharuLayoutDetection {
                label_id,
                label: self
                    .class_names
                    .get(label_id)
                    .cloned()
                    .unwrap_or_else(|| "__background__".to_owned()),
                score: floats[index * 5],
                bbox: floats[index * 5 + 1..index * 5 + 5].try_into().unwrap(),
                area,
                mask: KoharuLayoutMask {
                    x,
                    y,
                    width,
                    height,
                    pixels,
                },
            });
        }

        Ok(KoharuLayoutDetections {
            image_width,
            image_height,
            detections,
        })
    }
}

/// Text's label, first in the checkpoint's classes as in
/// `KoharuLayoutThresholds::with_background`.
const TEXT: i64 = 0;

/// The selections to keep, in their order: one per query, its text if it has
/// one, or else its best-scoring class, which the selections, sorted by
/// score, list first.
///
/// RF-DETR keeps every class a query scores above its threshold, so one box
/// can come back as both text and onomatopoeia (roboflow/rf-detr#1414). This
/// checkpoint's classes are exclusive: in its training labels, text and
/// onomatopoeia overlap by an IoU of 0.5 only 10 times in 172,836 boxes. On
/// 212 pages of Blue Archive's comics, 77 boxes came back as both, and text
/// was right for 42 of the 56 that could be told apart: the onomatopoeia
/// class also scores asides and balloon lettering, while the higher score
/// was right for 29.
fn one_label_per_query(queries: &[i64], labels: &[i64]) -> Vec<usize> {
    let mut chosen = std::collections::HashMap::new();
    for (index, (&query, &label)) in queries.iter().zip(labels).enumerate() {
        chosen
            .entry(query)
            .and_modify(|kept| {
                if label == TEXT {
                    *kept = index;
                }
            })
            .or_insert(index);
    }
    let mut kept: Vec<usize> = chosen.into_values().collect();
    kept.sort_unstable();
    kept
}

fn validate_thresholds(thresholds: KoharuLayoutThresholds) -> Result<()> {
    for (class, threshold) in [
        ("text", thresholds.text),
        ("onomatopoeia", thresholds.onomatopoeia),
        ("bubble", thresholds.bubble),
        ("panel", thresholds.panel),
    ] {
        ensure!(
            (0.0..=1.0).contains(&threshold),
            "{class} confidence threshold must be between 0 and 1"
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct KoharuLayoutDetections {
    pub image_width: u32,
    pub image_height: u32,
    pub detections: Vec<KoharuLayoutDetection>,
}

#[derive(Debug, Clone, Serialize)]
pub struct KoharuLayoutDetection {
    pub label_id: usize,
    pub label: String,
    pub score: f32,
    pub bbox: [f32; 4],
    pub area: u32,
    #[serde(skip_serializing)]
    pub mask: KoharuLayoutMask,
}

#[derive(Debug, Clone)]
pub struct KoharuLayoutMask {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl KoharuLayoutMask {
    #[must_use]
    pub fn contains(&self, x: u32, y: u32) -> bool {
        let Some(local_x) = x.checked_sub(self.x) else {
            return false;
        };
        let Some(local_y) = y.checked_sub(self.y) else {
            return false;
        };
        if local_x >= self.width || local_y >= self.height {
            return false;
        }
        self.pixels
            .get(local_y as usize * self.width as usize + local_x as usize)
            .is_some_and(|value| *value != 0)
    }
}

fn tensor_to_vec_f32(tensor: &Tensor) -> Result<Vec<f32>> {
    let tensor = tensor
        .to_device(Device::Cpu)
        .to_kind(Kind::Float)
        .contiguous();
    let length = tensor.numel();
    let mut values = vec![0.0; length];
    tensor.f_copy_data(&mut values, length)?;
    Ok(values)
}

fn tensor_to_vec_i64(tensor: &Tensor) -> Result<Vec<i64>> {
    let tensor = tensor
        .to_device(Device::Cpu)
        .to_kind(Kind::Int64)
        .contiguous();
    let length = tensor.numel();
    let mut values = vec![0; length];
    tensor.f_copy_data(&mut values, length)?;
    Ok(values)
}

fn tensor_to_vec_u8(tensor: &Tensor) -> Result<Vec<u8>> {
    let tensor = tensor
        .to_device(Device::Cpu)
        .to_kind(Kind::Uint8)
        .contiguous();
    let length = tensor.numel();
    let mut values = vec![0; length];
    tensor.f_copy_data(&mut values, length)?;
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::super::model::{MaskFeatures, Output};
    use super::{
        Kind, KoharuLayoutRFDetrImageProcessor, KoharuLayoutThresholds, ResolutionPolicy, Tensor,
        one_label_per_query, validate_thresholds,
    };

    #[test]
    fn each_query_keeps_its_text_or_else_its_best_class() {
        // Selections by score: query 3 as onomatopoeia then text, query 5 as
        // a bubble, query 7 as a bubble then a panel.
        let queries = [3, 3, 5, 7, 7];
        let labels = [1, 0, 2, 2, 3];

        assert_eq!(one_label_per_query(&queries, &labels), [1, 2, 3]);
    }

    #[test]
    fn class_thresholds_must_be_probabilities() {
        let thresholds = KoharuLayoutThresholds {
            text: 0.25,
            onomatopoeia: 1.1,
            bubble: 0.5,
            panel: 0.5,
        };

        let error = validate_thresholds(thresholds).unwrap_err();
        assert!(error.to_string().contains("onomatopoeia"));
    }

    /// A BF16 checkpoint output must postprocess without mixing kinds: an FP32
    /// constant would promote the box and threshold products to FP32 mid-run.
    /// The box geometry below is exact in BF16, so a promoted product that
    /// changed the numbers would show up here.
    #[tokio::test]
    async fn bf16_outputs_are_postprocessed_without_mixing_kinds() {
        koharu_runtime::Runtime::discover([koharu_runtime::Feature::Torch])
            .unwrap()
            .initialize()
            .await
            .unwrap();
        const QUERIES: i64 = 300;
        const CHANNELS: i64 = 4;
        const MASK: i64 = 54;
        // A 216-pixel square target keeps the mask grid at 54 pixels; the
        // processor itself accepts any policy that resolves to that.
        let processor = KoharuLayoutRFDetrImageProcessor {
            policy: ResolutionPolicy::Square(216),
            num_select: QUERIES as i64,
            class_names: vec![
                "text".to_owned(),
                "onomatopoeia".to_owned(),
                "bubble".to_owned(),
                "panel".to_owned(),
            ],
        };

        // Query 0 is text and carries the only mask that projects positive.
        let mut logits = vec![-12.0f32; (QUERIES * 5) as usize];
        logits[0] = 12.0;
        let pred_logits = Tensor::from_slice(&logits)
            .view([1, QUERIES, 5])
            .to_kind(Kind::BFloat16);
        let mut boxes = vec![0.0f32; (QUERIES * 4) as usize];
        boxes[..4].copy_from_slice(&[0.5, 0.5, 0.25, 0.25]);
        let pred_boxes = Tensor::from_slice(&boxes)
            .view([1, QUERIES, 4])
            .to_kind(Kind::BFloat16);
        let mut query = vec![0.0f32; (QUERIES * CHANNELS) as usize];
        query[0] = 1.0;
        let query = Tensor::from_slice(&query)
            .view([1, QUERIES, CHANNELS])
            .to_kind(Kind::BFloat16);
        let mut spatial = vec![-1.0f32; (CHANNELS * MASK * MASK) as usize];
        for y in 5..15 {
            for x in 10..20 {
                spatial[(y * MASK + x) as usize] = 1.0;
            }
        }
        let spatial = Tensor::from_slice(&spatial)
            .view([1, CHANNELS, MASK, MASK])
            .to_kind(Kind::BFloat16);
        let bias = Tensor::from_slice(&[0.0f32]).to_kind(Kind::BFloat16);
        let output = Output {
            pred_logits,
            pred_boxes,
            masks: MaskFeatures::from_parts(spatial, query, bias),
        };

        let thresholds = KoharuLayoutThresholds {
            text: 0.3,
            onomatopoeia: 0.4,
            bubble: 0.4,
            panel: 0.5,
        };
        let detections = processor
            .postprocess(&output, 216, 216, thresholds)
            .unwrap();

        assert_eq!(detections.detections.len(), 1);
        let detection = &detections.detections[0];
        assert_eq!(detection.label, "text");
        assert_eq!(detection.bbox, [81.0, 81.0, 135.0, 135.0]);
        assert!(detection.score > 0.99);
        assert_eq!(
            (
                detection.mask.x,
                detection.mask.y,
                detection.mask.width,
                detection.mask.height
            ),
            (40, 20, 40, 40)
        );
        // Bilinear interpolation leaves the mask's four corners at zero, so
        // the area is the extent minus those corners.
        assert_eq!(detection.mask.pixels.len(), 40 * 40);
        let covered = detection
            .mask
            .pixels
            .iter()
            .filter(|&&pixel| pixel != 0)
            .count() as u32;
        assert_eq!(detection.area, covered);
        assert!(covered >= 40 * 40 - 4, "covered {covered}");
    }
}
