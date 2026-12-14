//! Sentry client setup, privacy scrubbing, and the flush used before exits.
//!
//! A shared deployment runs this binary for several people, so telemetry must
//! describe the failure without the caller's data: no PII, no breadcrumbs, and
//! no URLs. A translation error carries the provider endpoint it failed on, so
//! every string a report can carry is passed through [`redact_urls`] and the
//! request record is dropped.

use std::borrow::Cow;
use std::time::Duration;

use sentry::protocol::{Context, Event};
use sentry::{ClientOptions, IntoDsn};
use tracing_subscriber::registry::LookupSpan;

/// Upper bound on the envelopes flushed before the process ends.
///
/// A stop drains connections for five seconds and running pipeline tasks for
/// three, so one more second stays inside the ten seconds `docker stop` waits
/// before SIGKILL.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

pub fn initialize() -> sentry::ClientInitGuard {
    sentry::init(ClientOptions {
        dsn: option_env!("SENTRY_DSN")
            .into_dsn()
            .expect("invalid SENTRY_DSN environment variable"),
        release: sentry::release_name!(),
        // Never ship request payloads, URLs, or breadcrumbs: a translation
        // error can name a provider endpoint, and a shared host must not hand
        // that to a third party. Build public images without SENTRY_DSN at all.
        send_default_pii: false,
        max_breadcrumbs: 0,
        before_send: Some(std::sync::Arc::new(scrub_event)),
        shutdown_timeout: FLUSH_TIMEOUT,
        sample_rate: 0.1,
        auto_session_tracking: true,
        ..Default::default()
    })
}

pub fn tracing_layer<S>() -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'span> LookupSpan<'span>,
{
    sentry::integrations::tracing::layer()
}

/// Delivers the envelopes that are already queued, waiting at most
/// [`FLUSH_TIMEOUT`]. `std::process::exit` skips the `ClientInitGuard`'
/// destructor, so each exit path calls this first.
pub fn flush() {
    if let Some(client) = sentry::Hub::current().client() {
        client.flush(Some(FLUSH_TIMEOUT));
    }
}

/// Removes what a report must not carry: the request record (its URL names an
/// internal endpoint) and every URL inside the strings a report can carry.
fn scrub_event(mut event: Event<'static>) -> Option<Event<'static>> {
    event.request = None;
    for text in [
        &mut event.culprit,
        &mut event.transaction,
        &mut event.message,
    ]
    .into_iter()
    .flatten()
    {
        *text = redact_urls(text).into_owned();
    }
    if let Some(logentry) = event.logentry.as_mut() {
        logentry.message = redact_urls(&logentry.message).into_owned();
    }
    for exception in &mut event.exception.values {
        if let Some(value) = exception.value.as_mut() {
            *value = redact_urls(value).into_owned();
        }
    }
    for tag in event.tags.values_mut() {
        *tag = redact_urls(tag).into_owned();
    }
    for value in event.extra.values_mut() {
        redact_value(value);
    }
    // The tracing integration puts event fields here, so an `endpoint` field
    // carries the same URL as the error message.
    for context in event.contexts.values_mut() {
        if let Context::Other(fields) = context {
            for value in fields.values_mut() {
                redact_value(value);
            }
        }
    }
    Some(event)
}

/// Replaces every URL in a JSON value, descending into maps and arrays.
fn redact_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => *text = redact_urls(text).into_owned(),
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact_value),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(redact_value),
        _ => {}
    }
}

/// Replaces each `http`/`https` URL in `text` with `[url]`.
///
/// The scan stops at the characters a URL in a log line or an error body is
/// followed by: whitespace, quotes, brackets, and the punctuation that ends a
/// sentence.
pub fn redact_urls(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut rest = text;
    let mut redacted = false;
    while let Some(start) = url_start(rest) {
        let (before, from_scheme) = rest.split_at(start);
        let scheme = if from_scheme.starts_with("https://") {
            "https://"
        } else {
            "http://"
        };
        let body = &from_scheme[scheme.len()..];
        let end = body
            .find(ends_url)
            .map(|index| scheme.len() + index)
            .unwrap_or(from_scheme.len());
        out.push_str(before);
        out.push_str("[url]");
        redacted = true;
        rest = &from_scheme[end..];
    }
    if !redacted {
        return Cow::Borrowed(text);
    }
    out.push_str(rest);
    Cow::Owned(out)
}

