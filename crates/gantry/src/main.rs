use std::path::{Path, PathBuf};

use clap::Parser;
use futures::FutureExt;
use gantry::{api, config, docker, error, watcher};
use tokio::net::TcpListener;

#[derive(Parser)]
#[command(
    name = "gantry",
    about = "Dependency-aware startup and health probing for docker compose"
)]
struct Cli {
    #[arg(short, long, default_value = "/etc/gantry/config.yaml")]
    config: PathBuf,
    #[arg(short, long, default_value = "9090")]
    port: u16,
}

#[tokio::main]
async fn main() {
    use tracing_subscriber::EnvFilter;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("gantry=info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();

    if let Err(e) = serve(cli.config, cli.port).await {
        eprintln!("fatal: {e}");
        std::process::exit(1);
    }
}

async fn serve(config_path: PathBuf, port: u16) -> error::Result<()> {
    // As PID 1 in a container, gantry gets no default SIGTERM action. Without
    // a handler `docker stop` waits out its grace period and kills it. The
    // handler comes first, since startup can wait on a slow Docker daemon.
    let shutdown = shutdown_signal()?.shared();
    let (listener, router) = tokio::select! {
        started = start(&config_path, port) => started?,
        () = shutdown.clone() => {
            tracing::info!("stopped during startup");
            return Ok(());
        }
    };
    let server = axum::serve(listener, router).with_graceful_shutdown(shutdown.clone());
    tokio::select! {
        served = server => served?,
        // Open WebSockets and long requests must not hold the exit past
        // Docker's grace period.
        () = async {
            shutdown.await;
            tokio::time::sleep(DRAIN).await;
        } => tracing::warn!("requests still open after {}s; exiting", DRAIN.as_secs()),
    }
    tracing::info!("stopped");
    Ok(())
}

/// Load the config, attach to the current containers, start watching
/// Docker events and bind the API port.
async fn start(config_path: &Path, port: u16) -> error::Result<(TcpListener, axum::Router)> {
    tracing::info!("loading config from {}", config_path.display());
    let config = config::GantryConfig::load(config_path)?;
    let app_state = api::AppState::new(config, docker::DockerClient::connect()?)?;

    tracing::info!(
        "{} services, {} targets",
        app_state.config.services.len(),
        app_state.config.targets.len(),
    );
    let endpoint = std::env::var("DOCKER_HOST");
    tracing::info!(
        "using Docker at {}",
        endpoint.as_deref().unwrap_or("the local socket")
    );

    // Replay events from before attachment. An external restart while the
    // remaining services are being inspected must invalidate the first run.
    let watch_since = chrono::Utc::now().timestamp();
    app_state.attach().await;

    // Watch Docker events for external container start/stop
    tokio::spawn(watcher::watch_docker_events(app_state.clone(), watch_since));

    let addr = format!("0.0.0.0:{port}");
    tracing::info!("listening on {addr}");
    let listener = TcpListener::bind(&addr).await?;
    Ok((listener, api::routes::router(app_state)))
}

/// How long in-flight requests may finish after a shutdown signal.
const DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// Resolve on the first SIGTERM or SIGINT.
fn shutdown_signal() -> error::Result<impl std::future::Future<Output = ()>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => tracing::info!("SIGTERM received; shutting down"),
            _ = interrupt.recv() => tracing::info!("SIGINT received; shutting down"),
        }
    })
}
