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

/// What one successful feature initialization hands to its process-wide slot.
///
/// Only Torch carries a payload: its slot is what fixes the process-wide
/// device. The llama.cpp handle lives in its own cell because a backend cannot
/// be constructed outside llama.cpp initialization.
#[derive(Debug)]
enum FeatureState {
    Torch(Device),
    Llama,
    Diffusion,
}

/// The process-wide native runtimes.
///
/// One slot per feature, rather than one slot for the whole request: a caller
/// that initialized only Torch (`init_cpu`) can later add llama.cpp or
/// stable-diffusion.cpp (`init` or `init_gpu`), and an initialization that
/// failed leaves only its own slot empty for the retry.
struct Runtimes {
    torch: OnceCell<FeatureState>,
    llama: OnceCell<FeatureState>,
    diffusion: OnceCell<FeatureState>,
}

impl Runtimes {
    const fn new() -> Self {
        Self {
            torch: OnceCell::const_new(),
            llama: OnceCell::const_new(),
            diffusion: OnceCell::const_new(),
        }
    }

    fn slot(&self, feature: Feature) -> &OnceCell<FeatureState> {
        match feature {
            Feature::Torch => &self.torch,
            Feature::Llama => &self.llama,
            Feature::Diffusion => &self.diffusion,
        }
    }

    /// The device the first successful Torch initialization selected.
    fn torch_device(&self) -> Option<&Device> {
        match self.torch.get()? {
            FeatureState::Torch(device) => Some(device),
            FeatureState::Llama | FeatureState::Diffusion => None,
        }
    }

    fn init(&self) -> Option<RuntimeInit> {
        runtime_init_from(
            self.torch.get().is_some(),
            self.llama.get().is_some(),
            self.diffusion.get().is_some(),
        )
    }
}

static RUNTIMES: Runtimes = Runtimes::new();

/// The initialized llama.cpp backend, handed out by [`llama_backend`].
static LLAMA: OnceCell<LlamaBackend> = OnceCell::const_new();

/// Guards `koharu_torch::set_num_interop_threads`.
///
/// LibTorch aborts the process when the interop thread count is set a second
/// time or after a parallel region started. Runtime initialization is retried
/// after a failed download, so the single call lives behind this guard rather
/// than inside the retryable Torch initialization.
static INTEROP_THREADS: std::sync::Once = std::sync::Once::new();

/// Initializes every process-wide native runtime used by Koharu.
///
/// Concurrent callers share one attempt per runtime. A failed attempt may be
/// retried, and a runtime that completed successfully is retained and is not
/// initialized again; a caller that previously initialized only some of them
/// adds the rest. Retry timing belongs to the application bootstrap rather than
/// this deterministic, single-attempt API.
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
/// required. A later `init` or `init_gpu` still adds the skipped runtimes.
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
    initialize_features(&RUNTIMES, &features, preference, initialize_feature).await
}

/// Initializes the requested features through `activate`, in Torch, llama.cpp,
/// stable-diffusion.cpp order.
///
/// A feature that already succeeded keeps its slot, and a feature whose
/// activation fails leaves its slot empty, so the next call retries only that
/// one. The returned device is the one the first successful Torch
/// initialization chose, whatever a later feature's plan discovered.
async fn initialize_features<F, Fut>(
    runtimes: &Runtimes,
    features: &[Feature],
    preference: DevicePreference,
    activate: F,
) -> anyhow::Result<Device>
where
    F: Fn(Feature, DevicePreference) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<FeatureState>>,
{
    for feature in [Feature::Torch, Feature::Llama, Feature::Diffusion] {
        if features.contains(&feature) {
            runtimes
                .slot(feature)
                .get_or_try_init(|| activate(feature, preference))
                .await?;
        }
    }
    runtimes
        .torch_device()
        .cloned()
        .context("every runtime feature set includes Torch")
}

/// Installs and activates one feature's native runtime, then creates the
/// process-wide handle that belongs to it.
async fn initialize_feature(
    feature: Feature,
    preference: DevicePreference,
) -> anyhow::Result<FeatureState> {
    let runtime = Runtime::discover_with([feature], preference)?;
    let device = runtime
        .initialize()
        .await
        .with_context(|| format!("failed to initialize the {feature:?} runtime"))?;
    match feature {
        Feature::Torch => {
            // Interop stays at one thread because every model here issues its
            // work from one thread already; intra-op parallelism is what the
            // operators use.
            set_interop_threads_once(&INTEROP_THREADS, || {
                koharu_torch::set_num_interop_threads(1);
            });
            set_torch_threads_from_env();
            Ok(FeatureState::Torch(device))
        }
        Feature::Llama => {
            koharu_llama::send_logs_to_tracing(koharu_llama::LogOptions::default());
            let backend = LlamaBackend::init().context("failed to initialize llama.cpp backend")?;
            // Only this activation stores the handle, and the feature slot
            // serializes it, so a second store means the backend was
            // initialized outside this path.
            if LLAMA.set(backend).is_err() {
                anyhow::bail!("the llama.cpp backend was initialized twice");
            }
            Ok(FeatureState::Llama)
        }
        Feature::Diffusion => {
            koharu_diffusion::send_logs_to_tracing()
                .context("failed to redirect stable-diffusion.cpp logs")?;
            Ok(FeatureState::Diffusion)
        }
    }
}

/// Applies LibTorch's process-wide interop thread count at most once.
///
/// Taking the guard as a parameter keeps the single-call contract outside the
/// retried activation, and lets a unit test drive it without LibTorch loaded.
fn set_interop_threads_once(guard: &std::sync::Once, apply: impl FnOnce()) {
    guard.call_once(apply);
}

