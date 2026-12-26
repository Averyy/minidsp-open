use super::config::{read_config, restore_config_mutes, write_config};
use super::maintenance::{
    copy_preset, enter_measurement_mode, get_bm_state, get_default_peq_frequencies, get_display,
    get_dre, get_tokens, get_verify_program, initialize_all_presets_to_defaults,
    reboot_device_route, reset_active_preset_to_defaults, reset_peq_to_defaults,
    reset_preset_to_defaults_route, restore_measurement_mode, set_bm_channel_route,
    set_bm_mixer_cell_route, set_display, set_dre,
};
use super::master::{
    list_devices, set_device_status, set_preset, set_source, sync_clock, volume_direction,
};
use super::openapi::{llms_txt, openapi};
use super::playback::{
    play_device, playback_status, rattle_status, start_rattle, stop_playback, stop_rattle,
};
use super::settings::{get_settings, set_settings};
use super::snapshot::{export_snapshot, import_snapshot, learn_snapshot};
use super::ws::{device_get_or_ws, ws_raw_bridge};
use crate::http::{ApiError, ApiResult};
use crate::state::DaemonState;
use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use minidsp_protocol::http_origin::origin_allowed;
use std::sync::Arc;

/// Get device or return JSON 404.
pub(super) async fn get_device_or_404(
    state: &DaemonState,
    id: usize,
) -> ApiResult<Arc<minidsp::client::MiniDspClient>> {
    state.get_device(id).await.ok_or_else(ApiError::not_found)
}

pub(super) async fn get_ready_device_or_404(
    state: &DaemonState,
    id: usize,
) -> ApiResult<Arc<minidsp::client::MiniDspClient>> {
    if state.device_operation_active(id) {
        return Err(ApiError::conflict("device busy"));
    }
    get_device_or_404(state, id).await
}

pub(super) async fn get_ready_device_or_status(
    state: &DaemonState,
    id: usize,
) -> Result<Arc<minidsp::client::MiniDspClient>, StatusCode> {
    if state.device_operation_active(id) {
        return Err(StatusCode::CONFLICT);
    }
    state.get_device(id).await.ok_or(StatusCode::NOT_FOUND)
}

pub fn router(state: Arc<DaemonState>) -> Router {
    router_with_origins(state, None).expect("default CORS origin is valid")
}

pub fn router_with_origins(
    state: Arc<DaemonState>,
    allowed_origins: Option<&str>,
) -> Result<Router, axum::http::header::InvalidHeaderValue> {
    let configured = allowed_origins
        .map(str::parse::<axum::http::HeaderValue>)
        .transpose()?;
    let origin_policy = axum::middleware::from_fn(move |request, next| {
        browser_origin_policy(request, next, configured.clone())
    });

    Ok(Router::new()
        .route("/settings", get(get_settings).post(set_settings))
        .route("/devices", get(list_devices))
        .route(
            "/devices/{id}",
            get(device_get_or_ws).post(set_device_status),
        )
        .route("/devices/{id}/config", post(write_config).get(read_config))
        .route(
            "/devices/{id}/config/restore-mutes",
            post(restore_config_mutes),
        )
        .route(
            "/devices/{id}/snapshot",
            get(export_snapshot).post(import_snapshot),
        )
        .route("/devices/{id}/snapshot/learn", post(learn_snapshot))
        .route("/devices/{id}/volume/{direction}", post(volume_direction))
        .route("/devices/{id}/source/{source}", post(set_source))
        .route("/devices/{id}/preset/{preset}", post(set_preset))
        .route("/devices/{id}/play", get(playback_status).post(play_device))
        .route("/devices/{id}/play/stop", post(stop_playback))
        .route(
            "/devices/{id}/rattle",
            get(rattle_status).post(start_rattle),
        )
        .route("/devices/{id}/rattle/stop", post(stop_rattle))
        .route("/sync", post(sync_clock))
        .route("/devices/{id}/display", get(get_display).post(set_display))
        .route("/devices/{id}/dre", get(get_dre).post(set_dre))
        .route(
            "/devices/{id}/measurement-mode",
            post(enter_measurement_mode),
        )
        .route(
            "/devices/{id}/measurement-mode/restore",
            post(restore_measurement_mode),
        )
        .route("/devices/{id}/tokens", get(get_tokens))
        .route("/devices/{id}/verify-program", get(get_verify_program))
        .route("/devices/{id}/preset/copy", post(copy_preset))
        .route(
            "/devices/{id}/preset/reset",
            post(reset_active_preset_to_defaults),
        )
        .route(
            "/devices/{id}/preset/{preset}/reset",
            post(reset_preset_to_defaults_route),
        )
        .route(
            "/devices/{id}/preset/reset-all",
            post(initialize_all_presets_to_defaults),
        )
        .route("/devices/{id}/reboot", post(reboot_device_route))
        .route("/devices/{id}/bm", get(get_bm_state))
        .route("/devices/{id}/bm/channel/{ch}", post(set_bm_channel_route))
        .route(
            "/devices/{id}/bm/mixer/{row}/{col}",
            post(set_bm_mixer_cell_route),
        )
        .route("/devices/{id}/peq/reset", post(reset_peq_to_defaults))
        .route(
            "/devices/{id}/peq/default-frequencies",
            get(get_default_peq_frequencies),
        )
        .route("/devices/{id}/ws", get(ws_raw_bridge))
        .route("/openapi.json", get(openapi))
        .route("/llms.txt", get(llms_txt))
        .fallback(fallback)
        .layer(axum::middleware::from_fn(finish_without_client))
        .layer(axum::middleware::map_response(json_status_errors))
        .layer(origin_policy)
        .with_state(state))
}

