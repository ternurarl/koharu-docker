//! GET/PATCH /config and provider secret routes.
//!
//! Configuration is section-based (config.toml): "pipeline", "providers",
//! "typesetting". Credentials never enter that file: they arrive with their own
//! request.
//!
//! Where a credential is held depends on the provider. `deepseek` and
//! `openai-compatible` take the key from the request, keep it in memory for the
//! one task that uses it, and drop it when that task ends, so a shared host
//! never writes it anywhere. The other providers keep reading the OS credential
//! service, mirroring the desktop preferences layer.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use koharu_pipeline::PipelineConfig;
use koharu_renderer::TypesettingConfig;
use koharu_translator::{Provider, ProvidersConfig};
use serde::{Deserialize, Serialize};

use crate::error::{ApiError, ApiResult};
use crate::state::AppState;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfig {
    pub pipeline: PipelineConfig,
    pub providers: ProvidersConfig,
    pub typesetting: TypesettingConfig,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AppConfigPatch {
    pub pipeline: Option<PipelineConfig>,
    pub providers: Option<ProvidersConfig>,
    pub typesetting: Option<TypesettingConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSecretRequest {
    pub secret: String,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/config", get(get_config).patch(patch_config))
        .route(
            "/config/providers/{id}/secret",
            put(set_provider_secret).delete(clear_provider_secret),
        )
}

fn read_config() -> ApiResult<AppConfig> {
    let pipeline = (*PipelineConfig::load()?.read()?).clone();
    let providers = (*ProvidersConfig::load()?.read()?).clone();
    let typesetting = (*TypesettingConfig::load()?.read()?).clone();
    Ok(AppConfig {
        pipeline,
        providers,
        typesetting,
    })
}

async fn get_config(State(_app): State<AppState>) -> ApiResult<Json<AppConfig>> {
    Ok(Json(read_config()?))
}

fn apply_patch(patch: AppConfigPatch) -> ApiResult<AppConfig> {
    if let Some(pipeline) = patch.pipeline {
        let config = PipelineConfig::load()?;
        let mut value = config.write()?;
        *value = pipeline;
        value.save()?;
    }
    if let Some(providers) = patch.providers {
        let config = ProvidersConfig::load()?;
        let mut value = config.write()?;
        *value = providers;
        value.save()?;
    }
    if let Some(typesetting) = patch.typesetting {
        let config = TypesettingConfig::load()?;
        let mut value = config.write()?;
        *value = typesetting;
        value.save()?;
    }
    read_config()
}

async fn patch_config(
    State(_app): State<AppState>,
    Json(patch): Json<AppConfigPatch>,
) -> ApiResult<Json<AppConfig>> {
    Ok(Json(apply_patch(patch)?))
}

async fn set_provider_secret(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ProviderSecretRequest>,
) -> ApiResult<StatusCode> {
    koharu_secrets::ensure_configured(&req.secret)
        .map_err(|error| ApiError::bad_request(error.to_string()))?;
    match id.parse::<Provider>() {
        Ok(provider) if provider.takes_task_secret() => {
            app.secrets.lock().insert(provider, req.secret)
        }
        // Anything else, including an id this build does not know, keeps the
        // previous behaviour and lands in the OS credential service under `id`.
        _ => {
            let secret = koharu_secrets::SecretString::from(req.secret);
            koharu_secrets::set(&id, &secret).map_err(ApiError::internal)?;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_provider_secret(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    match id.parse::<Provider>() {
        Ok(provider) if provider.takes_task_secret() => app.secrets.lock().remove(provider),
        _ => koharu_secrets::delete(&id).map_err(ApiError::internal)?,
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, path::PathBuf};

    use koharu_translator::{GenerationConfig, Language, ModelSelection, Provider};

    use super::*;
    use crate::routes::llm::{LlmLoadRequest, apply_current_llm, reset_current_llm};

    fn config_path(home: &std::path::Path) -> PathBuf {
        home.join(".koharu").join("config.toml")
    }

    fn current_pipeline() -> (PipelineConfig, koharu_config::ConfigRevision) {
        let config = PipelineConfig::load().unwrap();
        let value = (*config.read().unwrap()).clone();
        (value, config.revision())
    }

    /// Exercises the three routes that share `ConfigWrite` against the real
    /// configuration file: a partial `[pipeline.translation.model]` override, a
    /// cleared option that must reach the file, and a failed write that must
    /// leave memory and the revision untouched.
    ///
    /// This is the only test in the crate that reads the process home directory,
    /// so it can point `HOME` at a temporary directory before the first load.
    #[test]
    fn config_routes_keep_disk_state_and_roll_back_failed_saves() {
        let home = tempfile::tempdir().unwrap();
        // SAFETY: no other test in this binary loads configuration, and this
        // runs before the process-wide manager is initialized.
        unsafe { std::env::set_var("HOME", home.path()) };

        let path = config_path(home.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            "[pipeline.translation.model]\nprovider = \"openai\"\nmodel = \"gpt-5\"\n",
        )
        .unwrap();

        let (loaded, _) = current_pipeline();
        assert_eq!(loaded.translation.model.provider, Provider::OpenAi);
        assert_eq!(loaded.translation.model.model.as_deref(), Some("gpt-5"));
        assert_eq!(
            loaded.translation.target_language,
            Language::English,
            "the sibling target language must keep its default"
        );
        assert_eq!(loaded.translation.generation, GenerationConfig::default());

        let mut configured = loaded.clone();
        configured.translation.instructions = Some("Translate naturally.".to_owned());
        apply_patch(AppConfigPatch {
            pipeline: Some(configured.clone()),
            ..AppConfigPatch::default()
        })
        .unwrap();
        assert_eq!(current_pipeline().0, configured);

        let mut cleared = configured.clone();
        cleared.translation.instructions = None;
        cleared.translation.generation.reasoning = None;
        cleared.translation.generation.vision = None;
        apply_patch(AppConfigPatch {
            pipeline: Some(cleared.clone()),
            ..AppConfigPatch::default()
        })
        .unwrap();
        // Only options whose default is a value must be marked; `instructions`
        // defaults to `None`, so leaving it out already loads as `None`.
        let document = fs::read_to_string(&path).unwrap();
        for option in ["reasoning", "vision", "quantization"] {
            assert!(
                document.contains(&format!("{option}]\n__koharu_cleared = true")),
                "cleared {option} must reach the file: {document}"
            );
        }
        assert!(!document.contains("instructions"), "{document}");
        assert_eq!(current_pipeline().0, cleared);

        // A directory where the file belongs makes every write fail.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();

        let before = cleared.clone();
        let revision = current_pipeline().1;

        let mut changed = before.clone();
        changed.translation.instructions = Some("changed".to_owned());
        assert!(
            apply_patch(AppConfigPatch {
                pipeline: Some(changed),
                ..AppConfigPatch::default()
            })
            .is_err()
        );
        assert_eq!(current_pipeline(), (before.clone(), revision));

        assert!(
            apply_current_llm(LlmLoadRequest {
                model: ModelSelection {
                    provider: Provider::OpenAi,
                    model: Some("gpt-4o".to_owned()),
                    ..ModelSelection::default()
                },
                instructions: Some("changed".to_owned()),
            })
            .is_err()
        );
        assert_eq!(current_pipeline(), (before.clone(), revision));

        assert!(reset_current_llm().is_err());
        assert_eq!(current_pipeline(), (before, revision));
    }
}
