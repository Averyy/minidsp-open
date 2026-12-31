//! Shared raw-bridge command execution for WebSocket and TCP daemon transports.

use crate::state::DaemonState;
use minidsp::client::MiniDspClient;
use minidsp::queue::Priority;
use minidsp_protocol::commands;
use minidsp_protocol::harmful;
use minidsp_protocol::packet::MAX_PAYLOAD;
use minidsp_protocol::programs::BridgeProgram;
use std::sync::Arc;

/// Execute a raw bridge command against the live device and return the raw
/// MiniDSP payload that should be framed back to the client.
///
/// `SetConfig`, `Reset`, and `EnterBootloader` are special on the physical
/// 2x4 HD: the command can succeed while never yielding a usable raw
/// completion frame. Route them through the verified high-level client path
/// and synthesize the standard completion payload so daemon WS/TCP clients
/// still see a successful response.
pub async fn execute_raw_bridge_command(
    state: &DaemonState,
    client: &Arc<MiniDspClient>,
    program: &mut BridgeProgram,
    mut payload: Vec<u8>,
) -> Result<Vec<u8>, String> {
    let opcode = payload.first().copied().unwrap_or_default();
    if payload.len() > MAX_PAYLOAD {
        return Err(format!(
            "payload of {} bytes exceeds one HID report",
            payload.len()
        ));
    }
    if let Some(reason) = harmful::refused_command(client.profile(), &payload) {
        return Err(reason.into());
    }
    if !commands::is_read_command(opcode) && state.operation_active_for(client).await {
        return Err("device busy".into());
    }
    let is_sent_by_client = matches!(
        opcode,
        commands::CMD_SET_CONFIG
            | commands::CMD_RESET
            | commands::CMD_ENTER_BOOTLOADER
            | commands::CMD_COPY_PRESET
    ) || commands::begins_preset_block(&payload);
    if is_sent_by_client {
        client.queue().end_packets_of(program.id());
    }
    if opcode == commands::CMD_COPY_PRESET {
        client
            .refuse_copy_of_measurement()
            .await
            .map_err(|err| err.to_string())?;
    }
    let _master = match opcode {
        commands::CMD_SET_VOLUME | commands::CMD_SET_MUTE | commands::CMD_SET_SOURCE => {
            Some(state.lock_master(client).await)
        }
        _ => None,
    };
    let settings = *state.settings.read().await;
    settings.clamp_payload(&mut payload);
    let request = payload.clone();
    client
        .refuse_from_bridge(&payload, program)
        .await
        .map_err(|err| err.to_string())?;
    if !commands::is_read_command(opcode) && !state.note_sent(client, program.id(), &payload).await
    {
        return Err("device busy".into());
    }
    if commands::begins_preset_block(&payload) {
        let begun = client.begin_block_for(program.id(), &payload).await;
        return begun.map_err(|err| err.to_string());
    }
    client
        .renew_tokens_for_bridge(&payload, program)
        .await
        .map_err(|err| err.to_string())?;
    if payload.first().copied() == Some(commands::CMD_SET_CONFIG) && payload.len() >= 2 {
        let preset = payload[1];
        let reset_mode = payload
            .get(2)
            .copied()
            .unwrap_or(commands::PRESET_CHANGE_NORMAL);
        client
            .set_config_with_mode(preset, reset_mode)
            .await
            .map_err(|e| e.to_string())?;

        let raw_resp = vec![if reset_mode == commands::PRESET_CHANGE_WITHOUT_RESET {
            client.leave_to(program.id());
            commands::RESP_OK
        } else {
            note_taken(client, program, &request).await;
            commands::RESP_PRESET_COMPLETE
        }];
        state.persist_device_shadow(client).await;
        return Ok(raw_resp);
    }

    client.invalidate_config_readback_for_write(&payload).await;
    if payload.first().copied() == Some(commands::CMD_RESET) {
        client
            .reset_with_verification()
            .await
            .map_err(|e| e.to_string())?;

        let raw_resp = vec![commands::RESP_RESET_COMPLETE];
        client
            .mirror_raw_command_if_success(&request, &raw_resp)
            .await;
        state.persist_device_shadow(client).await;
        return Ok(raw_resp);
    }

    if payload.first().copied() == Some(commands::CMD_ENTER_BOOTLOADER) {
        client.reboot_device().await.map_err(|e| e.to_string())?;

        let raw_resp = vec![commands::RESP_RESET_COMPLETE];
        client
            .mirror_raw_command_if_success(&request, &raw_resp)
            .await;
        state.persist_device_shadow(client).await;
        return Ok(raw_resp);
    }

    let copied = match opcode {
        commands::CMD_COPY_PRESET => {
            let begun = client.begin_copy(program.id()).await;
            Some(begun.map_err(|err| err.to_string())?)
        }
        _ => None,
    };
    let result = client
        .queue()
        .execute_raw_for(program.id(), payload, Priority::Normal)
        .await;
    if opcode == commands::CMD_SET_VOLUME {
        let now = *state.settings.read().await;
        if now != settings
            && let Err(err) = client.enforce_volume_settings(now).await
        {
            tracing::warn!("cannot lower the volume to the new maximum: {err}");
        }
    }
    let raw_resp = match result {
        Ok(resp) => client
            .renew_tokens_for_bridge(&request, program)
            .await
            .map(|()| resp)
            .map_err(|err| err.to_string()),
        Err(err) => {
            client.unfinished().note_lost(&request);
            Err(err.to_string())
        }
    };
    if raw_resp.is_err() {
        client.revoke_trust_after_failed_write(&request).await;
    }
    let raw_resp = raw_resp?;
    client
        .mirror_raw_command_if_success(&request, &raw_resp)
        .await;
    let is_taken = !matches!(
        raw_resp.first(),
        Some(&(commands::RESP_ERROR | commands::RESP_FAILED))
    );
    if let Some(before) = copied
        && let Err(err) = client.end_copy(before, is_taken).await
    {
        tracing::warn!("the other presets don't have their tokens yet after a copy: {err}");
    }
    if is_taken {
        note_taken(client, program, &request).await;
    }
    persist_after_write(state, client, &request).await;
    Ok(raw_resp)
}

