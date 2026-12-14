//! POST /pipelines - start a pipeline run as a long-running operation.
//!
//! Returns an operationId. Progress, warnings, and completion flow through
//! the /events SSE stream. Cancellation goes to DELETE /operations/{id}.

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context as _, bail};
use axum::{Json, Router, extract::State, routing::post};
use koharu_pipeline::{
    Committer, InpaintingModel, OcrModel, Operation, PipelineConfig, Progress, Request, RunStatus,
    Scope, Stage, StageOutput, StopToken,
};
use koharu_scene::Snapshot;
use koharu_translator::{Provider, ProviderSecrets};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{ApiError, ApiResult, external_error_summary};
use crate::project::{Project, ProjectIdentity};
use crate::state::{
    AppEvent, AppState, JobProgress, JobStatus, JobSummary, SecretGeneration, StagedSecrets,
    prune_finished_jobs,
};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartPipelineRequest {
    #[serde(default)]
    pub operation: Operation,
    #[serde(default)]
    pub scope: Scope,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StartPipelineResponse {
    pub operation_id: String,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/pipelines", post(start_pipeline))
}

/// The stages an operation runs, in execution order.
///
/// `Operation::stages` is private to koharu-pipeline, so this repeats its
/// mapping: `through` reaches the named stage through the stages that feed it,
/// and `stages` keeps the canonical order whatever order the caller listed.
fn operation_stages(operation: &Operation) -> Vec<Stage> {
    match operation {
        Operation::Full => Stage::ALL.to_vec(),
        Operation::Through {
            stage: Stage::Detection,
        } => vec![Stage::Detection],
        Operation::Through { stage: Stage::Ocr } => vec![Stage::Detection, Stage::Ocr],
        Operation::Through {
            stage: Stage::Translation,
        } => vec![Stage::Detection, Stage::Ocr, Stage::Translation],
        Operation::Through {
            stage: Stage::Inpainting,
        } => vec![Stage::Detection, Stage::Inpainting],
        Operation::Only { stage } => vec![*stage],
        Operation::Stages { stages } => Stage::ALL
            .into_iter()
            .filter(|stage| stages.contains(stage))
            .collect(),
    }
}

/// The optional native runtimes this process offers the task subprocess.
///
/// The boot path decides them: `--cpu` initializes Torch only, `--gpu` adds
/// stable-diffusion.cpp, and neither flag adds llama.cpp as well. A task
/// subprocess initializes exactly the same set, so a model whose runtime is
/// missing here cannot run there either.
#[derive(Clone, Copy, Debug)]
struct NativeRuntimes {
    llama: bool,
    diffusion: bool,
}

impl NativeRuntimes {
    fn current() -> Self {
        match koharu_ml::runtime_init() {
            Some(koharu_ml::RuntimeInit::Cpu) => Self {
                llama: false,
                diffusion: false,
            },
            Some(koharu_ml::RuntimeInit::Gpu) => Self {
                llama: false,
                diffusion: true,
            },
            Some(koharu_ml::RuntimeInit::Full) => Self {
                llama: true,
                diffusion: true,
            },
            // Nothing was initialized, so there is no runtime to compare a
            // model against. The server initializes Torch before it builds
            // AppState, so only a test reaches this arm.
            None => Self {
                llama: true,
                diffusion: true,
            },
        }
    }
}

/// Rejects a run this process cannot complete, before the request owns a job
/// record, a concurrency slot, or the staged credentials.
///
/// The subprocess would otherwise discover each of these only after it started,
/// sometimes after downloading a model: `--cpu` initializes neither llama.cpp
/// nor stable-diffusion.cpp, and the entity scope names text entities that
/// neither detection nor inpainting can act on.
fn validate_run(
    config: &PipelineConfig,
    runtimes: NativeRuntimes,
    operation: &Operation,
    scope: &Scope,
) -> ApiResult<()> {
    let stages = operation_stages(operation);
    if stages.is_empty() {
        return Err(ApiError::bad_request(
            "at least one pipeline stage must be selected",
        ));
    }
    if matches!(scope, Scope::Entities(_))
        && stages
            .iter()
            .any(|stage| matches!(stage, Stage::Detection | Stage::Inpainting))
    {
        return Err(ApiError::bad_request(
            "detection and inpainting do not support entity-only scope",
        ));
    }
    if !runtimes.llama {
        if stages.contains(&Stage::Ocr) && matches!(config.ocr, OcrModel::PaddleOcrVl1_6) {
            return Err(ApiError::bad_request(
                "paddleocr-vl-1.6 needs the llama.cpp runtime, which this server did not \
                 initialize; select manga-ocr, baberu-ocr, or hayai-ocr, or start the server \
                 without --cpu or --gpu",
            ));
        }
        if stages.contains(&Stage::Translation)
            && config.translation.model.provider == Provider::Local
        {
            return Err(ApiError::bad_request(
                "local translation needs the llama.cpp runtime, which this server did not \
                 initialize; select a remote provider, or start the server without --cpu or \
                 --gpu",
            ));
        }
    }
    if !runtimes.diffusion
        && stages.contains(&Stage::Inpainting)
        && matches!(
            config.inpainting,
            InpaintingModel::Flux2Klein(_) | InpaintingModel::RoremMixed(_)
        )
    {
        return Err(ApiError::bad_request(
            "flux2-klein and rorem-mixed need the stable-diffusion.cpp runtime, which --cpu \
             does not initialize; select lama or aot-inpainting",
        ));
    }
    Ok(())
}

/// Whether running `operation` executes the translation stage.
fn requires_translation(operation: &Operation) -> bool {
    match operation {
        Operation::Full => true,
        Operation::Through { stage } => matches!(stage, Stage::Translation),
        Operation::Only { stage } => matches!(stage, Stage::Translation),
        Operation::Stages { stages } => stages.contains(&Stage::Translation),
    }
}

/// Claims staged credentials only for a task that runs translation.
///
/// A detection, OCR, or inpainting task gets no credentials and leaves the
/// staging area untouched for the next translation task.
fn claim_task_secrets(
    staged: &mut StagedSecrets,
    operation: &Operation,
) -> (ProviderSecrets, Option<SecretGeneration>) {
    if requires_translation(operation) {
        let (secrets, generation) = staged.claim();
        (secrets, Some(generation))
    } else {
        (ProviderSecrets::default(), None)
    }
}

/// Drops only the generation this translation task claimed.
fn release_task_secrets(staged: &mut StagedSecrets, generation: Option<SecretGeneration>) {
    if let Some(generation) = generation {
        staged.forget_up_to(generation);
    }
}

/// Resolves the live project for a commit and rejects a project switch.
fn active_project_for_commit<'a>(
    guard: &'a mut Option<Project>,
    expected: &ProjectIdentity,
) -> anyhow::Result<&'a mut Project> {
    let project = guard.as_mut().context("no project is open")?;
    if project.name != expected.name || project.session.project_id() != expected.id {
        bail!("the open project changed while the pipeline was running");
    }
    Ok(project)
}

