//! The task subprocess boundary.
//!
//! One pipeline task loads its models in a child of the current executable.
//! The parent exports its scene into a scratch project, the child opens that
//! scratch project and runs the pipeline there, and it sends each committed
//! stage patch back so the parent can commit it to the session it already
//! owns. The child exits after `TaskExecution::release_resources`. Exiting is
//! what returns the anonymous mappings, heap, memfd allocations, and swap
//! pages the model runtimes keep after their Rust owners are dropped.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow, bail};
use koharu_config::Config;
use koharu_scene::{Patch, PatchTransfer, Revision, Snapshot};
use revision::{DeserializeRevisioned, SerializeRevisioned};
use secrecy::zeroize::Zeroize;
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    process::Command,
};

use crate::{
    Committer, ErrorKind, Pipeline, PipelineConfig, PipelineError, Report, Request, RunStatus,
    Stage, StageOutput, StopToken,
    error::summarize,
    pipeline::TaskRelease,
    progress::{self, Progress},
};

const WORKER_BINARY: &str = "pipeline-task";
const FRAME_LIMIT: usize = 512 * 1024 * 1024;

/// Runs `request` against `snapshot` inside a task subprocess.
///
/// The child works on a scratch copy of `snapshot`, so it never takes the
/// project lock the parent already holds. Every patch the child commits is
/// committed again by `committer` on the parent's session, in the same order.
///
/// `config` is the configuration the parent is running with, not the one the
/// configuration file holds: a command line override exists only in the
/// parent's memory, so the child cannot read it back by itself.
pub(crate) async fn execute(
    snapshot: Snapshot,
    request: Request,
    committer: &mut dyn Committer,
    config: WorkerConfig,
) -> Result<TaskRelease> {
    let scratch = tempfile::tempdir().context("failed to create the task scratch project")?;
    export_scene(&snapshot, scratch.path()).await?;

    let executable = worker_executable()?;
    let mut child = Command::new(executable)
        .arg(scratch.path())
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .context("failed to start the pipeline task subprocess")?;
    let mut stdin = child
        .stdin
        .take()
        .context("pipeline task subprocess has no standard input")?;
    let mut stdout = child
        .stdout
        .take()
        .context("pipeline task subprocess has no standard output")?;

    let stop = request.stop.clone();
    let progress = request.progress.clone();
    // The scratch copy has its own document and its own revision sequence, so
    // the child cannot read either off the patches it builds. The parent sends
    // its own, and the child stamps every transfer with them.
    let project = snapshot.project_id().document();
    let base = snapshot.revision();
    let assignment = WorkerAssignment::from_request(request, project, base, config)?;
    let mut input = encode(&assignment)?;
    stdin
        .write_all(&input)
        .await
        .context("failed to send the task assignment")?;
    // The frame carries the task credentials in plaintext. `clear` only sets
    // the length to zero and leaves the bytes in the allocation, so wipe them
    // before the buffer goes away, and drop the decoded assignment now rather
    // than at the end of the call.
    input.zeroize();
    drop(assignment);
    // The cancel byte rides the same stdin as the assignment. The child reads
    // the assignment by its length prefix first, so the byte never lands
    // inside a frame.
    let cancel = async {
        stop.cancelled().await;
        let _ = stdin.write_all(&[1]).await;
    };
    let read = async {
        let mut forwarder = Forwarder::new(snapshot, progress, committer);
        loop {
            let Some(frame) = read_frame(&mut stdout).await? else {
                break;
            };
            if let Some(outcome) = forwarder.apply(decode::<WorkerEvent>(&frame)?).await? {
                return Ok((outcome, forwarder.scene.revision()));
            }
        }
        Err(anyhow!(
            "task subprocess closed its output before reporting an outcome"
        ))
    };

    // The outcome always comes from `read`. Cancelling only has to deliver the
    // stop byte, after which the child finishes the run and reports the same
    // outcome, so the two branches never compete over what the caller sees.
    tokio::pin!(read);
    let (finished, final_revision) = tokio::select! {
        outcome = &mut read => outcome?,
        () = cancel => read.await?,
    };
    // The child's cancel reader is a blocking read on this pipe, and its
    // runtime shutdown waits for that read to finish before the process can
    // exit. Closing stdin is what releases it, so dropping the handle here is
    // what lets `wait` return instead of deadlocking against the child.
    drop(stdin);
    let status = child
        .wait()
        .await
        .context("failed to wait for the pipeline task subprocess")?;
    if !status.success() {
        bail!("pipeline task subprocess exited with {status}");
    }
    // The child has its own stop flag. The parent's token stays as the caller
    // left it, so a caller can reuse it for the next task.
    let _scratch = scratch;
    finished.into_release(base, final_revision)
}

