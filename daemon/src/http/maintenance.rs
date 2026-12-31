use super::routes::get_ready_device_or_404;
use crate::http::{ApiError, ApiResult, WorkGuard};
use crate::state::DaemonState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use minidsp::client::{ClientError, MiniDspClient};
use minidsp::queue::Priority;
use minidsp_protocol::commands;
use minidsp_protocol::device::dsp::{BmMixer, DEFAULT_PEQ_FREQS_HZ};
use minidsp_protocol::status::{
    BmChannelConfig, BmChannelPatch, BmMixerCellConfig, BmMixerCellPatch, BmStateConfig,
};
use std::sync::Arc;

pub(super) async fn get_display(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<impl IntoResponse> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.profile().has_display {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "Not Found"));
    }
    // Read display settings from EEPROM
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xE8, 2),
            Priority::Normal,
        )
        .await
        .map_err(ApiError::failed)?;
    match resp {
        minidsp_protocol::commands::Response::FlashData(data) if data.len() >= 2 => {
            Ok(Json(serde_json::json!({
                "idle_time": data[0],
                "brightness": data[1],
            }))
            .into_response())
        }
        _ => Err(ApiError::internal("unexpected answer from the device")),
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
    let _operation = WorkGuard::shared(state.clone(), id)?;
    for write in writes {
        client
            .execute_write(write, Priority::High, "set display")
            .await
            .map_err(ApiError::client)?;
    }
    Ok(StatusCode::OK)
}

pub(super) async fn get_dre(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<impl IntoResponse> {
    let client = get_ready_device_or_404(&state, id).await?;
    if !client.profile().has_dre {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "Not Found"));
    }
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xED, 1),
            Priority::Normal,
        )
        .await
        .map_err(ApiError::failed)?;
    match resp {
        minidsp_protocol::commands::Response::FlashData(data) if !data.is_empty() => {
            Ok(Json(serde_json::json!({ "enabled": data[0] != 0 })).into_response())
        }
        _ => Err(ApiError::internal("unexpected answer from the device")),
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
    let _operation = WorkGuard::shared(state.clone(), id)?;
    client
        .execute_write(commands::set_dre(enabled), Priority::High, "set DRE")
        .await
        .map_err(ApiError::client)?;
    Ok(StatusCode::OK)
}

pub(super) async fn get_tokens(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<impl IntoResponse> {
    let client = get_ready_device_or_404(&state, id).await?;
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xC8, 16),
            Priority::Normal,
        )
        .await
        .map_err(ApiError::failed)?;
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
        _ => Err(ApiError::internal("unexpected answer from the device")),
    }
}

pub(super) async fn get_verify_program(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<impl IntoResponse> {
    let client = get_ready_device_or_404(&state, id).await?;
    let resp = client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xA3, 9),
            Priority::Normal,
        )
        .await
        .map_err(ApiError::failed)?;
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
        _ => Err(ApiError::internal("unexpected answer from the device")),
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
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
    let touched = client.reset_all_peq_to_defaults().await;
    if !matches!(touched, Err(ClientError::Unsupported)) {
        state.persist_device_shadow(&client).await;
    }
    Ok(Json(serde_json::json!({
        "status": "peq_reset",
        "bands_reset": touched.map_err(ApiError::client)?,
        "default_frequencies_hz": DEFAULT_PEQ_FREQS_HZ,
    })))
}

/// `GET /devices/{id}/peq/default-frequencies` — the frequency Device Console
/// shows for each band after a reset, in the order of the band numbers.
pub(super) async fn get_default_peq_frequencies(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    get_ready_device_or_404(&state, id).await?;
    Ok(Json(serde_json::json!({
        "frequencies_hz": DEFAULT_PEQ_FREQS_HZ,
    })))
}

async fn device_with_bass_management(
    state: &DaemonState,
    id: usize,
) -> ApiResult<Arc<MiniDspClient>> {
    let client = get_ready_device_or_404(state, id).await?;
    if client.supports_bass_management() {
        Ok(client)
    } else {
        Err(ApiError::new(
            StatusCode::NOT_IMPLEMENTED,
            "device does not support bass management",
        ))
    }
}

pub(super) async fn get_bm_state(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<BmStateConfig>> {
    let client = device_with_bass_management(&state, id).await?;
    let bm = client.read_bass_management_state().await;
    Ok(Json(bm.map_err(ApiError::client)?))
}

pub(super) async fn set_bm_channel_route(
    State(state): State<Arc<DaemonState>>,
    Path((id, ch)): Path<(usize, u8)>,
    Json(patch): Json<BmChannelPatch>,
) -> ApiResult<Json<BmChannelConfig>> {
    let client = device_with_bass_management(&state, id).await?;
    let _operation = WorkGuard::shared(state.clone(), id)?;
    let written = client.set_bm_channel(ch, patch).await;
    written.map_err(ApiError::client)?;
    let updated = client.read_bm_channel(ch).await;
    let updated = updated.map_err(ApiError::client)?;
    state.persist_device_shadow(&client).await;
    Ok(Json(updated))
}

pub(super) async fn set_bm_mixer_cell_route(
    State(state): State<Arc<DaemonState>>,
    Path((id, row, col)): Path<(usize, u8, u8)>,
    Json(patch): Json<BmMixerCellPatch>,
) -> ApiResult<Json<BmMixerCellConfig>> {
    set_bm_cell(state, id, BmMixer::Bass, row, col, patch).await
}

pub(super) async fn set_bm_output_mixer_cell_route(
    State(state): State<Arc<DaemonState>>,
    Path((id, row, col)): Path<(usize, u8, u8)>,
    Json(patch): Json<BmMixerCellPatch>,
) -> ApiResult<Json<BmMixerCellConfig>> {
    set_bm_cell(state, id, BmMixer::Output, row, col, patch).await
}

async fn set_bm_cell(
    state: Arc<DaemonState>,
    id: usize,
    mixer: BmMixer,
    row: u8,
    col: u8,
    patch: BmMixerCellPatch,
) -> ApiResult<Json<BmMixerCellConfig>> {
    let client = device_with_bass_management(&state, id).await?;
    let _operation = WorkGuard::shared(state.clone(), id)?;
    let written = client.set_bm_mixer_cell(mixer, row, col, patch).await;
    written.map_err(ApiError::client)?;
    let updated = client.read_bm_mixer_cell(mixer, row, col).await;
    let updated = updated.map_err(ApiError::client)?;
    state.persist_device_shadow(&client).await;
    Ok(Json(updated))
}

pub(super) async fn copy_preset(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<StatusCode> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
    let copied = client.copy_preset_verified().await;
    state.persist_device_shadow(&client).await;
    copied.map_err(ApiError::client)?;
    Ok(StatusCode::OK)
}

pub(super) async fn reset_active_preset_to_defaults(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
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
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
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
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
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
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
    client.reboot_device().await.map_err(ApiError::client)?;
    Ok(Json(serde_json::json!({
        "status": "rebooted",
    })))
}

pub(super) async fn enter_measurement_mode(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
) -> ApiResult<Json<serde_json::Value>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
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
    let _operation = WorkGuard::exclusive(state.clone(), id, &client)?;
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
        state.persist_device_shadow(client).await;
    }
}
