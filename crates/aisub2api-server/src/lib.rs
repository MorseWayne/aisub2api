//! Axum HTTP server for aisub2api.

pub mod app;
mod downstream;
pub mod logging;
pub mod middleware;
use aisub2api_protocol::aggregate as non_stream;
mod openai;
pub mod persistence;
pub mod routes;

pub use app::AppState;

use std::future::IntoFuture;
use std::sync::Arc;

use aisub2api_config::Settings;
use axum::Router;
use axum::routing::{get, post, put};
use middleware::RateLimitLayer;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use persistence::MetricsStore;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;
use tracing::{error, info, warn};

const GRACEFUL_SHUTDOWN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Build the Axum router with all routes and middleware.
pub fn build_router(state: AppState, _settings: &Settings) -> Router {
    let rate_limit_layer = RateLimitLayer::new(state.rate_limit_runtime.clone());

    Router::new()
        .route("/health", get(routes::health))
        .route("/v1/messages", post(routes::messages))
        .route("/v1/chat/completions", post(openai::chat_completions))
        .route(
            "/v1/responses",
            get(openai::responses_websocket_upgrade_required).post(openai::responses),
        )
        .route("/v1/models", get(routes::list_models))
        .route("/admin/config", get(routes::admin_get_config))
        .route("/admin/config", put(routes::admin_update_config))
        .route("/admin/restart", post(routes::admin_restart))
        .route("/admin/metrics", get(routes::admin_metrics))
        .route("/admin/models/refresh", post(routes::admin_refresh_models))
        .with_state(state)
        .layer(rate_limit_layer)
        .layer(TraceLayer::new_for_http())
}

/// Run the server with the given settings.
pub async fn run(settings: Settings) -> anyhow::Result<()> {
    run_with_log_filter(settings, None).await
}

pub async fn run_with_log_filter(
    settings: Settings,
    log_filter: Option<logging::LogFilter>,
) -> anyhow::Result<()> {
    let host = settings.server.host.clone();
    let port = settings.server.port;

    // Initialize metrics persistence
    let store = Settings::config_dir().and_then(|dir| {
        let db_path = dir.join("metrics.db");
        match MetricsStore::open(db_path) {
            Ok(store) => Some(Arc::new(store)),
            Err(e) => {
                warn!("Metrics persistence disabled: {e}");
                None
            }
        }
    });

    let mut state = AppState::new(settings.clone(), store);
    state.log_filter = log_filter;
    state.metrics.load_stored_totals().await;
    let router = build_router(state.clone(), &settings);

    // Spawn config file watcher
    let _watcher =
        Settings::config_file_path().and_then(|path| spawn_config_watcher(state.clone(), path));

    // Spawn SIGUSR1 handler for in-process config reload
    spawn_sigusr1_handler(state.clone());

    // Spawn model cache warmup
    spawn_model_warmup(state.clone());

    let addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&addr).await?;
    info!("Listening on http://{addr}");

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.await;
        })
        .into_future();
    tokio::pin!(server);

    tokio::select! {
        result = &mut server => {
            result?;
        }
        _ = shutdown_signal() => {
            let _ = shutdown_tx.send(());
            match tokio::time::timeout(GRACEFUL_SHUTDOWN_TIMEOUT, &mut server).await {
                Ok(result) => result?,
                Err(_) => warn!(
                    "Graceful shutdown timed out after {}s; forcing shutdown",
                    GRACEFUL_SHUTDOWN_TIMEOUT.as_secs()
                ),
            }
        }
    }

    info!("Server shut down");
    Ok(())
}

/// Spawn a background task to warm up model cache for all configured providers.
fn spawn_model_warmup(state: AppState) {
    tokio::spawn(async move {
        // Small delay to let the server start
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let provider_ids: Vec<String> = {
            let s = state.settings.read().await;
            s.providers.keys().cloned().collect()
        };

        for provider_id in &provider_ids {
            match state.get_or_refresh_models(provider_id).await {
                Ok(models) => {
                    info!(
                        "Warmed up model cache for '{}': {} models",
                        provider_id,
                        models.len()
                    );
                }
                Err(e) => {
                    warn!("Failed to fetch models for '{provider_id}': {e}");
                }
            }
        }

        info!("Model cache warmup complete");
    });
}

/// Watch the containing directory so replacing the file does not detach the watch.
fn watch_file(
    path: &std::path::Path,
    tx: tokio::sync::mpsc::Sender<()>,
) -> Option<RecommendedWatcher> {
    let directory = path.parent()?;
    let watch_path = path.to_path_buf();
    let handler = move |result: notify::Result<Event>| match result {
        Ok(event)
            if event.need_rescan()
                || (matches!(
                    event.kind,
                    EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                ) && event.paths.contains(&watch_path)) =>
        {
            // One pending wakeup is enough: the worker always reads the latest file.
            let _ = tx.try_send(());
        }
        Err(e) => warn!("Config watcher error: {e}"),
        _ => {}
    };

    RecommendedWatcher::new(handler, notify::Config::default())
        .and_then(|mut watcher| {
            watcher.watch(directory, RecursiveMode::NonRecursive)?;
            Ok(watcher)
        })
        .inspect_err(|e| {
            warn!(
                "Failed to watch config directory {}: {e}",
                directory.display()
            )
        })
        .ok()
}

