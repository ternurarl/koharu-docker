//! Shared application state threaded through every State<AppState> handler.
//!
//! Owns the process-wide pipeline, renderer, event bus, job/cancel registries,
//! and the currently open project. Everything here is Tauri-free; the desktop
//! app manages its own equivalent state through Tauri's managed state.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use koharu_pipeline::StopToken;
use koharu_scene::EntityId;
use koharu_translator::{Provider, ProviderSecrets};
use parking_lot::Mutex;
use serde::Serialize;

use crate::error::sanitize_external_summary;
use crate::project::{Project, ProjectIdentity, ProjectLibrary};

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
    seq: Arc<Mutex<u64>>,
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = tokio::sync::broadcast::channel(256);
        Self {
            tx,
            seq: Arc::new(Mutex::new(0)),
        }
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<SequencedEvent> {
        self.subscribe_from_cursor().0
    }

    /// Subscribes and returns the sequence number that the snapshot represents.
    ///
    /// Number allocation and delivery share the lock, so every event sent after
    /// this call has a sequence greater than the cursor and no earlier event can
    /// be delivered to this receiver.
    pub fn subscribe_from_cursor(&self) -> (tokio::sync::broadcast::Receiver<SequencedEvent>, u64) {
        let seq = self.seq.lock();
        let receiver = self.tx.subscribe();
        (receiver, *seq)
    }

    pub fn publish(&self, event: AppEvent) {
        let mut seq = self.seq.lock();
        *seq += 1;
        let _ = self.tx.send(SequencedEvent { seq: *seq, event });
    }

    pub fn latest_seq(&self) -> u64 {
        *self.seq.lock()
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

/// Generation of the staging area, captured under the lock by a translation
/// task when it claims its credentials.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SecretGeneration(u64);

struct StagedEntry {
    value: String,
    staged_at: Instant,
    generation: u64,
}

/// Credentials a caller staged with `PUT /api/v1/config/providers/{id}/secret`.
///
/// Memory only: nothing here is written to disk and nothing here reaches the
/// OS credential service. Each provider records its own arrival time and
/// generation, so one provider expiring never removes another and a late task
/// cleanup cannot drop a key staged after that task started. A translation
/// task takes what is staged and holds it for its own lifetime; any other task
/// leaves the staging area untouched.
#[derive(Default)]
pub struct StagedSecrets {
    entries: HashMap<Provider, StagedEntry>,
    generation: u64,
}

impl StagedSecrets {
    pub fn insert(&mut self, provider: Provider, value: String) {
        self.insert_at(provider, value, Instant::now());
    }

    fn insert_at(&mut self, provider: Provider, value: String, at: Instant) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.insert(
            provider,
            StagedEntry {
                value,
                staged_at: at,
                generation: self.generation,
            },
        );
    }

    pub fn remove(&mut self, provider: Provider) {
        self.entries.remove(&provider);
    }

    /// Hands the staged credentials to a translation task and empties the
    /// staging area, returning the generation token the task must pass to
    /// [`Self::forget_up_to`] when it ends.
    pub fn claim(&mut self) -> (ProviderSecrets, SecretGeneration) {
        let generation = SecretGeneration(self.generation);
        let mut secrets = ProviderSecrets::default();
        for (provider, entry) in std::mem::take(&mut self.entries) {
            secrets.insert(provider, entry.value);
        }
        (secrets, generation)
    }

    /// A copy of what is staged, for callers that only need to read, such as
    /// the model catalog.
    pub fn staged(&self) -> ProviderSecrets {
        let mut secrets = ProviderSecrets::default();
        for (provider, entry) in &self.entries {
            secrets.insert(*provider, entry.value.clone());
        }
        secrets
    }

    /// Drops only credentials from generations at or before `generation`.
    /// Credentials a later caller staged after the task started have a newer
    /// generation and stay.
    pub fn forget_up_to(&mut self, generation: SecretGeneration) {
        self.entries
            .retain(|_, entry| entry.generation > generation.0);
    }

    /// Drops credentials that no task ever claimed, independently per provider.
    pub fn expire(&mut self) {
        self.expire_at(Instant::now());
    }

    fn expire_at(&mut self, now: Instant) {
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.staged_at) <= STAGED_SECRET_TTL);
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
    /// Projects that currently have a pipeline task running.
    pub running: RunningPipelines,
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
            running: RunningPipelines::default(),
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
        let mut jobs = self.jobs.lock();
        prune_finished_jobs(&mut jobs, Instant::now());
        jobs.values()
            .cloned()
            .map(|mut job| {
                job.sanitize_external();
                job
            })
            .collect()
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
    #[serde(skip)]
    pub finished_at: Option<Instant>,
}