/// Applies one task subprocess event stream to the parent's session.
///
/// The parent owns the revision sequence: each committed patch advances its
/// session by one revision, and the child's stamp for the next transfer is
/// checked against the snapshot this struct holds. The parent's own base and
/// final revision are what a caller reads in the report, because the child's
/// scratch copy numbers its revisions from its own first commit.
struct Forwarder<'a> {
    scene: Snapshot,
    progress: Option<crate::ProgressSink>,
    committer: &'a mut dyn Committer,
}

impl<'a> Forwarder<'a> {
    fn new(
        scene: Snapshot,
        progress: Option<crate::ProgressSink>,
        committer: &'a mut dyn Committer,
    ) -> Self {
        Self {
            scene,
            progress,
            committer,
        }
    }

    /// Applies one event and returns the outcome once the child reports it.
    async fn apply(&mut self, event: WorkerEvent) -> Result<Option<WorkerOutcome>> {
        match event {
            WorkerEvent::Progress(event) => {
                progress::emit(self.progress.as_ref(), event.try_into()?);
                Ok(None)
            }
            WorkerEvent::Patch(transfer) => {
                let stage = parse_stage(&transfer.stage)?;
                let page = transfer.page;
                let patch = Patch::from_transfer(&self.scene, transfer)
                    .context("task subprocess returned a patch for a different scene")?;
                self.scene = self
                    .committer
                    .commit(StageOutput { page, stage, patch })
                    .await
                    .with_context(|| format!("failed to commit {stage} output for page {page}"))?;
                Ok(None)
            }
            WorkerEvent::Finished(finished) => Ok(Some(finished)),
        }
    }
}

/// Locates the task subprocess binary next to the running executable.
///
/// Tests run inside the package's test harness, which lives beside the
/// compiled binaries, so the same lookup works for the application and the
/// lifecycle test.
fn worker_executable() -> Result<PathBuf> {
    let current = std::env::current_exe().context("failed to locate the current executable")?;
    let directory = current
        .parent()
        .context("current executable has no directory")?;
    let name = format!("{WORKER_BINARY}{}", std::env::consts::EXE_SUFFIX);
    let candidate = directory.join(&name);
    if candidate.is_file() {
        return Ok(candidate);
    }
    // `cargo test` places the harness in `deps` and the binaries one level up.
    let sibling = directory.join("..").join(name);
    if sibling.is_file() {
        return Ok(sibling);
    }
    bail!("pipeline task subprocess binary {WORKER_BINARY} was not found next to the application")
}

/// Copies `snapshot` into a project directory a subprocess can open.
///
/// The copy gets a fresh document identity, so a patch built against it cannot
/// be applied to the parent's project by accident. The caller sends the
/// transfer form of each patch instead, which the parent rebuilds against its
/// own snapshot.
async fn export_scene(snapshot: &Snapshot, directory: &Path) -> Result<()> {
    let checkpoint = snapshot.checkpoint()?;
    let mut blobs = Vec::new();
    for id in snapshot.blob_ids() {
        blobs.push((id, snapshot.read_blob(id).await?));
    }
    koharu_scene::Session::from_checkpoint(directory, &checkpoint, blobs)
        .await
        .context("failed to export the scene for the task subprocess")?;
    Ok(())
}

/// Entry point of the task subprocess.
///
/// The child reads one assignment, runs the pipeline against the scratch
/// project the parent exported, and writes one frame per progress event and
/// committed patch.
pub async fn run(project: PathBuf) -> Result<()> {
    let mut stdin = tokio::io::stdin();
    let mut frame = read_assignment(&mut stdin).await?;
    let decoded = decode::<WorkerAssignment>(&frame);
    // The frame is the whole assignment in plaintext, credentials included.
    // `Vec<u8>` does not zero its allocation on drop.
    frame.zeroize();
    let assignment = decoded.context("pipeline task assignment is not readable")?;
    drop(stdin);
    let mut stdout = tokio::io::stdout();
    let stop = StopToken::default();
    let cancelling = stop.clone();
    // This read stays on a plain thread on purpose. A Tokio blocking task
    // would hold up `BlockingPool::shutdown`, and this read only finishes when
    // the parent sends the stop byte or closes the pipe, so the process could
    // never exit. A detached thread is abandoned when `main` returns instead.
    let _cancel = std::thread::spawn(move || {
        let mut byte = [0_u8; 1];
        if std::io::Read::read_exact(&mut std::io::stdin(), &mut byte).is_ok() {
            cancelling.stop();
        }
    });
    let outcome = match run_assignment(&project, assignment, &mut stdout, stop).await {
        Ok(outcome) => outcome,
        Err(error) => WorkerOutcome::Failed(WorkerFailure::from_error(&error)),
    };
    write_frame(&mut stdout, &WorkerEvent::Finished(outcome)).await?;
    stdout.shutdown().await?;
    Ok(())
}

