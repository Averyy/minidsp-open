//! HTTP API handlers — axum routes for the daemon.

mod config;
pub mod json;
mod maintenance;
mod master;
mod openapi;
mod playback;
pub mod routes;
mod settings;
mod snapshot;
mod ws;

use crate::state::DaemonState;
use axum::{Json, http::StatusCode};
use minidsp::client::{ClientError, MiniDspClient};
use minidsp::transport::TransportError;
use minidsp_protocol::snapshot::SnapshotError;
use serde::Serialize;
use std::sync::Arc;

/// JSON error response — minidsp-rs compatible format: `{"error": "message"}`.
#[derive(Debug, Serialize)]
pub(crate) struct ApiError {
    pub(crate) error: String,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, msg: impl Into<String>) -> (StatusCode, Json<Self>) {
        (status, Json(Self { error: msg.into() }))
    }
    fn not_found() -> (StatusCode, Json<Self>) {
        Self::new(StatusCode::NOT_FOUND, "device not found")
    }
    fn internal(msg: impl Into<String>) -> (StatusCode, Json<Self>) {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, msg)
    }
    fn bad_request(msg: impl Into<String>) -> (StatusCode, Json<Self>) {
        Self::new(StatusCode::BAD_REQUEST, msg)
    }
    fn conflict(msg: impl Into<String>) -> (StatusCode, Json<Self>) {
        Self::new(StatusCode::CONFLICT, msg)
    }
    fn failed(err: ClientError) -> (StatusCode, Json<Self>) {
        let status = status_after_writes(client_error_to_status(&err));
        Self::new(status, err.to_string())
    }
    fn client(err: ClientError) -> (StatusCode, Json<Self>) {
        Self::new(client_error_to_status(&err), err.to_string())
    }
}

/// Result type alias for handlers returning JSON errors.
type ApiResult<T> = Result<T, (StatusCode, Json<ApiError>)>;

fn client_error_to_status(err: &ClientError) -> StatusCode {
    match err {
        ClientError::Conflict(_) | ClientError::Transport(TransportError::PreconditionFailed) => {
            StatusCode::CONFLICT
        }
        ClientError::Timeout | ClientError::Transport(TransportError::Timeout) => {
            StatusCode::GATEWAY_TIMEOUT
        }
        ClientError::Busy | ClientError::Transport(_) => StatusCode::SERVICE_UNAVAILABLE,
        ClientError::Unsupported => StatusCode::NOT_IMPLEMENTED,
        ClientError::OutOfRange(_) | ClientError::Snapshot(SnapshotError::Invalid(_)) => {
            StatusCode::BAD_REQUEST
        }
        ClientError::Snapshot(SnapshotError::Incomplete | SnapshotError::UnknownPreset(_)) => {
            StatusCode::CONFLICT
        }
        ClientError::Stopped(_, cause) => status_after_writes(client_error_to_status(cause)),
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Clients take an answer below 500 to mean that nothing was written.
fn status_after_writes(status: StatusCode) -> StatusCode {
    status.max(StatusCode::INTERNAL_SERVER_ERROR)
}

struct WorkGuard {
    state: Arc<DaemonState>,
    id: usize,
}

impl WorkGuard {
    fn exclusive(state: Arc<DaemonState>, id: usize, client: &MiniDspClient) -> ApiResult<Self> {
        if !state.try_begin_device_operation(id) {
            return Err(ApiError::conflict("device busy"));
        }
        let work = Self { state, id };
        client
            .refuse_while_program_sends()
            .map_err(ApiError::client)?;
        Ok(work)
    }

    fn shared(state: Arc<DaemonState>, id: usize) -> ApiResult<Self> {
        if !state.try_begin_shared_operation(id) {
            return Err(ApiError::conflict("device busy"));
        }
        Ok(Self { state, id })
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.state.finish_device_operation(self.id);
    }
}
