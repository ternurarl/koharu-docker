use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet, VecDeque},
    io::Cursor,
    sync::{Arc, Mutex},
};

use anyhow::{Context as _, Result, anyhow, bail};
use async_trait::async_trait;
use image::{
    DynamicImage, ExtendedColorType, GrayImage, ImageEncoder as _, Luma, RgbImage,
    codecs::png::{CompressionType, FilterType, PngEncoder},
};
use imageproc::{
    contours::{BorderType, find_contours_with_threshold},
    distance_transform::{Norm, distance_transform},
    geometry::{approximate_polygon_dp, arc_length, contour_area},
    morphology::dilate,
};
use koharu_ml::koharu_layout_rfdetr_seg_2xl::{
    KoharuLayoutDetection, KoharuLayoutDetections, KoharuLayoutMask, KoharuLayoutRFDetrSeg2XL,
    KoharuLayoutThresholds, glyph_mask,
};
use koharu_scene::{
    AssetInput, AssetMetadata, AssetRole, At, BubbleRegion, DetectionAnalysis, DetectionLabel,
    EntityId, EntityOrigin, FitsTo, FlowsIn, Generation, Geometry, Inside, Origin, PanelRegion,
    Point, Presents, RecognizedFrom, Region, RegionKind, RegionSpec, RemovePolicy, TextLayout,
    TextLayoutKind, TextRegion, TextRole, Typography, WritingMode,
};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use specta::Type;

use super::{StageInput, StageProcessor, finish, generation};
use crate::{DetectionModel, ModelCell};

mod order;

const MODEL_ID: &str = "mayocream/koharu-layout-highres";
const MODEL_NAME: &str = "koharu-layout-rfdetr-seg-2xl";
const PRODUCER: &str = "dev.koharu.pipeline.detection";
const ANGLE_SNAP_DEGREES: f32 = 3.0;
/// How far either side of upright an angle search looks.
const ANGLE_SEARCH_HALF_DEGREES: f64 = 45.0;
/// The first pass' step: 19 samples over the whole range. The best coarse
/// sample is within half a step of the true peak, so the second pass only has
/// to resolve that neighbourhood.
const ANGLE_COARSE_STEP_DEGREES: f64 = 5.0;
/// The second pass' step, and its half-width around the coarse best: the same
/// 0.5-degree lattice the single pass used to cover end to end.
const ANGLE_FINE_STEP_DEGREES: f64 = 0.5;
const TYPOGRAPHY_SAMPLE_MARGIN_PER_1024: f32 = 4.0;
const COLOR_SNAP_DARK_LUMINANCE: u32 = 64 * 256;
const COLOR_SNAP_LIGHT_LUMINANCE: u32 = 191 * 256;
const COLOR_CLUSTER_MIN_DISTANCE_SQUARED: u32 = 32 * 32;
const COLOR_CLUSTER_COUNT: usize = 4;
const MIN_EXTREME_COLOR_PIXELS: u32 = 4;
const MIN_MEASURED_STROKE_WIDTH: u8 = 2;
const DIALOGUE_MASK_CONTAINMENT_THRESHOLD: f32 = 0.9;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, Type)]
#[serde(default)]
pub struct KoharuLayoutRFDetrSeg2XLConfig {
    pub text_threshold: Option<f32>,
    pub onomatopoeia_threshold: Option<f32>,
    pub bubble_threshold: Option<f32>,
    pub panel_threshold: Option<f32>,
}

pub(super) struct Processor {
    config: DetectionModel,
    device: koharu_ml::Device,
    model: ModelCell<Model>,
}

impl Processor {
    pub(super) fn new(mut config: DetectionModel, device: koharu_ml::Device) -> Self {
        let DetectionModel::KoharuLayoutRFDetrSeg2XL(settings) = &mut config;
        for (name, value) in [
            ("text", &mut settings.text_threshold),
            ("onomatopoeia", &mut settings.onomatopoeia_threshold),
            ("bubble", &mut settings.bubble_threshold),
            ("panel", &mut settings.panel_threshold),
        ] {
            // A stored threshold is only a preference; refusing to start over one
            // leaves the application unusable until the file is edited by hand.
            if let Some(threshold) = *value
                && !(threshold.is_finite() && (0.0..=1.0).contains(&threshold))
            {
                tracing::warn!(
                    label = name,
                    threshold = %threshold,
                    "confidence threshold is not between zero and one; using the model default"
                );
                *value = None;
            }
        }

        Self {
            config,
            device,
            model: ModelCell::new(),
        }
    }
}

#[async_trait]
impl StageProcessor for Processor {
    fn model(&self) -> &'static str {
        MODEL_NAME
    }

    fn skip(&self, input: &StageInput) -> Result<bool> {
        // A region run replaces the detection of that region on purpose. Whether
        // a text region exists there says nothing about the region's current
        // content, and skipping would leave the requested area undetected.
        if input.region.is_some() {
            return Ok(false);
        }
        for entity in input.scene.descendants(input.page)? {
            let id = entity.id();
            if input.contains_entity(id)?
                && entity
                    .component::<Region>()?
                    .is_some_and(|region| region.kind == TextRegion::kind())
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn unload(&self) -> bool {
        self.model.unload()
    }

    async fn release(&self) -> bool {
        self.model.release().await
    }

    async fn load(&self) -> Result<()> {
        self.model
            .ensure(|| Model::load(self.device.clone(), &self.config))
            .await
    }

    async fn process(&self, input: StageInput) -> Result<koharu_scene::Patch> {
        self.model
            .lock()
            .await
            .as_ref()
            .ok_or_else(|| anyhow!("detection model is not loaded"))?
            .run(input)
            .await
    }
}

struct Model {
    network: Arc<Mutex<KoharuLayoutRFDetrSeg2XL>>,
    thresholds: KoharuLayoutThresholds,
}

impl Model {
    async fn load(device: koharu_ml::Device, config: &DetectionModel) -> Result<Self> {
        let DetectionModel::KoharuLayoutRFDetrSeg2XL(config) = config;
        let network = KoharuLayoutRFDetrSeg2XL::load(device).await?;
        let mut thresholds = network.recommended_thresholds();
        thresholds.text = config.text_threshold.unwrap_or(thresholds.text);
        thresholds.onomatopoeia = config
            .onomatopoeia_threshold
            .unwrap_or(thresholds.onomatopoeia);
        thresholds.bubble = config.bubble_threshold.unwrap_or(thresholds.bubble);
        thresholds.panel = config.panel_threshold.unwrap_or(thresholds.panel);
        Ok(Self {
            network: Arc::new(Mutex::new(network)),
            thresholds,
        })
    }

    async fn run(&self, input: StageInput) -> Result<koharu_scene::Patch> {
        let page = input.page;
        let image = input
            .images
            .get(&input.scene, page, "source")
            .await?
            .ok_or_else(|| anyhow!("page {page} has no source image"))?;
        let output = self.detect(image.clone()).await?;
        build_patch(&input, &image, output, &generation(PRODUCER, MODEL_ID)?).await
    }

    async fn detect(&self, image: Arc<DynamicImage>) -> Result<KoharuLayoutDetections> {
        let network = self.network.clone();
        let thresholds = self.thresholds;
        tokio_rayon::spawn(move || {
            let network = network
                .lock()
                .map_err(|_| anyhow!("layout model lock is poisoned"))?;
            network.inference_with_thresholds(&image, thresholds)
        })
        .await
    }
}

struct DetectedRegion<'a> {
    entity: EntityId,
    mask: &'a KoharuLayoutMask,
    area: u32,
}

struct DetectedText<'a> {
    entity: EntityId,
    mask: &'a KoharuLayoutMask,
    bounds: [f32; 4],
    content: EntityId,
    layer: EntityId,
}

enum RegionOutput<'a> {
    Bubble(DetectedRegion<'a>),
    Text(DetectedText<'a>),
    Other,
}

#[derive(Default)]
struct PageRegions<'a> {
    bubbles: Vec<DetectedRegion<'a>>,
    texts: Vec<DetectedText<'a>>,
}

#[derive(Clone, Copy)]
struct ImageSize {
    width: u32,
    height: u32,
}

async fn build_patch(
    input: &StageInput,
    image: &DynamicImage,
    output: KoharuLayoutDetections,
    generation: &Generation,
) -> Result<koharu_scene::Patch> {
    let page = input.page;
    let mut edit = input.scene.edit_as(generation.clone());
    edit.observe_subtree(page)?;
    let detached = remove_previous_regions(input, &mut edit, generation)
        .context("failed to replace the previous detection regions")?;
    write_page(input, &mut edit, page, image, output, generation, &detached)
        .await
        .context("failed to write detection output")?;
    finish(edit)
}

/// The dialogue relations a region run would otherwise delete.
///
/// A bubble region that overlaps the scope is re-detected from scratch, so its
/// old entity, and every relation incident to it, is removed. Text outside the
/// scope that pointed into that bubble survives the run but would lose its
/// bubble, so it is recorded here and reattached to the bubble the new detection
/// produces.
#[derive(Default)]
struct DetachedDialogue {
    layers: Vec<DetachedLayer>,
    regions: Vec<DetachedRegion>,
}

struct DetachedLayer {
    layer: EntityId,
    /// The text region the layer's content was recognized from, used as the
    /// layer's placement if the new detection produced no bubble for it. A layer
    /// with an authored frame is placed by that frame and needs no fallback.
    region: Option<EntityId>,
    geometry: Geometry,
}

struct DetachedRegion {
    region: EntityId,
    geometry: Geometry,
}

fn remove_previous_regions(
    input: &StageInput,
    edit: &mut koharu_scene::Edit,
    generation: &Generation,
) -> Result<DetachedDialogue> {
    let mut remove = BTreeSet::new();
    for entity in input.scene.descendants(input.page)? {
        let id = entity.id();
        if !input.contains_entity(id)? {
            continue;
        }
        if generated_by(input, id, generation)? && entity.component::<Region>()?.is_some() {
            remove.insert(id);
        }
    }
    // A removed text region leaves its content without a detection source and
    // its presentation layer without a region to fit, which would duplicate the
    // text the new detection writes. Both are removed when this producer owns
    // them. A layer the user owns, or one that presents text the user owns,
    // keeps its content alive.
    let mut layers = BTreeSet::new();
    let mut contents = BTreeSet::new();
    for region in &remove {
        if input
            .scene
            .component::<Region>(*region)?
            .is_none_or(|value| value.kind != TextRegion::kind())
        {
            continue;
        }
        for recognized in input.scene.relations_to_as::<RecognizedFrom>(*region) {
            let content = recognized.value().source;
            contents.insert(content);
            for presentation in input.scene.relations_to_as::<Presents>(content) {
                let layer = presentation.value().source;
                if generated_by(input, layer, generation)? {
                    layers.insert(layer);
                }
            }
        }
    }
    let mut orphans = Vec::new();
    for content in contents {
        if !generated_by(input, content, generation)? {
            continue;
        }
        if input
            .scene
            .relations_to_as::<Presents>(content)
            .all(|relation| layers.contains(&relation.value().source))
        {
            orphans.push(content);
        }
    }
    let detached = detach_dialogue(input, &remove, &layers)?;

    for layer in layers {
        if input.scene.entity(layer).is_ok() {
            edit.remove_entity(layer, RemovePolicy::Cascade)?;
        }
    }
    for content in orphans {
        if input.scene.entity(content).is_ok() {
            edit.remove_entity(content, RemovePolicy::Cascade)?;
        }
    }
    for entity in remove {
        if input.scene.entity(entity).is_ok() {
            edit.remove_entity(entity, RemovePolicy::Cascade)?;
        }
    }
    Ok(detached)
}

fn generated_by(input: &StageInput, entity: EntityId, generation: &Generation) -> Result<bool> {
    Ok(input
        .scene
        .component::<EntityOrigin>(entity)?
        .is_some_and(|origin| {
            matches!(origin.origin, Origin::Generated(ref owner) if owner.producer == generation.producer)
        }))
}

/// Records the dialogue relations that pointed into the bubble regions this run
/// removes.
///
/// Everything in the removal set is replaced by the new detection. A text
/// region or text layer outside that set keeps its own entity, so the relation
/// it had into a removed bubble is recorded to be reattached to the bubble the
/// new detection produces. Text whose own region this run replaced is being
/// removed with it, so it is not recorded.
fn detach_dialogue(
    input: &StageInput,
    removed: &BTreeSet<EntityId>,
    removed_layers: &BTreeSet<EntityId>,
) -> Result<DetachedDialogue> {
    let mut detached = DetachedDialogue::default();
    for entity in input.scene.descendants(input.page)? {
        let id = entity.id();
        if removed.contains(&id) {
            continue;
        }
        let inside_removed = entity
            .component::<Region>()?
            .is_some_and(|value| value.kind == TextRegion::kind())
            && input
                .scene
                .relations_from_as::<Inside>(id)
                .any(|relation| removed.contains(&relation.value().target));
        if inside_removed && let Some(geometry) = crate::scope::resolved_geometry(&input.scene, id)?
        {
            detached.regions.push(DetachedRegion {
                region: id,
                geometry,
            });
        }
        if removed_layers.contains(&id) {
            continue;
        }
        let flows_into_removed = input
            .scene
            .relations_from_as::<FlowsIn>(id)
            .any(|relation| removed.contains(&relation.value().target));
        if flows_into_removed
            && let Some(geometry) = crate::scope::resolved_geometry(&input.scene, id)?
        {
            let region = if input.scene.component::<Geometry>(id)?.is_none() {
                source_region(input, id)?.filter(|region| !removed.contains(region))
            } else {
                None
            };
            detached.layers.push(DetachedLayer {
                layer: id,
                region,
                geometry,
            });
        }
    }
    Ok(detached)
}