/// Applies `KOHARU_TORCH_THREADS`, or else `OMP_NUM_THREADS`, to intra-op
/// parallelism. Unlike the interop count, the intra-op count may be set again.
fn set_torch_threads_from_env() {
    if let Some(threads) = std::env::var("KOHARU_TORCH_THREADS")
        .ok()
        .or_else(|| std::env::var("OMP_NUM_THREADS").ok())
        .and_then(|value| value.parse::<i32>().ok())
        .filter(|&count| count > 0)
    {
        koharu_torch::set_num_threads(threads);
    }
}

pub(crate) fn initialized_device() -> Option<&'static Device> {
    RUNTIMES.torch_device()
}

/// Returns the runtime-owned device selected for every model backend.
#[must_use]
pub fn device() -> Device {
    if let Some(device) = RUNTIMES.torch_device() {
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
    RUNTIMES.init()
}

/// Maps the initialized features to the runtimes a task subprocess copies.
fn runtime_init_from(torch: bool, llama: bool, diffusion: bool) -> Option<RuntimeInit> {
    if !torch {
        return None;
    }
    Some(match (llama, diffusion) {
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::Once;

    use koharu_runtime::{Backend, Device, DevicePreference, Feature};

    use super::{
        FeatureState, RuntimeInit, Runtimes, initialize_features, runtime_init_from,
        set_interop_threads_once,
    };

    /// A feature state that needs no native runtime.
    fn fake_state(feature: Feature) -> FeatureState {
        match feature {
            Feature::Torch => FeatureState::Torch(Device::cuda(0)),
            Feature::Llama => FeatureState::Llama,
            Feature::Diffusion => FeatureState::Diffusion,
        }
    }

    #[tokio::test]
    async fn a_cpu_start_adds_the_remaining_runtimes_on_demand() {
        let runtimes = Runtimes::new();
        let calls = RefCell::new(Vec::new());
        let activate = |feature: Feature, _: DevicePreference| {
            calls.borrow_mut().push(feature);
            std::future::ready(Ok(fake_state(feature)))
        };

        let device = initialize_features(
            &runtimes,
            &[Feature::Torch],
            DevicePreference::Cpu,
            activate,
        )
        .await
        .unwrap();
        assert_eq!(device.backend, Backend::Cuda);
        assert_eq!(*calls.borrow(), [Feature::Torch]);
        assert_eq!(runtimes.init(), Some(RuntimeInit::Cpu));

        let features = [Feature::Torch, Feature::Llama, Feature::Diffusion];
        let device = initialize_features(&runtimes, &features, DevicePreference::Any, activate)
            .await
            .unwrap();
        assert_eq!(*calls.borrow(), features);
        assert_eq!(runtimes.init(), Some(RuntimeInit::Full));
        // The device stays the one the first Torch initialization chose,
        // whatever the later plans discovered.
        assert_eq!(device.backend, Backend::Cuda);

        initialize_features(&runtimes, &features, DevicePreference::Any, activate)
            .await
            .unwrap();
        assert_eq!(calls.borrow().len(), 3);
    }

    #[tokio::test]
    async fn a_failed_runtime_initialization_retries_only_that_runtime() {
        let runtimes = Runtimes::new();
        let calls = RefCell::new(Vec::new());
        let activate = |feature: Feature, _: DevicePreference| {
            calls.borrow_mut().push(feature);
            let attempted_before = calls
                .borrow()
                .iter()
                .filter(|&&call| call == feature)
                .count()
                > 1;
            let state = if feature == Feature::Diffusion && !attempted_before {
                Err(anyhow::anyhow!("the package download failed"))
            } else {
                Ok(fake_state(feature))
            };
            std::future::ready(state)
        };
        let features = [Feature::Torch, Feature::Llama, Feature::Diffusion];

        let error = initialize_features(&runtimes, &features, DevicePreference::Any, activate)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("download failed"));
        // The runtimes that succeeded before the failure are kept.
        assert!(runtimes.torch_device().is_some());
        assert!(runtimes.slot(Feature::Llama).get().is_some());
        assert!(runtimes.slot(Feature::Diffusion).get().is_none());

        let device = initialize_features(&runtimes, &features, DevicePreference::Any, activate)
            .await
            .unwrap();
        assert_eq!(device.backend, Backend::Cuda);
        assert_eq!(
            *calls.borrow(),
            [
                Feature::Torch,
                Feature::Llama,
                Feature::Diffusion,
                Feature::Diffusion
            ]
        );
        assert!(runtimes.slot(Feature::Diffusion).get().is_some());
    }

    #[test]
    fn runtime_init_reports_the_initialized_features() {
        assert_eq!(runtime_init_from(false, false, false), None);
        assert_eq!(
            runtime_init_from(true, false, false),
            Some(RuntimeInit::Cpu)
        );
        assert_eq!(runtime_init_from(true, false, true), Some(RuntimeInit::Gpu));
        assert_eq!(
            runtime_init_from(true, true, false),
            Some(RuntimeInit::Full)
        );
        assert_eq!(runtime_init_from(true, true, true), Some(RuntimeInit::Full));
    }

    #[test]
    fn a_retried_initialization_sets_the_interop_thread_count_once() {
        let guard = Once::new();
        let applied = RefCell::new(0_u32);

        for _ in 0..2 {
            set_interop_threads_once(&guard, || *applied.borrow_mut() += 1);
        }

        assert_eq!(*applied.borrow(), 1);
    }
}
