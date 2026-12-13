use anyhow::Context;
use koharu_llama::llama_backend::LlamaBackend;
use koharu_runtime::{DevicePreference, Feature, Hardware, Runtime};
use tokio::sync::OnceCell;

mod backend;

pub mod aot_inpainting;
pub mod baberu_ocr;
pub mod comic_layout_yolo26s;
pub mod comic_onomatopoeia;
pub mod comic_text_bubble_detector;
pub mod comic_text_detector;
pub mod flux2_klein;
pub mod font_detector;
pub mod hayai_ocr;
pub mod koharu_layout_rfdetr_seg_2xl;
pub mod lama;
pub mod llm;
pub mod manga_ocr;
pub mod manga_text_mask;
pub mod paddle_ocr_vl;
pub mod paddle_ocr_vl_quantized;
pub mod pp_doclayout_v3;
pub mod pp_ocr_v6;
pub mod rorem_mixed;
pub mod speech_bubble_yolo11n;
pub mod speech_bubble_yolov8m;

pub use koharu_diffusion as diffusion;
pub use koharu_llama as llama;
pub use koharu_runtime::{Backend, Device, DeviceType};
pub use koharu_torch as torch;

static LLAMA: OnceCell<LlamaBackend> = OnceCell::const_new();
static DIFFUSION: OnceCell<()> = OnceCell::const_new();
static READY: OnceCell<Device> = OnceCell::const_new();

/// Initializes every process-wide native runtime used by Koharu.
///
/// Concurrent callers share one attempt. A failed attempt may be retried; any
/// backend that completed successfully is retained and is not initialized
/// again. Retry timing belongs to the application bootstrap rather than this
/// deterministic, single-attempt API.
#[tracing::instrument(skip_all)]
pub async fn init() -> anyhow::Result<Device> {
    init_features(
        vec![Feature::Torch, Feature::Llama, Feature::Diffusion],
        DevicePreference::Any,
    )
    .await
}

/// Initializes only the CPU-capable Torch backend, skipping llama.cpp and
/// stable-diffusion.cpp. Use for headless servers that translate through
/// remote providers and inpaint with Torch-only models, so no Vulkan GPU is
/// required.
///
/// The CPU-only preference is what keeps a host with a GPU from installing the
/// accelerator build of LibTorch, whose CPU operators run without MKL, oneDNN
/// and OpenMP.
#[tracing::instrument(skip_all)]
pub async fn init_cpu() -> anyhow::Result<Device> {
    init_features(vec![Feature::Torch], DevicePreference::Cpu).await
}

/// Initializes Torch + stable-diffusion for iGPU inpainting, skipping
/// llama.cpp (translation is remote).
#[tracing::instrument(skip_all)]
pub async fn init_gpu() -> anyhow::Result<Device> {
    init_features(
        vec![Feature::Torch, Feature::Diffusion],
        DevicePreference::Any,
    )
    .await
}

async fn init_features(
    features: Vec<Feature>,
    preference: DevicePreference,
) -> anyhow::Result<Device> {
    let device = READY
        .get_or_try_init(move || async move {
            let runtime = Runtime::discover_with(features.iter().copied(), preference)?;
            let device = runtime
                .initialize()
                .await
                .context("failed to initialize runtimes")?;

            if features.contains(&Feature::Torch) {
                // Torch's thread settings are process-wide and
                // `set_num_interop_threads` may only be called before any
                // parallel region runs; torch aborts on a second call after
                // that. The `READY.get_or_try_init` closure above runs this
                // block at most once per process, which is what makes the
                // unconditional call safe. Interop stays at one thread because
                // every model here issues its work from one thread already;
                // intra-op parallelism is what the operators use.
                koharu_torch::set_num_interop_threads(1);
                if let Some(threads) = std::env::var("KOHARU_TORCH_THREADS")
                    .ok()
                    .or_else(|| std::env::var("OMP_NUM_THREADS").ok())
                    .and_then(|value| value.parse::<i32>().ok())
                    .filter(|&count| count > 0)
                {
                    koharu_torch::set_num_threads(threads);
                }
            }

            if features.contains(&Feature::Llama) {
                LLAMA
                    .get_or_try_init(|| async {
                        koharu_llama::send_logs_to_tracing(koharu_llama::LogOptions::default());
                        LlamaBackend::init().context("failed to initialize llama.cpp backend")
                    })
                    .await?;
            }
            if features.contains(&Feature::Diffusion) {
                DIFFUSION
                    .get_or_try_init(|| async {
                        koharu_diffusion::send_logs_to_tracing()
                            .context("failed to redirect stable-diffusion.cpp logs")?;
                        Ok::<(), anyhow::Error>(())
                    })
                    .await?;
            }
            Ok::<Device, anyhow::Error>(device)
        })
        .await?
        .clone();
    Ok(device)
}

pub(crate) fn initialized_device() -> Option<&'static Device> {
    READY.get()
}

/// Returns the runtime-owned device selected for every model backend.
#[must_use]
pub fn device() -> Device {
    if let Some(device) = READY.get() {
        device.clone()
    } else if let Some(device) = Hardware::discover().device() {
        device.clone()
    } else {
        tracing::warn!("GPU is not available, falling back to CPU");
        Device::cpu()
    }
}

/// Returns the initialized process-wide llama.cpp backend.
#[must_use]
pub fn llama_backend() -> Option<&'static LlamaBackend> {
    LLAMA.get()
}

/// Which native runtimes `init`, `init_cpu`, or `init_gpu` brought up.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeInit {
    /// Torch only, from `init_cpu`.
    Cpu,
    /// Torch and stable-diffusion.cpp, from `init_gpu`.
    Gpu,
    /// Torch, llama.cpp, and stable-diffusion.cpp, from `init`.
    Full,
}

/// Reports which native runtimes this process initialized.
///
/// A task subprocess uses this to initialize the same runtimes as its parent.
/// `None` means this process has not initialized any, so there is nothing to
/// copy.
#[must_use]
pub fn runtime_init() -> Option<RuntimeInit> {
    if READY.get().is_none() {
        return None;
    }
    Some(match (LLAMA.get().is_some(), DIFFUSION.get().is_some()) {
        (true, _) => RuntimeInit::Full,
        (false, true) => RuntimeInit::Gpu,
        (false, false) => RuntimeInit::Cpu,
    })
}

macro_rules! model_repository {
    ($repository:literal @ $revision:literal { $($name:ident = $filename:literal),+ $(,)? }) => {
        $(
            const $name: koharu_runtime::HuggingFaceFile<'static> =
                koharu_runtime::HuggingFaceFile::pinned(
                    $repository,
                    $revision,
                    $filename,
                );
        )+
    };
}

pub(crate) use model_repository;