async fn run_assignment(
    project: &Path,
    assignment: WorkerAssignment,
    output: &mut tokio::io::Stdout,
    stop: StopToken,
) -> Result<WorkerOutcome> {
    // The child resolves its runtimes from the same package store as the
    // parent. Left unset it would install its own copy of every package into
    // the default cache directory before the first task can start.
    koharu_runtime::Store::configure(assignment.store.as_str())
        .context("failed to adopt the parent's runtime package store")?;
    // The child initializes the same runtimes the parent did. A CPU-only parent
    // has no llama.cpp or stable-diffusion.cpp, and retrying their init here
    // would fail the task on a machine that has no GPU.
    let device = match assignment.runtime {
        WorkerRuntime::Cpu => koharu_ml::init_cpu().await?,
        WorkerRuntime::Gpu => koharu_ml::init_gpu().await?,
        WorkerRuntime::Full => koharu_ml::init().await?,
    };
    let document = assignment.project;
    let mut base = assignment.base;
    let (mut request, config) = assignment.into_parts()?;
    request.stop = stop;
    let (progress_sender, mut progress_receiver) =
        tokio::sync::mpsc::unbounded_channel::<WorkerProgress>();
    request.progress = Some(Arc::new(move |event| {
        let _ = progress_sender.send(WorkerProgress::from(event));
    }));
    let pipeline = Pipeline::from_config(config.pipeline()?, config.providers()?, device)?;
    let mut session = koharu_scene::Session::open(project).await?;
    let snapshot = session.snapshot();
    let mut committer = WorkerCommitter {
        output,
        session: &mut session,
        progress: &mut progress_receiver,
        project: document,
        base: &mut base,
    };
    let task = pipeline.execute(snapshot, request, &mut committer).await;
    committer.drain_progress().await?;
    let release = task.release_resources().await;
    Ok(WorkerOutcome::from_release(release))
}

struct WorkerCommitter<'a, W> {
    output: &'a mut W,
    session: &'a mut koharu_scene::Session,
    progress: &'a mut tokio::sync::mpsc::UnboundedReceiver<WorkerProgress>,
    /// The parent's document. The scratch copy has a different one.
    project: koharu_scene::DocumentId,
    /// The revision the parent's next commit expects, advanced after each one.
    base: &'a mut Revision,
}

#[async_trait::async_trait]
impl<W: AsyncWrite + Unpin + Send> Committer for WorkerCommitter<'_, W> {
    async fn commit(&mut self, output: StageOutput) -> Result<Snapshot> {
        self.drain_progress().await?;
        let stage = output.stage.to_string();
        let page = output.page;
        // The patch was built against the scratch copy, whose document and
        // revision the parent would reject. The parent commits these in order
        // and nothing else writes to its session during the task, so its
        // revision advances by one per forwarded patch.
        let mut transfer = output.patch.to_transfer(stage, page);
        transfer.project = self.project;
        transfer.base = *self.base;
        let previous = self.session.snapshot().revision();
        let snapshot = self.session.commit(output.patch).await?.snapshot;
        // `Session::commit` returns the revision unchanged for a patch with no
        // operations, and the parent's commit of the rebuilt transfer does the
        // same. Forwarding such a stage would move this side's stamp one
        // revision past the parent, and every later transfer would be rejected
        // with `RevisionConflict`; a stage that changed nothing sends no patch,
        // exactly as the parent's own session would advance nothing for it.
        if snapshot.revision() == previous {
            return Ok(snapshot);
        }
        write_frame(self.output, &WorkerEvent::Patch(transfer)).await?;
        *self.base = self
            .base
            .next()
            .context("parent revision overflow while forwarding a committed stage")?;
        Ok(snapshot)
    }
}

impl<W> WorkerCommitter<'_, W>
where
    W: AsyncWrite + Unpin,
{
    async fn drain_progress(&mut self) -> Result<()> {
        while let Ok(progress) = self.progress.try_recv() {
            write_frame(self.output, &WorkerEvent::Progress(progress)).await?;
        }
        Ok(())
    }
}

/// The configuration the parent is running with.
///
/// [`Pipeline::from_config`] receives the caller's live handles, and a command
/// line override such as `--ocr manga-ocr` exists only in that in-memory value.
/// The child cannot read it back from the configuration file, so the parent
/// serializes what it is actually running with.
#[revision::revisioned(revision = 1)]
#[derive(Clone, Default)]
pub(crate) struct WorkerConfig {
    pipeline: String,
    providers: String,
}

impl WorkerConfig {
    pub(crate) fn read(
        pipeline: &Config<PipelineConfig>,
        providers: &Config<koharu_translator::ProvidersConfig>,
    ) -> Result<Self> {
        Ok(Self {
            pipeline: serde_json::to_string(&*pipeline.read()?)?,
            providers: serde_json::to_string(&*providers.read()?)?,
        })
    }

