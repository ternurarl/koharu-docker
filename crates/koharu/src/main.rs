#![cfg_attr(
    all(not(debug_assertions), feature = "gui"),
    windows_subsystem = "windows"
)]

use clap::Parser as _;
use koharu::cli::Cli;
use koharu::panic;
use koharu::sentry;
use tracing_subscriber::{layer::SubscriberExt as _, util::SubscriberInitExt as _};

#[tokio::main]
#[cfg_attr(feature = "gui", tauri::cef_entry_point)]
async fn main() {
    let cli = Cli::parse();
    let _guard = sentry::initialize();
    panic::install(cli.panic_mode());
    let filter = tracing_subscriber::filter::EnvFilter::builder()
        .with_default_directive(tracing::Level::INFO.into())
        .from_env_lossy();
    tracing_subscriber::registry()
        .with(filter)
        .with(sentry::tracing_layer())
        .with(koharu::tracing::TimingLayer::new())
        .init();

    if cli.headless {
        run_headless(cli).await;
        return;
    }
    run_gui().await;
}

/// Delivers the queued telemetry, then ends the process.
///
/// `std::process::exit` runs no destructors, so the `ClientInitGuard` would
/// otherwise drop the queued envelopes. The flush itself is bounded by
/// `koharu::sentry`'s timeout, which keeps a stop inside `docker stop`'s ten
/// seconds.
fn exit(code: i32) -> ! {
    sentry::flush();
    std::process::exit(code)
}

#[cfg(feature = "headless")]
async fn run_headless(cli: Cli) {
    if let Err(error) = koharu_rpc::serve(&cli.host, cli.port, cli.data, cli.cpu, cli.gpu).await {
        tracing::error!("headless server failed: {error:#}");
        exit(1);
    }
    // `serve` has stopped the server and its subprocesses by now. Returning
    // from here would drop the Tokio runtime, which waits for the blocking
    // tasks it still runs; a stop has to finish inside the container's stop
    // timeout, so the process ends here instead.
    exit(0)
}

#[cfg(not(feature = "headless"))]
async fn run_headless(_cli: Cli) {
    eprintln!(
        "error: --headless requested but this binary was not built with the headless feature"
    );
    exit(2)
}

#[cfg(feature = "gui")]
async fn run_gui() {
    tokio::task::block_in_place(|| koharu_app::run(tauri::generate_context!()))
        .expect("failed to run the desktop application");
}

#[cfg(not(feature = "gui"))]
async fn run_gui() {
    eprintln!("error: this binary was built headless-only; the desktop GUI is unavailable");
    exit(2)
}