impl JobSummary {
    /// Removes internal URLs and paths from any error before it leaves the
    /// process through /operations or /events.
    pub(crate) fn sanitize_external(&mut self) {
        self.error = self.error.as_deref().map(sanitize_external_summary);
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

impl JobStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Completed | Self::Cancelled | Self::Failed)
    }
}

/// Finished job records kept for /operations history.
pub const MAX_FINISHED_JOBS: usize = 50;
/// How long a finished job record stays in /operations history.
pub const FINISHED_JOB_TTL: Duration = Duration::from_secs(60 * 60);

/// Drops finished jobs that are too old or beyond the history capacity.
///
/// Running and cancelling jobs are never pruned: their record has to survive
/// until the subprocess exits and reports its final status.
pub(crate) fn prune_finished_jobs(jobs: &mut HashMap<String, JobSummary>, now: Instant) {
    jobs.retain(|_, job| {
        !job.status.is_finished()
            || job
                .finished_at
                .is_none_or(|finished| now.saturating_duration_since(finished) <= FINISHED_JOB_TTL)
    });

    let mut finished = jobs
        .iter()
        .filter(|(_, job)| job.status.is_finished())
        .map(|(id, job)| (job.finished_at.unwrap_or(now), id.clone()))
        .collect::<Vec<_>>();
    if finished.len() <= MAX_FINISHED_JOBS {
        return;
    }
    finished.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let excess = finished.len() - MAX_FINISHED_JOBS;
    for (_, id) in finished.into_iter().take(excess) {
        jobs.remove(&id);
    }
}

/// Coordinates at most one running pipeline task per open project identity.
#[derive(Default)]
pub struct RunningPipelines {
    active: Mutex<HashMap<ProjectIdentity, String>>,
}

impl RunningPipelines {
    /// Registers `operation_id` for `project`, or returns `false` when another
    /// task already owns that project.
    pub fn try_start(&self, project: ProjectIdentity, operation_id: &str) -> bool {
        let mut active = self.active.lock();
        if active.contains_key(&project) {
            return false;
        }
        active.insert(project, operation_id.to_owned());
        true
    }

