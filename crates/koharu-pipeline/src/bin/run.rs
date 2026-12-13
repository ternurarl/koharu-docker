use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail, ensure};
use clap::{Parser, ValueEnum};
use koharu_config::Config;
use koharu_pipeline::{
    Committer, DetectionModel, Flux2KleinConfig, InpaintingModel, KoharuLayoutRFDetrSeg2XLConfig,
    OcrModel, Operation, Pipeline, PipelineConfig, Progress, Request, RoremMixedConfig, Scope,
    Stage, StageOutput, TranslationConfig,
};
use koharu_renderer::{RasterOptions, Renderer};
use koharu_scene::{
    AssetInput, AssetMetadata, AssetRole, At, Geometry, PageDraft, RasterLayerKind, Session,
    Snapshot, TextLayout, Typography,
};
use koharu_translator::{GenerationConfig, Language, ModelSelection, Provider, ProvidersConfig};
use serde::Serialize;

#[derive(Debug, Parser)]
#[command(version, about = "Run Koharu's complete in-process pipeline")]
struct Arguments {
    #[arg(short, long, value_name = "INPUT")]
    input: PathBuf,

    #[arg(short, long, value_name = "OUTPUT")]
    output: Option<PathBuf>,

    #[arg(long, value_name = "DIR")]
    dump_dir: Option<PathBuf>,

    #[arg(long, value_delimiter = ',')]
    stages: Vec<Stage>,

    #[arg(long, value_enum, default_value = "koharu-layout-rfdetr-seg-2xl")]
    detection: DetectionChoice,

    #[arg(long, value_enum, default_value = "paddleocr-vl-1.6")]
    ocr: OcrChoice,

    #[arg(long, value_enum, default_value = "lama")]
    inpainting: InpaintingChoice,

    #[arg(long, default_value = "en-US")]
    target_language: Language,

    #[arg(long)]
    translation_instructions: Option<String>,

    #[arg(long, default_value = "gemma4-12b-it")]
    llm: String,

    #[arg(long)]
    cpu: bool,
}

struct SessionCommitter<'a>(&'a mut Session);

