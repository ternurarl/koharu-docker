//! The process panic hook.
//!
//! A panic in the desktop app is fatal: the window cannot continue without the
//! state the panicking thread owned, so the hook closes the app with a dialog.
//! The headless server is the opposite: a request handler or a pipeline task
//! panicking is one failed unit of work, and the other requests, tasks, and
//! open SSE streams have to keep running. The hook therefore only reports the
//! panic in that mode and lets the panicking task unwind and die.
//!
//! `sentry-panic` is deliberately not installed: it would capture every panic
//! as a crash report, which includes the message an error body carries. The
//! hook flushes what is already queued and reports nothing.

/// How the process reacts to a panic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The desktop app: show the closing dialog and end the process.
    Desktop,
    /// The headless server: report the panic and let the panicking task die,
    /// leaving the process and its other tasks running.
    Headless,
}

/// Installs the panic hook for `mode`, keeping the behavior of the hook that
/// was installed before it (the default hook prints the panic and its location).
pub fn install(mode: Mode) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        previous(info);

        let message = message_of(info.payload());
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();

        crate::sentry::flush();

        match mode {
            Mode::Headless => {
                // Returning from the hook lets the panicking task unwind and
                // end; the server, its listener, and the other tasks stay.
                eprintln!(
                    "a task panicked; the headless server keeps running: {message} at {location}"
                );
            }
            Mode::Desktop => {
                #[cfg(feature = "gui")]
                rfd::MessageDialog::new()
                    .set_level(rfd::MessageLevel::Error)
                    .set_title("Koharu has stopped")
                    .set_description(format!(
                        "Something went wrong and Koharu needs to close.\n\n{message}\n\nat {location}"
                    ))
                    .set_buttons(rfd::MessageButtons::Ok)
                    .show();

                #[cfg(not(feature = "gui"))]
                eprintln!("Koharu has stopped: {message}\n\nat {location}");

                std::process::exit(1);
            }
        }
    }));
}

/// The message a panic payload carries: a `&str` when the panic was raised
/// with a literal, a `String` when `panic!` formatted its arguments.
fn message_of(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a panic in a task under the headless hook. The old hook called
    /// `std::process::exit(1)`, which would end the test binary here instead of
    /// letting this test observe the result.
    #[tokio::test]
    async fn a_panicking_task_does_not_end_the_process() {
        install(Mode::Headless);
        let task = tokio::spawn(async {
            panic!("pipeline task blew up");
        });
        let outcome = task.await;
        assert!(outcome.is_err(), "the task ended with a panic");
        // Reaching this line is the assertion: the process is still alive.
        assert!(outcome.unwrap_err().is_panic(), "the panic was caught");
    }

    #[test]
    fn the_hook_reads_both_panic_payload_forms() {
        let formatted =
            std::panic::catch_unwind(|| panic!("formatted {}", 7)).expect_err("the closure panics");
        assert_eq!(message_of(formatted.as_ref()), "formatted 7");

        let literal = std::panic::catch_unwind(|| std::panic::panic_any("static text"))
            .expect_err("the closure panics");
        assert_eq!(message_of(literal.as_ref()), "static text");
    }
}
