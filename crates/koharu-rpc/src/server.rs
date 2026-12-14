//! Server bootstrap - configures the runtime store, initializes ML, and
//! attaches the router to a TCP listener.

use std::future::IntoFuture as _;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result};

use crate::api;
use crate::state::{App, DRAIN_TIMEOUT, TASK_STOP_TIMEOUT};

/// Run the headless HTTP server until the process is stopped.
///
/// host/port are the bind address; data is the persistent root (projects +
/// model packages), defaulting to the platform data dir + "Koharu". cpu
/// forces CPU inference and initializes only Torch, skipping llama.cpp and
/// stable-diffusion.cpp (for remote-provider translation without a GPU);
/// gpu initializes Torch + stable-diffusion for iGPU inpainting while still
/// skipping llama.cpp. With neither flag the full ML runtime is initialized.
///
/// A stop signal ends the call: the server stops accepting connections, open
/// `/events` streams end, and running pipeline tasks get [`TASK_STOP_TIMEOUT`]
/// to finish before their subprocesses are killed.
pub async fn serve(
    host: &str,
    port: u16,
    data: Option<PathBuf>,
    cpu: bool,
    gpu: bool,
) -> Result<()> {
    let data_dir = data.unwrap_or_else(|| {
        dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Koharu")
    });
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("failed to create {}", data_dir.display()))?;

    // Runtime package store (torch/llama/diffusion artifacts) lives under the
    // data directory so it can be persisted as a volume.
    koharu_runtime::Store::configure(data_dir.join("packages"))?;

    // The handlers are installed before the ML runtime starts, because that
    // start downloads packages and can run for minutes. PID 1 in a container
    // never gets the default action of a signal it has no handler for, so a
    // process without a handler ignores the SIGTERM `docker stop` sends and
    // is killed only when the stop timeout expires.
    let mut stop = StopSignal::install()?;

    let device = tokio::select! {
        device = init_device(cpu, gpu) => device?,
        () = stop.recv() => {
            tracing::info!("stop signal received while the ML runtime was starting");
            return Ok(());
        }
    };

    tracing::info!(
        data_dir = %data_dir.display(),
        device = ?device.backend,
        "starting Koharu headless server"
    );

    let app = App::new(device, data_dir)?;
    // A caller that stages a credential and then never starts a task would
    // otherwise leave it in memory for the life of the process.
    {
        let sweeper = app.clone();
        let mut stopping = app.shutdown_signal();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! {
                    _ = stopping.changed() => break,
                    _ = tick.tick() => sweeper.secrets.lock().expire(),
                }
            }
        });
    }
    let listener = tokio::net::TcpListener::bind((host, port))
        .await
        .with_context(|| format!("failed to bind {host}:{port}"))?;

    let stop_app = app.clone();
    let stop_signal = async move {
        let mut stop = stop;
        stop.recv().await;
        tracing::info!("stop signal received; the headless server is stopping");
        stop_app.begin_shutdown();
    };
    let server = axum::serve(listener, api::router(app.clone()))
        .with_graceful_shutdown(stop_signal)
        .into_future();
    // The deadline counts from the stop signal. Wrapping the server future in
    // `timeout` instead would start the clock when the server began listening
    // and close it on a running server.
    let drain = drain_deadline(app.shutdown_signal());
    let outcome = tokio::select! {
        outcome = server => Some(outcome),
        () = drain => None,
    };
    app.stop_tasks(TASK_STOP_TIMEOUT).await;
    match outcome {
        Some(Ok(())) => Ok(()),
        Some(Err(error)) => Err(error).context("server error"),
        None => {
            tracing::warn!("connections were still open {DRAIN_TIMEOUT:?} after the stop signal");
            Ok(())
        }
    }
}

/// Resolves [`DRAIN_TIMEOUT`] after the stop signal.
async fn drain_deadline(mut stopping: tokio::sync::watch::Receiver<bool>) {
    while !*stopping.borrow_and_update() {
        if stopping.changed().await.is_err() {
            return;
        }
    }
    tokio::time::sleep(DRAIN_TIMEOUT).await;
}

async fn init_device(cpu: bool, gpu: bool) -> Result<koharu_ml::Device> {
    if cpu {
        koharu_ml::init_cpu()
            .await
            .context("failed to initialize the CPU ML runtime")
    } else if gpu {
        koharu_ml::init_gpu()
            .await
            .context("failed to initialize the GPU ML runtime")
    } else {
        koharu_ml::init()
            .await
            .context("failed to initialize the ML runtime")
    }
}

/// The signals that ask the process to stop.
struct StopSignal {
    #[cfg(unix)]
    terminate: tokio::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: tokio::signal::unix::Signal,
}

impl StopSignal {
    /// Registers the handlers. On Unix that is SIGTERM, which is what
    /// `docker stop` sends, and SIGINT; elsewhere it is the console interrupt.
    fn install() -> Result<Self> {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};
            Ok(Self {
                terminate: signal(SignalKind::terminate())
                    .context("failed to install the SIGTERM handler")?,
                interrupt: signal(SignalKind::interrupt())
                    .context("failed to install the SIGINT handler")?,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    /// Resolves when the process is asked to stop.
    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = self.terminate.recv() => {}
                _ = self.interrupt.recv() => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
    }
}
