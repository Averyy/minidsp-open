use super::routes::get_ready_device_or_404;
use crate::http::{ApiError, ApiResult, WorkGuard, client_error_to_status};
use crate::state::DaemonState;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use minidsp::client::ClientError;
use std::sync::Arc;

pub(super) async fn export_snapshot(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<impl IntoResponse> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let snapshot = client
        .capture_device_snapshot()
        .await
        .map_err(ApiError::client)?;
    let status = if snapshot.is_strict_complete() {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    Ok((status, Json(snapshot)))
}

pub(super) async fn import_snapshot(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    body: Bytes,
) -> ApiResult<Json<minidsp::snapshot::DeviceSnapshot>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let mut snapshot: minidsp::snapshot::DeviceSnapshot = serde_json::from_slice(&body)
        .map_err(|_| ApiError::bad_request("invalid snapshot JSON"))?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let _master = state.lock_master(&client).await;
    snapshot.master.volume = state.settings.read().await.clamp_db(snapshot.master.volume);
    let restored = client.restore_device_snapshot(&snapshot).await;
    if !matches!(restored, Err(ClientError::Snapshot(_))) {
        state.persist_device_shadow(&client).await;
    }
    restored.map_err(ApiError::client)?;
    let verified = client.capture_device_snapshot().await.map_err(|e| {
        ApiError::new(
            client_error_to_status(&e),
            format!("snapshot verification export failed: {e}"),
        )
    })?;
    Ok(Json(verified))
}

pub(super) async fn learn_snapshot(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<(StatusCode, Json<minidsp::snapshot::DeviceSnapshot>)> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let snapshot = client.learn_device_snapshot().await;
    state.persist_device_shadow(&client).await;
    let snapshot = snapshot.map_err(|e| {
        ApiError::new(
            client_error_to_status(&e),
            format!("snapshot learn failed: {e}"),
        )
    })?;
    let status = if snapshot.is_strict_complete() {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    Ok((status, Json(snapshot)))
}
