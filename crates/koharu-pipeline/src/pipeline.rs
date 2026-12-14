use std::sync::{Arc, Weak};

use anyhow::{Context as _, Result};
use arc_swap::ArcSwap;
use koharu_config::Config;
use koharu_scene::Snapshot;

use crate::{
    Committer, PipelineConfig, PipelineError, Report, Request, ResourceSnapshot, Stage,
    execution::{Execution, RunOutcome},
    resources::ResourceMonitor,
    stage_runner::StageRunner,
    worker::WorkerConfig,
};

#[derive(Clone)]
pub struct Pipeline {
    current: Arc<ArcSwap<StageRunner>>,
    resources: Arc<ResourceMonitor>,
    execution: Arc<tokio::sync::Mutex<()>>,
    /// The live configuration this pipeline was built from.
    ///
    /// A task subprocess cannot read these values back from the configuration
    /// file: a command line override such as `--ocr manga-ocr` exists only in
    /// the in-memory handle the caller passed to [`Self::from_config`], so the
    /// parent sends the values it is actually running with.
    config: Config<PipelineConfig>,
    providers: Config<koharu_translator::ProvidersConfig>,
    /// The shutdown feed of the background configuration watcher.
    ///
    /// The last `Pipeline` handle drops this sender, which closes the feed. The
    /// watcher's `changed()` then returns an error and the task returns; a
    /// `JoinHandle` would not do, because dropping one detaches the task instead
    /// of stopping it.
    _watch: Arc<tokio::sync::watch::Sender<()>>,
}

impl Pipeline {
    pub fn load(device: koharu_ml::Device) -> Result<Self> {
        Self::from_config(
            PipelineConfig::load()?,
            koharu_translator::ProvidersConfig::load()?,
            device,
        )
    }

    #[tracing::instrument(skip_all)]
    pub fn from_config(
        config: Config<PipelineConfig>,
        providers: Config<koharu_translator::ProvidersConfig>,
        device: koharu_ml::Device,
    ) -> Result<Self> {
        let translator =
            koharu_translator::Translator::from_config(device.clone(), providers.clone())?;
        let resources = ResourceMonitor::new(&device);
        // Subscribe before the first read, so a change that lands between
        // building this runner and the watcher's first poll is still applied.
        let changes = config.subscribe();
        let runner = {
            let value = config.read()?;
            StageRunner::new(&value, translator.clone(), &device, resources.clone())?
        };
        let current = Arc::new(ArcSwap::from_pointee(runner));
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(());
        tokio::runtime::Handle::try_current()
            .context("pipeline requires a Tokio runtime")?
            .spawn(watch_configuration(
                config.clone(),
                translator,
                device,
                Arc::downgrade(&current),
                Arc::downgrade(&resources),
                changes,
                shutdown_rx,
            ));
        Ok(Self {
            current,
            resources,
            execution: Arc::new(tokio::sync::Mutex::new(())),
            config,
            providers,
            _watch: Arc::new(shutdown),
        })
    }

    pub fn subscribe_resources(&self) -> tokio::sync::watch::Receiver<ResourceSnapshot> {
        self.resources.start();
        self.resources.subscribe()
    }

    /// Runs one task in a subprocess and returns after that subprocess exits.
    ///
    /// The subprocess loads the models, commits each stage into a scratch copy
    /// of `snapshot`, and reports the committed patches back. `committer`
    /// applies those patches to the caller's session, so the caller's session
    /// keeps its own lock and its own undo history. The subprocess exits once
    /// it has released its models and image cache, which is the point where the
    /// operating system reclaims the memory the model runtimes retain.
    #[tracing::instrument(skip_all)]
    pub async fn execute_in_subprocess(
        &self,
        snapshot: Snapshot,
        request: Request,
        committer: &mut dyn Committer,
    ) -> Result<TaskRelease> {
        let _execution = self.execution.lock().await;
        let config = WorkerConfig::read(&self.config, &self.providers)?;
        crate::worker::execute(snapshot, request, committer, config).await
    }

    #[tracing::instrument(skip_all)]
    pub async fn execute(
        &self,
        snapshot: Snapshot,
        request: Request,
        committer: &mut dyn Committer,
    ) -> TaskExecution {
        let _execution = self.execution.lock().await;
        let runner = self.current.load_full();
        let RunOutcome { result, images } = match Execution::new(
            runner.clone(),
            self.resources.clone(),
            snapshot,
            request,
            committer,
        ) {
            Ok(execution) => execution.run().await,
            Err(error) => RunOutcome {
                result: Err(error),
                images: Vec::new(),
            },
        };
        TaskExecution {
            result,
            runner,
            images,
            execution: self.execution.clone(),
        }
    }
}

/// Rebuilds the stage runner whenever the caller's configuration changes.
///
/// `runner` and `resources` are weak on purpose: the watcher must not be the
/// reason a stage runner, and with it every loaded model and the resource
/// monitor behind it, outlives the pipeline that owns them. The task returns as
/// soon as `shutdown` closes or a weak handle no longer upgrades.
async fn watch_configuration(
    config: Config<PipelineConfig>,
    translator: koharu_translator::Translator,
    device: koharu_ml::Device,
    runner: Weak<ArcSwap<StageRunner>>,
    resources: Weak<ResourceMonitor>,
    mut changes: tokio::sync::watch::Receiver<koharu_config::ConfigRevision>,
    mut shutdown: tokio::sync::watch::Receiver<()>,
) {
    loop {
        tokio::select! {
            changed = changes.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            _ = shutdown.changed() => return,
        }
        let (Some(current), Some(resources)) = (runner.upgrade(), resources.upgrade()) else {
            return;
        };
        match config
            .read()
            .and_then(|value| StageRunner::new(&value, translator.clone(), &device, resources))
        {
            Ok(runner) => current.store(Arc::new(runner)),
            Err(error) => tracing::error!(%error, "failed to reload pipeline"),
        }
    }
}

