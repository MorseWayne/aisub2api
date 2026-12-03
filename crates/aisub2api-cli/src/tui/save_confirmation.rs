use std::time::Duration;

use serde::Deserialize;
use tokio::sync::oneshot;

use super::app::{App, Toast};

#[derive(Deserialize)]
struct AppliedConfig {
    revision: String,
    restart_required: Vec<String>,
    log_filter_active: bool,
    log_level_from_env: bool,
}

impl AppliedConfig {
    fn feedback(&self) -> Toast {
        let mut details = Vec::new();
        if !self.restart_required.is_empty() {
            details.push(format!(
                "Restart required: {}",
                self.restart_required.join(", ")
            ));
        }
        if !self.log_filter_active {
            details.push("Server logging unavailable".into());
        } else if self.log_level_from_env {
            details.push("RUST_LOG controls the log level".into());
        }
        if details.is_empty() {
            Toast::success("Saved and applied by server")
        } else {
            Toast::warning(format!("Saved. {}", details.join(". ")))
        }
    }
}

pub(super) fn start(app: &mut App) {
    let pending = app.initial_startup.restart_required(&app.settings);
    let saved = if pending.is_empty() {
        "Saved to disk".to_owned()
    } else {
        format!(
            "Saved. Running server may need restart: {}",
            pending.join(", ")
        )
    };
    app.show_toast(Toast::info(&saved));
    let Some(handle) = &app.tokio_handle else {
        return;
    };
    let revision = app.settings.revision();
    let token = app.settings.admin_auth_token().to_owned();
    // A changed listen address takes effect on process restart. Confirm with the
    // instance that was configured when the editor opened.
    let url = format!("{}/admin/config", app.initial_server_url);
    let configured_url = format!(
        "{}/admin/config",
        super::server_client_base_url(&app.settings)
    );
    let (tx, rx) = oneshot::channel();
    app.save_confirmation = Some(rx);
    handle.spawn(async move {
        let mut tx = tx;
        let feedback = tokio::select! {
            _ = tx.closed() => return,
            result = confirm(&url, &configured_url, &token, &revision) => result,
        };
        let toast = feedback.unwrap_or_else(|reason| Toast::warning(format!("{saved}. {reason}")));
        let _ = tx.send(toast);
    });
}

async fn confirm(
    initial_url: &str,
    configured_url: &str,
    token: &str,
    revision: &str,
) -> Result<Toast, &'static str> {
    let mut url = initial_url;
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(1))
        .build()
        .map_err(|_| "Could not confirm server state")?;
    for _ in 0..5 {
        // Allow the file watcher to coalesce writes, including credential rotation.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let response = match client.get(url).bearer_auth(token).send().await {
            Ok(response) => response,
            Err(e) if e.is_connect() && url != configured_url => {
                // The process may already have restarted on the saved address.
                url = configured_url;
                continue;
            }
            Err(_) => return Err("Server unreachable. Application unconfirmed"),
        };
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            continue;
        }
        let applied: AppliedConfig = response
            .error_for_status()
            .map_err(|_| "Server could not confirm application")?
            .json()
            .await
            .map_err(|_| "Server does not report applied settings")?;
        if applied.revision == revision {
            return Ok(applied.feedback());
        }
    }
    Err("Server has not confirmed this save")
}

pub(super) fn poll(app: &mut App) {
    use oneshot::error::TryRecvError;
    let Some(rx) = &mut app.save_confirmation else {
        return;
    };
    match rx.try_recv() {
        Ok(toast) => app.show_toast(toast),
        Err(TryRecvError::Empty) => return,
        Err(TryRecvError::Closed) => {}
    }
    app.save_confirmation = None;
}
