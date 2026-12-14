//! GET /operations, DELETE /operations/{id} - job registry + cancellation.

use std::collections::HashMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get},
};
use koharu_pipeline::StopToken;
use parking_lot::Mutex;
use serde::Serialize;

use crate::error::ApiResult;
use crate::state::{AppState, JobStatus, JobSummary};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListOperationsResponse {
    pub operations: Vec<JobSummary>,
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/operations", get(list_operations))
        .route("/operations/{id}", delete(cancel_operation))
}

async fn list_operations(State(app): State<AppState>) -> ApiResult<Json<ListOperationsResponse>> {
    Ok(Json(ListOperationsResponse {
        operations: app.jobs_snapshot(),
    }))
}

async fn cancel_operation(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    cancel_job(&app.jobs, &app.cancels, &id);
    Ok(StatusCode::NO_CONTENT)
}

/// Requests cancellation and keeps the record visible as cancelling.
///
/// The running task owns the final status and removes its cancel token when
/// its subprocess exits, so the record must stay until then. A job with no
/// active token is already finished and can be removed from history.
fn cancel_job(
    jobs: &Mutex<HashMap<String, JobSummary>>,
    cancels: &Mutex<HashMap<String, StopToken>>,
    id: &str,
) {
    let stop = cancels.lock().get(id).cloned();
    if let Some(stop) = stop {
        stop.stop();
        let mut jobs = jobs.lock();
        if let Some(job) = jobs.get_mut(id)
            && !job.status.is_finished()
        {
            job.status = JobStatus::Cancelling;
        }
        return;
    }
    jobs.lock().remove(id);
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::state::{FINISHED_JOB_TTL, MAX_FINISHED_JOBS, prune_finished_jobs};

    fn job(id: &str, status: JobStatus, finished_at: Option<Instant>) -> JobSummary {
        JobSummary {
            id: id.to_owned(),
            kind: "pipeline".to_owned(),
            status,
            error: None,
            stage: None,
            page: None,
            model: None,
            completed: None,
            total: None,
            finished_at,
        }
    }

    #[test]
    fn cancelling_keeps_the_record_until_the_task_exits() {
        let jobs = Mutex::new(HashMap::from([(
            "op-1".to_owned(),
            job("op-1", JobStatus::Running, None),
        )]));
        let stop = StopToken::default();
        let cancels = Mutex::new(HashMap::from([("op-1".to_owned(), stop.clone())]));

        cancel_job(&jobs, &cancels, "op-1");

        assert!(stop.stopped());
        let jobs = jobs.lock();
        let record = jobs.get("op-1").expect("cancelling record must remain");
        assert!(matches!(record.status, JobStatus::Cancelling));
        assert_eq!(
            serde_json::to_string(&record.status).unwrap(),
            "\"cancelling\""
        );
    }

    #[test]
    fn cancelling_a_finished_job_without_a_token_removes_history() {
        let jobs = Mutex::new(HashMap::from([(
            "op-1".to_owned(),
            job("op-1", JobStatus::Completed, Some(Instant::now())),
        )]));
        let cancels = Mutex::new(HashMap::new());

        cancel_job(&jobs, &cancels, "op-1");

        assert!(jobs.lock().is_empty());
    }

    #[test]
    fn finished_history_is_bounded_by_count_and_age() {
        let base = Instant::now();
        let now = base + FINISHED_JOB_TTL + std::time::Duration::from_secs(1);
        let mut jobs = HashMap::new();
        for index in 0..=MAX_FINISHED_JOBS {
            jobs.insert(
                format!("finished-{index}"),
                job(
                    &format!("finished-{index}"),
                    JobStatus::Completed,
                    Some(
                        base + std::time::Duration::from_secs(
                            (MAX_FINISHED_JOBS - index) as u64 + 2,
                        ),
                    ),
                ),
            );
        }
        jobs.insert("old".to_owned(), job("old", JobStatus::Failed, Some(base)));
        jobs.insert(
            "running".to_owned(),
            job("running", JobStatus::Running, None),
        );
        jobs.insert(
            "cancelling".to_owned(),
            job("cancelling", JobStatus::Cancelling, None),
        );

        prune_finished_jobs(&mut jobs, now);

        assert!(!jobs.contains_key("old"), "aged record must be dropped");
        assert!(jobs.contains_key("running"));
        assert!(jobs.contains_key("cancelling"));
        let finished = jobs.values().filter(|job| job.status.is_finished()).count();
        assert_eq!(finished, MAX_FINISHED_JOBS);
        assert!(jobs.contains_key("finished-0"));
        assert!(!jobs.contains_key(&format!("finished-{MAX_FINISHED_JOBS}")));
    }
}