fn spawn_config_watcher(
    state: AppState,
    config_path: std::path::PathBuf,
) -> Option<tokio::task::JoinSet<()>> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let watcher = watch_file(&config_path, tx.clone())?;
    info!(
        "Watching config file for changes: {}",
        config_path.display()
    );
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(async move {
        let _watcher = watcher;
        let mut link_watch = None;
        // Reconcile once after registering to cover changes since startup loaded settings.
        loop {
            match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
                Ok(Some(())) => continue,
                Ok(None) => break,
                Err(_) => {}
            }
            // Writes through a symlink produce events in its target directory.
            let target = std::fs::read_link(&config_path).ok().map(|target| {
                let target = config_path.with_file_name(target);
                target.canonicalize().unwrap_or(target)
            });
            if link_watch.as_ref().map(|(path, _)| path) != target.as_ref() {
                link_watch = target
                    .and_then(|path| watch_file(&path, tx.clone()).map(|watcher| (path, watcher)));
            }
            if let Err(e) = state.reload_from_disk(&config_path, false).await {
                error!("Failed to reload config: {e}");
            }
            if rx.recv().await.is_none() {
                break;
            }
        }
    });

    Some(tasks)
}

/// Spawn a background task that listens for SIGUSR1 and reloads config.
#[cfg(unix)]
fn spawn_sigusr1_handler(state: AppState) {
    tokio::spawn(async move {
        let mut sigusr1 =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())
                .expect("failed to install SIGUSR1 handler");

        while sigusr1.recv().await.is_some() {
            info!("Received SIGUSR1, reloading config...");
            if let Some(path) = Settings::config_file_path()
                && let Err(e) = state.reload_from_disk(&path, true).await
            {
                error!("Failed to reload config via SIGUSR1: {e}");
            }
        }
    });
}

#[cfg(not(unix))]
fn spawn_sigusr1_handler(_state: AppState) {
    // No-op on non-Unix platforms
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let ctrl_c = tokio::signal::ctrl_c();
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler");

        tokio::select! {
            _ = ctrl_c => info!("Received SIGINT"),
            _ = sigterm.recv() => info!("Received SIGTERM"),
        }
    }

    #[cfg(windows)]
    {
        let mut ctrl_c =
            tokio::signal::windows::ctrl_c().expect("failed to install CTRL+C handler");
        let mut ctrl_break =
            tokio::signal::windows::ctrl_break().expect("failed to install CTRL+BREAK handler");
        let mut ctrl_close =
            tokio::signal::windows::ctrl_close().expect("failed to install CTRL+CLOSE handler");
        let mut ctrl_shutdown = tokio::signal::windows::ctrl_shutdown()
            .expect("failed to install CTRL+SHUTDOWN handler");

        tokio::select! {
            _ = ctrl_c.recv() => info!("Received CTRL+C"),
            _ = ctrl_break.recv() => info!("Received CTRL+BREAK"),
            _ = ctrl_close.recv() => info!("Received CTRL+CLOSE"),
            _ = ctrl_shutdown.recv() => info!("Received CTRL+SHUTDOWN"),
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let ctrl_c = tokio::signal::ctrl_c();
        let _ = ctrl_c.await;
        info!("Received SIGINT");
    }
}

#[cfg(test)]
mod reload_tests {
    use super::*;
    use std::time::Duration;

    async fn wait_for_limit(state: &AppState, expected: u32) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.settings.read().await.limits.rate_limit != expected {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("watcher applied the latest file");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn watcher_follows_writes_through_a_config_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let real_dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let target = real_dir.path().join("actual.toml");
        let mut settings = Settings::default();
        let state = AppState::new(settings.clone(), None);
        settings.limits.rate_limit = 211;
        std::fs::write(&target, settings.to_toml()).unwrap();
        std::os::unix::fs::symlink(target, &path).unwrap();
        let _watcher = spawn_config_watcher(state.clone(), path.clone()).unwrap();
        wait_for_limit(&state, 211).await;
        settings.limits.rate_limit = 212;
        std::fs::write(&path, settings.to_toml()).unwrap();
        wait_for_limit(&state, 212).await;
    }

    #[tokio::test]
    async fn watcher_applies_first_save_rapid_saves_and_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut settings = Settings::default();
        let state = AppState::new(settings.clone(), None);
        let _watcher = spawn_config_watcher(state.clone(), path.clone()).unwrap();

        settings.limits.rate_limit = 201;
        std::fs::write(&path, settings.to_toml()).unwrap();
        wait_for_limit(&state, 201).await;
        settings.limits.rate_limit = 202;
        std::fs::write(&path, settings.to_toml()).unwrap();
        settings.limits.rate_limit = 203;
        let temp = dir.path().join("replacement");
        std::fs::write(&temp, settings.to_toml()).unwrap();
        std::fs::rename(temp, &path).unwrap();
        wait_for_limit(&state, 203).await;
        settings.limits.rate_limit = 204;
        std::fs::write(&path, settings.to_toml()).unwrap();
        wait_for_limit(&state, 204).await;
    }
}
