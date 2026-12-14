//! Shared application state threaded through every State<AppState> handler.
//!
//! Owns the process-wide pipeline, renderer, event bus, job/cancel registries,
//! and the currently open project. Everything here is Tauri-free; the desktop
//! app manages its own equivalent state through Tauri's managed state.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use koharu_pipeline::StopToken;
use koharu_scene::EntityId;
use koharu_translator::{Provider, ProviderSecrets};
use parking_lot::Mutex;
use serde::Serialize;
use std::time::{Duration, Instant};

use crate::project::{Project, ProjectLibrary};

pub type AppState = Arc<App>;

#[derive(Clone, Serialize)]
pub struct SequencedEvent {
    pub seq: u64,
    pub event: AppEvent,
}

/// Broadcast bus with a monotonic sequence number for SSE "id:" fields.
///
/// Subscribers observe the live tail; a fresh connection is seeded with a
/// snapshot by the /events handler before switching to live delivery.
#[derive(Clone)]
pub struct EventBus {
    tx: tokio::sync::broadcast::Sender<SequencedEvent>,
    seq: Arc<AtomicU64>,
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(256);
        Self {
            tx,
            seq: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SequencedEvent> {
        self.tx.subscribe()
    }

    pub fn publish(&self, event: AppEvent) {
        let seq = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.tx.send(SequencedEvent { seq, event });
    }

    pub fn latest_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

/// How long a staged credential may sit unused before it is dropped.
///
/// This is a backstop for a caller that sent a key and then never started a
/// task, such as a client that failed while creating its project. It is not
/// the way a task's credentials are destroyed: those leave with the task.
const STAGED_SECRET_TTL: Duration = Duration::from_secs(10 * 60);

/// Credentials a caller staged with `PUT /api/v1/config/providers/{id}/secret`.
///
/// Memory only: nothing here is written to disk and nothing here reaches the
/// OS credential service. A task takes what is staged and holds it for its own
/// lifetime. `staged_at` records when the newest key arrived, so a task that
/// has just finished can drop the generation it was given without touching keys
/// a later caller has already staged for its own task.
#[derive(Default)]
pub struct StagedSecrets {
    secrets: ProviderSecrets,
    staged_at: Option<Instant>,
}

impl StagedSecrets {
    pub fn insert(&mut self, provider: Provider, value: String) {
        self.secrets.insert(provider, value);
        self.staged_at = Some(Instant::now());
    }

    pub fn remove(&mut self, provider: Provider) {
        self.secrets.remove(provider);
    }

    /// Hands the staged credentials to a task and empties the staging area, so
    /// the running task holds the only copy.
    pub fn take(&mut self) -> ProviderSecrets {
        self.staged_at = None;
        std::mem::take(&mut self.secrets)
    }

    /// A copy of what is staged, for callers that only need to read, such as
    /// the model catalog.
    pub fn staged(&self) -> ProviderSecrets {
        self.secrets.clone()
    }

    /// Drops credentials staged at or before `cutoff`. A finishing task passes
    /// the moment it started: everything staged since then belongs to a later
    /// caller and stays.
    pub fn forget_staged_at_or_before(&mut self, cutoff: Instant) {
        if self.staged_at.is_some_and(|staged| staged <= cutoff) {
            self.secrets = ProviderSecrets::default();
            self.staged_at = None;
        }
    }

    /// Drops credentials that no task ever claimed.
    pub fn expire(&mut self) {
        if self
            .staged_at
            .is_some_and(|staged| staged.elapsed() > STAGED_SECRET_TTL)
        {
            self.secrets = ProviderSecrets::default();
            self.staged_at = None;
        }
    }
}

/// How long the server waits for open connections to finish after a stop
/// signal. `docker stop` waits ten seconds before it sends SIGKILL, so this
/// plus [`TASK_STOP_TIMEOUT`] stays under that budget.
pub const DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a running pipeline task gets to finish after the stop signal
/// before its subprocess is killed.
pub const TASK_STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// Server-wide state shared behind an Arc.
pub struct App {
    pub version: String,
    pub device: koharu_ml::Device,
    pub pipeline: koharu_pipeline::Pipeline,
    pub renderer: koharu_renderer::Renderer,
    pub project: tokio::sync::Mutex<Option<Project>>,
    pub library: ProjectLibrary,
    pub jobs: Mutex<HashMap<String, JobSummary>>,
    pub cancels: Mutex<HashMap<String, StopToken>>,
    /// Credentials waiting for the next task. See [`StagedSecrets`].
    pub secrets: Mutex<StagedSecrets>,
    pub bus: EventBus,
    pub data_dir: PathBuf,
    /// Flips to `true` when the server stops accepting connections, so open
    /// `/events` streams end instead of holding the graceful drain open.
    pub shutdown: tokio::sync::watch::Sender<bool>,
    /// The pipeline tasks started through `POST /pipelines`, so a stop can
    /// wait for them and kill the subprocesses they still own.
    pub tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl App {
    /// Assemble the live state. device is the runtime-selected accelerator;
    /// data_dir is the server's persistent root (projects + model packages).
    pub fn new(device: koharu_ml::Device, data_dir: PathBuf) -> anyhow::Result<AppState> {
        let pipeline = koharu_pipeline::Pipeline::load(device.clone())?;
        let renderer = koharu_renderer::Renderer::new()?;
        let library = ProjectLibrary::new(data_dir.join("projects"))?;
        let (shutdown, _) = tokio::sync::watch::channel(false);
        Ok(Arc::new(Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            device,
            pipeline,
            renderer,
            project: tokio::sync::Mutex::new(None),
            library,
            jobs: Mutex::new(HashMap::new()),
            cancels: Mutex::new(HashMap::new()),
            secrets: Mutex::new(StagedSecrets::default()),
            bus: EventBus::new(),
            data_dir,
            shutdown,
            tasks: Mutex::new(Vec::new()),
        }))
    }

    /// A receiver that resolves once the server has begun shutting down.
    pub fn shutdown_signal(&self) -> tokio::sync::watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// Tells everything that waits on [`Self::shutdown_signal`] to finish.
    pub fn begin_shutdown(&self) {
        self.shutdown.send_replace(true);
    }

    /// Keeps a spawned pipeline task so [`Self::stop_tasks`] can reach it.
    pub fn track_task(&self, task: tokio::task::JoinHandle<()>) {
        let mut tasks = self.tasks.lock();
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }

    /// Stops every running pipeline task and reaps its subprocess.
    ///
    /// Each task is asked to stop first, which sends the stop byte to its
    /// `pipeline-task` child so the child ends its run and reports. A task
    /// that is still running after `grace` is aborted: dropping the task
    /// future drops the `tokio::process::Child` it spawned, and that child was
    /// started with `kill_on_drop`, so the subprocess dies with it.
    pub async fn stop_tasks(&self, grace: Duration) {
        for stop in self.cancels.lock().values() {
            stop.stop();
        }
        let tasks = std::mem::take(&mut *self.tasks.lock());
        let deadline = tokio::time::Instant::now() + grace;
        while !tasks.iter().all(|task| task.is_finished()) {
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for task in &tasks {
            task.abort();
        }
        // Awaiting an aborted task returns once its future has been dropped,
        // which is the point where the child process has been killed.
        for task in tasks {
            let _ = task.await;
        }
    }

    /// Human-readable accelerator label for /meta.
    pub fn ml_device_label(&self) -> String {
        match &self.device.backend {
            koharu_runtime::Backend::Cpu => "cpu".to_owned(),
            koharu_runtime::Backend::Cuda => "cuda".to_owned(),
            koharu_runtime::Backend::Rocm => "rocm".to_owned(),
            koharu_runtime::Backend::Vulkan => "vulkan".to_owned(),
            koharu_runtime::Backend::Metal => "metal".to_owned(),
            koharu_runtime::Backend::Other(name) => name.clone(),
        }
    }

    pub fn jobs_snapshot(&self) -> Vec<JobSummary> {
        self.jobs.lock().values().cloned().collect()
    }
}

/// One pipeline job, surfaced through /operations and /events.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummary {
    pub id: String,
    pub kind: String,
    pub status: JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
}

/// Events streamed over /events. The "event" field is the discriminator;
/// frames carry no SSE event: name, matching the legacy contract.
#[derive(Clone, Serialize)]
#[serde(tag = "event", rename_all = "camelCase")]
pub enum AppEvent {
    Snapshot { jobs: Vec<JobSummary> },
    JobStarted { id: String, kind: String },
    JobProgress(JobProgress),
    JobFinished(JobFinished),
    JobWarning(JobWarning),
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobProgress {
    pub id: String,
    pub status: JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_page: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overall_percent: Option<f32>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobFinished {
    pub id: String,
    pub status: JobStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobWarning {
    pub id: String,
    pub message: String,
}
