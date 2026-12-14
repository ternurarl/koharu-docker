//! Typed API errors. Every handler returns `ApiResult<T>`; failures land as
//! JSON `{ "status": u16, "message": String }` matching the legacy contract.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Serialize;

pub type ApiResult<T> = Result<T, ApiError>;

const MAX_SUMMARY_CHARS: usize = 512;

#[derive(Debug, Serialize)]
pub struct ApiError {
    pub status: u16,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status: status.as_u16(),
            message: sanitize_external_summary(&message.into()),
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, message)
    }

    /// A failure whose details belong in the server log, not in the response.
    ///
    /// The anyhow chain can carry a request URL or an upstream body, so the
    /// client gets a sanitized outermost summary and the rest is logged.
    pub fn service_unavailable(error: anyhow::Error) -> Self {
        tracing::error!("request could not be served: {error:#}");
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            external_error_summary(&error),
        )
    }

    pub fn internal(error: anyhow::Error) -> Self {
        tracing::error!("request failed: {error:#}");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            external_error_summary(&error),
        )
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(error: anyhow::Error) -> Self {
        Self::internal(error)
    }
}

/// Maps a project lifecycle outcome to the status the caller can act on: an
/// unusable name is the caller's mistake, an unknown project is missing, and a
/// name that is already taken is a conflict. Everything else stays a server
/// failure.
impl From<crate::project::ProjectError> for ApiError {
    fn from(error: crate::project::ProjectError) -> Self {
        use crate::project::ProjectError;
        match error {
            ProjectError::InvalidName { message } => Self::bad_request(message),
            ProjectError::NotFound { name } => {
                Self::not_found(format!("project {name:?} does not exist"))
            }
            ProjectError::AlreadyExists { name } => {
                Self::conflict(format!("project {name:?} already exists"))
            }
            ProjectError::Storage(error) => Self::internal(error),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self)).into_response()
    }
}

/// Outermost safe summary of an error chain for a caller outside the process.
pub(crate) fn external_error_summary(error: &anyhow::Error) -> String {
    sanitize_external_summary(&error.to_string())
}

/// Removes internal URLs and filesystem paths from a message sent to a caller.
///
/// Upstream provider errors can embed request URLs, and subprocess errors can
/// embed scratch or model paths. Only the first line and a bounded prefix are
/// kept, with each URL or path replaced by a placeholder.
pub(crate) fn sanitize_external_summary(message: &str) -> String {
    let line = message.lines().next().unwrap_or_default().trim();
    let mut output = String::with_capacity(line.len().min(MAX_SUMMARY_CHARS));
    let mut rest = line;
    let mut previous: Option<char> = None;

    while !rest.is_empty() {
        let character = rest.chars().next().expect("rest is non-empty");
        if character.is_whitespace() {
            if !output.ends_with(' ') {
                output.push(' ');
            }
            rest = &rest[character.len_utf8()..];
            previous = Some(' ');
            continue;
        }
        let boundary = previous.is_none_or(|value| !value.is_ascii_alphanumeric() && value != '_');
        if boundary {
            if let Some(length) = url_length(rest) {
                output.push_str("[url]");
                rest = &rest[length..];
                previous = Some(']');
                continue;
            }
            if let Some(length) = path_length(rest) {
                output.push_str("[path]");
                rest = &rest[length..];
                previous = Some(']');
                continue;
            }
        }
        output.push(character);
        rest = &rest[character.len_utf8()..];
        previous = Some(character);
    }

    if output.chars().count() > MAX_SUMMARY_CHARS {
        output = output.chars().take(MAX_SUMMARY_CHARS).collect();
        output.push_str("...");
    }
    output
}

fn url_length(text: &str) -> Option<usize> {
    let scheme_end = text.find("://")?;
    let scheme = &text[..scheme_end];
    let mut scheme_chars = scheme.chars();
    if !scheme_chars
        .next()
        .is_some_and(|value| value.is_ascii_alphabetic())
    {
        return None;
    }
    if !scheme_chars.all(|value| value.is_ascii_alphanumeric() || matches!(value, '+' | '-' | '.'))
    {
        return None;
    }
    Some(span_end(text, scheme_end + 3))
}

fn path_length(text: &str) -> Option<usize> {
    if text.starts_with('/') || text.starts_with("~/") || text.starts_with("\\\\") {
        let end = span_end(text, 0);
        return (end > 1).then_some(end);
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return Some(span_end(text, 0));
    }
    if text.starts_with("./") || text.starts_with("../") {
        return Some(span_end(text, 0));
    }
    let end = span_end(text, 0);
    let token = &text[..end];
    if end > 1 && token.contains('\\') {
        return Some(end);
    }
    None
}

fn span_end(text: &str, start: usize) -> usize {
    let mut end = start;
    for (offset, character) in text[start..].char_indices() {
        if character.is_whitespace()
            || matches!(character, '"' | '\'' | '`' | '<' | '>' | ')' | ']' | '}')
        {
            break;
        }
        end = start + offset + character.len_utf8();
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_urls_paths_and_multiline_bodies() {
        let summary = sanitize_external_summary(concat!(
            "provider request to https://api.example.invalid/v1/chat?key=secret failed at ",
            "/home/debian/koharu-build/scratch/project.khrproj\n",
            "upstream body: another /var/private/secret"
        ));
        assert!(!summary.contains("https://"), "{summary}");
        assert!(!summary.contains("api.example.invalid"), "{summary}");
        assert!(!summary.contains("/home/debian"), "{summary}");
        assert!(!summary.contains("/var/private"), "{summary}");
        assert!(summary.contains("[url]"), "{summary}");
        assert!(summary.contains("[path]"), "{summary}");
        assert!(!summary.contains("upstream body"), "{summary}");
    }

    #[test]
    fn sanitizes_windows_and_relative_paths() {
        let summary = sanitize_external_summary(
            r"failed to open C:\Users\alice\AppData\Local\Koharu\project.khrproj and .\target\task",
        );
        assert!(!summary.contains("C:\\Users"), "{summary}");
        assert!(!summary.contains("target\\task"), "{summary}");
        assert_eq!(summary.matches("[path]").count(), 2, "{summary}");
    }

    #[test]
    fn api_error_and_internal_summary_never_expose_endpoints() {
        let error = anyhow::anyhow!(
            "failed to call http://127.0.0.1:4000/internal/task from /tmp/koharu/task.bin"
        );
        let summary = external_error_summary(&error);
        let api = ApiError::internal(error);
        let body = serde_json::to_string(&api).unwrap();
        for leaked in ["127.0.0.1", "/tmp/koharu", "http://"] {
            assert!(!summary.contains(leaked), "{summary}");
            assert!(!body.contains(leaked), "{body}");
        }
        assert!(body.contains("[url]"), "{body}");
        assert!(body.contains("[path]"), "{body}");
    }
}