    fn pipeline(&self) -> Result<Config<PipelineConfig>> {
        Ok(Config::memory(serde_json::from_str(&self.pipeline)?))
    }

    fn providers(&self) -> Result<Config<koharu_translator::ProvidersConfig>> {
        Ok(Config::memory(serde_json::from_str(&self.providers)?))
    }
}

#[revision::revisioned(revision = 3)]
#[derive(Clone)]
struct WorkerAssignment {
    operation: String,
    scope: String,
    inpainting_mask: Option<WorkerMask>,
    /// The parent's document, written into every patch the child sends back.
    project: koharu_scene::DocumentId,
    /// The parent's revision when the task started.
    base: Revision,
    runtime: WorkerRuntime,
    /// The package store the parent resolved its runtimes from. Without it the
    /// child falls back to the default cache directory and installs its own
    /// copy of Torch, stable-diffusion.cpp, and the model packages.
    store: String,
    /// The provider credentials this task may use. The scratch project the
    /// parent exports holds only scene data, so the assignment frame is the
    /// only place the keys cross the process boundary.
    #[revision(start = 2)]
    secrets: koharu_translator::ProviderSecrets,
    /// The configuration the parent is running with.
    #[revision(start = 3)]
    config: WorkerConfig,
}

/// Which ML runtimes the parent initialized, so the child initializes the same
/// ones instead of discovering a GPU the parent deliberately skipped.
#[revision::revisioned(revision = 1)]
#[derive(Clone, Copy)]
enum WorkerRuntime {
    /// Torch only.
    Cpu,
    /// Torch and stable-diffusion.cpp.
    Gpu,
    /// Torch, llama.cpp, and stable-diffusion.cpp.
    Full,
}

impl WorkerRuntime {
    /// Reads the runtimes the parent initialized. A parent that never
    /// initialized any, such as the in-process test pipeline, has only Torch
    /// available, so the child does the same.
    fn current() -> Self {
        match koharu_ml::runtime_init() {
            Some(koharu_ml::RuntimeInit::Gpu) => Self::Gpu,
            Some(koharu_ml::RuntimeInit::Full) => Self::Full,
            Some(koharu_ml::RuntimeInit::Cpu) | None => Self::Cpu,
        }
    }
}

#[revision::revisioned(revision = 1)]
#[derive(Clone)]
struct WorkerMask {
    page: koharu_scene::EntityId,
    png: Vec<u8>,
}

impl WorkerAssignment {
    fn from_request(
        request: Request,
        project: koharu_scene::DocumentId,
        base: Revision,
        config: WorkerConfig,
    ) -> Result<Self> {
        Ok(Self {
            operation: serde_json::to_string(&request.operation)?,
            scope: serde_json::to_string(&request.scope)?,
            inpainting_mask: request.inpainting_mask.map(|mask| WorkerMask {
                page: mask.page,
                png: mask.png.to_vec(),
            }),
            project,
            base,
            runtime: WorkerRuntime::current(),
            store: koharu_runtime::Store::root().display().to_string(),
            secrets: request.secrets,
            config,
        })
    }

    /// The request the child runs and the configuration it runs with.
    fn into_parts(self) -> Result<(Request, WorkerConfig)> {
        Ok((
            Request {
                operation: serde_json::from_str(&self.operation)?,
                scope: serde_json::from_str(&self.scope)?,
                stop: StopToken::default(),
                progress: None,
                inpainting_mask: self.inpainting_mask.map(|mask| crate::InpaintingMask {
                    page: mask.page,
                    png: Arc::from(mask.png),
                }),
                secrets: self.secrets,
            },
            self.config,
        ))
    }
}

#[revision::revisioned(revision = 1)]
enum WorkerEvent {
    Progress(WorkerProgress),
    Patch(PatchTransfer),
    Finished(WorkerOutcome),
}

#[revision::revisioned(revision = 1)]
enum WorkerProgress {
    Started {
        pages: Vec<koharu_scene::EntityId>,
        stages: Vec<String>,
    },
    Loading {
        page: koharu_scene::EntityId,
        stage: String,
        model: String,
    },
    Running {
        page: koharu_scene::EntityId,
        stage: String,
        model: String,
    },
    Finished {
        page: koharu_scene::EntityId,
        stage: String,
        model: String,
        elapsed_ms: u64,
    },
    Skipped {
        page: koharu_scene::EntityId,
        stage: String,
    },
}