/// The program has its answer either way.
async fn note_taken(client: &MiniDspClient, program: &BridgeProgram, request: &[u8]) {
    if let Err(err) = client.note_taken(program.id(), request).await {
        tracing::warn!("a preset doesn't have its token yet although it is whole: {err}");
    }
}

async fn persist_after_write(state: &DaemonState, client: &Arc<MiniDspClient>, request: &[u8]) {
    let serial = client.serial();
    let Some(&opcode) = request.first() else {
        return;
    };
    match opcode {
        commands::CMD_FIR_LOAD_START => {
            state.fir_transfer(serial, Some(true));
            return;
        }
        commands::CMD_FIR_LOAD_DATA | commands::CMD_WRITE_FLASH_BLOCK => return,
        _ if commands::is_read_command(opcode) => return,
        _ => {}
    }
    if state.fir_transfer(serial, None) {
        if writes_tap_count(client, request) {
            return;
        }
        state.fir_transfer(serial, Some(false));
    }
    if matches!(
        opcode,
        commands::CMD_WRITE_DSP
            | commands::CMD_WRITE_BIQUAD
            | commands::CMD_BYPASS_FILTER
            | commands::CMD_RELOAD_DSP_PARAM
            | commands::CMD_FINISH_FLASH_BLOCK
            | commands::CMD_COPY_PRESET
            | commands::CMD_WRITE_FLASH
            | commands::CMD_WRITE_FLASH_FULL_ADDR
            | commands::CMD_ERASE_FLASH
    ) {
        state.persist_device_shadow(client).await;
    }
}

fn writes_tap_count(client: &MiniDspClient, request: &[u8]) -> bool {
    let [commands::CMD_WRITE_DSP, _, hi, lo, ..] = *request else {
        return false;
    };
    let addr = u16::from_be_bytes([hi, lo]);
    client
        .profile()
        .dsp_table
        .is_some_and(|table| table.firs().any(|fir| fir.taps_count == addr))
}