    pub fn finish(&self, project: &ProjectIdentity, operation_id: &str) {
        let mut active = self.active.lock();
        if active
            .get(project)
            .is_some_and(|active_id| active_id == operation_id)
        {
            active.remove(project);
        }
    }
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

impl AppEvent {
    pub(crate) fn sanitize_external(&mut self) {
        match self {
            Self::Snapshot { jobs } => {
                for job in jobs {
                    job.sanitize_external();
                }
            }
            Self::JobFinished(finished) => {
                finished.error = finished.error.as_deref().map(sanitize_external_summary);
            }
            Self::JobWarning(warning) => {
                warning.message = sanitize_external_summary(&warning.message);
            }
            Self::JobStarted { .. } | Self::JobProgress(_) => {}
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_providers_expire_independently() {
        let base = Instant::now();
        let mut staged = StagedSecrets::default();
        staged.insert_at(Provider::DeepSeek, "deepseek-key".to_owned(), base);
        staged.insert_at(
            Provider::OpenAiCompatible,
            "compatible-key".to_owned(),
            base + Duration::from_secs(60),
        );

        staged.expire_at(base + STAGED_SECRET_TTL + Duration::from_secs(1));

        assert!(staged.staged().get(Provider::DeepSeek).is_none());
        assert_eq!(
            staged.staged().get(Provider::OpenAiCompatible),
            Some("compatible-key")
        );

        staged
            .expire_at(base + Duration::from_secs(60) + STAGED_SECRET_TTL + Duration::from_secs(1));
        assert!(staged.staged().get(Provider::OpenAiCompatible).is_none());
    }

    #[test]
    fn generation_cleanup_keeps_a_key_staged_in_the_same_instant() {
        let at = Instant::now();
        let mut staged = StagedSecrets::default();
        staged.insert_at(Provider::DeepSeek, "first".to_owned(), at);
        let (claimed, generation) = staged.claim();
        assert_eq!(claimed.get(Provider::DeepSeek), Some("first"));

        staged.insert_at(Provider::OpenAiCompatible, "second".to_owned(), at);
        staged.forget_up_to(generation);

        assert!(staged.staged().get(Provider::DeepSeek).is_none());
        assert_eq!(
            staged.staged().get(Provider::OpenAiCompatible),
            Some("second")
        );
    }

    #[test]
    fn a_task_started_with_no_secrets_keeps_keys_staged_while_it_runs() {
        let at = Instant::now();
        let mut staged = StagedSecrets::default();
        let (claimed, generation) = staged.claim();
        assert!(claimed.get(Provider::DeepSeek).is_none());

        staged.insert_at(Provider::DeepSeek, "later".to_owned(), at);
        staged.forget_up_to(generation);

        assert_eq!(staged.staged().get(Provider::DeepSeek), Some("later"));
    }

    #[test]
    fn event_bus_publish_is_strictly_monotonic_across_threads() {
        let bus = EventBus::new();
        let receiver = bus.subscribe();
        let threads = (0..4)
            .map(|worker| {
                let bus = bus.clone();
                std::thread::spawn(move || {
                    for index in 0..50 {
                        bus.publish(AppEvent::JobWarning(JobWarning {
                            id: format!("op-{worker}-{index}"),
                            message: "warning".to_owned(),
                        }));
                    }
                })
            })
            .collect::<Vec<_>>();
        for thread in threads {
            thread.join().unwrap();
        }

        let mut receiver = receiver;
        let mut last = 0;
        for _ in 0..200 {
            let event = receiver.try_recv().expect("queued event");
            assert!(event.seq > last, "{} after {last}", event.seq);
            last = event.seq;
        }
        assert_eq!(last, 200);
    }

    #[test]
    fn event_payloads_are_sanitized_at_the_external_boundary() {
        let mut event = AppEvent::JobFinished(JobFinished {
            id: "op-1".to_owned(),
            status: JobStatus::Failed,
            error: Some(
                "request to https://api.example.invalid/v1 failed at /tmp/koharu/scratch"
                    .to_owned(),
            ),
        });
        event.sanitize_external();
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(!serialized.contains("https://"), "{serialized}");
        assert!(!serialized.contains("/tmp/koharu"), "{serialized}");

        let mut warning = AppEvent::JobWarning(JobWarning {
            id: "op-1".to_owned(),
            message: "provider https://api.example.invalid/v1 returned /var/cache/file".to_owned(),
        });
        warning.sanitize_external();
        let serialized = serde_json::to_string(&warning).unwrap();
        assert!(!serialized.contains("https://"), "{serialized}");
        assert!(!serialized.contains("/var/cache"), "{serialized}");
    }

    #[test]
    fn subscribe_from_cursor_starts_after_previous_events() {
        let bus = EventBus::new();
        bus.publish(AppEvent::JobWarning(JobWarning {
            id: "old-1".to_owned(),
            message: "old".to_owned(),
        }));
        bus.publish(AppEvent::JobWarning(JobWarning {
            id: "old-2".to_owned(),
            message: "old".to_owned(),
        }));

        let (mut receiver, cursor) = bus.subscribe_from_cursor();
        assert_eq!(cursor, 2);

        bus.publish(AppEvent::JobWarning(JobWarning {
            id: "new".to_owned(),
            message: "new".to_owned(),
        }));
        let event = receiver.try_recv().expect("new event");
        assert_eq!(event.seq, 3);
    }
}