impl From<Progress> for WorkerProgress {
    fn from(progress: Progress) -> Self {
        match progress {
            Progress::Started { pages, stages } => Self::Started {
                pages,
                stages: stages.iter().map(ToString::to_string).collect(),
            },
            Progress::Loading { page, stage, model } => Self::Loading {
                page,
                stage: stage.to_string(),
                model,
            },
            Progress::Running { page, stage, model } => Self::Running {
                page,
                stage: stage.to_string(),
                model,
            },
            Progress::Finished {
                page,
                stage,
                model,
                elapsed,
            } => Self::Finished {
                page,
                stage: stage.to_string(),
                model,
                elapsed_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            },
            Progress::Skipped { page, stage } => Self::Skipped {
                page,
                stage: stage.to_string(),
            },
        }
    }
}

impl TryFrom<WorkerProgress> for Progress {
    type Error = anyhow::Error;

    fn try_from(progress: WorkerProgress) -> Result<Self> {
        Ok(match progress {
            WorkerProgress::Started { pages, stages } => Self::Started {
                pages,
                stages: stages
                    .iter()
                    .map(|name| parse_stage(name))
                    .collect::<Result<_>>()?,
            },
            WorkerProgress::Loading { page, stage, model } => Self::Loading {
                page,
                stage: parse_stage(&stage)?,
                model,
            },
            WorkerProgress::Running { page, stage, model } => Self::Running {
                page,
                stage: parse_stage(&stage)?,
                model,
            },
            WorkerProgress::Finished {
                page,
                stage,
                model,
                elapsed_ms,
            } => Self::Finished {
                page,
                stage: parse_stage(&stage)?,
                model,
                elapsed: Duration::from_millis(elapsed_ms),
            },
            WorkerProgress::Skipped { page, stage } => Self::Skipped {
                page,
                stage: parse_stage(&stage)?,
            },
        })
    }
}

#[revision::revisioned(revision = 1)]
enum WorkerOutcome {
    Completed(WorkerReport),
    Failed(WorkerFailure),
}

#[revision::revisioned(revision = 1)]
struct WorkerReport {
    status: WorkerStatus,
    completed: u64,
    total: u64,
    elapsed_ms: u64,
    released_models: Vec<WorkerModelRelease>,
    image_cache_items: u64,
}

#[revision::revisioned(revision = 1)]
enum WorkerStatus {
    Completed,
    Stopped,
}

#[revision::revisioned(revision = 1)]
struct WorkerFailure {
    stage: Option<String>,
    kind: WorkerErrorKind,
    message: String,
    released_models: Vec<WorkerModelRelease>,
    image_cache_items: u64,
}

#[revision::revisioned(revision = 1)]
enum WorkerErrorKind {
    InvalidInput,
    ModelLoad,
    Processing,
    Commit,
    InvalidOutput,
}

#[revision::revisioned(revision = 1)]
struct WorkerModelRelease {
    stage: String,
    released: bool,
}

impl WorkerOutcome {
    fn from_release(release: TaskRelease) -> Self {
        let released_models = worker_releases(&release.released_models);
        let image_cache_items = u64::try_from(release.image_cache_items).unwrap_or(u64::MAX);
        match release.result {
            Ok(report) => Self::Completed(WorkerReport {
                status: match report.status {
                    RunStatus::Completed => WorkerStatus::Completed,
                    RunStatus::Stopped => WorkerStatus::Stopped,
                },
                completed: u64::try_from(report.completed).unwrap_or(u64::MAX),
                total: u64::try_from(report.total).unwrap_or(u64::MAX),
                elapsed_ms: u64::try_from(report.elapsed.as_millis()).unwrap_or(u64::MAX),
                released_models,
                image_cache_items,
            }),
            Err(error) => {
                // The chain names provider endpoints, the runtime package store,
                // and local file paths. The producing process logs it whole;
                // `summary` rewrites the addresses and sends the rest, and the
                // parent adds the stage prefix back when it rebuilds the error.
                tracing::error!(
                    stage = error.stage.map(|stage| stage.to_string()),
                    kind = ?error.kind,
                    error = %format!("{error:#}"),
                    "pipeline task failed"
                );
                Self::Failed(WorkerFailure {
                    stage: error.stage.map(|stage| stage.to_string()),
                    kind: WorkerErrorKind::from(error.kind),
                    message: error.summary(),
                    released_models,
                    image_cache_items,
                })
            }
        }
    }