/// Releases the per-project slot and cancel token when the task ends, including
/// on panic or abort, so a failed task never blocks the project forever.
struct TaskGuard {
    app: AppState,
    project: ProjectIdentity,
    operation_id: String,
}

impl Drop for TaskGuard {
    fn drop(&mut self) {
        self.app.running.finish(&self.project, &self.operation_id);
        self.app.cancels.lock().remove(&self.operation_id);
    }
}

async fn start_pipeline(
    State(app): State<AppState>,
    Json(req): Json<StartPipelineRequest>,
) -> ApiResult<Json<StartPipelineResponse>> {
    // A run this process cannot complete is refused here: the caller learns it
    // from the response instead of from a job that fails after a download, and
    // a rejected request never takes the project slot or claims the staged
    // credentials.
    {
        let config = PipelineConfig::load()?;
        let config = (*config.read()?).clone();
        validate_run(
            &config,
            NativeRuntimes::current(),
            &req.operation,
            &req.scope,
        )?;
    }

    let (snapshot, project_identity) = {
        let guard = app.project.lock().await;
        let project = guard
            .as_ref()
            .ok_or_else(|| ApiError::bad_request("no project open"))?;
        (project.snapshot(), project.identity())
    };

    let operation_id = Uuid::new_v4().to_string();
    if !app
        .running
        .try_start(project_identity.clone(), &operation_id)
    {
        return Err(ApiError::conflict(
            "a pipeline is already running for this project",
        ));
    }

    // Translation claims the staged generation under the secrets lock. Other
    // operations leave staged credentials in place.
    let (secrets, secret_generation) = {
        let mut staged = app.secrets.lock();
        claim_task_secrets(&mut staged, &req.operation)
    };
    let stop = StopToken::default();
    app.cancels
        .lock()
        .insert(operation_id.clone(), stop.clone());
    app.jobs.lock().insert(
        operation_id.clone(),
        JobSummary {
            id: operation_id.clone(),
            kind: "pipeline".to_owned(),
            status: JobStatus::Running,
            error: None,
            stage: None,
            page: None,
            model: None,
            completed: None,
            total: None,
            finished_at: None,
        },
    );
    app.bus.publish(AppEvent::JobStarted {
        id: operation_id.clone(),
        kind: "pipeline".to_owned(),
    });

    let app_c = app.clone();
    let op_id_c = operation_id.clone();
    let task_guard = TaskGuard {
        app: app.clone(),
        project: project_identity.clone(),
        operation_id: operation_id.clone(),
    };
    let task = tokio::spawn(async move {
        let _task_guard = task_guard;
        let progress = Arc::new(Mutex::new((0_usize, 0_usize)));
        let progress_app = app_c.clone();
        let progress_id = op_id_c.clone();
        let request = Request {
            operation: req.operation,
            scope: req.scope,
            stop: stop.clone(),
            progress: Some(Arc::new(move |event: Progress| {
                let update = match event {
                    Progress::Started { pages, stages } => {
                        let mut progress = progress.lock();
                        *progress = (0, pages.len().saturating_mul(stages.len()));
                        Some((progress.0, progress.1, None, None, None))
                    }
                    Progress::Loading { page, stage, model } => {
                        let progress = progress.lock();
                        Some((progress.0, progress.1, Some(page), Some(stage), Some(model)))
                    }
                    Progress::Finished {
                        page, stage, model, ..
                    } => {
                        let mut progress = progress.lock();
                        progress.0 = progress.0.saturating_add(1).min(progress.1);
                        Some((progress.0, progress.1, Some(page), Some(stage), Some(model)))
                    }
                    Progress::Skipped { page, stage } => {
                        let mut progress = progress.lock();
                        progress.0 = progress.0.saturating_add(1).min(progress.1);
                        Some((progress.0, progress.1, Some(page), Some(stage), None))
                    }
                    Progress::Running { .. } => None,
                };
                let Some((completed, total, page, stage, model)) = update else {
                    return;
                };
                let stage_name = stage.map(|stage| stage.to_string());
                let overall_percent =
                    (total > 0).then(|| (completed as f32 / total as f32) * 100.0);
                {
                    let mut jobs = progress_app.jobs.lock();
                    if let Some(job) = jobs.get_mut(&progress_id) {
                        job.completed = Some(completed);
                        job.total = Some(total);
                        job.page = page;
                        job.stage = stage_name.clone();
                        job.model = model;
                    }
                }
                progress_app.bus.publish(AppEvent::JobProgress(JobProgress {
                    id: progress_id.clone(),
                    status: JobStatus::Running,
                    stage: stage_name,
                    current_page: page,
                    completed: Some(completed),
                    total: Some(total),
                    overall_percent,
                }));
            })),
            inpainting_mask: None,
            secrets,
        };

        struct SessionCommitter {
            app: AppState,
            expected: ProjectIdentity,
        }

        #[async_trait::async_trait]
        impl Committer for SessionCommitter {
            async fn commit(&mut self, output: StageOutput) -> anyhow::Result<Snapshot> {
                let mut guard = self.app.project.lock().await;
                let project = active_project_for_commit(&mut guard, &self.expected)?;
                let commit = project.session.commit(output.patch).await?;
                Ok(commit.snapshot)
            }
        }

        let mut committer = SessionCommitter {
            app: app_c.clone(),
            expected: project_identity,
        };
        let release = app_c
            .pipeline
            .execute_in_subprocess(snapshot, request, &mut committer)
            .await;
        // The task subprocess reports what it released so the caller can check
        // the release order survived the process boundary.
        if let Ok(release) = &release {
            tracing::info!(
                operation_id = %op_id_c,
                released_models = ?release.released_models,
                image_cache_items = release.image_cache_items,
                "task resources released"
            );
        }
        let result = release.and_then(|release| release.result.map_err(anyhow::Error::from));
        let (status, error) = match result {
            Ok(report) if report.status == RunStatus::Stopped => (JobStatus::Cancelled, None),
            Ok(_) => (JobStatus::Completed, None),
            Err(error) => {
                tracing::error!(operation_id = %op_id_c, "pipeline run failed: {error:#}");
                // The response and the job record carry an outermost sanitized
                // summary only; the full chain stays in the server log.
                (JobStatus::Failed, Some(external_error_summary(&error)))
            }
        };

        release_task_secrets(&mut app_c.secrets.lock(), secret_generation);
        let now = Instant::now();
        {
            let mut jobs = app_c.jobs.lock();
            if let Some(job) = jobs.get_mut(&op_id_c) {
                job.status = status;
                job.error = error.clone();
                job.finished_at = Some(now);
            }
            prune_finished_jobs(&mut jobs, now);
        }
        app_c
            .bus
            .publish(AppEvent::JobFinished(crate::state::JobFinished {
                id: op_id_c.clone(),
                status,
                error,
            }));
    });
    // A stop signal waits for this task and kills the subprocess it owns.
    app.track_task(task);

    Ok(Json(StartPipelineResponse { operation_id }))
}