pub struct TaskExecution {
    result: std::result::Result<Report, PipelineError>,
    runner: Arc<StageRunner>,
    images: Vec<Arc<crate::ImageCache>>,
    /// The task session this execution ran in.
    execution: Arc<tokio::sync::Mutex<()>>,
}

impl TaskExecution {
    /// Releases the models and the decoded images this task holds.
    ///
    /// The task session is taken for the whole release. Another task may have
    /// started as soon as the run returned, and unloading a model that task is
    /// running against fails it, so the release waits for that task to finish
    /// instead of walking in under it.
    pub async fn release_resources(self) -> TaskRelease {
        let _execution = self.execution.lock().await;
        let released_models = self.runner.release_task_models().await;
        for images in &self.images {
            images.clear();
        }
        let image_cache_items = self.images.iter().map(|images| images.len()).sum();
        TaskRelease {
            result: self.result,
            released_models,
            image_cache_items,
        }
    }
}

pub struct TaskRelease {
    pub result: std::result::Result<Report, PipelineError>,
    pub released_models: Vec<(Stage, bool)>,
    pub image_cache_items: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use anyhow::anyhow;

    use crate::StageOutput;

    /// Runs a task against a session that refuses to commit, which is enough to
    /// exercise everything around the commit boundary.
    struct RejectCommitter;

    #[async_trait::async_trait]
    impl Committer for RejectCommitter {
        async fn commit(&mut self, _output: StageOutput) -> Result<Snapshot> {
            Err(anyhow!("the release lock test must not commit"))
        }
    }

    fn pipeline() -> Pipeline {
        Pipeline::from_config(
            Config::memory(PipelineConfig::default()),
            Config::memory(koharu_translator::ProvidersConfig::default()),
            koharu_ml::Device::cpu(),
        )
        .unwrap()
    }

    async fn empty_snapshot() -> Snapshot {
        koharu_scene::Session::memory().await.unwrap().snapshot()
    }

    /// The configuration watcher must not keep the stage runner, the resource
    /// monitor behind it, or its own task alive once every `Pipeline` handle is
    /// gone.
    #[tokio::test]
    async fn dropping_every_pipeline_handle_releases_the_background_work() {
        let pipeline = pipeline();
        // Start the resource poller, so the test covers the task as well as the
        // monitor value. It samples through a weak handle.
        let _resources = pipeline.subscribe_resources();
        let runner = Arc::downgrade(&pipeline.current);
        let resources = Arc::downgrade(&pipeline.resources);

        drop(pipeline);

        for _ in 0..1_000 {
            if runner.upgrade().is_none() && resources.upgrade().is_none() {
                return;
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            runner.upgrade().is_none(),
            "the configuration watcher still holds the stage runner after the last handle was dropped"
        );
        assert!(
            resources.upgrade().is_none(),
            "the configuration watcher still holds the resource monitor after the last handle was dropped"
        );
    }

    /// The watcher itself ends when its shutdown feed closes, so the task does
    /// not stay parked for the life of the process.
    #[tokio::test]
    async fn the_configuration_watcher_ends_when_its_shutdown_feed_closes() {
        let config = Config::memory(PipelineConfig::default());
        let provider = Config::memory(koharu_translator::ProvidersConfig::default());
        let device = koharu_ml::Device::cpu();
        let translator =
            koharu_translator::Translator::from_config(device.clone(), provider).unwrap();
        let resources = ResourceMonitor::new(&device);
        let current = Arc::new(ArcSwap::from_pointee(
            StageRunner::new(
                &PipelineConfig::default(),
                translator.clone(),
                &device,
                resources.clone(),
            )
            .unwrap(),
        ));
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(());
        let changes = config.subscribe();

        let watcher = tokio::spawn(watch_configuration(
            config,
            translator,
            device,
            Arc::downgrade(&current),
            Arc::downgrade(&resources),
            changes,
            shutdown_rx,
        ));
        tokio::task::yield_now().await;
        assert!(!watcher.is_finished());

        drop(shutdown);
        tokio::time::timeout(Duration::from_secs(1), watcher)
            .await
            .expect("closing the shutdown feed must end the watcher")
            .unwrap();
    }

    /// A reload still reaches the runner while a handle is alive.
    #[tokio::test]
    async fn a_configuration_change_replaces_the_stage_runner() {
        let config = Config::memory(PipelineConfig::default());
        let pipeline = Pipeline::from_config(
            config.clone(),
            Config::memory(koharu_translator::ProvidersConfig::default()),
            koharu_ml::Device::cpu(),
        )
        .unwrap();
        let before = pipeline.current.load_full();

        config.write().unwrap().ocr = crate::OcrModel::MangaOcr;
        for _ in 0..1_000 {
            if !Arc::ptr_eq(&before, &pipeline.current.load_full()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("the watcher did not apply a configuration change");
    }

    /// `release_resources` must not unload models while a task holds the task
    /// session.
    #[tokio::test]
    async fn release_resources_waits_for_a_running_task() {
        let pipeline = pipeline();
        let task = pipeline
            .execute(
                empty_snapshot().await,
                Request::default(),
                &mut RejectCommitter,
            )
            .await;
        assert!(task.result.is_ok());

        // Another task holds the session from here on.
        let guard = pipeline.execution.lock().await;
        let release = tokio::spawn(async move { task.release_resources().await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !release.is_finished(),
            "release must wait for the task that holds the session"
        );

        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), release)
            .await
            .expect("release must finish once the session is free")
            .unwrap();
    }
}
