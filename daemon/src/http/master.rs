use super::routes::{get_ready_device_or_404, get_ready_device_or_status};
use crate::http::json::*;
use crate::http::{ApiError, ApiResult, config};
use crate::playback;
use crate::state::DaemonState;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use minidsp::client::{ClientError, MiniDspClient};
use minidsp_protocol::config_api::{ConfigOp, plan};
use minidsp_protocol::playback::{SyncRequest, SyncResponse};
use minidsp_protocol::settings::Settings;
use std::sync::Arc;

pub(super) async fn list_devices(State(state): State<Arc<DaemonState>>) -> impl IntoResponse {
    let devices = state.devices.read().await;
    let mut list = Vec::new();
    let mut ids: Vec<_> = devices.keys().copied().collect();
    ids.sort_unstable();
    for id in ids {
        let Some(client) = devices.get(&id) else {
            continue;
        };
        let info = client.device_info();
        list.push(DeviceJson {
            url: info.url,
            version: VersionJson {
                hw_id: info.version.hw_id,
                fw_major: info.version.fw_major,
                fw_minor: info.version.fw_minor,
                dsp_version: info.version.dsp_version,
                serial: info.version.serial,
            },
            product_name: info.product_name,
        });
    }
    Json(list)
}

pub(super) async fn set_device_status(
    State(state): State<Arc<DaemonState>>,
    Path(id): Path<usize>,
    Json(body): Json<MasterStatusPostJson>,
) -> ApiResult<Json<MasterStatusResponseJson>> {
    let client = get_ready_device_or_404(&state, id).await?;
    let body = ConfigWriteJson {
        master_status: Some(body),
        ..Default::default()
    };
    let steps = plan(&body, client.profile()).map_err(config::refused)?;
    for step in steps {
        match config::execute(&state, &client, step.op).await {
            Ok(()) => {}
            Err(ClientError::Unsupported) if matches!(step.op, ConfigOp::Dirac(_)) => {}
            Err(err) => return Err(ApiError::client(err)),
        }
    }

    let master = client.get_master_status().await.map_err(ApiError::client)?;
    Ok(master_response(&client, master).await)
}

async fn master_response(
    client: &MiniDspClient,
    master: minidsp_protocol::eeprom::MasterStatusRaw,
) -> Json<MasterStatusResponseJson> {
    let source = client
        .profile()
        .sources
        .source_for_index(master.source)
        .map(|s| s.pascal_case().to_string());
    Json(MasterStatusResponseJson {
        preset: Some(master.preset),
        source,
        volume: Some(master.volume_db()),
        mute: Some(master.is_muted()),
        dirac: read_dirac_state(client).await,
    })
}

/// Read Dirac bypass state from EEPROM, or None if device doesn't support Dirac.
async fn read_dirac_state(client: &minidsp::client::MiniDspClient) -> Option<bool> {
    if !client.profile().has_dirac {
        return None;
    }
    match client
        .raw_command(
            minidsp_protocol::commands::read_flash(0xFF, 0xE0, 1),
            minidsp::queue::Priority::Normal,
        )
        .await
    {
        Ok(minidsp_protocol::commands::Response::FlashData(data)) if !data.is_empty() => {
            Some(data[0] == 0) // 0 = active, 1 = bypassed
        }
        _ => Some(false),
    }
}

pub(super) async fn sync_clock(Json(body): Json<SyncRequest>) -> impl IntoResponse {
    Json(SyncResponse {
        client_time_us: body.client_time_us,
        server_time_us: playback::server_time_us(),
    })
}

pub(super) async fn volume_direction(
    State(state): State<Arc<DaemonState>>,
    Path((id, direction)): Path<(usize, String)>,
) -> Result<impl IntoResponse, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    let _master = state.lock_master(&client).await;
    let master = client
        .get_master_status()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    match direction.as_str() {
        "up" => {
            let new_vol = Settings::OFF.relative_steps(master.volume, 1);
            client
                .set_volume(new_vol)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        "down" => {
            let new_vol = Settings::OFF.relative_steps(master.volume, -1);
            client
                .set_volume(new_vol)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        "toggle_mute" => {
            client
                .set_mute(!master.is_muted())
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    }

    let updated = client
        .get_master_status()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(master_response(&client, updated).await)
}

pub(super) async fn set_source(
    State(state): State<Arc<DaemonState>>,
    Path((id, source)): Path<(usize, String)>,
) -> Result<impl IntoResponse, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    let src = minidsp_protocol::source::Source::from_str_lowercase(&source)
        .or_else(|| minidsp_protocol::source::Source::from_str_pascal(&source))
        .ok_or(StatusCode::BAD_REQUEST)?;
    let idx = client
        .profile()
        .sources
        .index_for_source(src)
        .ok_or(StatusCode::BAD_REQUEST)?;
    let _master = state.lock_master(&client).await;
    client
        .set_source(idx)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let master = client
        .get_master_status()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(master_response(&client, master).await)
}

pub(super) async fn set_preset(
    State(state): State<Arc<DaemonState>>,
    Path((id, preset)): Path<(usize, u8)>,
) -> Result<impl IntoResponse, StatusCode> {
    let client = get_ready_device_or_status(&state, id).await?;
    if preset >= client.profile().presets {
        return Err(StatusCode::BAD_REQUEST);
    }
    let master = client
        .set_config(preset)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(master_response(&client, master).await)
}
