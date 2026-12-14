//! Tracing output for the pipeline command-line binaries.
//!
//! `pipeline-task` writes the task frame protocol to standard output, so these
//! processes record every event on standard error; the parent starts the task
//! subprocess with that stream inherited, which puts the child's records next
//! to its own.

use std::io::IsTerminal as _;

use tracing_subscriber::{EnvFilter, layer::SubscriberExt as _, util::SubscriberInitExt as _};

/// Installs the process-wide subscriber that reads `RUST_LOG`.
///
/// The default directive is `info`, the same level `koharu` uses when the
/// variable is unset, so a retried download or a failed stage reaches the
/// caller's log without any configuration. Standard output stays free for the
/// frame protocol.
pub fn init_tracing() {
    let filter = EnvFilter::builder()
        .with_default_directive(tracing::Level::INFO.into())
        .from_env_lossy();
    let ansi = std::io::stderr().is_terminal();
    // A second installation in the same process is a no-op: the subscriber is
    // process-wide and the first one already writes the format this crate uses.
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(ansi),
        )
        .try_init();
}