fn source_region(input: &StageInput, layer: EntityId) -> Result<Option<EntityId>> {
    let Some(presents) = input.scene.relation_from::<Presents>(layer)? else {
        return Ok(None);
    };
    Ok(input
        .scene
        .relation_from::<RecognizedFrom>(presents.value().target)?
        .map(|relation| relation.value().target))
}

async fn write_page(
    input: &StageInput,
    edit: &mut koharu_scene::Edit,
    page: EntityId,
    image: &DynamicImage,
    output: KoharuLayoutDetections,
    generation: &Generation,
    detached: &DetachedDialogue,
) -> Result<()> {
    let KoharuLayoutDetections {
        mut detections,
        image_width,
        image_height,
    } = output;
    let size = ImageSize {
        width: image_width,
        height: image_height,
    };
    if let Some(region) = input.region {
        detections.retain(|detection| intersects(detection.bbox, region));
    }
    sort_by_layout(&mut detections);

    let image = image.to_rgb8();
    let regions = write_regions(&input.scene, edit, page, &image, &detections, generation)
        .context("failed to write detected regions")?;
    link_dialogue_regions(edit, &regions, generation)
        .context("failed to associate detected text with dialogue regions")?;
    restore_dialogue_regions(edit, &regions.bubbles, detached)
        .context("failed to keep the dialogue relations outside the scope")?;
    write_masks(input, edit, page, &image, &detections, size)
        .await
        .context("failed to write detection masks")
}

fn write_regions<'a>(
    snapshot: &koharu_scene::Snapshot,
    edit: &mut koharu_scene::Edit,
    page: EntityId,
    image: &RgbImage,
    detections: &'a [KoharuLayoutDetection],
    generation: &Generation,
) -> Result<PageRegions<'a>> {
    let mut regions = PageRegions::default();
    let inferred = detections
        .par_iter()
        .map(|detection| {
            (detection.label == "text")
                .then(|| infer_typography(image, detection))
                .flatten()
        })
        .collect::<Vec<_>>();
    let text_group = snapshot.page(page)?.text_group()?;
    let managed_text_group = if let Some(group) = text_group {
        snapshot
            .component::<EntityOrigin>(group.id())?
            .is_some_and(|origin| origin.origin != Origin::User)
            .then_some(group.id())
    } else {
        None
    };
    for (index, (detection, inferred)) in detections.iter().zip(inferred).enumerate() {
        match write_region(edit, page, detection, inferred, generation)
            .with_context(|| format!("failed to write {} detection {index}", detection.label))?
        {
            RegionOutput::Bubble(bubble) => regions.bubbles.push(bubble),
            RegionOutput::Text(text) => {
                if let Some(group) = managed_text_group {
                    edit.move_entity(text.layer, Some(group), At::End)
                        .context("failed to place the detected text layer in its group")?;
                }
                regions.texts.push(text);
            }
            RegionOutput::Other => {}
        }
    }
    Ok(regions)
}

fn write_region<'a>(
    edit: &mut koharu_scene::Edit,
    page: EntityId,
    detection: &'a KoharuLayoutDetection,
    inferred: Option<InferredTypography>,
    generation: &Generation,
) -> Result<RegionOutput<'a>> {
    let entity = edit
        .add_entity(page, At::End)
        .context("failed to create a detected region")?;
    let kind = region_kind(&detection.label)?;
    let geometry = if detection.label == "bubble" {
        mask_geometry(&detection.mask).unwrap_or_else(|| rectangle_geometry(detection.bbox))
    } else if detection.label == "text" {
        inferred.map_or_else(
            || rectangle_geometry(detection.bbox),
            |typography| {
                rotated_rectangle_geometry(
                    &detection.mask,
                    detection.bbox,
                    typography.angle_degrees,
                )
            },
        )
    } else {
        rectangle_geometry(detection.bbox)
    };
    edit.set(entity, &geometry)
        .context("failed to set detected region geometry")?;
    edit.set(
        entity,
        &Region {
            origin: Origin::Generated(generation.clone()),
            kind: kind.clone(),
            label: Some(detection.label.clone()),
        },
    )
    .context("failed to set detected region metadata")?;
    edit.set(
        entity,
        &DetectionAnalysis {
            origin: Origin::Generated(generation.clone()),
            labels: vec![DetectionLabel {
                kind,
                confidence: detection.score,
            }],
        },
    )
    .context("failed to set detection analysis")?;
    if detection.label != "text" {
        return Ok(if detection.label == "bubble" {
            RegionOutput::Bubble(DetectedRegion {
                entity,
                mask: &detection.mask,
                area: detection.area,
            })
        } else {
            RegionOutput::Other
        });
    }

    let content = edit.add_text_content(page, At::End)?;
    let layer = edit.add_text_layer(
        page,
        At::End,
        content,
        &TextLayout {
            origin: Origin::Generated(generation.clone()),
            kind: TextLayoutKind::Paragraph,
            angle_degrees: None,
        },
    )?;
    write_text_role(edit, content, "dev.koharu.text.free-text", generation)
        .context("failed to set the detected text role")?;
    edit.set(
        layer,
        &Typography {
            origin: Origin::Generated(generation.clone()),
            preferred_font: None,
            font_weight: None,
            font_style: None,
            size: None,
            auto_fit: true,
            color: inferred.map(|value| [value.color[0], value.color[1], value.color[2], u8::MAX]),
            stroke_color: inferred
                .and_then(|value| value.stroke_color)
                .map(|color| [color[0], color[1], color[2], u8::MAX]),
            stroke_width: inferred.and_then(|value| value.stroke_width),
            alignment: None,
            writing_mode: inferred.map(|value| value.writing_mode),
            extensions: Default::default(),
        },
    )
    .context("failed to set detected typography")?;
    edit.relate::<RecognizedFrom>(content, entity)
        .context("failed to associate detected text content with its region")?;

    Ok(RegionOutput::Text(DetectedText {
        entity,
        mask: &detection.mask,
        bounds: detection.bbox,
        content,
        layer,
    }))
}

fn link_dialogue_regions(
    edit: &mut koharu_scene::Edit,
    regions: &PageRegions<'_>,
    generation: &Generation,
) -> Result<()> {
    for text in &regions.texts {
        let bubble = containing_bubble(&regions.bubbles, text);
        if let Some(bubble) = bubble {
            edit.relate::<Inside>(text.entity, bubble.entity)?;
            edit.relate::<FlowsIn>(text.layer, bubble.entity)?;
            write_text_role(edit, text.content, "dev.koharu.text.dialogue", generation)?;
        } else {
            edit.relate::<FitsTo>(text.layer, text.entity)?;
        }
    }
    Ok(())
}

fn containing_bubble<'regions, 'detections>(
    bubbles: &'regions [DetectedRegion<'detections>],
    text: &DetectedText<'detections>,
) -> Option<&'regions DetectedRegion<'detections>> {
    bubbles
        .iter()
        .filter(|bubble| {
            mask_containment(bubble.mask, text.mask, text.bounds)
                >= DIALOGUE_MASK_CONTAINMENT_THRESHOLD
        })
        .min_by_key(|bubble| bubble.area)
}