fn url_start(text: &str) -> Option<usize> {
    [text.find("http://"), text.find("https://")]
        .into_iter()
        .flatten()
        .min()
}

fn ends_url(c: char) -> bool {
    c.is_whitespace() || "\"'`<>()[]{},;".contains(c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentry::protocol::{Exception, LogEntry, Request};

    /// The stop window `docker stop` grants before SIGKILL. A stop drains open
    /// connections, then stops running tasks, and only then does `main` flush
    /// telemetry, so the three budgets have to fit inside it.
    #[cfg(feature = "headless")]
    #[test]
    fn the_exit_flush_fits_inside_the_container_stop_window() {
        let budget = koharu_rpc::DRAIN_TIMEOUT + koharu_rpc::TASK_STOP_TIMEOUT + FLUSH_TIMEOUT;
        assert!(
            budget < Duration::from_secs(10),
            "the stop budget is {budget:?}"
        );
    }

    #[test]
    fn text_without_a_url_is_borrowed_unchanged() {
        let text = "connection reset by peer";
        assert!(matches!(redact_urls(text), Cow::Borrowed(_)));
        assert_eq!(redact_urls(text), "connection reset by peer");
    }

    #[test]
    fn a_provider_endpoint_is_redacted() {
        assert_eq!(
            redact_urls(
                "error sending request for url (https://api.deepseek.com/chat/completions)"
            ),
            "error sending request for url ([url])"
        );
        assert_eq!(
            redact_urls("POST http://127.0.0.1:11434/v1/chat/completions failed"),
            "POST [url] failed"
        );
    }

    #[test]
    fn every_url_in_a_line_is_redacted() {
        assert_eq!(
            redact_urls("https://a.example/v1 -> https://b.example/v1; retrying"),
            "[url] -> [url]; retrying"
        );
    }

    #[test]
    fn a_url_at_the_end_of_the_text_is_redacted() {
        assert_eq!(
            redact_urls("endpoint=https://translate.example/v1"),
            "endpoint=[url]"
        );
        assert_eq!(redact_urls("https://example.com"), "[url]");
    }

    #[test]
    fn non_url_text_around_a_url_survives() {
        assert_eq!(
            redact_urls("翻译请求失败: https://api.example/v1 超时"),
            "翻译请求失败: [url] 超时"
        );
    }

    #[test]
    fn scrub_event_drops_the_request_and_every_url() {
        let mut event = Event {
            message: Some("failed https://api.example/v1".to_owned()),
            logentry: Some(LogEntry {
                message: "GET https://api.example/v1".to_owned(),
                params: Vec::new(),
            }),
            request: Some(Request {
                url: Some(
                    "http://127.0.0.1:4000/api/v1/pipelines"
                        .parse()
                        .expect("a test URL"),
                ),
                ..Request::default()
            }),
            ..Event::default()
        };
        event.exception.values.push(Exception {
            ty: "reqwest::Error".to_owned(),
            value: Some("error at https://api.example/v1".to_owned()),
            ..Exception::default()
        });
        event
            .tags
            .insert("endpoint".to_owned(), "https://api.example/v1".to_owned());
        event.extra.insert(
            "provider".to_owned(),
            serde_json::json!({"url": "https://api.example/v1"}),
        );
        event.contexts.insert(
            "Rust Tracing Fields".to_owned(),
            Context::Other(std::collections::BTreeMap::from([(
                "endpoint".to_owned(),
                serde_json::json!("https://api.example/v1"),
            )])),
        );

        let scrubbed = scrub_event(event).expect("the event is kept");

        assert!(scrubbed.request.is_none(), "the request record is dropped");
        assert_eq!(scrubbed.message.as_deref(), Some("failed [url]"));
        assert_eq!(
            scrubbed
                .logentry
                .as_ref()
                .map(|entry| entry.message.as_str()),
            Some("GET [url]")
        );
        assert_eq!(
            scrubbed.exception.values[0].value.as_deref(),
            Some("error at [url]")
        );
        assert_eq!(scrubbed.tags["endpoint"], "[url]");
        assert_eq!(scrubbed.extra["provider"]["url"], "[url]");
        assert!(matches!(
            &scrubbed.contexts["Rust Tracing Fields"],
            Context::Other(fields) if fields["endpoint"] == "[url]"
        ));
    }
}