#[cfg(test)]
mod tests {
    use koharu_pipeline::Operation;
    use koharu_scene::EntityId;
    use koharu_translator::Provider;

    use super::*;
    use crate::project::ProjectLibrary;
    use crate::state::RunningPipelines;

    const CPU: NativeRuntimes = NativeRuntimes {
        llama: false,
        diffusion: false,
    };
    const GPU: NativeRuntimes = NativeRuntimes {
        llama: false,
        diffusion: true,
    };
    const FULL: NativeRuntimes = NativeRuntimes {
        llama: true,
        diffusion: true,
    };

    /// A configuration whose every selected model runs on Torch alone, so a CPU
    /// server can complete any stage with it.
    fn torch_only_config() -> PipelineConfig {
        PipelineConfig {
            ocr: OcrModel::HayaiOcr,
            translation: koharu_pipeline::TranslationConfig {
                model: koharu_translator::ModelSelection {
                    provider: Provider::DeepSeek,
                    ..Default::default()
                },
                ..Default::default()
            },
            ..PipelineConfig::default()
        }
    }

    #[test]
    fn a_cpu_server_rejects_paddleocr_vl_for_an_ocr_run() {
        let paddle = PipelineConfig {
            ocr: OcrModel::PaddleOcrVl1_6,
            ..torch_only_config()
        };
        let error = validate_run(
            &paddle,
            CPU,
            &Operation::Through { stage: Stage::Ocr },
            &Scope::Project,
        )
        .unwrap_err();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("paddleocr-vl-1.6"), "{error:?}");

