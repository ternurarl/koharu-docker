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

    /// The message this error sends across a process boundary.
    ///
    /// The chain below the outermost context names internal endpoints, the
    /// runtime package store, and local file paths, so it stays in the log of
    /// the process that produced it. Callers that only need to report a failure
    /// use this summary.
    pub(crate) fn summary(&self) -> String {
        self.to_string()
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
