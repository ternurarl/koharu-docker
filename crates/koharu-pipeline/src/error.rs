use std::{error::Error as StdError, fmt};

use crate::Stage;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    InvalidInput,
    ModelLoad,
    Processing,
    Commit,
    InvalidOutput,
}

#[derive(Debug)]
pub struct PipelineError {
    pub stage: Option<Stage>,
    pub kind: ErrorKind,
    pub(crate) released_models: Vec<(Stage, bool)>,
    source: anyhow::Error,
}

impl PipelineError {
    pub(crate) fn new(
        kind: ErrorKind,
        stage: Option<Stage>,
        source: impl Into<anyhow::Error>,
    ) -> Self {
        Self {
            stage,
            kind,
            released_models: Vec::new(),
            source: source.into(),
        }
    }

    /// The chain this error sends across a process boundary.
    ///
    /// The receiver rebuilds a [`PipelineError`] from the stage and kind it
    /// received, so the summary carries neither: it names the failure without
    /// the `pipeline <stage> failed:` prefix that [`fmt::Display`] adds. The chain
    /// below it names provider endpoints, the runtime package store, and local
    /// file paths, so [`summarize`] rewrites the addresses and keeps the rest.
    pub(crate) fn summary(&self) -> String {
        summarize(&self.source)
    }
}

impl fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.stage {
            Some(stage) if formatter.alternate() => {
                write!(formatter, "pipeline {stage} failed: {:#}", self.source)
            }
            Some(stage) => write!(formatter, "pipeline {stage} failed: {}", self.source),
            None if formatter.alternate() => {
                write!(formatter, "pipeline failed: {:#}", self.source)
            }
            None => write!(formatter, "pipeline failed: {}", self.source),
        }
    }
}

impl StdError for PipelineError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Formats the whole chain of `error` for a process boundary.
///
/// Every context survives, because the outermost one is the model name and the
/// innermost one is what the model reported: an HTTP status, a timeout, or a
/// rate limit is the diagnosis, and dropping it leaves the caller with
/// `failed to load <model>` and nothing to act on.
///
/// A request URL can carry a provider key in its query string, and a store path
/// names the account that runs the process, so both are rewritten with
/// [`redact`] before the text crosses the boundary. The producing process logs
/// the unredacted chain itself.
pub(crate) fn summarize(error: &anyhow::Error) -> String {
    redact(&format!("{error:#}"))
}

/// Rewrites the URLs and absolute paths a message names.
fn redact(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut token_start = None;
    for (index, character) in message.char_indices() {
        if character.is_whitespace() {
            if let Some(start) = token_start.take() {
                out.push_str(&redact_token(&message[start..index]));
            }
            out.push(character);
        } else if token_start.is_none() {
            token_start = Some(index);
        }
    }
    if let Some(start) = token_start {
        out.push_str(&redact_token(&message[start..]));
    }
    out
}

/// Rewrites one whitespace-delimited token, keeping the punctuation around it.
fn redact_token(token: &str) -> String {
    let Some(start) = token
        .char_indices()
        .find(|(_, character)| !is_bracketing(*character))
        .map(|(index, _)| index)
    else {
        return token.to_owned();
    };
    let end = token
        .char_indices()
        .rev()
        .find(|(_, character)| !is_bracketing(*character))
        .map_or(token.len(), |(index, character)| {
            index + character.len_utf8()
        });
    let body = &token[start..end];
    let replacement = if is_url(body) {
        "[url]"
    } else if is_absolute_path(body) {
        "[path]"
    } else {
        return token.to_owned();
    };
    format!("{}{replacement}{}", &token[..start], &token[end..])
}

/// Punctuation a message wraps an address in: `(https://host/x),` or `<path>`.
fn is_bracketing(character: char) -> bool {
    matches!(
        character,
        '(' | ')'
            | '['
            | ']'
            | '{'
            | '}'
            | '<'
            | '>'
            | '"'
            | '\''
            | ','
            | ';'
            | '.'
            | ':'
            | '='
            | '`'
    )
}

fn is_url(token: &str) -> bool {
    token.find("://").is_some_and(|index| index > 0)
}

fn is_absolute_path(token: &str) -> bool {
    match token.as_bytes() {
        [b'/', ..] => token.len() > 1,
        [b'~', b'/', ..] | [b'~', b'\\', ..] | [b'\\', b'\\', ..] => true,
        [drive, b':', b'\\', ..] | [drive, b':', b'/', ..] => drive.is_ascii_alphabetic(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The diagnosis is the reason the summary exists, so an HTTP status, a
    /// timeout, and a rate limit must survive the redaction unchanged.
    #[test]
    fn a_summary_keeps_the_reported_reason() {
        let error = anyhow::Error::msg("deepseek API request failed with HTTP 401: invalid key")
            .context("deepseek failed")
            .context("failed to load paddleocr-vl-1.6");
        assert_eq!(
            summarize(&error),
            "failed to load paddleocr-vl-1.6: deepseek failed: \
             deepseek API request failed with HTTP 401: invalid key"
        );

        let error = anyhow::Error::msg("error sending request: operation timed out")
            .context("deepseek request failed");
        assert!(summarize(&error).contains("operation timed out"));

        let error = anyhow::Error::msg("deepseek quota or rate limit was exceeded");
        assert!(summarize(&error).contains("quota or rate limit"));
    }

    /// A provider key can ride in a query string, so a URL never leaves the
    /// process, and neither does the account name in a store path.
    #[test]
    fn a_summary_rewrites_urls_and_absolute_paths() {
        let error = anyhow::Error::msg(
            "failed to download https://us.aws.cdn.hf.co/xet/model.safetensors?key=secret \
             into /home/koharu/.cache/koharu/packages/hugging-face/models/x",
        );
        let summary = summarize(&error);
        assert!(!summary.contains("https://"), "{summary}");
        assert!(!summary.contains("secret"), "{summary}");
        assert!(!summary.contains("/home/"), "{summary}");
        assert_eq!(summary, "failed to download [url] into [path]");
    }

    /// Messages wrap addresses in punctuation and use both path syntaxes.
    #[test]
    fn redaction_keeps_the_surrounding_punctuation() {
        assert_eq!(
            redact("error sending request for url (https://api.example/v1/chat), retrying"),
            "error sending request for url ([url]), retrying"
        );
        assert_eq!(
            redact("failed to open C:\\Users\\name\\config.toml: denied"),
            "failed to open [path]: denied"
        );
        assert_eq!(
            redact("failed to open /var/lib/koharu/config.toml"),
            "failed to open [path]"
        );
        assert_eq!(
            redact("failed to publish /home/koharu/.cache/models/x:"),
            "failed to publish [path]:"
        );
        assert_eq!(
            redact("download ended after 5 of 9 bytes"),
            "download ended after 5 of 9 bytes"
        );
    }
}