        // The model is only a dependency of the stages the run reaches.
        assert!(
            validate_run(
                &paddle,
                CPU,
                &Operation::Only {
                    stage: Stage::Detection
                },
                &Scope::Project,
            )
            .is_ok()
        );
        // The Torch OCR model is what --cpu documents as supported.
        assert!(
            validate_run(
                &torch_only_config(),
                CPU,
                &Operation::Through { stage: Stage::Ocr },
                &Scope::Project,
            )
            .is_ok()
        );
        // Full mode initialized llama.cpp, so the GGUF model is usable there.
        assert!(validate_run(&paddle, FULL, &Operation::Full, &Scope::Project).is_ok());
    }

    #[test]
    fn a_cpu_server_rejects_local_translation() {
        let local = PipelineConfig {
            ocr: OcrModel::HayaiOcr,
            ..PipelineConfig::default()
        };
        assert_eq!(local.translation.model.provider, Provider::Local);
        let error = validate_run(
            &local,
            CPU,
            &Operation::Only {
                stage: Stage::Translation,
            },
            &Scope::Project,
        )
        .unwrap_err();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("local translation"), "{error:?}");

        // A remote provider is a network wait and needs no local runtime.
        assert!(
            validate_run(
                &torch_only_config(),
                CPU,
                &Operation::Only {
                    stage: Stage::Translation
                },
                &Scope::Project,
            )
            .is_ok()
        );
    }

    #[test]
    fn a_cpu_server_rejects_diffusion_inpainting_and_keeps_lama() {
        let flux = PipelineConfig {
            inpainting: InpaintingModel::Flux2Klein(Default::default()),
            ..torch_only_config()
        };
        let error = validate_run(
            &flux,
            CPU,
            &Operation::Only {
                stage: Stage::Inpainting,
            },
            &Scope::Project,
        )
        .unwrap_err();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("stable-diffusion.cpp"), "{error:?}");

        assert!(matches!(
            torch_only_config().inpainting,
            InpaintingModel::LaMa {}
        ));
        assert!(
            validate_run(
                &torch_only_config(),
                CPU,
                &Operation::Stages {
                    stages: vec![Stage::Detection, Stage::Inpainting]
                },
                &Scope::Project,
            )
            .is_ok()
        );
        // --gpu initialized stable-diffusion.cpp but not llama.cpp.
        assert!(
            validate_run(
                &flux,
                GPU,
                &Operation::Only {
                    stage: Stage::Inpainting
                },
                &Scope::Project,
            )
            .is_ok()
        );
    }

    #[test]
    fn the_entity_scope_is_rejected_for_detection_and_inpainting() {
        let config = torch_only_config();
        let scope = Scope::Entities(vec![EntityId::new()]);
        for operation in [
            Operation::Full,
            Operation::Through {
                stage: Stage::Detection,
            },
            Operation::Only {
                stage: Stage::Detection,
            },
            Operation::Only {
                stage: Stage::Inpainting,
            },
            Operation::Stages {
                stages: vec![Stage::Detection, Stage::Ocr],
            },
        ] {
            let error = validate_run(&config, FULL, &operation, &scope).unwrap_err();
            assert_eq!(error.status, 400, "{operation:?}");
            assert!(error.message.contains("entity-only scope"), "{error:?}");
        }

        // The text stages act on the selected entities themselves.
        for operation in [
            Operation::Only { stage: Stage::Ocr },
            Operation::Only {
                stage: Stage::Translation,
            },
        ] {
            assert!(
                validate_run(&config, FULL, &operation, &scope).is_ok(),
                "{operation:?}"
            );
        }
    }

    #[test]
    fn a_stage_list_that_selects_no_stage_is_rejected() {
        let error = validate_run(
            &torch_only_config(),
            CPU,
            &Operation::Stages { stages: Vec::new() },
            &Scope::Project,
        )
        .unwrap_err();
        assert_eq!(error.status, 400);
    }

    #[test]
    fn every_operation_expands_to_the_stages_the_pipeline_runs() {
        assert_eq!(operation_stages(&Operation::Full), Stage::ALL.to_vec());
        assert_eq!(
            operation_stages(&Operation::Through {
                stage: Stage::Detection
            }),
            vec![Stage::Detection]
        );
        assert_eq!(
            operation_stages(&Operation::Through { stage: Stage::Ocr }),
            vec![Stage::Detection, Stage::Ocr]
        );
        assert_eq!(
            operation_stages(&Operation::Through {
                stage: Stage::Translation
            }),
            vec![Stage::Detection, Stage::Ocr, Stage::Translation]
        );
        assert_eq!(
            operation_stages(&Operation::Through {
                stage: Stage::Inpainting
            }),
            vec![Stage::Detection, Stage::Inpainting]
        );
        assert_eq!(
            operation_stages(&Operation::Stages {
                stages: vec![Stage::Inpainting, Stage::Detection]
            }),
            vec![Stage::Detection, Stage::Inpainting]
        );
    }

    #[test]
    fn only_operations_with_translation_require_staged_secrets() {
        assert!(requires_translation(&Operation::Full));
        assert!(!requires_translation(&Operation::Through {
            stage: Stage::Detection
        }));
        assert!(!requires_translation(&Operation::Through {
            stage: Stage::Ocr
        }));
        assert!(requires_translation(&Operation::Through {
            stage: Stage::Translation
        }));
        assert!(!requires_translation(&Operation::Through {
            stage: Stage::Inpainting
        }));
        assert!(!requires_translation(&Operation::Only {
            stage: Stage::Detection
        }));
        assert!(!requires_translation(&Operation::Only {
            stage: Stage::Ocr
        }));
        assert!(requires_translation(&Operation::Only {
            stage: Stage::Translation
        }));
        assert!(!requires_translation(&Operation::Stages {
            stages: vec![Stage::Detection, Stage::Ocr]
        }));
        assert!(requires_translation(&Operation::Stages {
            stages: vec![Stage::Detection, Stage::Translation]
        }));
    }

    #[test]
    fn non_translation_task_keeps_staged_secrets_and_late_keys_survive_cleanup() {
        let mut staged = StagedSecrets::default();
        staged.insert(Provider::DeepSeek, "deepseek-key".to_owned());

        let (secrets, generation) = claim_task_secrets(
            &mut staged,
            &Operation::Only {
                stage: Stage::Detection,
            },
        );
        assert!(secrets.get(Provider::DeepSeek).is_none());
        assert_eq!(generation, None);
        assert_eq!(
            staged.staged().get(Provider::DeepSeek),
            Some("deepseek-key")
        );

        let (secrets, generation) = claim_task_secrets(
            &mut staged,
            &Operation::Only {
                stage: Stage::Translation,
            },
        );
        assert_eq!(secrets.get(Provider::DeepSeek), Some("deepseek-key"));
        assert!(staged.staged().get(Provider::DeepSeek).is_none());

        // A key staged after the task started must survive the task's cleanup.
        staged.insert(
            Provider::OpenAiCompatible,
            "later-openai-compatible-key".to_owned(),
        );
        release_task_secrets(&mut staged, generation);
        assert_eq!(
            staged.staged().get(Provider::OpenAiCompatible),
            Some("later-openai-compatible-key")
        );
    }

    #[tokio::test]
    async fn one_running_task_per_project_and_commit_rejected_after_switch() {
        let data = tempfile::tempdir().unwrap();
        let library = ProjectLibrary::new(data.path().join("projects")).unwrap();
        let project_a = library.create("A").await.unwrap();
        let project_b = library.create("B").await.unwrap();
        let identity_a = project_a.identity();

        let running = RunningPipelines::default();
        assert!(running.try_start(identity_a.clone(), "op-1"));
        assert!(!running.try_start(identity_a.clone(), "op-2"));
        // A stale task finishing with another id must not release the slot.
        running.finish(&identity_a, "op-2");
        assert!(!running.try_start(identity_a.clone(), "op-3"));
        running.finish(&identity_a, "op-1");
        assert!(running.try_start(identity_a.clone(), "op-4"));
        running.finish(&identity_a, "op-4");

        let mut active = Some(project_a);
        {
            let project = active_project_for_commit(&mut active, &identity_a).unwrap();
            assert_eq!(project.name, "A");
        }
        active = Some(project_b);
        let error = active_project_for_commit(&mut active, &identity_a)
            .err()
            .unwrap();
        assert!(error.to_string().contains("changed"), "{error}");
        active = None;
        assert!(active_project_for_commit(&mut active, &identity_a).is_err());
    }

    #[test]
    fn failed_job_summary_hides_internal_endpoint_and_path() {
        let error = anyhow::anyhow!(
            "pipeline failed: request to https://api.provider.invalid/v1 failed: /tmp/koharu/scratch missing"
        );
        let summary = external_error_summary(&error);
        assert!(!summary.contains("https://"), "{summary}");
        assert!(!summary.contains("api.provider.invalid"), "{summary}");
        assert!(!summary.contains("/tmp/koharu"), "{summary}");
    }
}
