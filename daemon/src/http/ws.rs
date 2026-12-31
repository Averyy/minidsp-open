use super::routes::get_ready_device_or_404;
use super::{ApiError, ApiResult};
use crate::state::DaemonState;
use axum::Json;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{FromRequest, Path, Query, State, WebSocketUpgrade};
use axum::response::IntoResponse;
use minidsp::client::{ClientError, MiniDspClient};
use minidsp_protocol::commands;
use minidsp_protocol::programs::BridgeProgram;
use minidsp_protocol::status::{DeviceStatus, StatusSummary, StatusUpdates};
use serde::Deserialize;
use std::sync::Arc;

#[derive(Debug, Deserialize, Default)]
pub(super) struct WsQueryParams {
    #[serde(default)]
    poll: Option<String>,
    #[serde(default)]
    levels: Option<String>,
}

/// GET /devices/{id} — returns JSON status OR upgrades to WebSocket for state/levels.
/// This is the compatibility endpoint: ezBEQ connects with `?levels=true&poll=true`.
pub(super) async fn device_get_or_ws(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    Query(params): Query<WsQueryParams>,
    req: axum::extract::Request,
) -> ApiResult<axum::response::Response> {
    let client = get_ready_device_or_404(&state, id).await?;

    // Check if this is a WebSocket upgrade request
    let is_ws = req
        .headers()
        .get("upgrade")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));

    if is_ws {
        let ws = WebSocketUpgrade::from_request(req, &state)
            .await
            .map_err(|err| ApiError::bad_request(err.to_string()))?;
        let poll = params.poll.is_some();
        let levels = params.levels.is_some();
        return Ok(ws
            .on_upgrade(move |socket| ws_state_levels(socket, client, poll, levels))
            .into_response());
    }

    let status = client
        .get_status_summary()
        .await
        .map_err(ApiError::failed)?;
    Ok(Json(DeviceStatus {
        status: &status,
        dsp: client.profile().dsp_info(),
    })
    .into_response())
}

fn ws_state_interval_ms(poll: bool, levels: bool) -> u64 {
    if levels {
        // Match the official Device Console meter cadence on the 2x4 HD.
        500
    } else if poll {
        1000
    } else {
        5000
    }
}

/// WebSocket: state + level streaming (compatibility endpoint on /devices/{id}).
async fn ws_state_levels(
    mut socket: WebSocket,
    client: Arc<minidsp::client::MiniDspClient>,
    poll: bool,
    levels: bool,
) {
    let interval_ms = ws_state_interval_ms(poll, levels);
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(interval_ms));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    let mut updates = levels.then(StatusUpdates::default);

    // Send initial status immediately so clients don't wait for first tick
    match status_unless_closed(&mut socket, &client).await {
        None => return,
        Some(Ok(status)) => {
            if send_status(&mut socket, &mut updates, &status)
                .await
                .is_err()
            {
                return;
            }
        }
        Some(Err(_)) => {}
    }

    loop {
        tokio::select! {
            // Send status on each tick
            _ = tick.tick() => {
                if client.queue().is_levels_paused() {
                    continue;
                }
                match status_unless_closed(&mut socket, &client).await {
                    Some(Ok(status)) => {
                        if send_status(&mut socket, &mut updates, &status).await.is_err() {
                            return;
                        }
                    }
                    None | Some(Err(_)) => return,
                }
            }
            // Listen for client close/messages
            msg = socket.recv() => {
                if closed(&msg) {
                    return;
                }
            }
        }
    }
}

async fn send_status(
    socket: &mut WebSocket,
    updates: &mut Option<StatusUpdates>,
    status: &StatusSummary,
) -> Result<(), axum::Error> {
    let json = match updates {
        Some(updates) => serde_json::to_string(&updates.next(status)),
        None => serde_json::to_string(status),
    };
    socket
        .send(Message::Text(json.unwrap_or_default().into()))
        .await
}

fn closed(message: &Option<Result<Message, axum::Error>>) -> bool {
    matches!(message, None | Some(Err(_)) | Some(Ok(Message::Close(_))))
}

async fn status_unless_closed(
    socket: &mut WebSocket,
    client: &MiniDspClient,
) -> Option<Result<StatusSummary, ClientError>> {
    let status = client.get_status_summary_polled();
    tokio::pin!(status);
    loop {
        tokio::select! {
            result = &mut status => return Some(result),
            message = socket.recv() => if closed(&message) {
                return None;
            },
        }
    }
}

/// WebSocket: raw frame bridge (on /devices/{id}/ws).
pub(super) async fn ws_raw_bridge(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    ws: WebSocketUpgrade,
) -> ApiResult<impl IntoResponse> {
    get_ready_device_or_404(&state, id).await?;
    Ok(ws.on_upgrade(move |socket| ws_raw_handler(socket, id, state)))
}

/// A device that is connected again meanwhile gets a new client.
async fn ws_raw_handler(socket: WebSocket, id: usize, state: Arc<DaemonState>) {
    let mut program = BridgeProgram::default();
    serve_raw_frames(socket, id, &state, &mut program).await;
    if let Some(client) = state.get_device(id).await {
        client.note_gone(program.id());
    }
}

async fn serve_raw_frames(
    mut socket: WebSocket,
    id: usize,
    state: &DaemonState,
    program: &mut BridgeProgram,
) {
    while let Some(msg) = socket.recv().await {
        match msg {
            Ok(Message::Binary(data)) => {
                // Decode frame and execute
                if let Some(payload) = minidsp_protocol::packet::decode_frame(&data) {
                    let Some(client) = state.get_device(id).await else {
                        return;
                    };
                    let resp =
                        crate::bridge::execute_raw_bridge_command(state, &client, program, payload)
                            .await
                            .unwrap_or_else(|err| {
                                tracing::warn!("WebSocket bridge command error: {err}");
                                vec![commands::RESP_ERROR]
                            });
                    let frame = minidsp_protocol::packet::encode_frame(&resp);
                    if socket.send(Message::Binary(frame.into())).await.is_err() {
                        return;
                    }
                }
            }
            Ok(Message::Close(_)) | Err(_) => return,
            _ => {}
        }
    }
}
