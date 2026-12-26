use crate::http::{ApiError, ApiResult};
use crate::state::DaemonState;
use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use minidsp::client::ClientError;
use minidsp::transport::TransportError;
use minidsp_protocol::settings::Settings;
use std::sync::Arc;
use std::time::Duration;

const ENFORCE_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) async fn get_settings(State(state): State<Arc<DaemonState>>) -> Json<Settings> {
    Json(*state.settings.read().await)
}

pub(super) async fn set_settings(
    State(state): State<Arc<DaemonState>>,
    body: Bytes,
) -> ApiResult<Json<Settings>> {
    let settings: Settings = serde_json::from_slice(&body)
        .map_err(|err| ApiError::bad_request(format!("invalid settings: {err}")))?;
    let (persistence, devices) = {
        let mut current = state.settings.write().await;
        *current = settings;
        // Keep the new runtime policy even if persistence or hardware fails.
        let persistence = state.persist_settings(settings);
        let devices: Vec<_> = state.devices.read().await.values().cloned().collect();
        (persistence, devices)
    };
    let applying: Vec<_> = devices
        .into_iter()
        .map(|client| {
            let state = state.clone();
            tokio::spawn(async move {
                let _master = state.lock_master(&client).await;
                client.enforce_volume_settings(settings).await
            })
        })
        .collect();
    let deadline = tokio::time::Instant::now() + ENFORCE_TIMEOUT;
    let mut failure = None;
    for task in applying {
        if let Ok(Ok(Err(err))) = tokio::time::timeout_at(deadline, task).await
            && !matches!(
                err,
                ClientError::Transport(TransportError::Disconnected | TransportError::Timeout)
            )
        {
            failure = Some(err.to_string());
        }
    }
    persistence.map_err(|err| {
        ApiError::internal(format!("settings active but persistence failed: {err}"))
    })?;
    if let Some(err) = failure {
        return Err(ApiError::internal(format!(
            "settings saved but lowering master volume failed: {err}"
        )));
    }
    Ok(Json(settings))
}
