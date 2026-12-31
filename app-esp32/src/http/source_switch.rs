use super::*;
use minidsp_protocol::sequence::{next_turn, INTERRUPTED};
use minidsp_protocol::whole_presets::Failure as _;

pub(super) const SOURCE_SWITCH_RECOVERY_TIMEOUT: Duration = Duration::from_secs(35);

// A preset change holds the device for about 4 s, during which the MiniDSP
// answers nothing anyway; a Wi-DG would just deliver the reply late. This
// stays under the CLI's 10 s status timeout, and a client that gives up
// sooner reopens the connection before its next command.
pub(super) const RAW_BRIDGE_OPERATION_WAIT: Duration = Duration::from_secs(8);

// Opening waits out a control request the MiniDSP never answers, which takes
// the driver 5 s.
pub(super) const AUDIO_REOPEN_TIMEOUT: Duration = Duration::from_secs(7);

pub(super) const AUDIO_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) const CLOSE_BEFORE_PORT_RESET_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) const AUDIO_RECOVERY_SETTLE: Duration = Duration::from_millis(250);

pub(super) type Failure = (u16, String);

pub(super) type SourceSwitchResult =
    Result<(Arc<DeviceState>, bool, Option<String>, Option<Source>), Failure>;

fn device_failure(err: UsbHidError) -> Failure {
    (usb_status(&err), err.to_string())
}

fn busy_failure(message: String) -> Failure {
    (409, message)
}

/// Switch the device source to USB for playback, returning the previous source
/// info needed to restore it after playback completes.
pub(super) fn switch_to_usb_source(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
) -> SourceSwitchResult {
    let usb_index = dev
        .profile()
        .sources
        .index_for_source(Source::Usb)
        .ok_or((500, "USB source missing from device profile".to_string()))?;

    let current_source = {
        let _op = try_begin_operation_or_busy(dev).map_err(busy_failure)?;
        dev.current_source()
            .map_err(device_failure)?
            .ok_or((500, "current source unavailable".to_string()))?
    };

    if current_source == Source::Usb {
        return Ok((dev.clone(), false, None, None));
    }

    restores::after_run(
        dev.serial(),
        Restore {
            source: dev.profile().sources.index_for_source(current_source),
            ..Default::default()
        },
    );
    let (recovered, _) = match set_source_index_with_recovery(
        state,
        dev,
        usb_index,
        Source::Usb,
        SOURCE_SWITCH_RECOVERY_TIMEOUT,
    ) {
        Ok(result) => result,
        Err(err) => {
            // The switch command may have landed even though confirmation
            // failed; don't leave the device on USB behind a 500.
            if let Err(restore_err) = restore_source_after_playback(
                state,
                audio,
                dev,
                Some(current_source),
                "failed playback source switch",
            ) {
                warn!("{restore_err}");
            }
            return Err(err);
        }
    };

    Ok((
        recovered,
        true,
        Some(format_previous_source(current_source)),
        Some(current_source),
    ))
}

pub(super) fn source_switch_error_is_recoverable(err: &UsbHidError) -> bool {
    match err {
        UsbHidError::Timeout | UsbHidError::Disconnected | UsbHidError::Transfer(_) => true,
        UsbHidError::Protocol(message) => message.starts_with("set source did not persist"),
        _ => false,
    }
}

pub(super) fn same_device_identity(
    current: &Arc<DeviceState>,
    previous: &Arc<DeviceState>,
) -> bool {
    current.hw_id().hw_id == previous.hw_id().hw_id
        && current.dsp_version() == previous.dsp_version()
        && (previous.serial() == 0 || current.serial() == previous.serial())
}