/// A client that disconnects cancels its handler. Halfway through a change
/// that could leave the device muted or a preset half written.
async fn finish_without_client(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if request.method().is_safe() {
        return next.run(request).await;
    }
    tokio::spawn(next.run(request)).await.unwrap_or_else(|err| {
        ApiError::internal(format!("device work ended early: {err}")).into_response()
    })
}

async fn json_status_errors(response: axum::response::Response) -> axum::response::Response {
    use axum::body::HttpBody;
    let status = response.status();
    if !status.is_client_error() && !status.is_server_error() {
        return response;
    }
    if response.body().size_hint().exact() == Some(0) {
        return ApiError::new(
            status,
            status.canonical_reason().unwrap_or("request failed"),
        )
        .into_response();
    }
    let plain = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .is_some_and(|kind| kind.as_bytes().starts_with(b"text/plain"));
    if plain {
        let text = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .unwrap_or_default();
        return ApiError::new(status, String::from_utf8_lossy(&text)).into_response();
    }
    response
}

// Enforce before extractors or handlers: simple form/text requests can mutate
// state without a CORS preflight, and WebSockets do not enforce CORS themselves.
async fn browser_origin_policy(
    request: axum::extract::Request,
    next: axum::middleware::Next,
    configured: Option<axum::http::HeaderValue>,
) -> axum::response::Response {
    use axum::http::{Method, header};
    let headers = request.headers();
    let origin = headers.get(header::ORIGIN).cloned();
    let allowed = headers.get_all(header::ORIGIN).iter().count() <= 1
        && origin_allowed(
            origin.as_ref().map(|v| v.to_str().unwrap_or("")),
            headers.get(header::HOST).and_then(|v| v.to_str().ok()),
            configured.as_ref().and_then(|v| v.to_str().ok()),
        );
    let preflight = request.method() == Method::OPTIONS;
    let protected = matches!(
        *request.method(),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    ) || headers.contains_key(header::SEC_WEBSOCKET_KEY)
        || headers
            .get(header::UPGRADE)
            .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    if !allowed && (protected || preflight) {
        return ApiError::new(StatusCode::FORBIDDEN, "origin not allowed").into_response();
    }
    let requested_headers = headers.get(header::ACCESS_CONTROL_REQUEST_HEADERS).cloned();
    let mut response = if preflight {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(request).await
    };
    response
        .headers_mut()
        .append(header::VARY, header::HeaderValue::from_static("Origin"));
    if allowed && let Some(origin) = origin {
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        if preflight {
            response.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                header::HeaderValue::from_static("GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS"),
            );
            if let Some(requested_headers) = requested_headers {
                response
                    .headers_mut()
                    .insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested_headers);
            }
            response.headers_mut().append(
                header::VARY,
                header::HeaderValue::from_static("Access-Control-Request-Headers"),
            );
        }
    }
    response
}

/// Axum fallback handler — returns JSON errors for unmatched routes.
async fn fallback() -> impl IntoResponse {
    ApiError::new(StatusCode::NOT_FOUND, "not found")
}