#[async_trait::async_trait]
impl Committer for SessionCommitter<'_> {
    async fn commit(&mut self, output: StageOutput) -> Result<koharu_scene::Snapshot> {
        Ok(self.0.commit(output.patch).await?.snapshot)
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum DetectionChoice {
    #[value(name = "koharu-layout-rfdetr-seg-2xl")]
    KoharuLayoutRFDetrSeg2XL,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OcrChoice {
    #[value(name = "paddleocr-vl-1.6")]
    PaddleOcrVl1_6,
    #[value(name = "manga-ocr")]
    MangaOcr,
    #[value(name = "baberu-ocr")]
    BaberuOcr,
    #[value(name = "hayai-ocr")]
    HayaiOcr,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum InpaintingChoice {
    #[value(name = "lama")]
    LaMa,
    #[value(name = "aot-inpainting")]
    AotInpainting,
    #[value(name = "flux2-klein")]
    Flux2Klein,
    #[value(name = "rorem-mixed")]
    RoremMixed,
}

impl Arguments {
    fn operation(&self) -> Operation {
        if self.stages.is_empty() {
            Operation::Full
        } else {
            Operation::Stages {
                stages: self.stages.clone(),
            }
        }
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            self.output.is_some() || self.dump_dir.is_some(),
            "at least one of --output or --dump-dir must be provided"
        );
        if self.cpu {
            let stages = if self.stages.is_empty() {
                Stage::ALL.as_slice()
            } else {
                self.stages.as_slice()
            };
            if stages.contains(&Stage::Translation) {
                bail!(
                    "--cpu only supports Torch stages (local LLM translation requires a GPU runtime); \
                     omit translation with --stages detection,ocr,inpainting"
                );
            }
            if stages.contains(&Stage::Inpainting)
                && matches!(
                    self.inpainting,
                    InpaintingChoice::Flux2Klein | InpaintingChoice::RoremMixed
                )
            {
                bail!(
                    "--cpu only supports Torch inpainting models (lama, aot-inpainting); \
                     the selected diffusion model requires a GPU runtime"
                );
            }
        }
        Ok(())
    }

    fn pipeline_config(&self) -> PipelineConfig {
        PipelineConfig {
            detection: match self.detection {
                DetectionChoice::KoharuLayoutRFDetrSeg2XL => {
                    DetectionModel::KoharuLayoutRFDetrSeg2XL(
                        KoharuLayoutRFDetrSeg2XLConfig::default(),
                    )
                }
            },
            ocr: match self.ocr {
                OcrChoice::PaddleOcrVl1_6 => OcrModel::PaddleOcrVl1_6,
                OcrChoice::MangaOcr => OcrModel::MangaOcr,
                OcrChoice::BaberuOcr => OcrModel::BaberuOcr,
                OcrChoice::HayaiOcr => OcrModel::HayaiOcr,
            },
            translation: TranslationConfig {
                model: ModelSelection {
                    provider: Provider::Local,
                    model: Some(self.llm.clone()),
                    quantization: None,
                    vision: true,
                    reasoning: true,
                },
                generation: GenerationConfig::default(),
                target_language: self.target_language,
                instructions: self.translation_instructions.clone(),
            },
            inpainting: match self.inpainting {
                InpaintingChoice::LaMa => InpaintingModel::LaMa {},
                InpaintingChoice::AotInpainting => InpaintingModel::AotInpainting {},
                InpaintingChoice::Flux2Klein => {
                    InpaintingModel::Flux2Klein(Flux2KleinConfig::default())
                }
                InpaintingChoice::RoremMixed => {
                    InpaintingModel::RoremMixed(RoremMixedConfig::default())
                }
            },
            processor: Default::default(),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let arguments = Arguments::parse();
    arguments.validate()?;
    let device = initialize_with_retry(arguments.cpu).await;

    let source = fs::read(&arguments.input)
        .with_context(|| format!("failed to read {}", arguments.input.display()))?;
    let decoded = image::load_from_memory(&source).context("failed to decode input image")?;
    let name = arguments
        .input
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("input");
    let mut session = Session::memory().await?;
    let mut page = None;
    let patch = session.snapshot().patch(|edit| {
        let id = edit.add_page(
            PageDraft::new(
                name,
                f64::from(decoded.width()),
                f64::from(decoded.height()),
            ),
            At::End,
        )?;
        edit.set_asset(
            id,
            &AssetRole::new("source")?,
            AssetInput::new(
                Arc::<[u8]>::from(source),
                image_media_type(&arguments.input),
                AssetMetadata {
                    width: Some(decoded.width()),
                    height: Some(decoded.height()),
                    attributes: BTreeMap::new(),
                },
            ),
        )?;
        page = Some(id);
        Ok(())
    })?;
    session.commit(patch).await?;
    let page = page.expect("page ID is assigned by the edit");

    let pipeline = Pipeline::from_config(
        Config::memory(arguments.pipeline_config()),
        Config::memory(ProvidersConfig::default()),
        device,
    )?;
    let snapshot = session.snapshot();
    let mut committer = SessionCommitter(&mut session);
    let release = pipeline
        .execute_in_subprocess(
            snapshot,
            Request {
                operation: arguments.operation(),
                scope: Scope::Pages(vec![page]),
                progress: Some(Arc::new(|event| {
                    if let Progress::Finished { stage, elapsed, .. } = event {
                        eprintln!("{stage} finished in {:.2}s", elapsed.as_secs_f64());
                    }
                })),
                ..Request::default()
            },
            &mut committer,
        )
        .await?;
    let report = release.result?;
    eprintln!("pipeline finished in {:.2}s", report.elapsed.as_secs_f64());

    let snapshot = session.snapshot();
    if let Some(dump_dir) = arguments.dump_dir.as_deref() {
        dump_page(&snapshot, page, dump_dir).await?;
    }

    if let Some(output) = arguments.output.as_deref() {
        let renderer = Renderer::new()?;
        let render_started = Instant::now();
        let frame = renderer.render(&snapshot, page).await?;
        let raster = renderer.rasterize(&frame, RasterOptions::default()).await?;
        let render_elapsed = render_started.elapsed();
        raster
            .image
            .save(output)
            .with_context(|| format!("failed to write {}", output.display()))?;
        eprintln!(
            "rendered {} in {:.2}s",
            output.display(),
            render_elapsed.as_secs_f64()
        );
    }
    Ok(())
}

#[derive(Serialize)]
struct DumpedTextLayer {
    id: String,
    layout: TextLayout,
    frame: Option<Geometry>,
    source: Option<String>,
    translation: Option<String>,
    typography: Option<Typography>,
}

async fn dump_page(
    snapshot: &Snapshot,
    page: koharu_scene::EntityId,
    dir: &std::path::Path,
) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("failed to create {}", dir.display()))?;

    if let Some(mask) = snapshot.asset(page, &AssetRole::new("text-mask")?)? {
        let bytes = snapshot.read_blob(mask.blob).await?;
        fs::write(dir.join("text-mask.png"), &bytes)?;
    }

    let source_role = AssetRole::new("source")?;
    let mut cleanup_bytes = None;
    for entity in snapshot.descendants(page)? {
        if entity
            .component::<koharu_scene::RasterLayer>()?
            .is_some_and(|layer| layer.kind == RasterLayerKind::Cleanup)
            && let Some(asset) = snapshot.asset(entity.id(), &source_role)?
        {
            cleanup_bytes = Some(snapshot.read_blob(asset.blob).await?);
            break;
        }
    }
    if let Some(cleanup_bytes) = cleanup_bytes {
        let out_path = dir.join("inpainted.png");
        if let Some(source_asset) = snapshot.asset(page, &source_role)? {
            let source_bytes = snapshot.read_blob(source_asset.blob).await?;
            let mut base = image::load_from_memory(&source_bytes)?.to_rgba8();
            let overlay = image::load_from_memory(&cleanup_bytes)?.to_rgba8();
            image::imageops::overlay(&mut base, &overlay, 0, 0);
            base.save(&out_path)?;
        } else {
            fs::write(&out_path, &cleanup_bytes)?;
        }
    }

    let mut text_layers = Vec::new();
    if let Some(group) = snapshot.page(page)?.text_group()? {
        for layer in group.text_layers()? {
            let content = layer.content()?;
            text_layers.push(DumpedTextLayer {
                id: layer.id().to_string(),
                layout: layer.layout()?,
                frame: layer.frame()?,
                source: content.source()?.map(|text| text.text.value),
                translation: content.translation()?.map(|text| text.text.value),
                typography: layer.typography()?,
            });
        }
    }
    fs::write(
        dir.join("page.json"),
        serde_json::to_string_pretty(&text_layers)?,
    )?;
    Ok(())
}

async fn initialize_with_retry(cpu: bool) -> koharu_ml::Device {
    let mut delay = Duration::from_secs(1);
    let mut attempt = 0_u64;
    loop {
        attempt += 1;
        let result = if cpu {
            koharu_ml::init_cpu().await
        } else {
            koharu_ml::init().await
        };
        match result {
            Ok(device) => return device,
            Err(error) => {
                let jitter = Duration::from_millis((attempt.wrapping_mul(137)) % 251);
                let wait = delay + jitter;
                eprintln!(
                    "runtime initialization attempt {attempt} failed: {error}; retrying in {:.1}s",
                    wait.as_secs_f64()
                );
                tokio::time::sleep(wait).await;
                delay = delay.saturating_mul(2).min(Duration::from_secs(30));
            }
        }
    }
}

fn image_media_type(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => "image/png",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_flags_select_models() {
        let arguments = Arguments::try_parse_from([
            "run",
            "--input",
            "input.png",
            "--output",
            "output.png",
            "--ocr",
            "manga-ocr",
            "--inpainting",
            "flux2-klein",
        ])
        .unwrap();
        assert!(matches!(
            arguments.pipeline_config().ocr,
            OcrModel::MangaOcr
        ));
        assert!(matches!(
            arguments.pipeline_config().inpainting,
            InpaintingModel::Flux2Klein(_)
        ));
    }

    #[test]
    fn cpu_validation_accepts_torch_stages_and_rejects_translation() {
        let valid = Arguments::try_parse_from([
            "run",
            "--input",
            "input.png",
            "--dump-dir",
            "out",
            "--stages",
            "detection,inpainting",
            "--cpu",
        ])
        .unwrap();
        assert!(valid.validate().is_ok());

        let invalid = Arguments::try_parse_from([
            "run",
            "--input",
            "input.png",
            "--dump-dir",
            "out",
            "--cpu",
        ])
        .unwrap();
        assert!(invalid.validate().is_err());
    }
}