pub(super) fn wait_for_source_state(
    state: &SharedDeviceState,
    previous: &Arc<DeviceState>,
    target: Source,
    timeout: Duration,
) -> Result<(Arc<DeviceState>, StatusSummary), Failure> {
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(current) = get_device(state) {
            if same_device_identity(&current, previous) {
                let status = {
                    let Ok(_op) = try_begin_operation_or_busy(&current) else {
                        std::thread::sleep(POLL_INTERVAL);
                        continue;
                    };
                    match current.current_source() {
                        Ok(Some(source)) if source == target => current.get_status_summary().ok(),
                        _ => None,
                    }
                };
                if let Some(status) = status {
                    return Ok((current, status));
                }
            }
        }

        if Instant::now() >= deadline {
            return Err((
                500,
                format!(
                    "source did not settle to {} after {:?}",
                    target.pascal_case(),
                    timeout
                ),
            ));
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

pub(super) fn set_source_index_with_recovery(
    state: &SharedDeviceState,
    dev: &Arc<DeviceState>,
    target_index: u8,
    target: Source,
    timeout: Duration,
) -> Result<(Arc<DeviceState>, StatusSummary), Failure> {
    {
        let _op = try_begin_operation_or_busy(dev).map_err(busy_failure)?;
        match dev.set_source(target_index) {
            Ok(()) => {}
            Err(err) if source_switch_error_is_recoverable(&err) => {
                warn!(
                    "source switch to {} dropped transport ({}); waiting for recovery",
                    target.pascal_case(),
                    err
                );
            }
            Err(err) => return Err(device_failure(err)),
        }
    }

    wait_for_source_state(state, dev, target, timeout)
}

pub(super) fn set_source_with_recovery(
    state: &SharedDeviceState,
    dev: &Arc<DeviceState>,
    target: Source,
    timeout: Duration,
) -> Result<(Arc<DeviceState>, StatusSummary), Failure> {
    let current = {
        let _op = try_begin_operation_or_busy(dev).map_err(busy_failure)?;
        dev.current_source()
            .map_err(device_failure)?
            .ok_or((500, "current source unavailable".to_string()))?
    };

    if current == target {
        let status = {
            let _op = try_begin_operation_or_busy(dev).map_err(busy_failure)?;
            dev.get_status_summary().map_err(device_failure)?
        };
        return Ok((dev.clone(), status));
    }

    let target_index = dev
        .profile()
        .sources
        .index_for_source(target)
        .ok_or((400, "source not available on this device".to_string()))?;
    set_source_index_with_recovery(state, dev, target_index, target, timeout)
}

pub(super) fn ensure_audio_device_available(
    audio: &usb_audio::SharedAudioState,
    reason: &str,
) -> Result<Arc<usb_audio::Uac2Device>, String> {
    if let Some(device) = audio.current_device() {
        return Ok(device);
    }

    usb_audio::install(audio.clone()).map_err(|err| err.to_string())?;
    audio.resume_opening(reason);
    let _ = audio.reopen_last_known(reason);
    audio
        .wait_for_current_device(AUDIO_REOPEN_TIMEOUT)
        .ok_or_else(|| "USB audio interface not connected".to_string())
}

/// `ensure_audio_device_available()` that also power-cycles the USB port when
/// an unanswered control request keeps the driver from opening the interface.
/// The cycle replaces the shared device state, so callers fetch it again.
pub(super) fn audio_device_for_playback(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    reason: &str,
) -> Result<Arc<usb_audio::Uac2Device>, String> {
    ensure_audio_device_available(audio, reason).or_else(|err| {
        if !audio.open_was_refused() || dev.assert_connection_current().is_err() {
            return Err(err);
        }
        warn!("USB audio cannot be opened; recycling the USB root port ({reason})");
        recycle_root_port_for_playback(state, audio, dev, &mut None, reason)
            .map_err(|recycle_err| format!("{err}; {recycle_err}"))
    })
}

pub(super) fn settle_audio_device_after_recovery(reason: &str) {
    // The UAC2 driver can report the interface opened a little before the
    // controller has fully quiesced after close/reopen or root-port recovery.
    // Give the host stack one short settle window before the next start attempt.
    debug!(
        "waiting {:?} after audio recovery ({reason})",
        AUDIO_RECOVERY_SETTLE
    );
    std::thread::sleep(AUDIO_RECOVERY_SETTLE);
}

/// Close the playback interface and wait for the cleanup worker to finish
/// closing it. Leaves the open gate paused; callers resume it.
pub(super) fn close_audio_device_for_recovery(
    audio: &usb_audio::SharedAudioState,
    current_device: &mut Option<Arc<usb_audio::Uac2Device>>,
    reason: &str,
    timeout: Duration,
) -> Result<(), String> {
    audio.pause_and_close_current(reason);
    drop(current_device.take());
    if audio.wait_for_cleanup_complete(timeout) {
        Ok(())
    } else {
        Err(format!(
            "timed out waiting for USB audio teardown before {reason}"
        ))
    }
}

pub(super) fn reopen_audio_device_after_recovery(
    audio: &usb_audio::SharedAudioState,
    reason: &str,
) -> Result<Arc<usb_audio::Uac2Device>, String> {
    audio.resume_opening(reason);
    let _ = audio.reopen_last_known(reason);
    let device = audio
        .wait_for_current_device(AUDIO_REOPEN_TIMEOUT)
        .ok_or_else(|| format!("USB audio interface did not recover after {reason}"))?;
    settle_audio_device_after_recovery(reason);
    Ok(device)
}

pub(super) fn refresh_audio_device_for_playback(
    audio: &usb_audio::SharedAudioState,
    current_device: &mut Option<Arc<usb_audio::Uac2Device>>,
    reason: &str,
) -> Result<Arc<usb_audio::Uac2Device>, String> {
    if let Err(err) =
        close_audio_device_for_recovery(audio, current_device, reason, AUDIO_CLOSE_TIMEOUT)
    {
        audio.resume_opening(reason);
        return Err(err);
    }
    reopen_audio_device_after_recovery(audio, reason)
}

pub(super) fn restart_audio_driver_for_playback(
    audio: &usb_audio::SharedAudioState,
    current_device: &mut Option<Arc<usb_audio::Uac2Device>>,
    reason: &str,
) -> Result<Arc<usb_audio::Uac2Device>, String> {
    let hold = audio.hold_opening(reason);
    let restarted =
        close_audio_device_for_recovery(audio, current_device, reason, AUDIO_CLOSE_TIMEOUT)
            .and_then(|()| {
                usb_audio::restart(audio.clone(), reason).map_err(|err| err.to_string())
            });
    drop(hold);
    if let Err(err) = restarted {
        // Leave the gate open so a later TX_CONNECTED or reopen can still
        // bring the interface back.
        audio.resume_opening(reason);
        return Err(err);
    }
    reopen_audio_device_after_recovery(audio, reason)
}

pub(super) fn recycle_root_port_for_playback(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    current_device: &mut Option<Arc<usb_audio::Uac2Device>>,
    reason: &str,
) -> Result<Arc<usb_audio::Uac2Device>, String> {
    // An earlier recycle in this run may have replaced the state, and the wait
    // below ends as soon as it differs from this one.
    let dev = get_device(state)
        .filter(|current| same_device_identity(current, dev))
        .unwrap_or_else(|| dev.clone());
    // HID reactivation after the recycle calls resume_opening(); the hold
    // keeps the interface closed until the driver restart below is done.
    let hold = audio.hold_opening(reason);
    if let Err(err) = close_audio_device_for_recovery(
        audio,
        current_device,
        reason,
        CLOSE_BEFORE_PORT_RESET_TIMEOUT,
    ) {
        // A close stuck behind a hung device only completes once the device
        // disconnects, which is exactly what the recycle forces.
        warn!("{err}; recycling the USB root port anyway");
    }

    let recycled = (|| {
        crate::usb_hid::recycle_root_port_global(reason).map_err(|err| err.to_string())?;
        wait_for_rebooted_device(state, RebootedDevice::of(dev), REBOOT_RECOVERY_TIMEOUT)?;
        if !audio.wait_for_cleanup_complete(AUDIO_CLOSE_TIMEOUT) {
            return Err(format!("USB audio teardown still pending after {reason}"));
        }
        usb_audio::restart(audio.clone(), reason).map_err(|err| err.to_string())
    })();
    drop(hold);
    if let Err(err) = recycled {
        audio.resume_opening(reason);
        return Err(err);
    }
    reopen_audio_device_after_recovery(audio, reason)
}

pub(super) fn set_source_with_audio_coordination(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    target: Source,
    timeout: Duration,
    context: &str,
) -> Result<(Arc<DeviceState>, StatusSummary), Failure> {
    let current = {
        let _op = try_begin_operation_or_busy(dev).map_err(busy_failure)?;
        dev.current_source()
            .map_err(device_failure)?
            .ok_or((500, "current source unavailable".to_string()))?
    };

    let switching_away_from_usb = current == Source::Usb && target != Source::Usb;
    if switching_away_from_usb {
        audio.pause_and_close_current(context);
        if !audio.wait_for_cleanup_complete(AUDIO_CLOSE_TIMEOUT) {
            let recovery_reason = format!("{context} audio close timeout");
            audio.resume_opening(&recovery_reason);
            let _ = audio.reopen_last_known(&recovery_reason);
            return Err((
                500,
                format!(
                    "timed out waiting for USB audio teardown before switching source to {}",
                    target.pascal_case()
                ),
            ));
        }
    }

    let result = set_source_with_recovery(state, dev, target, timeout);
    let result = match result {
        Ok(ok) if target == Source::Usb => {
            ensure_audio_device_available(audio, context).map_err(|err| {
                (
                    500,
                    format!("source switched to Usb but audio interface did not recover: {err}"),
                )
            })?;
            Ok(ok)
        }
        Err(err) if switching_away_from_usb => {
            let recovery_reason = format!("{context} failed");
            audio.resume_opening(&recovery_reason);
            let _ = audio.reopen_last_known(&recovery_reason);
            Err(err)
        }
        other => other,
    };
    result
}

pub(super) fn raw_source_from_payload(
    dev: &Arc<DeviceState>,
    payload: &[u8],
) -> Result<Option<Source>, UsbHidError> {
    if payload.first().copied() != Some(commands::CMD_SET_SOURCE) {
        return Ok(None);
    }

    let Some(&source_index) = payload.get(1) else {
        return Err(UsbHidError::Protocol(
            "set source: missing source index".to_string(),
        ));
    };

    dev.profile()
        .sources
        .source_for_index(source_index)
        .ok_or_else(|| {
            UsbHidError::Protocol(format!(
                "source {source_index} not available on this device"
            ))
        })
        .map(Some)
}

pub(crate) fn raw_bridge_command_with_audio_coordination(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    program: &mut BridgeProgram,
    payload: &[u8],
) -> Result<Vec<u8>, UsbHidError> {
    if let Some(target) = raw_source_from_payload(dev, payload)? {
        drop(dev.begin_operation_for(program, RAW_BRIDGE_OPERATION_WAIT));
        set_source_with_audio_coordination(
            state,
            audio,
            dev,
            target,
            SOURCE_SWITCH_RECOVERY_TIMEOUT,
            "raw source change",
        )
        .map_err(|(_, message)| UsbHidError::Protocol(message))?;
        return Ok(payload[..2.min(payload.len())].to_vec());
    }

    let op = dev
        .begin_operation_for(program, RAW_BRIDGE_OPERATION_WAIT)
        .ok_or_else(|| UsbHidError::Protocol(DEVICE_BUSY.to_string()))?;
    if audio.is_playing() {
        return Err(UsbHidError::Protocol(DEVICE_BUSY.to_string()));
    }
    if op.is_misplaced(program.id(), payload) {
        return Err(UsbHidError::Conflict(INTERRUPTED.to_string()));
    }
    let answer = dev.raw_command(program, payload);
    let is_refused = answer.as_ref().is_err_and(UsbHidError::is_refusal);
    if let Some((next, pause)) = next_turn(program.id(), payload).filter(|_| !is_refused) {
        op.end_awaiting(next, pause);
    }
    answer
}

/// A program on a raw bridge has gone. The main loop puts in order what it has left
/// behind.
pub(crate) fn end_bridge_session(state: &SharedDeviceState, program: &BridgeProgram) {
    match get_device(state) {
        Some(dev) => dev.note_gone(program),
        None => unfinished().note_gone(program.id()),
    }
    crate::wake_main_loop();
}

pub(crate) fn tcp_bridge_command_with_audio_coordination(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    program: &mut BridgeProgram,
    payload: &[u8],
) -> Result<Vec<u8>, UsbHidError> {
    let raw_resp = raw_bridge_command_with_audio_coordination(state, audio, dev, program, payload)?;
    Ok(
        minidsp_protocol::packet::encode_device_console_tcp_response(
            payload,
            &raw_resp,
            dev.dialect(),
        ),
    )
}

pub(super) fn restore_source_after_playback(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    source: Option<Source>,
    context: &str,
) -> Result<(), String> {
    let Some(source) = source else {
        return Ok(());
    };

    // Playback recovery can recycle the root port, which replaces the HID
    // DeviceState; restore through the current one for the same unit.
    let dev = get_device(state)
        .filter(|current| same_device_identity(current, dev))
        .unwrap_or_else(|| dev.clone());

    match set_source_with_audio_coordination(
        state,
        audio,
        &dev,
        source,
        SOURCE_SWITCH_RECOVERY_TIMEOUT,
        context,
    ) {
        Ok(_) => {
            info!(
                "restored source after {context} to {}",
                source.pascal_case()
            );
            Ok(())
        }
        Err((_, err)) => {
            restore_source_if_gone(state, &dev, source);
            Err(format!("failed to restore source after {context}: {err}"))
        }
    }
}

pub(super) fn restore_source_if_gone(
    state: &SharedDeviceState,
    dev: &Arc<DeviceState>,
    source: Source,
) {
    if let Some(index) = dev.profile().sources.index_for_source(source) {
        restore_if_gone(
            state,
            dev,
            Restore {
                source: Some(index),
                ..Default::default()
            },
        );
    }
}

pub(super) fn restore_if_gone(state: &SharedDeviceState, dev: &Arc<DeviceState>, restore: Restore) {
    let present = get_device(state)
        .filter(|current| same_device_identity(current, dev))
        .is_some_and(|current| current.assert_connection_current().is_ok());
    if !present {
        warn!("MiniDSP gone; restoring when it reattaches");
        restores::on_reattach(dev.serial(), restore);
    }
}
