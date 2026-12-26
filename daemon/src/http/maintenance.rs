use super::routes::{get_ready_device_or_404, get_ready_device_or_status};
use crate::http::{ApiError, ApiResult, WorkGuard, client_error_to_status};
use crate::state::DaemonState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use minidsp::client::{ClientError, MiniDspClient};
use minidsp_protocol::commands;
use std::sync::Arc;

pub(super) async fn get_display(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> Result<impl IntoResponse, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    if !client.profile().has_display {
        return Err(StatusCode::NOT_FOUND);
    }
    // Read display settings from EEPROM
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xE8, 2),
            minidsp::queue::Priority::Normal,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match resp {
        minidsp_protocol::commands::Response::FlashData(data) if data.len() >= 2 => {
            Ok(Json(serde_json::json!({
                "idle_time": data[0],
                "brightness": data[1],
            }))
            .into_response())
        }
        _ => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub(super) async fn set_display(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    Json(body): Json<serde_json::Value>,
) -> ApiResult<StatusCode> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.profile().has_display {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "Not Found"));
    }
    let byte = |name: &str| match body.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| {
                ApiError::bad_request(format!("{name} must be a whole number from 0 to 255"))
            }),
    };
    let brightness = byte("brightness")?;
    let idle_time = byte("idle_time")?;
    let writes = brightness
        .map(commands::set_display_brightness)
        .into_iter()
        .chain(idle_time.map(commands::set_display_idle_time));
    for write in writes {
        client
            .raw_command(write, minidsp::queue::Priority::High)
            .await
            .map_err(ApiError::client)?;
    }
    Ok(StatusCode::OK)
}

pub(super) async fn get_dre(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> Result<impl IntoResponse, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    if !client.profile().has_dre {
        return Err(StatusCode::NOT_FOUND);
    }
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xED, 1),
            minidsp::queue::Priority::Normal,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match resp {
        minidsp_protocol::commands::Response::FlashData(data) if !data.is_empty() => {
            Ok(Json(serde_json::json!({ "enabled": data[0] != 0 })).into_response())
        }
        _ => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub(super) async fn set_dre(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    Json(body): Json<serde_json::Value>,
) -> ApiResult<StatusCode> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.profile().has_dre {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "Not Found"));
    }
    let enabled = match body.get("enabled") {
        None | Some(serde_json::Value::Null) => return Ok(StatusCode::OK),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| ApiError::bad_request("enabled must be true or false"))?,
    };
    client
        .raw_command(commands::set_dre(enabled), minidsp::queue::Priority::High)
        .await
        .map_err(ApiError::client)?;
    Ok(StatusCode::OK)
}

pub(super) async fn get_tokens(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> Result<impl IntoResponse, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xC8, 16),
            minidsp::queue::Priority::Normal,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match resp {
        minidsp_protocol::commands::Response::FlashData(data) => {
            let mut tokens = Vec::new();
            for chunk in data.chunks(4) {
                if chunk.len() == 4 {
                    tokens.push(u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
            Ok(Json(serde_json::json!({ "tokens": tokens })).into_response())
        }
        _ => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

pub(super) async fn get_verify_program(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> Result<impl IntoResponse, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xA3, 9),
            minidsp::queue::Priority::Normal,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match resp {
        minidsp_protocol::commands::Response::FlashData(bytes) => {
            let status = bytes.first().copied().unwrap_or(0);
            Ok(Json(serde_json::json!({
                "status": status,
                "ok": minidsp_protocol::eeprom::is_verify_program_ok(status),
                "bytes": bytes,
            }))
            .into_response())
        }
        _ => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

/// `POST /devices/{id}/peq/reset` — write the identity passthrough biquad
/// to every PEQ band on every input and output channel, mirroring the
/// official Device Console "Initialize to default Settings" action. Bumps
/// the active preset's modification token afterwards so any cached client
/// re-syncs on its next read.
pub(super) async fn reset_peq_to_defaults(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let touched = client.reset_all_peq_to_defaults().await;
    if !matches!(touched, Err(ClientError::Unsupported)) {
        state
            .persist_device_shadow_after_preset_mutation(&client)
            .await;
    }
    Ok(Json(serde_json::json!({
        "status": "peq_reset",
        "bands_reset": touched.map_err(ApiError::client)?,
        "default_frequencies_hz": client.default_peq_frequencies(),
    })))
}

/// `GET /devices/{id}/peq/default-frequencies` — return the official
/// Device Console default PEQ band frequency schedule (20, 40, 80, 160,
/// 320, 640, 1280, 2560, 5120, 10240 Hz). Useful for UI clients that want
/// to render the same default labels as the official app after a reset.
pub(super) async fn get_default_peq_frequencies(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    Ok(Json(serde_json::json!({
        "frequencies_hz": client.default_peq_frequencies(),
    })))
}

pub(super) async fn get_bm_state(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<minidsp_protocol::status::BmStateConfig>> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.supports_bass_management() {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "device does not support bass management",
        ));
    }
    let bm = client
        .read_bass_management_state()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(bm))
}

pub(super) async fn set_bm_channel_route(
    State(state): State<Arc<DaemonState>>,
    Path((id, ch)): Path<(usize, u8)>,
    Json(patch): Json<minidsp_protocol::status::BmChannelPatch>,
) -> ApiResult<Json<minidsp_protocol::status::BmChannelConfig>> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.supports_bass_management() {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "device does not support bass management",
        ));
    }
    client
        .set_bm_channel(ch, patch)
        .await
        .map_err(|e| match e {
            minidsp::client::ClientError::Unsupported => {
                ApiError::new(StatusCode::NOT_IMPLEMENTED, e.to_string())
            }
            _ => ApiError::client(e),
        })?;
    let updated = client
        .read_bm_channel(ch)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state
        .persist_device_shadow_after_preset_mutation(&client)
        .await;
    Ok(Json(updated))
}