    /// Builds the caller's release from the outcome and the parent's revisions.
    ///
    /// The child numbers its revisions in the scratch copy, so only the parent
    /// knows which revisions of its own session this task started from and
    /// ended at.
    fn into_release(self, base: Revision, final_revision: Revision) -> Result<TaskRelease> {
        match self {
            Self::Completed(report) => Ok(TaskRelease {
                result: Ok(Report {
                    status: match report.status {
                        WorkerStatus::Completed => RunStatus::Completed,
                        WorkerStatus::Stopped => RunStatus::Stopped,
                    },
                    base,
                    final_revision,
                    completed: usize::try_from(report.completed).unwrap_or(usize::MAX),
                    total: usize::try_from(report.total).unwrap_or(usize::MAX),
                    elapsed: Duration::from_millis(report.elapsed_ms),
                    released_models: model_releases(&report.released_models)?,
                }),
                released_models: model_releases(&report.released_models)?,
                image_cache_items: usize::try_from(report.image_cache_items).unwrap_or(usize::MAX),
            }),
            Self::Failed(failure) => Ok(TaskRelease {
                result: Err(PipelineError::new(
                    failure.kind.into(),
                    failure.stage.as_deref().map(parse_stage).transpose()?,
                    anyhow!(failure.message),
                )),
                released_models: model_releases(&failure.released_models)?,
                image_cache_items: usize::try_from(failure.image_cache_items).unwrap_or(usize::MAX),
            }),
        }
    }
}

impl WorkerFailure {
    /// Summarizes a failure that happened outside the pipeline run.
    ///
    /// Same rule as [`WorkerOutcome::from_release`]: [`summarize`] sends the
    /// chain with its addresses rewritten, and the parent adds the prefix.
    fn from_error(error: &anyhow::Error) -> Self {
        tracing::error!(
            error = %format!("{error:#}"),
            "pipeline task failed before the run started"
        );
        Self {
            stage: None,
            kind: WorkerErrorKind::Processing,
            message: summarize(error),
            released_models: Vec::new(),
            image_cache_items: 0,
        }
    }
}

impl From<ErrorKind> for WorkerErrorKind {
    fn from(kind: ErrorKind) -> Self {
        match kind {
            ErrorKind::InvalidInput => Self::InvalidInput,
            ErrorKind::ModelLoad => Self::ModelLoad,
            ErrorKind::Processing => Self::Processing,
            ErrorKind::Commit => Self::Commit,
            ErrorKind::InvalidOutput => Self::InvalidOutput,
        }
    }
}

impl From<WorkerErrorKind> for ErrorKind {
    fn from(kind: WorkerErrorKind) -> Self {
        match kind {
            WorkerErrorKind::InvalidInput => Self::InvalidInput,
            WorkerErrorKind::ModelLoad => Self::ModelLoad,
            WorkerErrorKind::Processing => Self::Processing,
            WorkerErrorKind::Commit => Self::Commit,
            WorkerErrorKind::InvalidOutput => Self::InvalidOutput,
        }
    }
}

fn parse_stage(name: &str) -> Result<Stage> {
    name.parse()
        .with_context(|| format!("task subprocess returned an unknown stage {name}"))
}

fn worker_releases(releases: &[(Stage, bool)]) -> Vec<WorkerModelRelease> {
    releases
        .iter()
        .map(|(stage, released)| WorkerModelRelease {
            stage: stage.to_string(),
            released: *released,
        })
        .collect()
}

fn model_releases(releases: &[WorkerModelRelease]) -> Result<Vec<(Stage, bool)>> {
    releases
        .iter()
        .map(|release| Ok((parse_stage(&release.stage)?, release.released)))
        .collect()
}

fn encode<T: SerializeRevisioned>(value: &T) -> Result<Vec<u8>> {
    let mut body = revision::to_vec(value)?;
    let mut frame = Vec::with_capacity(4 + body.len());
    let length = u32::try_from(body.len()).context("frame exceeds 4 GiB")?;
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&body);
    body.zeroize();
    Ok(frame)
}

fn decode<T: DeserializeRevisioned>(frame: &[u8]) -> Result<T> {
    revision::from_slice(frame).context("failed to decode a task subprocess frame")
}

async fn write_frame<W>(output: &mut W, event: &WorkerEvent) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let frame = encode(event)?;
    output.write_all(&frame).await?;
    output.flush().await?;
    Ok(())
}

async fn read_frame<R>(input: &mut R) -> Result<Option<Vec<u8>>>
where
    R: AsyncRead + Unpin,
{
    let mut length = [0_u8; 4];
    match input.read_exact(&mut length).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error).context("failed to read a task subprocess frame"),
    }
    let length = usize::try_from(u32::from_le_bytes(length))?;
    if length > FRAME_LIMIT {
        bail!("task subprocess frame exceeds {FRAME_LIMIT} bytes");
    }
    let mut frame = vec![0_u8; length];
    input
        .read_exact(&mut frame)
        .await
        .context("task subprocess frame ended early")?;
    Ok(Some(frame))
}