fn restore_dialogue_regions(
    edit: &mut koharu_scene::Edit,
    bubbles: &[DetectedRegion<'_>],
    detached: &DetachedDialogue,
) -> Result<()> {
    for detached in &detached.regions {
        if let Some(bubble) = covering_bubble(bubbles, &detached.geometry) {
            edit.relate::<Inside>(detached.region, bubble)?;
        }
    }
    for detached in &detached.layers {
        if let Some(bubble) = covering_bubble(bubbles, &detached.geometry) {
            edit.relate::<FlowsIn>(detached.layer, bubble)?;
        } else if let Some(region) = detached.region {
            // The re-detection produced no bubble around this text. Fitting the
            // text region keeps the layer placed instead of leaving it without
            // any automatic placement, which would drop it from the render.
            edit.relate::<FitsTo>(detached.layer, region)?;
        }
    }
    Ok(())
}

fn covering_bubble(bubbles: &[DetectedRegion<'_>], geometry: &Geometry) -> Option<EntityId> {
    let value = geometry_mask(&geometry.points)?;
    let bounds = [
        value.x as f32,
        value.y as f32,
        (value.x + value.width) as f32,
        (value.y + value.height) as f32,
    ];
    bubbles
        .iter()
        .filter(|bubble| {
            mask_containment(bubble.mask, &value, bounds) >= DIALOGUE_MASK_CONTAINMENT_THRESHOLD
        })
        .min_by_key(|bubble| bubble.area)
        .map(|bubble| bubble.entity)
}

/// Rasterizes a region's polygon so the bubble's own mask can judge the
/// containment the same way it judges a detected text block.
fn geometry_mask(points: &[Point]) -> Option<KoharuLayoutMask> {
    let first = points.first()?;
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (first.x, first.y, first.x, first.y);
    for point in &points[1..] {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    let left = min_x.floor().max(0.0) as u32;
    let top = min_y.floor().max(0.0) as u32;
    let right = max_x.ceil().max(0.0) as u32;
    let bottom = max_y.ceil().max(0.0) as u32;
    if right <= left || bottom <= top {
        return None;
    }
    let polygon = points
        .iter()
        .map(|point| (point.x as f32, point.y as f32))
        .collect::<Vec<_>>();
    let mut pixels = vec![0; (right - left) as usize * (bottom - top) as usize];
    for y in top..bottom {
        for x in left..right {
            if crate::scope::point_in_polygon((x as f32 + 0.5, y as f32 + 0.5), &polygon) {
                pixels[(y - top) as usize * (right - left) as usize + (x - left) as usize] =
                    u8::MAX;
            }
        }
    }
    Some(KoharuLayoutMask {
        x: left,
        y: top,
        width: right - left,
        height: bottom - top,
        pixels,
    })
}

fn write_text_role(
    edit: &mut koharu_scene::Edit,
    entity: EntityId,
    role: &str,
    generation: &Generation,
) -> Result<()> {
    edit.set(
        entity,
        &TextRole {
            origin: Origin::Generated(generation.clone()),
            role: role.to_owned(),
        },
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct InferredTypography {
    color: [u8; 3],
    stroke_color: Option<[u8; 3]>,
    stroke_width: Option<f32>,
    angle_degrees: f32,
    writing_mode: WritingMode,
}

#[derive(Clone, Copy)]
struct MaskPoint {
    x: f64,
    y: f64,
}

#[derive(Clone, Copy)]
struct MaskPixel {
    x: u32,
    y: u32,
    color: [u8; 3],
    inside_mask: bool,
}

/// How far outside a detection's box the typography sample reaches, 4 pixels
/// per 1024 of the page's longer side. Lettering is drawn at a size set by the
/// page's resolution, so its outline and glow scale with it too: a fixed 2
/// pixels of margin on a poster-sized page samples that outline, and the ring
/// judged as background is then the lettering's own edge.
fn typography_sample_margin(width: u32, height: u32) -> f32 {
    ((width.max(height) as f32 / 1024.0) * TYPOGRAPHY_SAMPLE_MARGIN_PER_1024).clamp(3.0, 32.0)
}

// BallonsTranslator normalizes vertical-line angles relative to upright text:
// https://github.com/dmMaze/BallonsTranslator/blob/4bcc635c19f6c63a902872cf77b3d554e14ed1b7/ballontranslator/utils/textblock.py#L576-L608
// RF-DETR provides foreground pixels rather than line quadrilaterals, so
// projection-profile sharpness supplies the line axis. Whole-block PCA is
// deliberately avoided because a tall multiline horizontal block otherwise
// looks vertical.
fn infer_typography(
    image: &RgbImage,
    detection: &KoharuLayoutDetection,
) -> Option<InferredTypography> {
    let mask = &detection.mask;
    let width = image.width();
    let height = image.height();
    let [bbox_left, bbox_top, bbox_right, bbox_bottom] = detection.bbox;
    // One margin for both the sampled window and its background ring, so the
    // ring never overlaps the block the colours are judged on.
    let margin = typography_sample_margin(width, height);
    let [left, top, right, bottom] = mask_window(
        [
            bbox_left - margin,
            bbox_top - margin,
            bbox_right + margin,
            bbox_bottom + margin,
        ],
        width,
        height,
    )?;
    let local_width = right - left + 2;
    let local_height = bottom - top + 2;
    let background_margin = margin.ceil() as u32;
    let mut points = Vec::new();
    let mut pixels = Vec::new();
    let mut background = Vec::new();
    for y in top..bottom {
        for x in left..right {
            let local_x = x - left + 1;
            let local_y = y - top + 1;
            let color = image.get_pixel(x, y).0;
            let inside_mask = mask.contains(x, y);
            pixels.push(MaskPixel {
                x: local_x,
                y: local_y,
                color,
                inside_mask,
            });
            if inside_mask {
                points.push(MaskPoint {
                    x: f64::from(x) + 0.5,
                    y: f64::from(y) + 0.5,
                });
            }
            if x < left + background_margin
                || x + background_margin >= right
                || y < top + background_margin
                || y + background_margin >= bottom
            {
                background.push(color);
            }
        }
    }
    if points.is_empty() {
        return None;
    }

    let background = if background.is_empty() {
        median_pixel_color(&pixels)
    } else {
        median_color(&background)
    };
    let (angle_degrees, vertical) = mask_angle(&points, detection.bbox);
    let (color, stroke_color, stroke_width) =
        infer_text_paint(&pixels, background, local_width, local_height);
    Some(InferredTypography {
        color,
        stroke_color,
        stroke_width,
        angle_degrees,
        writing_mode: if vertical {
            WritingMode::Vertical
        } else {
            WritingMode::Horizontal
        },
    })
}

fn mask_window([left, top, right, bottom]: [f32; 4], width: u32, height: u32) -> Option<[u32; 4]> {
    if width == 0 || height == 0 {
        return None;
    }
    let left = left.floor().clamp(0.0, width as f32) as u32;
    let top = top.floor().clamp(0.0, height as f32) as u32;
    let right = right.ceil().clamp(0.0, width as f32) as u32;
    let bottom = bottom.ceil().clamp(0.0, height as f32) as u32;
    (right > left && bottom > top).then_some([left, top, right, bottom])
}

fn mask_angle(points: &[MaskPoint], [left, top, right, bottom]: [f32; 4]) -> (f32, bool) {
    let first = points[0];
    let bounds = points[1..].iter().fold(
        [first.x, first.y, first.x, first.y],
        |[left, top, right, bottom], point| {
            [
                left.min(point.x),
                top.min(point.y),
                right.max(point.x),
                bottom.max(point.y),
            ]
        },
    );
    let mut scratch = ProjectionScratch::default();
    // Two passes over the same score: a coarse one that cannot miss the peak by
    // more than half its step, then a fine one over that neighbourhood. The
    // fine lattice is the one a single 0.5-degree sweep would have used, so the
    // answer is the same for a peak the coarse pass locates.
    let (coarse_horizontal, coarse_vertical) = coarse_angles(points, bounds, &mut scratch);
    // The neighbourhood of a coarse sample at the edge of the search reaches
    // past it; the search range, not the coarse step, is what bounds the answer.
    let horizontal = best_angle(
        points,
        bounds,
        (coarse_horizontal.1 - ANGLE_COARSE_STEP_DEGREES).max(-ANGLE_SEARCH_HALF_DEGREES)
            ..=(coarse_horizontal.1 + ANGLE_COARSE_STEP_DEGREES).min(ANGLE_SEARCH_HALF_DEGREES),
        ANGLE_FINE_STEP_DEGREES,
        false,
        &mut scratch,
    );
    let vertical = best_angle(
        points,
        bounds,
        (coarse_vertical.1 - ANGLE_COARSE_STEP_DEGREES).max(-ANGLE_SEARCH_HALF_DEGREES)
            ..=(coarse_vertical.1 + ANGLE_COARSE_STEP_DEGREES).min(ANGLE_SEARCH_HALF_DEGREES),
        ANGLE_FINE_STEP_DEGREES,
        true,
        &mut scratch,
    );
    let maximum_score = horizontal.0.max(vertical.0);
    let scores_are_close = (horizontal.0 - vertical.0).abs() <= maximum_score * 0.02;
    let is_vertical = if scores_are_close {
        bottom - top > right - left
    } else {
        vertical.0 > horizontal.0
    };
    let mut angle = if is_vertical {
        vertical.1
    } else {
        horizontal.1
    } as f32;
    if angle.abs() < ANGLE_SNAP_DEGREES {
        angle = 0.0;
    }
    (angle, is_vertical)
}

/// The two projection histograms one `projection_scores` call fills, kept
/// across the ~60 angles of one search instead of allocated per angle.
#[derive(Default)]
struct ProjectionScratch {
    horizontal: Vec<f64>,
    vertical: Vec<f64>,
}

impl ProjectionScratch {
    fn prepare(&mut self, horizontal_length: usize, vertical_length: usize) {
        self.horizontal.clear();
        self.horizontal.resize(horizontal_length, 0.0);
        self.vertical.clear();
        self.vertical.resize(vertical_length, 0.0);
    }
}

/// The best `(score, angle)` pair for each axis over the whole coarse lattice.
/// Both axes come from one pass because a projection at one angle already
/// scores both.
fn coarse_angles(
    points: &[MaskPoint],
    bounds: [f64; 4],
    scratch: &mut ProjectionScratch,
) -> ((f64, f64), (f64, f64)) {
    let mut best = ((f64::NEG_INFINITY, 0.0), (f64::NEG_INFINITY, 0.0));
    let mut angle_degrees = -ANGLE_SEARCH_HALF_DEGREES;
    while angle_degrees <= ANGLE_SEARCH_HALF_DEGREES {
        let (sin, cos) = angle_degrees.to_radians().sin_cos();
        let (horizontal_score, vertical_score) =
            projection_scores(points, bounds, sin, cos, scratch);
        if horizontal_score > best.0.0 {
            best.0 = (horizontal_score, angle_degrees);
        }
        if vertical_score > best.1.0 {
            best.1 = (vertical_score, angle_degrees);
        }
        angle_degrees += ANGLE_COARSE_STEP_DEGREES;
    }
    best
}

/// The best `(score, angle)` pair over `range`, stepping by `step` degrees.
fn best_angle(
    points: &[MaskPoint],
    bounds: [f64; 4],
    range: std::ops::RangeInclusive<f64>,
    step: f64,
    vertical: bool,
    scratch: &mut ProjectionScratch,
) -> (f64, f64) {
    let mut best = (f64::NEG_INFINITY, 0.0);
    let mut angle_degrees = *range.start();
    while angle_degrees <= *range.end() {
        let (sin, cos) = angle_degrees.to_radians().sin_cos();
        let (horizontal_score, vertical_score) =
            projection_scores(points, bounds, sin, cos, scratch);
        let score = if vertical {
            vertical_score
        } else {
            horizontal_score
        };
        if score > best.0 {
            best = (score, angle_degrees);
        }
        angle_degrees += step;
    }
    best
}

fn projection_scores(
    points: &[MaskPoint],
    bounds: [f64; 4],
    sin: f64,
    cos: f64,
    scratch: &mut ProjectionScratch,
) -> (f64, f64) {
    let (horizontal_origin, horizontal_length) = projection_extent(bounds, -sin, cos);
    let (vertical_origin, vertical_length) = projection_extent(bounds, cos, sin);
    scratch.prepare(horizontal_length, vertical_length);
    let horizontal = &mut scratch.horizontal;
    let vertical = &mut scratch.vertical;
    for point in points {
        let horizontal_projection = point.y * cos - point.x * sin - horizontal_origin;
        let horizontal_index = horizontal_projection.floor() as usize;
        let horizontal_fraction = horizontal_projection - horizontal_index as f64;
        horizontal[horizontal_index] += 1.0 - horizontal_fraction;
        horizontal[horizontal_index + 1] += horizontal_fraction;

        let vertical_projection = point.x * cos + point.y * sin - vertical_origin;
        let vertical_index = vertical_projection.floor() as usize;
        let vertical_fraction = vertical_projection - vertical_index as f64;
        vertical[vertical_index] += 1.0 - vertical_fraction;
        vertical[vertical_index + 1] += vertical_fraction;
    }
    let count = points.len() as f64;
    (
        horizontal.iter().map(|value| value * value).sum::<f64>() / count,
        vertical.iter().map(|value| value * value).sum::<f64>() / count,
    )
}

fn projection_extent(
    [left, top, right, bottom]: [f64; 4],
    axis_x: f64,
    axis_y: f64,
) -> (f64, usize) {
    let minimum_x = if axis_x >= 0.0 { left } else { right };
    let minimum_y = if axis_y >= 0.0 { top } else { bottom };
    let maximum_x = if axis_x >= 0.0 { right } else { left };
    let maximum_y = if axis_y >= 0.0 { bottom } else { top };
    let minimum = minimum_x * axis_x + minimum_y * axis_y;
    let maximum = maximum_x * axis_x + maximum_y * axis_y;
    let origin = minimum.floor();
    let length = (maximum.ceil() - origin).max(0.0) as usize + 2;
    (origin, length)
}

fn histogram_value_at(histogram: &[u32; 256], mut rank: usize) -> u8 {
    for (value, count) in histogram.iter().enumerate() {
        if rank < *count as usize {
            return value as u8;
        }
        rank -= *count as usize;
    }
    u8::MAX
}

fn histogram_median(histogram: &[u32; 256], count: usize) -> u8 {
    if count == 0 {
        return 0;
    }
    let lower = histogram_value_at(histogram, (count - 1) / 2);
    let upper = histogram_value_at(histogram, count / 2);
    ((u16::from(lower) + u16::from(upper)) / 2) as u8
}

// The detector mask may trace glyphs or cover a whole text region. Color alone
// is also insufficient because a black glyph core can be identical to artwork
// outside its white outline. A real outline is therefore identified by the
// topology of a color band enclosing another color, then measured across that
// exact band. Clustering remains the fallback for unoutlined text.
fn infer_text_paint(
    pixels: &[MaskPixel],
    background_seed: [u8; 3],
    width: u32,
    height: u32,
) -> ([u8; 3], Option<[u8; 3]>, Option<f32>) {
    let clusters = color_clusters(pixels, background_seed);
    if let Some(outline) = infer_outline(&clusters, background_seed, width, height) {
        return (
            outline.fill_color,
            Some(outline.stroke_color),
            Some(outline.stroke_width),
        );
    }

    let nonempty = clusters
        .iter()
        .enumerate()
        .filter(|(_, cluster)| !cluster.pixels.is_empty())
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if nonempty.len() == 1 {
        return (
            normalize_text_color(clusters[nonempty[0]].color),
            None,
            None,
        );
    }

    let background_index = nonempty
        .iter()
        .copied()
        .min_by_key(|index| color_distance_squared(clusters[*index].color, background_seed))
        .unwrap();
    let fill = nonempty
        .iter()
        .copied()
        .filter(|index| *index != background_index)
        .max_by_key(|index| cluster_ink_score(&clusters[*index], background_seed));
    let color = fill
        .map(|index| representative_ink_color(&clusters[index]))
        .unwrap_or(clusters[background_index].color);
    (normalize_text_color(color), None, None)
}

#[derive(Clone, Copy)]
struct OutlinePaint {
    fill_color: [u8; 3],
    stroke_color: [u8; 3],
    stroke_width: f32,
    score: u64,
}

fn infer_outline(
    clusters: &[ColorCluster; COLOR_CLUSTER_COUNT],
    background: [u8; 3],
    width: u32,
    height: u32,
) -> Option<OutlinePaint> {
    let mut assignments = vec![usize::MAX; width as usize * height as usize];
    for (index, cluster) in clusters.iter().enumerate() {
        for pixel in &cluster.pixels {
            assignments[pixel.y as usize * width as usize + pixel.x as usize] = index;
        }
    }

    let background_index = clusters
        .iter()
        .enumerate()
        .filter(|(_, cluster)| !cluster.pixels.is_empty())
        .min_by_key(|(_, cluster)| color_distance_squared(cluster.color, background))
        .map(|(index, _)| index)?;
    let mut best = None;
    for (stroke_index, stroke_cluster) in clusters.iter().enumerate() {
        if stroke_cluster.pixels.len() < 8 || stroke_index == background_index {
            continue;
        }
        let outside = reachable_without_cluster(&assignments, stroke_index, width, height);
        for (fill_index, fill_cluster) in clusters.iter().enumerate() {
            if fill_index == stroke_index || fill_cluster.pixels.is_empty() {
                continue;
            }
            let enclosed_fill = fill_cluster
                .pixels
                .iter()
                .copied()
                .filter(|pixel| !outside[pixel.y as usize * width as usize + pixel.x as usize])
                .collect::<Vec<_>>();
            if enclosed_fill.len() < 8 {
                continue;
            }
            let stroke_pixels = enclosing_cluster_pixels(
                &assignments,
                stroke_index,
                &stroke_cluster.pixels,
                &enclosed_fill,
                width,
                height,
            );
            if stroke_pixels.len() < 8 {
                continue;
            }

            let fill_color = median_pixel_color(&enclosed_fill);
            let stroke_color = median_pixel_color(&stroke_pixels);
            let contrast = color_distance_squared(fill_color, stroke_color);
            if contrast < COLOR_CLUSTER_MIN_DISTANCE_SQUARED
                || color_distance_squared(fill_color, background)
                    < COLOR_CLUSTER_MIN_DISTANCE_SQUARED
                || color_distance_squared(stroke_color, background)
                    < COLOR_CLUSTER_MIN_DISTANCE_SQUARED
                || color_lies_between(stroke_color, fill_color, background)
                || color_lies_between(fill_color, stroke_color, background)
            {
                continue;
            }
            let normalized_fill = normalize_text_color(fill_color);
            let normalized_stroke = normalize_text_color(stroke_color);
            if normalized_fill == normalized_stroke {
                continue;
            }

            let Some(stroke_width) =
                measured_stroke_width(&stroke_pixels, &enclosed_fill, &outside, width, height)
            else {
                continue;
            };
            let inside_fill = enclosed_fill
                .iter()
                .filter(|pixel| pixel.inside_mask)
                .count();
            let evidence = enclosed_fill.len() + inside_fill;
            let candidate = OutlinePaint {
                fill_color: normalized_fill,
                stroke_color: normalized_stroke,
                stroke_width,
                score: u64::from(contrast) * evidence.min(4096) as u64,
            };
            if best.is_none_or(|current: OutlinePaint| candidate.score > current.score) {
                best = Some(candidate);
            }
        }
    }
    best
}

fn reachable_without_cluster(
    assignments: &[usize],
    barrier: usize,
    width: u32,
    height: u32,
) -> Vec<bool> {
    let mut reachable = vec![false; assignments.len()];
    let mut queue = VecDeque::new();
    for x in 0..width {
        push_reachable(
            &mut reachable,
            &mut queue,
            assignments,
            barrier,
            x,
            0,
            width,
        );
        push_reachable(
            &mut reachable,
            &mut queue,
            assignments,
            barrier,
            x,
            height - 1,
            width,
        );
    }
    for y in 0..height {
        push_reachable(
            &mut reachable,
            &mut queue,
            assignments,
            barrier,
            0,
            y,
            width,
        );
        push_reachable(
            &mut reachable,
            &mut queue,
            assignments,
            barrier,
            width - 1,
            y,
            width,
        );
    }
    while let Some((x, y)) = queue.pop_front() {
        if x > 0 {
            push_reachable(
                &mut reachable,
                &mut queue,
                assignments,
                barrier,
                x - 1,
                y,
                width,
            );
        }
        if x + 1 < width {
            push_reachable(
                &mut reachable,
                &mut queue,
                assignments,
                barrier,
                x + 1,
                y,
                width,
            );
        }
        if y > 0 {
            push_reachable(
                &mut reachable,
                &mut queue,
                assignments,
                barrier,
                x,
                y - 1,
                width,
            );
        }
        if y + 1 < height {
            push_reachable(
                &mut reachable,
                &mut queue,
                assignments,
                barrier,
                x,
                y + 1,
                width,
            );
        }
    }
    reachable
}

fn push_reachable(
    reachable: &mut [bool],
    queue: &mut VecDeque<(u32, u32)>,
    assignments: &[usize],
    barrier: usize,
    x: u32,
    y: u32,
    width: u32,
) {
    let index = y as usize * width as usize + x as usize;
    if !reachable[index] && assignments[index] != barrier {
        reachable[index] = true;
        queue.push_back((x, y));
    }
}

fn enclosing_cluster_pixels(
    assignments: &[usize],
    cluster: usize,
    cluster_pixels: &[MaskPixel],
    enclosed_fill: &[MaskPixel],
    width: u32,
    height: u32,
) -> Vec<MaskPixel> {
    let mut selected = vec![false; assignments.len()];
    let mut queue = VecDeque::new();
    for fill in enclosed_fill {
        for y in fill.y.saturating_sub(1)..=(fill.y + 1).min(height - 1) {
            for x in fill.x.saturating_sub(1)..=(fill.x + 1).min(width - 1) {
                let index = y as usize * width as usize + x as usize;
                if assignments[index] == cluster && !selected[index] {
                    selected[index] = true;
                    queue.push_back((x, y));
                }
            }
        }
    }
    while let Some((x, y)) = queue.pop_front() {
        for next_y in y.saturating_sub(1)..=(y + 1).min(height - 1) {
            for next_x in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                let index = next_y as usize * width as usize + next_x as usize;
                if assignments[index] == cluster && !selected[index] {
                    selected[index] = true;
                    queue.push_back((next_x, next_y));
                }
            }
        }
    }
    cluster_pixels
        .iter()
        .copied()
        .filter(|pixel| selected[pixel.y as usize * width as usize + pixel.x as usize])
        .collect()
}

fn cluster_ink_score(cluster: &ColorCluster, background: [u8; 3]) -> u64 {
    let inside = cluster
        .pixels
        .iter()
        .filter(|pixel| pixel.inside_mask)
        .count();
    let evidence = if inside >= 8 {
        inside + cluster.pixels.len()
    } else {
        cluster.pixels.len()
    };
    u64::from(color_distance_squared(cluster.color, background)) * evidence.min(4096) as u64
}

fn representative_ink_color(cluster: &ColorCluster) -> [u8; 3] {
    let inside = cluster
        .pixels
        .iter()
        .copied()
        .filter(|pixel| pixel.inside_mask)
        .collect::<Vec<_>>();
    if inside.len() >= 8 {
        median_pixel_color(&inside)
    } else {
        median_pixel_color(&cluster.pixels)
    }
}

struct ColorCluster {
    color: [u8; 3],
    pixels: Vec<MaskPixel>,
}

fn color_clusters(
    pixels: &[MaskPixel],
    background: [u8; 3],
) -> [ColorCluster; COLOR_CLUSTER_COUNT] {
    let palette = color_palette(pixels);
    let darkest = extreme_palette_color(&palette, true);
    let lightest = extreme_palette_color(&palette, false);
    let distant = distant_palette_color(&palette, &[background, darkest, lightest]);
    let mut centers = [background, darkest, lightest, distant];
    for _ in 0..4 {
        let mut accumulators = [ColorAccumulator::default(); COLOR_CLUSTER_COUNT];
        for entry in &palette {
            let color = entry.color();
            let index = centers
                .iter()
                .enumerate()
                .min_by_key(|(_, center)| color_distance_squared(color, **center))
                .map(|(index, _)| index)
                .unwrap();
            accumulators[index].add(entry);
        }
        for (center, accumulator) in centers.iter_mut().zip(accumulators) {
            if let Some(color) = accumulator.color() {
                *center = color;
            }
        }
    }
    let mut groups: [Vec<MaskPixel>; COLOR_CLUSTER_COUNT] = std::array::from_fn(|_| Vec::new());
    for pixel in pixels {
        let index = centers
            .iter()
            .enumerate()
            .min_by_key(|(_, center)| color_distance_squared(pixel.color, **center))
            .map(|(index, _)| index)
            .unwrap();
        groups[index].push(*pixel);
    }
    std::array::from_fn(|index| ColorCluster {
        color: centers[index],
        pixels: std::mem::take(&mut groups[index]),
    })
}

fn extreme_palette_color(palette: &[ColorBin], darkest: bool) -> [u8; 3] {
    let select = |significant_only: bool| {
        let candidates = palette
            .iter()
            .filter(|bin| !significant_only || bin.count >= MIN_EXTREME_COLOR_PIXELS);
        if darkest {
            candidates.min_by_key(|bin| color_luminance(bin.color()))
        } else {
            candidates.max_by_key(|bin| color_luminance(bin.color()))
        }
    };
    select(true)
        .or_else(|| select(false))
        .map(ColorBin::color)
        .unwrap_or_default()
}

#[derive(Clone, Copy, Default)]
struct ColorBin {
    count: u32,
    sums: [u64; 3],
}

impl ColorBin {
    fn add(&mut self, color: [u8; 3]) {
        self.count += 1;
        for (sum, channel) in self.sums.iter_mut().zip(color) {
            *sum += u64::from(channel);
        }
    }

    fn color(&self) -> [u8; 3] {
        std::array::from_fn(|channel| {
            ((self.sums[channel] + u64::from(self.count / 2)) / u64::from(self.count)) as u8
        })
    }
}

#[derive(Clone, Copy, Default)]
struct ColorAccumulator {
    count: u64,
    sums: [u64; 3],
}

impl ColorAccumulator {
    fn add(&mut self, bin: &ColorBin) {
        self.count += u64::from(bin.count);
        for (sum, value) in self.sums.iter_mut().zip(bin.sums) {
            *sum += value;
        }
    }

    fn color(self) -> Option<[u8; 3]> {
        (self.count != 0).then(|| {
            std::array::from_fn(|channel| {
                ((self.sums[channel] + self.count / 2) / self.count) as u8
            })
        })
    }
}

fn color_palette(pixels: &[MaskPixel]) -> Vec<ColorBin> {
    let mut bins = vec![ColorBin::default(); 16 * 16 * 16];
    for pixel in pixels {
        let [red, green, blue] = pixel.color.map(|channel| usize::from(channel >> 4));
        bins[(red << 8) | (green << 4) | blue].add(pixel.color);
    }
    bins.retain(|bin| bin.count != 0);
    bins
}

fn distant_palette_color(palette: &[ColorBin], centers: &[[u8; 3]]) -> [u8; 3] {
    palette
        .iter()
        .max_by_key(|bin| {
            u64::from(minimum_color_distance(bin.color(), centers)) * u64::from(bin.count.min(64))
        })
        .map(ColorBin::color)
        .unwrap_or_default()
}

fn minimum_color_distance(color: [u8; 3], centers: &[[u8; 3]]) -> u32 {
    centers
        .iter()
        .map(|center| color_distance_squared(color, *center))
        .min()
        .unwrap_or_default()
}

fn median_pixel_color(pixels: &[MaskPixel]) -> [u8; 3] {
    let mut histograms = [[0_u32; 256]; 3];
    for pixel in pixels {
        for (histogram, channel) in histograms.iter_mut().zip(pixel.color) {
            histogram[usize::from(channel)] += 1;
        }
    }
    std::array::from_fn(|channel| histogram_median(&histograms[channel], pixels.len()))
}

fn measured_stroke_width(
    stroke_pixels: &[MaskPixel],
    fill_pixels: &[MaskPixel],
    outside: &[bool],
    width: u32,
    height: u32,
) -> Option<f32> {
    if stroke_pixels.len() < 8 || fill_pixels.len() < 8 {
        return None;
    }
    let mut fill_mask = GrayImage::from_pixel(width, height, Luma([0]));
    for pixel in fill_pixels {
        fill_mask.put_pixel(pixel.x, pixel.y, Luma([u8::MAX]));
    }
    let fill_distances = distance_transform(&fill_mask, Norm::L2);
    let mut histogram = [0_u32; 256];
    let mut count = 0_usize;
    for pixel in stroke_pixels {
        let mut touches_outside = false;
        for y in pixel.y.saturating_sub(1)..=(pixel.y + 1).min(height - 1) {
            for x in pixel.x.saturating_sub(1)..=(pixel.x + 1).min(width - 1) {
                if outside[y as usize * width as usize + x as usize] {
                    touches_outside = true;
                    break;
                }
            }
            if touches_outside {
                break;
            }
        }
        if !touches_outside {
            continue;
        }
        let distance = fill_distances.get_pixel(pixel.x, pixel.y).0[0];
        if distance == 0 {
            continue;
        }
        histogram[usize::from(distance)] += 1;
        count += 1;
    }
    if count < 8 {
        return None;
    }
    let width = histogram_median(&histogram, count);
    (width >= MIN_MEASURED_STROKE_WIDTH).then_some(f32::from(width))
}

fn color_lies_between(candidate: [u8; 3], start: [u8; 3], end: [u8; 3]) -> bool {
    let start = start.map(f64::from);
    let end = end.map(f64::from);
    let candidate = candidate.map(f64::from);
    let direction = std::array::from_fn::<_, 3, _>(|channel| end[channel] - start[channel]);
    let length_squared = direction.iter().map(|value| value * value).sum::<f64>();
    if length_squared <= f64::EPSILON {
        return false;
    }
    let projection = candidate
        .iter()
        .zip(start)
        .zip(direction)
        .map(|((&candidate, start), direction)| (candidate - start) * direction)
        .sum::<f64>()
        / length_squared;
    if !(0.0..=1.0).contains(&projection) {
        return false;
    }
    candidate
        .iter()
        .zip(start)
        .zip(direction)
        .map(|((&candidate, start), direction)| {
            let difference = candidate - (start + direction * projection);
            difference * difference
        })
        .sum::<f64>()
        <= 24.0_f64.powi(2) * 3.0
}

fn median_color(colors: &[[u8; 3]]) -> [u8; 3] {
    let mut histograms = [[0_u32; 256]; 3];
    for color in colors {
        for (histogram, channel) in histograms.iter_mut().zip(*color) {
            histogram[usize::from(channel)] += 1;
        }
    }
    std::array::from_fn(|channel| histogram_median(&histograms[channel], colors.len()))
}

fn color_distance_squared(left: [u8; 3], right: [u8; 3]) -> u32 {
    left.into_iter()
        .zip(right)
        .map(|(left, right)| i32::from(left) - i32::from(right))
        .map(|difference| difference.unsigned_abs().pow(2))
        .sum()
}

fn normalize_text_color(color: [u8; 3]) -> [u8; 3] {
    let luminance = color_luminance(color);
    if luminance <= COLOR_SNAP_DARK_LUMINANCE {
        [0, 0, 0]
    } else if luminance >= COLOR_SNAP_LIGHT_LUMINANCE {
        [u8::MAX; 3]
    } else {
        color
    }
}

fn color_luminance(color: [u8; 3]) -> u32 {
    u32::from(color[0]) * 54 + u32::from(color[1]) * 183 + u32::from(color[2]) * 19
}

fn rectangle_geometry([left, top, right, bottom]: [f32; 4]) -> Geometry {
    Geometry::rectangle(
        f64::from(left),
        f64::from(top),
        f64::from((right - left).max(1.0)),
        f64::from((bottom - top).max(1.0)),
    )
}

fn rotated_rectangle_geometry(
    mask: &KoharuLayoutMask,
    bbox: [f32; 4],
    angle_degrees: f32,
) -> Geometry {
    if angle_degrees.abs() < ANGLE_SNAP_DEGREES || mask.width == 0 || !valid_mask(mask) {
        return rectangle_geometry(bbox);
    }
    let [left, top, right, bottom] = bbox;
    let center_x = f64::from(left + right) * 0.5;
    let center_y = f64::from(top + bottom) * 0.5;
    let (sin, cos) = f64::from(angle_degrees).to_radians().sin_cos();
    // `bbox` is the axis-aligned box of glyphs already tilted by
    // `angle_degrees`, so turning its own width and height by that angle scales
    // the box by cos + sin. The tight oriented box only comes from the mask
    // pixels, each turned back into the text axes the angle names.
    let (mut min_x, mut min_y) = (f64::INFINITY, f64::INFINITY);
    let (mut max_x, mut max_y) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    let mut foreground = 0_usize;
    for (index, value) in mask.pixels.iter().enumerate() {
        if *value == 0 {
            continue;
        }
        foreground += 1;
        let x = f64::from(mask.x + index as u32 % mask.width) + 0.5;
        let y = f64::from(mask.y + index as u32 / mask.width) + 0.5;
        let (dx, dy) = (x - center_x, y - center_y);
        let local_x = dx * cos + dy * sin;
        let local_y = -dx * sin + dy * cos;
        min_x = min_x.min(local_x);
        min_y = min_y.min(local_y);
        max_x = max_x.max(local_x);
        max_y = max_y.max(local_y);
    }
    let width = max_x - min_x;
    let height = max_y - min_y;
    if foreground < 16 || width < 1.0 || height < 1.0 {
        return rectangle_geometry(bbox);
    }
    let local_center_x = (min_x + max_x) * 0.5;
    let local_center_y = (min_y + max_y) * 0.5;
    // `local_center` is measured on the text's own axes, so the offset back to
    // the page has to be turned forward by the same angle the pixels were turned
    // back by. Adding it unrotated moves the box off the glyphs whenever the
    // detected box's center is not the oriented box's center.
    let offset_x = local_center_x * cos - local_center_y * sin;
    let offset_y = local_center_x * sin + local_center_y * cos;
    let center_x = center_x + offset_x;
    let center_y = center_y + offset_y;
    Geometry {
        origin: Origin::User,
        points: [
            (-width * 0.5, -height * 0.5),
            (width * 0.5, -height * 0.5),
            (width * 0.5, height * 0.5),
            (-width * 0.5, height * 0.5),
        ]
        .map(|(x, y)| Point {
            x: center_x + x * cos - y * sin,
            y: center_y + x * sin + y * cos,
        })
        .into(),
    }
}

fn mask_geometry(mask: &KoharuLayoutMask) -> Option<Geometry> {
    let origin = (mask.x, mask.y);
    let mask = GrayImage::from_raw(mask.width, mask.height, mask.pixels.clone())?;
    let mut padded = GrayImage::new(mask.width() + 2, mask.height() + 2);
    image::imageops::replace(&mut padded, &mask, 1, 1);
    let contours = find_contours_with_threshold::<i32>(&padded, 0);
    let contour = contours
        .iter()
        .filter(|contour| contour.border_type == BorderType::Outer)
        .max_by(|left, right| {
            contour_area(&left.points)
                .partial_cmp(&contour_area(&right.points))
                .unwrap_or(Ordering::Equal)
        })?;
    if contour.points.len() < 3 {
        return None;
    }

    let epsilon = (arc_length(&contour.points, true) * 0.001).max(f64::EPSILON);
    let points = approximate_polygon_dp(&contour.points, epsilon, true)
        .into_iter()
        .map(|point| Point {
            x: f64::from(point.x - 1) + f64::from(origin.0),
            y: f64::from(point.y - 1) + f64::from(origin.1),
        })
        .collect::<Vec<_>>();
    (points.len() >= 3).then_some(Geometry {
        origin: Origin::User,
        points,
    })
}

/// The page's text mask: each text detection's mask fitted to its glyphs, so
/// inpainting redraws the lettering and not the paper or art between it, and
/// grown past each block's own glyphs. Onomatopoeia keeps out of it, as a drawn
/// mark of its own is redrawn with the art.
fn text_mask(detections: &[KoharuLayoutDetection], image: &RgbImage, size: ImageSize) -> GrayImage {
    // Fitting and growing one detection is independent of every other, and both
    // steps are pure: `glyph_mask` and `mask_dilation_radius` only read their
    // arguments. `stamp_mask` only ever writes `u8::MAX` into the page mask, so
    // the order the grown masks land in does not change the result, and
    // `par_iter().collect()` keeps the detections' order regardless.
    let grown = detections
        .par_iter()
        .filter(|detection| detection.label == "text")
        .map(|detection| {
            let fitted = glyph_mask(&detection.mask, detection.bbox, image);
            let radius = mask_dilation_radius(detection.bbox, size);
            grown_mask(&fitted, radius, size)
        })
        .collect::<Vec<_>>();
    let mut mask = GrayImage::new(size.width, size.height);
    for detection_mask in grown {
        stamp_mask(&mut mask, &detection_mask, 0, 0);
    }
    mask
}

/// `mask` widened by `radius` on every side, with the canvas it sits on grown
/// by the same amount so the dilation is not cut off at the mask's own edge.
/// Growth past the page is dropped, which is what keeping the canvas inside the
/// page does.
fn grown_mask(mask: &KoharuLayoutMask, radius: u8, size: ImageSize) -> KoharuLayoutMask {
    let grown = u32::from(radius);
    let left = grown.min(mask.x);
    let top = grown.min(mask.y);
    let right = grown.min(size.width.saturating_sub(mask.x.saturating_add(mask.width)));
    let bottom = grown.min(
        size.height
            .saturating_sub(mask.y.saturating_add(mask.height)),
    );
    let mut canvas = GrayImage::new(mask.width + left + right, mask.height + top + bottom);
    for (index, value) in mask.pixels.iter().enumerate() {
        if *value == 0 {
            continue;
        }
        let x = index as u32 % mask.width + left;
        let y = index as u32 / mask.width + top;
        canvas.put_pixel(x, y, Luma([u8::MAX]));
    }
    let dilated = dilate(&canvas, Norm::L2, radius);
    KoharuLayoutMask {
        x: mask.x - left,
        y: mask.y - top,
        width: dilated.width(),
        height: dilated.height(),
        pixels: dilated.into_raw(),
    }
}

/// One detection's text-mask growth: a quarter of the block's shorter side,
/// never more than 10 pixels per 1024 of the page's longer side. Manga
/// Translator UI's `mask_refinement/text_mask_utils.py` sizes this growth from
/// the line's glyph size, so small lettering keeps the art around it while a
/// big sound effect still grows wide; this repository only has block-level
/// boxes, so the box's shorter side stands in for the glyph size. A mask edge
/// that stops at the glyph hands the inpainter the lettering's own outline or
/// casing as the boundary, and it repaints the covered strokes in that colour.
/// The casing is what sets the page term: black lettering drawn on a white
/// sticker casing measures 16 pixels thick at the median and 82 at the widest
/// on a 2048-pixel page, so the growth has to pass that median for the edge to
/// land on the art; the quarter-of-the-short-side bound still keeps small
/// blocks from erasing the art around them.
fn mask_dilation_radius(bbox: [f32; 4], size: ImageSize) -> u8 {
    let page = ((size.width.max(size.height) as f32 / 1024.0) * 10.0).round();
    let short_side = (bbox[2] - bbox[0]).min(bbox[3] - bbox[1]).max(1.0);
    page.min((short_side * 0.25).round()).clamp(1.0, 32.0) as u8
}

async fn write_masks(
    input: &StageInput,
    edit: &mut koharu_scene::Edit,
    page: EntityId,
    image: &RgbImage,
    detections: &[KoharuLayoutDetection],
    size: ImageSize,
) -> Result<()> {
    write_mask(input, edit, page, image, detections, size).await?;
    edit.remove_asset(page, &AssetRole::new("bubble-mask")?)?;
    Ok(())
}

async fn write_mask(
    input: &StageInput,
    edit: &mut koharu_scene::Edit,
    page: EntityId,
    image: &RgbImage,
    detections: &[KoharuLayoutDetection],
    size: ImageSize,
) -> Result<()> {
    let mut mask = text_mask(detections, image, size);
    if let Some(bounds) = input.region {
        preserve_mask_outside_region(input, page, "text-mask", bounds, &mut mask).await?;
    }
    let mut bytes = Cursor::new(Vec::new());
    PngEncoder::new_with_quality(&mut bytes, CompressionType::Fast, FilterType::NoFilter)
        .write_image(
            mask.as_raw(),
            mask.width(),
            mask.height(),
            ExtendedColorType::L8,
        )?;
    edit.set_asset(
        page,
        &AssetRole::new("text-mask")?,
        AssetInput::new(
            Arc::<[u8]>::from(bytes.into_inner()),
            "image/png",
            AssetMetadata {
                width: Some(size.width),
                height: Some(size.height),
                attributes: BTreeMap::new(),
            },
        ),
    )?;
    Ok(())
}

async fn preserve_mask_outside_region(
    input: &StageInput,
    page: EntityId,
    role: &str,
    bounds: crate::Bounds,
    mask: &mut GrayImage,
) -> Result<()> {
    let previous = input
        .images
        .get(&input.scene, page, role)
        .await?
        .map(|image| image.to_luma8());
    if previous
        .as_ref()
        .is_some_and(|image| image.dimensions() != mask.dimensions())
    {
        bail!("existing {role} dimensions do not match page {page}");
    }
    for (x, y, pixel) in mask.enumerate_pixels_mut() {
        if f64::from(x + 1) <= bounds.x
            || f64::from(y + 1) <= bounds.y
            || f64::from(x) >= bounds.x + bounds.width
            || f64::from(y) >= bounds.y + bounds.height
        {
            *pixel = previous
                .as_ref()
                .map_or(Luma([0]), |image| *image.get_pixel(x, y));
        }
    }
    Ok(())
}

fn region_kind(label: &str) -> Result<RegionKind> {
    RegionKind::new(match label {
        "text" => TextRegion::KIND,
        "bubble" => BubbleRegion::KIND,
        "panel" => PanelRegion::KIND,
        _ => "dev.koharu.region.unknown",
    })
    .map_err(Into::into)
}

fn valid_mask(mask: &KoharuLayoutMask) -> bool {
    mask.width
        .checked_mul(mask.height)
        .and_then(|count| usize::try_from(count).ok())
        == Some(mask.pixels.len())
}

fn stamp_mask(target: &mut GrayImage, mask: &KoharuLayoutMask, origin_x: u32, origin_y: u32) {
    if !valid_mask(mask) {
        return;
    }
    for local_y in 0..mask.height {
        let Some(page_y) = mask.y.checked_add(local_y) else {
            continue;
        };
        let Some(target_y) = page_y.checked_sub(origin_y) else {
            continue;
        };
        if target_y >= target.height() {
            continue;
        }
        let row = local_y as usize * mask.width as usize;
        for local_x in 0..mask.width {
            let Some(page_x) = mask.x.checked_add(local_x) else {
                continue;
            };
            let Some(target_x) = page_x.checked_sub(origin_x) else {
                continue;
            };
            if target_x < target.width() && mask.pixels[row + local_x as usize] != 0 {
                target.put_pixel(target_x, target_y, Luma([u8::MAX]));
            }
        }
    }
}

fn intersects([left, top, right, bottom]: [f32; 4], region: crate::Bounds) -> bool {
    left < (region.x + region.width) as f32
        && right > region.x as f32
        && top < (region.y + region.height) as f32
        && bottom > region.y as f32
}

fn sort_by_layout(detections: &mut Vec<KoharuLayoutDetection>) {
    let order = order::sort(detections);
    let mut values = std::mem::take(detections)
        .into_iter()
        .map(Some)
        .collect::<Vec<_>>();
    *detections = order
        .into_iter()
        .map(|index| {
            values[index]
                .take()
                .expect("layout order contains each detection once")
        })
        .collect();
}

fn mask_containment(
    container: &KoharuLayoutMask,
    value: &KoharuLayoutMask,
    bounds: [f32; 4],
) -> f32 {
    if !valid_mask(container) || !valid_mask(value) {
        return 0.0;
    }

    if !bounds.iter().all(|value| value.is_finite()) {
        return 0.0;
    }
    let value_right = value.x.saturating_add(value.width);
    let value_bottom = value.y.saturating_add(value.height);
    let left = bounds[0]
        .floor()
        .max(value.x as f32)
        .min(value_right as f32) as u32;
    let top = bounds[1]
        .floor()
        .max(value.y as f32)
        .min(value_bottom as f32) as u32;
    let right = bounds[2].ceil().max(value.x as f32).min(value_right as f32) as u32;
    let bottom = bounds[3]
        .ceil()
        .max(value.y as f32)
        .min(value_bottom as f32) as u32;
    if left >= right || top >= bottom {
        return 0.0;
    }

    let mut value_area = 0usize;
    let mut intersection = 0usize;
    for y in top..bottom {
        for x in left..right {
            if !value.contains(x, y) {
                continue;
            }
            value_area += 1;
            intersection += usize::from(container.contains(x, y));
        }
    }
    if value_area == 0 {
        0.0
    } else {
        intersection as f32 / value_area as f32
    }
}

#[cfg(test)]
mod tests {
    use image::{GrayImage, Rgb, RgbImage};
    use koharu_ml::koharu_layout_rfdetr_seg_2xl::{
        KoharuLayoutDetection, KoharuLayoutMask, glyph_mask,
    };
    use koharu_scene::{
        At, BubbleRegion, FitsTo, FlowsIn, Geometry, Inside, Origin, PageDraft, RecognizedFrom,
        Session, TextLayout, TextLayoutKind, TextRegion, Typography, WritingMode,
    };

    use super::{
        DIALOGUE_MASK_CONTAINMENT_THRESHOLD, DetectedRegion, DetectedText, DetectionModel,
        ImageSize, KoharuLayoutRFDetrSeg2XLConfig, MaskPixel, PageRegions, Processor, RegionOutput,
        StageInput, StageProcessor, color_palette, generation, infer_typography,
        link_dialogue_regions, mask_containment, mask_dilation_radius, mask_geometry,
        normalize_text_color, remove_previous_regions, restore_dialogue_regions,
        rotated_rectangle_geometry, stamp_mask, text_mask, write_region,
    };

    #[test]
    fn out_of_range_thresholds_fall_back_to_the_model_defaults() {
        let processor = Processor::new(
            DetectionModel::KoharuLayoutRFDetrSeg2XL(KoharuLayoutRFDetrSeg2XLConfig {
                text_threshold: Some(15.0),
                onomatopoeia_threshold: Some(f32::NAN),
                bubble_threshold: Some(f32::NAN),
                panel_threshold: Some(0.55),
            }),
            koharu_ml::Device::cpu(),
        );

        let DetectionModel::KoharuLayoutRFDetrSeg2XL(settings) = &processor.config;
        assert_eq!(settings.text_threshold, None);
        assert_eq!(settings.onomatopoeia_threshold, None);
        assert_eq!(settings.bubble_threshold, None);
        assert_eq!(settings.panel_threshold, Some(0.55));
    }

    #[tokio::test]
    async fn detection_skips_a_page_with_existing_text() {
        let mut session = Session::memory().await.unwrap();
        let mut page = None;
        let patch = session
            .snapshot()
            .patch(|edit| {
                let id = edit.add_page(PageDraft::new("page", 100.0, 100.0), At::End)?;
                edit.add_analysis_region::<TextRegion>(
                    id,
                    At::End,
                    &Geometry::rectangle(10.0, 10.0, 20.0, 20.0),
                    None,
                )?;
                page = Some(id);
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(patch).await.unwrap().snapshot;
        let page = page.unwrap();
        let input = StageInput::new(
            snapshot,
            page,
            None,
            None,
            std::sync::Arc::new(crate::ImageCache::default()),
            None,
            koharu_translator::ProviderSecrets::default(),
        );
        let processor = Processor::new(
            DetectionModel::KoharuLayoutRFDetrSeg2XL(KoharuLayoutRFDetrSeg2XLConfig::default()),
            koharu_ml::Device::cpu(),
        );

        assert!(processor.skip(&input).unwrap());

        // Rerunning one region replaces the detection there, so the existing
        // text region is the reason to run rather than the reason to skip.
        let region = StageInput::new(
            input.scene.clone(),
            page,
            None,
            Some(crate::Bounds {
                x: 0.0,
                y: 0.0,
                width: 50.0,
                height: 50.0,
            }),
            std::sync::Arc::new(crate::ImageCache::default()),
            None,
            koharu_translator::ProviderSecrets::default(),
        );
        assert!(!processor.skip(&region).unwrap());
    }

    /// A page with one bubble spanning the scope, one detected text block
    /// inside the scope and one outside it. Both blocks flow in the bubble and
    /// both contents were recognized from their own text region.
    async fn regional_rerun_fixture() -> (
        Session,
        koharu_scene::Snapshot,
        koharu_scene::EntityId,
        RerunIds,
    ) {
        let generation = generation(super::PRODUCER, super::MODEL_ID).unwrap();
        let mut session = Session::memory().await.unwrap();
        let mut page = None;
        let patch = session
            .snapshot()
            .patch(|edit| {
                page = Some(edit.add_page(PageDraft::new("page", 200.0, 200.0), At::End)?);
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(patch).await.unwrap().snapshot;
        let page = page.unwrap();

        let mut edit = snapshot.edit_as(generation.clone());
        let bubble = edit
            .add_analysis_region::<BubbleRegion>(
                page,
                At::End,
                &Geometry::rectangle(10.0, 10.0, 180.0, 180.0),
                None,
            )
            .unwrap();
        let inside_region = edit
            .add_analysis_region::<TextRegion>(
                page,
                At::End,
                &Geometry::rectangle(20.0, 20.0, 30.0, 30.0),
                None,
            )
            .unwrap();
        let outside_region = edit
            .add_analysis_region::<TextRegion>(
                page,
                At::End,
                &Geometry::rectangle(120.0, 120.0, 30.0, 30.0),
                None,
            )
            .unwrap();
        edit.relate::<Inside>(inside_region, bubble).unwrap();
        edit.relate::<Inside>(outside_region, bubble).unwrap();
        let text = |edit: &mut koharu_scene::Edit, region| {
            let content = edit.add_text_content(page, At::End).unwrap();
            let layer = edit
                .add_text_layer(
                    page,
                    At::End,
                    content,
                    &TextLayout {
                        origin: Origin::Generated(generation.clone()),
                        kind: TextLayoutKind::Paragraph,
                        angle_degrees: None,
                    },
                )
                .unwrap();
            edit.relate::<RecognizedFrom>(content, region).unwrap();
            edit.relate::<FlowsIn>(layer, bubble).unwrap();
            (content, layer)
        };
        let (inside_content, inside_layer) = text(&mut edit, inside_region);
        let (outside_content, outside_layer) = text(&mut edit, outside_region);
        let ids = RerunIds {
            bubble,
            inside_region,
            inside_content,
            inside_layer,
            outside_region,
            outside_content,
            outside_layer,
        };
        let snapshot = session
            .commit(edit.finish().unwrap())
            .await
            .unwrap()
            .snapshot;
        (session, snapshot, page, ids)
    }

    struct RerunIds {
        bubble: koharu_scene::EntityId,
        inside_region: koharu_scene::EntityId,
        inside_content: koharu_scene::EntityId,
        inside_layer: koharu_scene::EntityId,
        outside_region: koharu_scene::EntityId,
        outside_content: koharu_scene::EntityId,
        outside_layer: koharu_scene::EntityId,
    }

    /// Re-detecting a region replaces the bubble that overlaps it. Text blocks
    /// outside the region keep their bubble association on the newly detected
    /// bubble, and the text the removed regions detected is gone rather than
    /// left behind as an orphan.
    #[tokio::test]
    async fn regional_rerun_keeps_outside_dialogue_and_removes_orphaned_text() {
        let (mut session, snapshot, page, ids) = regional_rerun_fixture().await;
        let generation = generation(super::PRODUCER, super::MODEL_ID).unwrap();
        let input = StageInput::new(
            snapshot.clone(),
            page,
            None,
            Some(crate::Bounds {
                x: 0.0,
                y: 0.0,
                width: 80.0,
                height: 80.0,
            }),
            std::sync::Arc::new(crate::ImageCache::default()),
            None,
            koharu_translator::ProviderSecrets::default(),
        );
        let mut edit = snapshot.edit_as(generation.clone());
        edit.observe_subtree(page).unwrap();
        let detached = remove_previous_regions(&input, &mut edit, &generation).unwrap();

        // The new detection re-finds the same bubble over the whole page.
        let new_bubble = edit
            .add_analysis_region::<BubbleRegion>(
                page,
                At::End,
                &Geometry::rectangle(10.0, 10.0, 180.0, 180.0),
                None,
            )
            .unwrap();
        let bubble_mask = KoharuLayoutMask {
            x: 0,
            y: 0,
            width: 200,
            height: 200,
            pixels: vec![u8::MAX; 200 * 200],
        };
        let regions = PageRegions {
            bubbles: vec![DetectedRegion {
                entity: new_bubble,
                mask: &bubble_mask,
                area: 200 * 200,
            }],
            texts: Vec::new(),
        };
        link_dialogue_regions(&mut edit, &regions, &generation).unwrap();
        restore_dialogue_regions(&mut edit, &regions.bubbles, &detached).unwrap();
        let snapshot = session
            .commit(edit.finish().unwrap())
            .await
            .unwrap()
            .snapshot;

        assert!(
            snapshot.entity(ids.inside_region).is_err(),
            "the replaced text region is removed"
        );
        assert!(
            snapshot.entity(ids.inside_content).is_err(),
            "the replaced region's content is not left orphaned"
        );
        assert!(
            snapshot.entity(ids.inside_layer).is_err(),
            "the replaced region's layer is not left orphaned"
        );
        assert!(snapshot.entity(ids.outside_content).is_ok());
        assert_eq!(
            snapshot
                .relation_from::<FlowsIn>(ids.outside_layer)
                .unwrap()
                .unwrap()
                .value()
                .target,
            new_bubble,
            "text outside the region keeps a bubble association"
        );
        let inside = snapshot
            .relations_from_as::<Inside>(ids.outside_region)
            .next()
            .expect("the text region outside the region keeps a bubble association");
        assert_eq!(inside.value().target, new_bubble);
        assert!(snapshot.entity(ids.bubble).is_err());
    }
    #[tokio::test]
    async fn joined_text_uses_balloon_flow_semantics() {
        let mut session = Session::memory().await.unwrap();
        let bubble_mask = KoharuLayoutMask {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
            pixels: vec![u8::MAX],
        };
        let text_mask = bubble_mask.clone();
        let generation = generation(super::PRODUCER, super::MODEL_ID).unwrap();
        let mut ids = None;
        let patch = session
            .snapshot()
            .patch(|edit| {
                let page = edit.add_page(PageDraft::new("page", 100.0, 100.0), At::End)?;
                let bubble = edit.add_analysis_region::<BubbleRegion>(
                    page,
                    At::End,
                    &Geometry::rectangle(10.0, 10.0, 80.0, 80.0),
                    None,
                )?;
                let region = edit.add_analysis_region::<TextRegion>(
                    page,
                    At::End,
                    &Geometry::rectangle(30.0, 30.0, 20.0, 20.0),
                    None,
                )?;
                let content = edit.add_text_content(page, At::End)?;
                let layer = edit.add_text_layer(
                    page,
                    At::End,
                    content,
                    &TextLayout {
                        origin: Origin::User,
                        kind: TextLayoutKind::Paragraph,
                        angle_degrees: None,
                    },
                )?;
                link_dialogue_regions(
                    edit,
                    &PageRegions {
                        bubbles: vec![DetectedRegion {
                            entity: bubble,
                            mask: &bubble_mask,
                            area: 1,
                        }],
                        texts: vec![DetectedText {
                            entity: region,
                            mask: &text_mask,
                            bounds: [0.0, 0.0, 1.0, 1.0],
                            content,
                            layer,
                        }],
                    },
                    &generation,
                )
                .unwrap();
                ids = Some((bubble, region, layer));
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(patch).await.unwrap().snapshot;
        let (bubble, region, layer) = ids.unwrap();

        assert_eq!(
            snapshot
                .relation_from::<FlowsIn>(layer)
                .unwrap()
                .unwrap()
                .value()
                .target,
            bubble
        );
        assert!(snapshot.relation_from::<FitsTo>(layer).unwrap().is_none());
        assert_eq!(
            snapshot
                .relations_from_as::<Inside>(region)
                .next()
                .unwrap()
                .value()
                .target,
            bubble
        );
    }

    #[test]
    fn bubble_geometry_follows_the_instance_mask_polygon() {
        let width = 9;
        let height = 9;
        let mut pixels = vec![0; width * height];
        for y in 0..height {
            for x in 0..width {
                if x.abs_diff(4) + y.abs_diff(4) <= 4 {
                    pixels[y * width + x] = u8::MAX;
                }
            }
        }

        let geometry = mask_geometry(&KoharuLayoutMask {
            x: 10,
            y: 20,
            width: width as u32,
            height: height as u32,
            pixels,
        })
        .unwrap();

        assert!(geometry.points.len() >= 4);
        assert!(
            geometry
                .points
                .iter()
                .all(|point| !(point.x == 10.0 && point.y == 20.0))
        );
        assert!(
            geometry
                .points
                .iter()
                .any(|point| point.x == 14.0 && point.y == 20.0)
        );
    }

    fn masked_text(
        local_width: f64,
        local_height: f64,
        angle_degrees: f64,
        color: [u8; 3],
    ) -> (RgbImage, KoharuLayoutDetection) {
        let width = 96;
        let height = 96;
        let center_x = f64::from(width) * 0.5;
        let center_y = f64::from(height) * 0.5;
        let (sin, cos) = angle_degrees.to_radians().sin_cos();
        let mut image = RgbImage::from_pixel(width, height, Rgb([200, 180, 160]));
        let mut pixels = vec![0; width as usize * height as usize];
        for y in 0..height {
            for x in 0..width {
                let dx = f64::from(x) + 0.5 - center_x;
                let dy = f64::from(y) + 0.5 - center_y;
                let local_x = dx * cos + dy * sin;
                let local_y = -dx * sin + dy * cos;
                if local_x.abs() <= local_width * 0.5 && local_y.abs() <= local_height * 0.5 {
                    pixels[y as usize * width as usize + x as usize] = u8::MAX;
                    image.put_pixel(x, y, Rgb(color));
                }
            }
        }
        (
            image,
            KoharuLayoutDetection {
                label_id: 0,
                label: "text".to_owned(),
                score: 1.0,
                bbox: [0.0, 0.0, width as f32, height as f32],
                area: pixels.iter().filter(|value| **value != 0).count() as u32,
                mask: KoharuLayoutMask {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    pixels,
                },
            },
        )
    }

    fn outlined_text(
        stroke_width: u32,
        fill: [u8; 3],
        stroke: [u8; 3],
    ) -> (RgbImage, KoharuLayoutDetection) {
        outlined_text_on_background(stroke_width, fill, stroke, [16, 24, 88])
    }

    fn outlined_text_on_background(
        stroke_width: u32,
        fill: [u8; 3],
        stroke: [u8; 3],
        background: [u8; 3],
    ) -> (RgbImage, KoharuLayoutDetection) {
        let width = 96;
        let height = 96;
        let [left, top, right, bottom] = [20, 38, 76, 58];
        let mut image = RgbImage::from_pixel(width, height, Rgb(background));
        let mut pixels = vec![0; width as usize * height as usize];
        for y in top..bottom {
            for x in left..right {
                pixels[y as usize * width as usize + x as usize] = u8::MAX;
                let is_fill = x >= left + stroke_width
                    && x < right - stroke_width
                    && y >= top + stroke_width
                    && y < bottom - stroke_width;
                image.put_pixel(x, y, if is_fill { Rgb(fill) } else { Rgb(stroke) });
            }
        }
        (
            image,
            KoharuLayoutDetection {
                label_id: 0,
                label: "text".to_owned(),
                score: 1.0,
                bbox: [left as f32, top as f32, right as f32, bottom as f32],
                area: pixels.iter().filter(|value| **value != 0).count() as u32,
                mask: KoharuLayoutMask {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    pixels,
                },
            },
        )
    }

    fn region_masked_text(fill: [u8; 3], background: [u8; 3]) -> (RgbImage, KoharuLayoutDetection) {
        let width = 96;
        let height = 96;
        let [left, top, right, bottom] = [20, 20, 76, 76];
        let mut image = RgbImage::from_pixel(width, height, Rgb(background));
        let mut pixels = vec![0; width as usize * height as usize];
        for y in top..bottom {
            for x in left..right {
                pixels[y as usize * width as usize + x as usize] = u8::MAX;
            }
        }
        for x in [27, 35, 43, 51, 59, 67] {
            for y in 28..68 {
                for ink_x in x..x + 3 {
                    image.put_pixel(ink_x, y, Rgb(fill));
                }
            }
        }
        (
            image,
            KoharuLayoutDetection {
                label_id: 0,
                label: "text".to_owned(),
                score: 1.0,
                bbox: [left as f32, top as f32, right as f32, bottom as f32],
                area: pixels.iter().filter(|value| **value != 0).count() as u32,
                mask: KoharuLayoutMask {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    pixels,
                },
            },
        )
    }

    fn outlined_text_on_textured_background() -> (RgbImage, KoharuLayoutDetection) {
        let width = 96;
        let height = 96;
        let [left, top, right, bottom] = [20, 20, 76, 76];
        let mut image = RgbImage::from_pixel(width, height, Rgb([24, 32, 96]));
        let mut pixels = vec![0; width as usize * height as usize];
        for y in top..bottom {
            for x in left..right {
                pixels[y as usize * width as usize + x as usize] = u8::MAX;
                let background = match (x / 7 + y / 5) % 3 {
                    0 => [0, 0, 0],
                    1 => [38, 48, 128],
                    _ => [24, 32, 96],
                };
                image.put_pixel(x, y, Rgb(background));
            }
        }
        for glyph_left in [26, 38, 50, 62] {
            for y in 28..68 {
                for x in glyph_left..glyph_left + 9 {
                    let is_fill =
                        x >= glyph_left + 3 && x < glyph_left + 6 && (31..65).contains(&y);
                    image.put_pixel(
                        x,
                        y,
                        if is_fill {
                            Rgb([0, 0, 0])
                        } else {
                            Rgb([255, 255, 255])
                        },
                    );
                }
            }
        }
        (
            image,
            KoharuLayoutDetection {
                label_id: 0,
                label: "text".to_owned(),
                score: 1.0,
                bbox: [left as f32, top as f32, right as f32, bottom as f32],
                area: pixels.iter().filter(|value| **value != 0).count() as u32,
                mask: KoharuLayoutMask {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    pixels,
                },
            },
        )
    }

    #[tokio::test]
    async fn detected_typography_preserves_the_measured_outline() {
        let mut session = Session::memory().await.unwrap();
        let mut page = None;
        let create = session
            .snapshot()
            .patch(|edit| {
                page = Some(edit.add_page(PageDraft::new("page", 96.0, 96.0), At::End)?);
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(create).await.unwrap().snapshot;
        let page = page.unwrap();
        let (image, detection) = outlined_text(3, [0, 0, 0], [255, 255, 255]);
        let inferred = infer_typography(&image, &detection);
        let generation = generation(super::PRODUCER, super::MODEL_ID).unwrap();
        let mut layer = None;
        let patch = snapshot
            .patch(|edit| {
                let output = write_region(edit, page, &detection, inferred, &generation).unwrap();
                let RegionOutput::Text(text) = output else {
                    panic!("expected a text region");
                };
                layer = Some(text.layer);
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(patch).await.unwrap().snapshot;
        let typography = snapshot
            .component::<Typography>(layer.unwrap())
            .unwrap()
            .unwrap();

        assert_eq!(typography.color, Some([0, 0, 0, 255]));
        assert_eq!(typography.stroke_color, Some([255, 255, 255, 255]));
        assert_eq!(typography.stroke_width, Some(3.0));
    }

    /// A white glyph on skin, outlined in dark, with the detection's mask
    /// covering only the glyph.
    fn outlined_glyph() -> (RgbImage, KoharuLayoutDetection) {
        let (width, height) = (200, 200);
        let outline_width = 6;
        let [left, top, right, bottom] = [80, 80, 120, 120];
        let margin = 2;
        let mut image = RgbImage::from_pixel(width, height, Rgb([245, 200, 180]));
        for y in top - outline_width..bottom + outline_width {
            for x in left - outline_width..right + outline_width {
                let glyph = (left..right).contains(&x) && (top..bottom).contains(&y);
                image.put_pixel(
                    x,
                    y,
                    if glyph {
                        Rgb([255, 255, 255])
                    } else {
                        Rgb([40, 32, 30])
                    },
                );
            }
        }
        let mut pixels = vec![0; (width * height) as usize];
        for y in top - margin..bottom + margin {
            for x in left - margin..right + margin {
                pixels[(y * width + x) as usize] = u8::MAX;
            }
        }
        (
            image,
            KoharuLayoutDetection {
                label_id: 0,
                label: "text".to_owned(),
                score: 1.0,
                bbox: [left as f32, top as f32, right as f32, bottom as f32],
                area: pixels.iter().filter(|value| **value != 0).count() as u32,
                mask: KoharuLayoutMask {
                    x: 0,
                    y: 0,
                    width,
                    height,
                    pixels,
                },
            },
        )
    }

    #[test]
    fn text_mask_grows_past_the_glyph_into_the_outline() {
        let (image, detection) = outlined_glyph();
        let size = ImageSize {
            width: 200,
            height: 200,
        };
        let radius = mask_dilation_radius(detection.bbox, size);
        let fitted = glyph_mask(&detection.mask, detection.bbox, &image);
        let mut fitted_page = GrayImage::new(size.width, size.height);
        stamp_mask(&mut fitted_page, &fitted, 0, 0);

        let mask = text_mask(std::slice::from_ref(&detection), &image, size);

        assert_eq!(
            mask.get_pixel(100, 100).0[0],
            u8::MAX,
            "the glyph's own pixels stay masked"
        );
        // Two scans through the glyph's middle, one across and one down, each
        // ending `radius` pixels further out than the mask fitted to the glyph.
        let extent = |image: &GrayImage, across: bool| {
            let scan = if across {
                image.width()
            } else {
                image.height()
            };
            let covered = (0..scan)
                .filter(|step| {
                    let (x, y) = if across { (*step, 100) } else { (100, *step) };
                    image.get_pixel(x, y).0[0] != 0
                })
                .collect::<Vec<_>>();
            let first = covered.first().copied().expect("the glyph is masked");
            let last = covered.last().copied().expect("the glyph is masked");
            (first, last)
        };
        for across in [true, false] {
            let (fitted_first, fitted_last) = extent(&fitted_page, across);
            let (first, last) = extent(&mask, across);
            let axis = if across { "across" } else { "down" };
            assert_eq!(
                first,
                fitted_first - u32::from(radius),
                "the mask stops at the glyph on the {axis} side"
            );
            assert_eq!(
                last,
                fitted_last + u32::from(radius),
                "the mask stops at the glyph on the {axis} side"
            );
        }
        for y in 0..20 {
            for x in 0..20 {
                assert_eq!(
                    mask.get_pixel(x, y).0[0],
                    0,
                    "the mask stays around the glyph at ({x}, {y})"
                );
            }
        }
    }

    /// A solid 200 x 30 bar tilted by 30 degrees, its axis-aligned box, and the
    /// mask the model would hand over for it.
    fn tilted_bar() -> (KoharuLayoutMask, [f32; 4]) {
        const PAGE: u32 = 400;
        let (length, thickness) = (200.0_f64, 30.0_f64);
        let angle_degrees = 30.0_f64;
        let (center_x, center_y) = (200.0_f64, 200.0_f64);
        let (sin, cos) = angle_degrees.to_radians().sin_cos();
        let mut pixels = vec![0; (PAGE * PAGE) as usize];
        let (mut left, mut top, mut right, mut bottom) = (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        );
        for y in 0..PAGE {
            for x in 0..PAGE {
                let (dx, dy) = (f64::from(x) + 0.5 - center_x, f64::from(y) + 0.5 - center_y);
                let local_x = dx * cos + dy * sin;
                let local_y = -dx * sin + dy * cos;
                if local_x.abs() <= length * 0.5 && local_y.abs() <= thickness * 0.5 {
                    pixels[(y * PAGE + x) as usize] = u8::MAX;
                    left = left.min(f64::from(x));
                    top = top.min(f64::from(y));
                    right = right.max(f64::from(x) + 1.0);
                    bottom = bottom.max(f64::from(y) + 1.0);
                }
            }
        }
        (
            KoharuLayoutMask {
                x: 0,
                y: 0,
                width: PAGE,
                height: PAGE,
                pixels,
            },
            [left as f32, top as f32, right as f32, bottom as f32],
        )
    }

    /// The detection box is the bar's axis-aligned bounds, so rotating those
    /// bounds by the bar's own angle would inflate the box by cos + sin; the
    /// oriented box has to come from the mask pixels and land back on the
    /// bar's real edges.
    #[test]
    fn tilted_text_gets_a_tight_oriented_box() {
        let (mask, bbox) = tilted_bar();
        let geometry = rotated_rectangle_geometry(&mask, bbox, 30.0);
        let points = &geometry.points;
        assert_eq!(points.len(), 4);
        let side =
            |a: usize, b: usize| (points[b].x - points[a].x).hypot(points[b].y - points[a].y);
        let (length, thickness) = (side(0, 1), side(1, 2));
        assert!(
            (length - 200.0).abs() <= 200.0 * 0.05,
            "the long side follows the bar: {length}"
        );
        assert!(
            (thickness - 30.0).abs() <= 30.0 * 0.05,
            "the short side follows the bar: {thickness}"
        );
        let angle = (points[1].y - points[0].y)
            .atan2(points[1].x - points[0].x)
            .to_degrees();
        assert!(
            (angle - 30.0).abs() <= 1.0,
            "the box keeps the bar's tilt: {angle}"
        );
    }

    /// A solid bar tilted by 30 degrees whose glyphs sit off the bounding box's
    /// center. The oriented box's local center is measured on the bar's own
    /// axes, so placing it has to turn that offset forward; adding it unrotated
    /// moves the box away from the glyphs.
    #[test]
    fn tilted_text_box_restores_its_local_center_offset() {
        const PAGE: u32 = 400;
        let (length, thickness) = (200.0_f64, 30.0_f64);
        let angle_degrees = 30.0_f64;
        let (center_x, center_y) = (200.0_f64, 200.0_f64);
        let (sin, cos) = angle_degrees.to_radians().sin_cos();
        // Local extent: centered along the bar, but only on one side of the
        // bounding box center across it.
        let (local_left, local_right) = (-length * 0.5, length * 0.5);
        let (local_top, local_bottom) = (0.0, thickness);
        let mut pixels = vec![0; (PAGE * PAGE) as usize];
        let (mut left, mut top, mut right, mut bottom) = (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        );
        for y in 0..PAGE {
            for x in 0..PAGE {
                let (dx, dy) = (f64::from(x) + 0.5 - center_x, f64::from(y) + 0.5 - center_y);
                let local_x = dx * cos + dy * sin;
                let local_y = -dx * sin + dy * cos;
                if (local_left..=local_right).contains(&local_x)
                    && (local_top..=local_bottom).contains(&local_y)
                {
                    pixels[(y * PAGE + x) as usize] = u8::MAX;
                    left = left.min(f64::from(x));
                    top = top.min(f64::from(y));
                    right = right.max(f64::from(x) + 1.0);
                    bottom = bottom.max(f64::from(y) + 1.0);
                }
            }
        }
        let mask = KoharuLayoutMask {
            x: 0,
            y: 0,
            width: PAGE,
            height: PAGE,
            pixels,
        };
        let bbox = [left as f32, top as f32, right as f32, bottom as f32];

        let geometry = rotated_rectangle_geometry(&mask, bbox, 30.0);
        let points = &geometry.points;
        assert_eq!(points.len(), 4);
        let center = (
            points.iter().map(|point| point.x).sum::<f64>() / 4.0,
            points.iter().map(|point| point.y).sum::<f64>() / 4.0,
        );
        // The bar's own center is its local center turned forward onto the page.
        let local_center = (0.0, (local_top + local_bottom) * 0.5);
        let expected = (
            center_x + local_center.0 * cos - local_center.1 * sin,
            center_y + local_center.0 * sin + local_center.1 * cos,
        );
        assert!(
            (center.0 - expected.0).abs() <= 1.0 && (center.1 - expected.1).abs() <= 1.0,
            "the oriented box keeps the glyphs' local offset: {center:?} vs {expected:?}"
        );
    }

    #[test]
    fn mask_dilation_radius_follows_the_glyph_size() {
        let size = ImageSize {
            width: 2048,
            height: 2048,
        };
        let small = mask_dilation_radius([100.0, 100.0, 140.0, 140.0], size);
        let large = mask_dilation_radius([100.0, 100.0, 300.0, 300.0], size);

        assert!(
            small < large,
            "a small block grows less than a large one: {small} < {large}"
        );
    }

    #[test]
    fn text_mask_excludes_onomatopoeia() {
        // A dark glyph at the left, which the text detection covers, and a
        // second one at the right, which an onomatopoeia detection covers.
        let mut page = RgbImage::from_pixel(16, 8, Rgb([255, 255, 255]));
        let glyph = |page: &mut RgbImage, left: u32| {
            for y in 2..6 {
                for x in left..left + 4 {
                    page.put_pixel(x, y, Rgb([0, 0, 0]));
                }
            }
        };
        glyph(&mut page, 2);
        glyph(&mut page, 10);
        let detection = |label: &str, left: u32| KoharuLayoutDetection {
            label_id: 0,
            label: label.to_owned(),
            score: 1.0,
            bbox: [left as f32, 2.0, left as f32 + 4.0, 6.0],
            area: 16,
            mask: KoharuLayoutMask {
                x: left,
                y: 2,
                width: 4,
                height: 4,
                pixels: vec![u8::MAX; 16],
            },
        };
        let detections = vec![
            detection("bubble", 0),
            detection("onomatopoeia", 10),
            detection("text", 2),
        ];

        let mask = text_mask(
            &detections,
            &page,
            ImageSize {
                width: 16,
                height: 8,
            },
        );

        assert_eq!(mask.get_pixel(3, 3).0[0], u8::MAX);
        assert_eq!(mask.get_pixel(11, 3).0[0], 0);
    }

    #[test]
    fn bubble_membership_uses_detected_ink_instead_of_text_box_corners() {
        let mask = |pixels| KoharuLayoutMask {
            x: 0,
            y: 0,
            width: 5,
            height: 5,
            pixels,
        };
        let bubble = mask(vec![
            0, 0, 1, 0, 0, //
            0, 1, 1, 1, 0, //
            1, 1, 1, 1, 1, //
            0, 1, 1, 1, 0, //
            0, 0, 1, 0, 0,
        ]);
        let dialogue = mask(vec![
            0, 0, 0, 0, 0, //
            0, 0, 1, 0, 0, //
            0, 1, 0, 1, 0, //
            0, 0, 1, 0, 0, //
            0, 0, 0, 0, 0,
        ]);
        let crossing = mask(vec![
            0, 0, 0, 0, 0, //
            0, 0, 0, 0, 0, //
            0, 0, 0, 1, 1, //
            0, 0, 0, 1, 1, //
            0, 0, 0, 1, 1,
        ]);

        let bounds = [0.0, 0.0, 5.0, 5.0];
        assert_eq!(mask_containment(&bubble, &dialogue, bounds), 1.0);
        assert!(mask_containment(&bubble, &crossing, bounds) < DIALOGUE_MASK_CONTAINMENT_THRESHOLD);
    }

    #[test]
    fn mask_containment_accepts_independent_local_extents() {
        let valid = KoharuLayoutMask {
            x: 5,
            y: 5,
            width: 2,
            height: 2,
            pixels: vec![1; 4],
        };
        let malformed = KoharuLayoutMask {
            x: 5,
            y: 5,
            width: 2,
            height: 2,
            pixels: vec![1; 3],
        };
        let different_size = KoharuLayoutMask {
            x: 5,
            y: 5,
            width: 1,
            height: 1,
            pixels: vec![1],
        };

        let bounds = [5.0, 5.0, 7.0, 7.0];
        assert_eq!(mask_containment(&valid, &malformed, bounds), 0.0);
        assert_eq!(mask_containment(&valid, &different_size, bounds), 1.0);
    }
    #[test]
    fn typography_comes_from_horizontal_text_mask() {
        let (image, detection) = masked_text(52.0, 12.0, 12.0, [24, 80, 160]);

        let inferred = infer_typography(&image, &detection).unwrap();

        assert!((inferred.angle_degrees - 12.0).abs() < 1.0);
        assert_eq!(inferred.color, [24, 80, 160]);
        assert_eq!(inferred.stroke_color, None);
        assert_eq!(inferred.stroke_width, None);
        assert_eq!(inferred.writing_mode, WritingMode::Horizontal);
    }

    #[test]
    fn vertical_text_angle_is_relative_to_upright_vertical() {
        let (image, detection) = masked_text(12.0, 52.0, 9.0, [120, 80, 40]);

        let inferred = infer_typography(&image, &detection).unwrap();

        assert!((inferred.angle_degrees - 9.0).abs() < 1.0);
        assert_eq!(inferred.writing_mode, WritingMode::Vertical);
    }

    #[test]
    fn tall_multiline_mask_uses_text_lines_instead_of_block_aspect() {
        let width = 96;
        let height = 96;
        let angle_degrees = 8.0_f64;
        let (sin, cos) = angle_degrees.to_radians().sin_cos();
        let mut image = RgbImage::from_pixel(width, height, Rgb([240, 240, 240]));
        let mut pixels = vec![0; width as usize * height as usize];
        for y in 0..height {
            for x in 0..width {
                let dx = f64::from(x) + 0.5 - f64::from(width) * 0.5;
                let dy = f64::from(y) + 0.5 - f64::from(height) * 0.5;
                let local_x = dx * cos + dy * sin;
                let local_y = -dx * sin + dy * cos;
                let inside = [-24.0, 0.0, 24.0]
                    .into_iter()
                    .any(|line_y| local_x.abs() <= 15.0 && (local_y - line_y).abs() <= 2.0);
                if inside {
                    pixels[y as usize * width as usize + x as usize] = u8::MAX;
                    image.put_pixel(x, y, Rgb([8, 8, 8]));
                }
            }
        }
        let detection = KoharuLayoutDetection {
            label_id: 0,
            label: "text".to_owned(),
            score: 1.0,
            bbox: [0.0, 0.0, width as f32, height as f32],
            area: pixels.iter().filter(|value| **value != 0).count() as u32,
            mask: KoharuLayoutMask {
                x: 0,
                y: 0,
                width,
                height,
                pixels,
            },
        };

        let inferred = infer_typography(&image, &detection).unwrap();

        assert_eq!(inferred.writing_mode, WritingMode::Horizontal);
        assert!((inferred.angle_degrees - 8.0).abs() < 1.0);
    }

    #[test]
    fn antialiased_dark_text_uses_the_high_contrast_core() {
        let (mut image, detection) = masked_text(52.0, 12.0, 0.0, [96, 94, 92]);
        for (index, &mask) in detection.mask.pixels.iter().enumerate() {
            if mask != 0 && index.is_multiple_of(3) {
                let x = index as u32 % image.width();
                let y = index as u32 / image.width();
                image.put_pixel(x, y, Rgb([8, 9, 7]));
            }
        }

        let inferred = infer_typography(&image, &detection).unwrap();

        assert_eq!(inferred.color, [0, 0, 0]);
    }

    #[test]
    fn text_colors_snap_only_at_luminance_extremes() {
        assert_eq!(normalize_text_color([20, 31, 24]), [0, 0, 0]);
        assert_eq!(normalize_text_color([230, 240, 250]), [255, 255, 255]);
        assert_eq!(normalize_text_color([255, 0, 0]), [0, 0, 0]);
        assert_eq!(normalize_text_color([0, 255, 0]), [0, 255, 0]);
        assert_eq!(normalize_text_color([20, 115, 235]), [20, 115, 235]);
        assert_eq!(normalize_text_color([40, 70, 40]), [0, 0, 0]);
    }

    #[test]
    fn outlined_text_uses_the_deep_fill_and_measures_the_border() {
        for stroke_width in [2, 3, 5] {
            let (image, detection) = outlined_text(stroke_width, [0, 0, 0], [255, 255, 255]);

            let inferred = infer_typography(&image, &detection).unwrap();

            assert_eq!(inferred.color, [0, 0, 0]);
            assert_eq!(inferred.stroke_color, Some([255, 255, 255]));
            assert_eq!(inferred.stroke_width, Some(stroke_width as f32));
        }
    }

    #[test]
    fn outlined_text_roles_do_not_flip_with_inverse_luminance() {
        let (image, detection) = outlined_text(3, [255, 255, 255], [0, 0, 0]);

        let inferred = infer_typography(&image, &detection).unwrap();

        assert_eq!(inferred.color, [255, 255, 255]);
        assert_eq!(inferred.stroke_color, Some([0, 0, 0]));
        assert_eq!(inferred.stroke_width, Some(3.0));
    }

    #[test]
    fn glyph_holes_matching_the_background_do_not_invert_the_paint() {
        let (image, detection) =
            outlined_text_on_background(3, [255, 255, 255], [0, 0, 0], [255, 255, 255]);

        let inferred = infer_typography(&image, &detection).unwrap();

        assert_eq!(inferred.color, [0, 0, 0]);
        assert_eq!(inferred.stroke_color, None);
        assert_eq!(inferred.stroke_width, None);
    }

    #[test]
    fn outlined_text_is_separated_from_matching_dark_artwork() {
        let (image, detection) = outlined_text_on_textured_background();

        let inferred = infer_typography(&image, &detection).unwrap();

        assert_eq!(inferred.color, [0, 0, 0]);
        assert_eq!(inferred.stroke_color, Some([255, 255, 255]));
        assert_eq!(inferred.stroke_width, Some(3.0));
    }

    #[test]
    fn colors_in_the_same_luminance_class_do_not_create_a_border() {
        let (image, detection) = outlined_text(3, [0, 0, 0], [48, 48, 48]);

        let inferred = infer_typography(&image, &detection).unwrap();

        assert_eq!(inferred.color, [0, 0, 0]);
        assert_eq!(inferred.stroke_color, None);
        assert_eq!(inferred.stroke_width, None);
    }

    #[test]
    fn wide_antialias_bands_do_not_create_borders() {
        for (fill, antialias, background) in [
            ([20, 115, 235], [133, 180, 240], [245, 245, 245]),
            ([0, 0, 0], [96, 96, 96], [245, 245, 245]),
        ] {
            let (image, detection) = outlined_text_on_background(4, fill, antialias, background);

            let inferred = infer_typography(&image, &detection).unwrap();

            assert_eq!(inferred.color, fill);
            assert_eq!(inferred.stroke_color, None);
            assert_eq!(inferred.stroke_width, None);
        }
    }

    #[test]
    fn text_region_background_is_not_mistaken_for_the_fill() {
        for (fill, background, expected) in [
            ([24, 40, 80], [225, 130, 175], [0, 0, 0]),
            ([220, 240, 255], [16, 24, 88], [255, 255, 255]),
            ([20, 115, 235], [245, 245, 245], [20, 115, 235]),
        ] {
            let (image, detection) = region_masked_text(fill, background);

            let inferred = infer_typography(&image, &detection).unwrap();

            assert_eq!(inferred.color, expected);
            assert_eq!(inferred.stroke_color, None);
            assert_eq!(inferred.stroke_width, None);
        }
    }

    #[test]
    fn color_palette_is_bounded_independently_of_crop_area() {
        let pixels = (0..65_536_u32)
            .map(|index| MaskPixel {
                x: 0,
                y: 0,
                color: [
                    index as u8,
                    (index >> 8) as u8,
                    index.wrapping_mul(31) as u8,
                ],
                inside_mask: true,
            })
            .collect::<Vec<_>>();

        assert!(color_palette(&pixels).len() <= 16 * 16 * 16);
    }
}