pub(super) async fn set_bm_mixer_cell_route(
    State(state): State<Arc<DaemonState>>,
    Path((id, row, col)): Path<(usize, u8, u8)>,
    Json(patch): Json<minidsp_protocol::status::BmMixerCellPatch>,
) -> ApiResult<Json<minidsp_protocol::status::BmMixerCellConfig>> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.supports_bass_management() {
        return Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "device does not support bass management",
        ));
    }
    client
        .set_bm_mixer_cell(row, col, patch)
        .await
        .map_err(|e| match e {
            minidsp::client::ClientError::Unsupported => {
                ApiError::new(StatusCode::NOT_IMPLEMENTED, e.to_string())
            }
            _ => ApiError::client(e),
        })?;
    let updated = client
        .read_bm_mixer_cell(row, col)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state
        .persist_device_shadow_after_preset_mutation(&client)
        .await;
    Ok(Json(updated))
}

pub(super) async fn copy_preset(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<StatusCode> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    // CopyPreset is followed by a verifyProgram read at 0xFFA3 to confirm the
    // device persisted the copied preset slots cleanly. A status byte > 0x0D
    // means the flash write failed and the cached preset is corrupt — bail
    // before bumping the modification token so we don't lie to clients about
    // a successful save.
    client
        .copy_preset_verified()
        .await
        .map_err(ApiError::client)?;
    // CopyPreset overwrites the other preset slots from the active preset —
    // that's a real preset mutation, not a transient master-status change. Bump the active
    // preset's modification token so any client (Device Console, ezBEQ) that
    // had a cached `<timestamp>` for it correctly detects the drift on next
    // read instead of trusting stale state.
    state
        .persist_device_shadow_after_preset_mutation(&client)
        .await;
    Ok(StatusCode::OK)
}

pub(super) async fn reset_active_preset_to_defaults(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let preset = client.reset_active_preset_to_defaults().await;
    state.persist_device_shadow(&client).await;
    Ok(Json(serde_json::json!({
        "status": "preset_reset",
        "preset": preset.map_err(ApiError::client)?,
    })))
}

pub(super) async fn reset_preset_to_defaults_route(
    State(state): State<Arc<DaemonState>>,
    Path((id, preset)): Path<(usize, u8)>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    if preset >= client.profile().presets {
        return Err(ApiError::bad_request("unknown preset"));
    }
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let result = client.reset_preset_to_defaults(preset).await;
    state.persist_device_shadow(&client).await;
    result.map_err(ApiError::client)?;
    Ok(Json(serde_json::json!({
        "status": "preset_reset",
        "preset": preset,
    })))
}

pub(super) async fn initialize_all_presets_to_defaults(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let result = client.initialize_all_presets_to_defaults(true).await;
    state.persist_device_shadow(&client).await;
    result.map_err(ApiError::client)?;
    Ok(Json(serde_json::json!({
        "status": "all_presets_reset",
        "rebooted": true,
    })))
}

pub(super) async fn reboot_device_route(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    client
        .reboot_device()
        .await
        .map_err(|err| client_error_to_status(&err))?;
    Ok(Json(serde_json::json!({
        "status": "rebooted",
    })))
}

pub(super) async fn enter_measurement_mode(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    let result = client.enter_measurement_mode().await;
    persist_after_bypass_change(&state, &client, &result).await;
    result.map_err(ApiError::client)?;
    Ok(Json(
        serde_json::json!({ "status": "measurement_mode_active" }),
    ))
}

pub(super) async fn restore_measurement_mode(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id)?;
    if !client.has_saved_measurement_state().await {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "measurement mode is not active",
        ));
    }
    let result = client.restore_measurement_mode().await;
    persist_after_bypass_change(&state, &client, &result).await;
    result.map_err(ApiError::client)?;
    Ok(Json(
        serde_json::json!({ "status": "measurement_mode_restored" }),
    ))
}

async fn persist_after_bypass_change(
    state: &DaemonState,
    client: &MiniDspClient,
    result: &Result<(), ClientError>,
) {
    if !matches!(
        result,
        Err(ClientError::Unsupported | ClientError::Conflict(_))
    ) {
        state
            .persist_device_shadow_after_preset_mutation(client)
            .await;
    }
}