async fn read_assignment(input: &mut tokio::io::Stdin) -> Result<Vec<u8>> {
    let mut length = [0_u8; 4];
    input
        .read_exact(&mut length)
        .await
        .context("pipeline task assignment is empty")?;
    let length = usize::try_from(u32::from_le_bytes(length))?;
    if length > FRAME_LIMIT {
        bail!("pipeline task assignment exceeds {FRAME_LIMIT} bytes");
    }
    let mut encoded = vec![0_u8; length];
    input
        .read_exact(&mut encoded)
        .await
        .context("pipeline task assignment ended early")?;
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    use koharu_scene::{At, EntityId, PageDraft, Session};

    /// Commits forwarded patches to the parent's own session, as the
    /// application and the headless server do.
    struct SessionCommitter<'a>(&'a mut Session);

    #[async_trait::async_trait]
    impl Committer for SessionCommitter<'_> {
        async fn commit(&mut self, output: StageOutput) -> Result<Snapshot> {
            Ok(self.0.commit(output.patch).await?.snapshot)
        }
    }

    async fn session_with_a_page() -> (Session, EntityId) {
        let mut session = Session::memory().await.unwrap();
        let mut page = None;
        let patch = session
            .snapshot()
            .patch(|edit| {
                page = Some(edit.add_page(PageDraft::new("page", 100.0, 100.0), At::End)?);
                Ok(())
            })
            .unwrap();
        session.commit(patch).await.unwrap();
        (session, page.expect("page ID is assigned by the edit"))
    }

    /// A stage that changed nothing must not shift the child's revision stamp:
    /// `Session::commit` returns the revision unchanged for a patch with no
    /// operations on both sides of the process boundary, and a stamp that
    /// advanced anyway fails the next stage with `RevisionConflict`.
    #[tokio::test]
    async fn a_stage_that_changed_nothing_keeps_the_parent_revision_in_lockstep() {
        let (mut parent, page) = session_with_a_page().await;
        let parent_base = parent.snapshot().revision();
        let project = parent.project_id().document();

        // The child's scratch copy, exported exactly as `execute` does.
        let directory = tempfile::tempdir().unwrap();
        export_scene(&parent.snapshot(), directory.path())
            .await
            .unwrap();
        let mut child = Session::open(directory.path()).await.unwrap();

        let (mut writer, mut reader) = tokio::io::duplex(1 << 20);
        let (_progress_sender, mut progress) = tokio::sync::mpsc::unbounded_channel();
        // A blank page: detection wrote nothing, so the stage patch has no
        // operations.
        let empty = child.snapshot().patch(|_| Ok(())).unwrap();
        // The next stage of the same task, built on the state the empty patch
        // leaves behind.
        let second = child
            .snapshot()
            .patch(|edit| {
                edit.add_page(PageDraft::new("second", 100.0, 100.0), At::End)?;
                Ok(())
            })
            .unwrap();
        let mut base = parent_base;
        {
            let mut committer = WorkerCommitter {
                output: &mut writer,
                session: &mut child,
                progress: &mut progress,
                project,
                base: &mut base,
            };
            committer
                .commit(StageOutput {
                    page,
                    stage: Stage::Detection,
                    patch: empty,
                })
                .await
                .unwrap();
            committer
                .commit(StageOutput {
                    page,
                    stage: Stage::Ocr,
                    patch: second,
                })
                .await
                .unwrap();
        }
        drop(writer);
        assert_eq!(base, parent_base.next().unwrap(), "one forwarded patch");

        let start = parent.snapshot();
        let mut session_committer = SessionCommitter(&mut parent);
        let mut forwarder = Forwarder::new(start, None, &mut session_committer);
        while let Some(frame) = read_frame(&mut reader).await.unwrap() {
            let event = decode::<WorkerEvent>(&frame).unwrap();
            assert!(
                forwarder.apply(event).await.is_ok(),
                "the parent must accept every forwarded stage"
            );
        }
        assert_eq!(
            forwarder.scene.revision(),
            parent_base.next().unwrap(),
            "the parent advanced by exactly the one stage that changed something"
        );
    }

    /// The configuration the caller holds reaches the assignment frame the
    /// child decodes, including values that exist only in memory.
    #[test]
    fn the_assignment_carries_the_callers_live_configuration() {
        let config = PipelineConfig {
            ocr: crate::OcrModel::MangaOcr,
            translation: crate::TranslationConfig {
                model: koharu_translator::ModelSelection {
                    provider: koharu_translator::Provider::Local,
                    model: Some("gemma4-12b-it".to_owned()),
                    quantization: None,
                    vision: true,
                    reasoning: true,
                },
                target_language: koharu_translator::Language::Japanese,
                instructions: Some("Keep honorifics.".to_owned()),
                ..crate::TranslationConfig::default()
            },
            detection: crate::DetectionModel::KoharuLayoutRFDetrSeg2XL(
                crate::KoharuLayoutRFDetrSeg2XLConfig {
                    text_threshold: Some(0.25),
                    ..Default::default()
                },
            ),
            inpainting: crate::InpaintingModel::Flux2Klein(crate::Flux2KleinConfig {
                prompt: "Keep the line art.".to_owned(),
            }),
            ..PipelineConfig::default()
        };
        let providers = koharu_translator::ProvidersConfig::default();
        let worker =
            WorkerConfig::read(&Config::memory(config.clone()), &Config::memory(providers))
                .unwrap();

        let assignment = WorkerAssignment::from_request(
            Request::default(),
            koharu_scene::DocumentId::new(),
            Revision::ZERO,
            worker,
        )
        .unwrap();
        let frame = encode(&assignment).unwrap();
        let decoded: WorkerAssignment = decode(&frame[4..]).unwrap();
        let pipeline = decoded.config.pipeline().unwrap();
        let pipeline = pipeline.read().unwrap();

        assert_eq!(pipeline.ocr, config.ocr);
        assert_eq!(pipeline.translation, config.translation);
        assert_eq!(pipeline.detection().unwrap(), config.detection().unwrap());
        assert_eq!(pipeline.inpainting().unwrap(), config.inpainting().unwrap());
    }

    /// The failure chain names internal endpoints and paths, so those are
    /// rewritten before it crosses the boundary; the stage prefix belongs to
    /// the parent, which adds it exactly once.
    #[test]
    fn a_failure_sent_to_the_parent_is_redacted_and_names_its_stage_once() {
        let error = anyhow!("failed to download https://internal.example/models.tar")
            .context("failed to load paddleocr-vl-1.6");
        let failure = WorkerFailure::from_error(&error);
        assert_eq!(
            failure.message,
            "failed to load paddleocr-vl-1.6: failed to download [url]"
        );
        assert!(!failure.message.contains("https://"));

        let release = TaskRelease {
            result: Err(PipelineError::new(
                ErrorKind::ModelLoad,
                Some(Stage::Ocr),
                anyhow!("connection to https://internal.example/models.tar refused")
                    .context("failed to load paddleocr-vl-1.6"),
            )),
            released_models: vec![(Stage::Ocr, true)],
            image_cache_items: 3,
        };
        let outcome = WorkerOutcome::from_release(release);
        let WorkerOutcome::Failed(failure) = &outcome else {
            panic!("a failed release must produce a failure outcome")
        };
        assert_eq!(
            failure.message,
            "failed to load paddleocr-vl-1.6: connection to [url] refused"
        );
        assert!(!failure.message.contains("https://"));
        assert!(!failure.message.contains("internal.example"));

        let base = Revision::ZERO;
        let release = outcome.into_release(base, base).unwrap();
        let error = release.result.unwrap_err();
        assert_eq!(error.kind, ErrorKind::ModelLoad);
        assert_eq!(error.stage, Some(Stage::Ocr));
        assert_eq!(release.released_models, vec![(Stage::Ocr, true)]);
        assert_eq!(release.image_cache_items, 3);
        let message = error.to_string();
        assert_eq!(
            message,
            "pipeline ocr failed: failed to load paddleocr-vl-1.6: connection to [url] refused"
        );
        assert_eq!(message.matches("pipeline ocr failed:").count(), 1);
        assert!(!format!("{error:#}").contains("internal.example"));
    }

    /// The reason a model reported is the diagnosis the caller acts on, so it
    /// crosses the boundary with the chain that leads to it.
    #[test]
    fn a_provider_status_survives_the_boundary() {
        let release = TaskRelease {
            result: Err(PipelineError::new(
                ErrorKind::Processing,
                Some(Stage::Translation),
                anyhow!("deepseek API request failed with HTTP 429: rate limited")
                    .context("deepseek failed"),
            )),
            released_models: Vec::new(),
            image_cache_items: 0,
        };
        let base = Revision::ZERO;
        let error = WorkerOutcome::from_release(release)
            .into_release(base, base)
            .unwrap()
            .result
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "pipeline translation failed: deepseek failed: \
             deepseek API request failed with HTTP 429: rate limited"
        );
    }

    /// The report a caller reads carries the parent's revisions, not the
    /// scratch copy's.
    #[test]
    fn a_completed_outcome_reports_the_parents_revisions() {
        let release = TaskRelease {
            result: Ok(Report {
                status: RunStatus::Completed,
                base: Revision::ZERO,
                final_revision: Revision::ZERO,
                completed: 2,
                total: 2,
                elapsed: Duration::from_millis(5),
                released_models: Vec::new(),
            }),
            released_models: Vec::new(),
            image_cache_items: 0,
        };
        let base = Revision::ZERO.next().unwrap();
        let final_revision = base.next().unwrap();
        let report = WorkerOutcome::from_release(release)
            .into_release(base, final_revision)
            .unwrap()
            .result
            .unwrap();
        assert_eq!(report.base, base);
        assert_eq!(report.final_revision, final_revision);
    }
}
