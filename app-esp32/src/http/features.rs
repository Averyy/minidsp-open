use super::*;

pub(super) const REBOOT_RECOVERY_TIMEOUT: Duration = Duration::from_secs(50);

pub(super) fn register_device_feature_routes(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
    beq_state: Option<crate::ezbeq::SharedEzBeqState>,
) -> Result<(), esp_idf_svc::sys::EspError> {
    // GET /devices/0/display
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/display", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
                Some(d) if !d.profile().has_display => {
                    return send_json(req, 404, r#"{"error":"not supported"}"#);
                }
                Some(d) => d,
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.read_display() {
                Ok((idle_time, brightness)) => {
                    let body = format!(r#"{{"idle_time":{idle_time},"brightness":{brightness}}}"#);
                    send_json(req, 200, &body)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/display
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/display", Method::Post, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
                Some(d) if !d.profile().has_display => {
                    return send_json(req, 404, r#"{"error":"not supported"}"#);
                }
                Some(d) => d,
            };
            let body = match read_request_body(&mut req, 512) {
                Ok(b) => b,
                Err((status, message)) => return send_error(req, status, message),
            };
            let json: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return send_error(req, 400, "invalid JSON"),
            };
            let (brightness, idle_time) = match (
                json_byte(&json, "brightness"),
                json_byte(&json, "idle_time"),
            ) {
                (Ok(brightness), Ok(idle_time)) => (brightness, idle_time),
                (Err(error), _) | (_, Err(error)) => return send_error(req, 400, &error),
            };
            let _op = try_device_operation_or_409!(req, dev);
            let written = brightness
                .map_or(Ok(()), |level| dev.set_display_brightness(level))
                .and_then(|()| idle_time.map_or(Ok(()), |secs| dev.set_display_idle_time(secs)));
            match written {
                Ok(()) => send_json(req, 200, r#"{"status":"ok"}"#),
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // GET /devices/0/dre
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/dre", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
                Some(d) if !d.profile().has_dre => {
                    return send_json(req, 404, r#"{"error":"not supported"}"#);
                }
                Some(d) => d,
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.read_dre() {
                Ok(enabled) => {
                    let body = format!(r#"{{"enabled":{enabled}}}"#);
                    send_json(req, 200, &body)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/dre
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/dre", Method::Post, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
                Some(d) if !d.profile().has_dre => {
                    return send_json(req, 404, r#"{"error":"not supported"}"#);
                }
                Some(d) => d,
            };
            let body = match read_request_body(&mut req, 256) {
                Ok(b) => b,
                Err((status, message)) => return send_error(req, status, message),
            };
            let json: serde_json::Value = match serde_json::from_slice(&body) {
                Ok(v) => v,
                Err(_) => return send_error(req, 400, "invalid JSON"),
            };
            let enabled = match json.get("enabled") {
                None | Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::Bool(enabled)) => Some(*enabled),
                Some(_) => return send_error(req, 400, "enabled must be true or false"),
            };
            let _op = try_device_operation_or_409!(req, dev);
            if let Some(enabled) = enabled {
                if let Err(e) = dev.set_dre(enabled) {
                    return send_usb_error(req, &e);
                }
            }
            send_json(req, 200, r#"{"status":"ok"}"#)
        })?;
    }

    // GET /devices/0/tokens
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/tokens", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.read_tokens() {
                Ok(bytes) => {
                    let tokens: Vec<u32> = bytes
                        .chunks_exact(4)
                        .map(|token| u32::from_be_bytes([token[0], token[1], token[2], token[3]]))
                        .collect();
                    let body = serde_json::to_string(&serde_json::json!({"tokens": tokens}))
                        .unwrap_or_default();
                    send_json(req, 200, &body)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // GET /devices/0/verify-program
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/verify-program", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.read_flash_data(0xFF, 0xA3, 9) {
                Ok(bytes) => {
                    let status = bytes.first().copied().unwrap_or(0);
                    let body = serde_json::to_string(&serde_json::json!({
                        "status": status,
                        "ok": minidsp_protocol::eeprom::is_verify_program_ok(status),
                        "bytes": bytes,
                    }))
                    .unwrap_or_default();
                    send_json(req, 200, &body)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/preset/copy
    {
        let st = state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/devices/0/preset/copy", Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.copy_preset() {
                Ok(()) => {
                    if let Ok(master) = dev.get_master_status() {
                        note_presets_changed(&beq, PresetChange::Copied(master.preset.into()));
                    }
                    send_empty_200(req)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/preset/reset
    {
        let st = state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/devices/0/preset/reset", Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            reset_preset_to_defaults_response(req, &dev, &beq, None)
        })?;
    }

    // POST /devices/0/preset/{preset}/reset
    {
        for preset in 0u8..4 {
            let st = state.clone();
            let audio = audio_state.clone();
            let path = format!("/devices/0/preset/{preset}/reset");
            let beq = beq_state.clone();
            server.fn_handler(&path, Method::Post, move |req| {
                let req = match reject_hid_during_playback(req, &audio)? {
                    Some(req) => req,
                    None => return Ok(()),
                };
                let dev = match get_device(&st) {
                    Some(d) => d,
                    None => return send_json(req, 503, r#"{"error":"no device"}"#),
                };
                reset_preset_to_defaults_response(req, &dev, &beq, Some(preset))
            })?;
        }
    }

    // POST /devices/0/preset/reset-all
    {
        let st = state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/devices/0/preset/reset-all", Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            if !dev.supports_default_preset_reset() {
                return send_error(req, 501, "default preset reset not supported");
            }
            match dev.initialize_all_presets_to_defaults(true) {
                Ok(()) => {
                    note_presets_changed(&beq, PresetChange::ResetAll);
                    match wait_for_rebooted_device(
                        &st,
                        RebootedDevice::of(dev),
                        REBOOT_RECOVERY_TIMEOUT,
                    ) {
                        Ok(_) => send_json(
                            req,
                            200,
                            r#"{"status":"all_presets_reset","rebooted":true}"#,
                        ),
                        Err(e) => send_error(req, 500, &e),
                    }
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/reboot
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/reboot", Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let reset = {
                let _op = try_device_operation_or_409!(req, dev);
                dev.reboot_device()
            };
            match reset {
                Ok(()) => match wait_for_rebooted_device(
                    &st,
                    RebootedDevice::of(dev),
                    REBOOT_RECOVERY_TIMEOUT,
                ) {
                    Ok(_) => send_json(req, 200, r#"{"status":"rebooted"}"#),
                    Err(e) => send_error(req, 500, &e),
                },
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/measurement-mode — snapshot PEQ state and bypass every
    // band so a REW sweep hits the device unfiltered.
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/measurement-mode", Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.enter_measurement_mode() {
                Ok(()) => {
                    dev.persist_peq_shadow();
                    send_json(req, 200, r#"{"status":"measurement_mode_active"}"#)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/measurement-mode/restore — roll back PEQ state to the
    // snapshot taken by the last POST /measurement-mode.
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler(
            "/devices/0/measurement-mode/restore",
            Method::Post,
            move |req| {
                let req = match reject_hid_during_playback(req, &audio)? {
                    Some(req) => req,
                    None => return Ok(()),
                };
                let dev = match get_device(&st) {
                    Some(d) => d,
                    None => return send_json(req, 503, r#"{"error":"no device"}"#),
                };
                let _op = try_device_operation_or_409!(req, dev);
                if !dev.is_measuring() {
                    return send_error(req, 404, "measurement mode is not active");
                }
                match dev.restore_measurement_mode() {
                    Ok(()) => {
                        dev.persist_peq_shadow();
                        send_json(req, 200, r#"{"status":"measurement_mode_restored"}"#)
                    }
                    Err(e) => send_usb_error(req, &e),
                }
            },
        )?;
    }

    // POST /devices/0/peq/reset
    {
        let st = state.clone();
        let audio = audio_state.clone();
        let beq = beq_state.clone();
        server.fn_handler("/devices/0/peq/reset", Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.reset_all_peq_to_defaults() {
                Ok(touched) => {
                    dev.persist_peq_shadow();
                    if let Ok(master) = dev.get_master_status() {
                        note_presets_changed(&beq, PresetChange::Reset(master.preset.into()));
                    }
                    let body = serde_json::to_string(&json!({
                        "status": "peq_reset",
                        "bands_reset": touched,
                        "default_frequencies_hz": dev.default_peq_frequencies(),
                    }))
                    .unwrap_or_default();
                    send_json(req, 200, &body)
                }
                Err(e) if e.to_string().contains("unsupported") => {
                    send_error(req, 501, "config read unsupported")
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // GET /devices/0/peq/default-frequencies
    {
        let st = state.clone();
        server.fn_handler(
            "/devices/0/peq/default-frequencies",
            Method::Get,
            move |req| {
                let dev = match get_device(&st) {
                    Some(d) => d,
                    None => return send_json(req, 503, r#"{"error":"no device"}"#),
                };
                let body = serde_json::to_string(&json!({
                    "frequencies_hz": dev.default_peq_frequencies(),
                }))
                .unwrap_or_default();
                send_json(req, 200, &body)
            },
        )?;
    }

    // GET /devices/0/bm
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/bm", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            if !dev.supports_bass_management() {
                return send_error(req, 501, "device does not support bass management");
            }
            let _op = try_device_operation_or_409!(req, dev);
            match dev.read_bass_management_state() {
                Ok(state) => {
                    let body = serde_json::to_string(&state).unwrap_or_default();
                    send_json(req, 200, &body)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/bm/channel/{ch}
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/bm/channel/*", Method::Post, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            if !dev.supports_bass_management() {
                return send_error(req, 501, "device does not support bass management");
            }
            let uri = req.uri().to_string();
            let Some(ch) = parse_bm_channel_path(&uri) else {
                return send_error(req, 400, "invalid bm channel path");
            };
            let body = match read_request_body(&mut req, 2048) {
                Ok(b) => b,
                Err((status, message)) => return send_error(req, status, message),
            };
            let patch = match serde_json::from_slice::<BmChannelPatch>(&body) {
                Ok(v) => v,
                Err(_) => return send_error(req, 400, "invalid JSON"),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev
                .set_bm_channel(ch, patch)
                .and_then(|()| dev.read_bm_channel(ch))
            {
                Ok(channel) => {
                    let body = serde_json::to_string(&channel).unwrap_or_default();
                    send_json(req, 200, &body)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0/bm/mixer/{row}/{col}
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/bm/mixer/*", Method::Post, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            if !dev.supports_bass_management() {
                return send_error(req, 501, "device does not support bass management");
            }
            let uri = req.uri().to_string();
            let Some((row, col)) = parse_bm_mixer_path(&uri) else {
                return send_error(req, 400, "invalid bm mixer path");
            };
            let body = match read_request_body(&mut req, 2048) {
                Ok(b) => b,
                Err((status, message)) => return send_error(req, status, message),
            };
            let patch = match serde_json::from_slice::<BmMixerCellPatch>(&body) {
                Ok(v) => v,
                Err(_) => return send_error(req, 400, "invalid JSON"),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev
                .set_bm_mixer_cell(row, col, patch)
                .and_then(|()| dev.read_bm_mixer_cell(row, col))
            {
                Ok(cell) => {
                    let body = serde_json::to_string(&cell).unwrap_or_default();
                    send_json(req, 200, &body)
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    Ok(())
}

fn json_byte(json: &serde_json::Value, name: &str) -> Result<Option<u8>, String> {
    match json.get(name) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| format!("{name} must be a whole number from 0 to 255")),
    }
}

fn note_presets_changed(beq_state: &Option<crate::ezbeq::SharedEzBeqState>, change: PresetChange) {
    if let Some(beq) = beq_state {
        beq.lock()
            .unwrap_or_else(|e| e.into_inner())
            .presets_changed(change);
    }
}

/// What a reboot wait needs from the device it rebooted. Holding the old
/// `DeviceState` through the wait would keep its shadow maps in internal RAM
/// while the main loop builds the replacement; the `Weak` keeps only the
/// allocation, so its address can't be reused by the new state.
pub(super) struct RebootedDevice {
    pub(super) hw_id: u8,
    pub(super) dsp_version: u8,
    pub(super) serial: u32,
    pub(super) previous: Weak<DeviceState>,
}

impl RebootedDevice {
    pub(super) fn of(dev: Arc<DeviceState>) -> Self {
        Self {
            hw_id: dev.hw_id().hw_id,
            dsp_version: dev.dsp_version(),
            serial: dev.serial(),
            previous: Arc::downgrade(&dev),
        }
    }
}

pub(super) fn wait_for_rebooted_device(
    state: &SharedDeviceState,
    rebooted: RebootedDevice,
    timeout: Duration,
) -> Result<Arc<DeviceState>, String> {
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    let started = Instant::now();
    let deadline = Instant::now() + timeout;
    let expected_hw_id = rebooted.hw_id;
    let expected_dsp = rebooted.dsp_version;
    let expected_serial = rebooted.serial;

    loop {
        if let Some(current) = get_device(state) {
            let same_identity = current.hw_id().hw_id == expected_hw_id
                && current.dsp_version() == expected_dsp
                && (expected_serial == 0 || current.serial() == expected_serial);

            if same_identity && Arc::as_ptr(&current) != rebooted.previous.as_ptr() {
                info!(
                    "HTTP reboot wait: device recovered after {:?}",
                    started.elapsed()
                );
                return Ok(current);
            }
        }

        if Instant::now() >= deadline {
            warn!(
                "HTTP reboot wait: timed out after {:?} waiting for hw_id={} dsp={} serial={}",
                started.elapsed(),
                expected_hw_id,
                expected_dsp,
                expected_serial
            );
            return Err("device did not recover after reboot".into());
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

pub(super) fn parse_bm_channel_path(uri: &str) -> Option<u8> {
    let parts = path_segments(uri);
    match parts.as_slice() {
        ["devices", "0", "bm", "channel", ch] => ch.parse().ok(),
        _ => None,
    }
}

pub(super) fn parse_bm_mixer_path(uri: &str) -> Option<(u8, u8)> {
    let parts = path_segments(uri);
    match parts.as_slice() {
        ["devices", "0", "bm", "mixer", row, col] => Some((row.parse().ok()?, col.parse().ok()?)),
        _ => None,
    }
}

pub(super) fn reset_preset_to_defaults_response<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    dev: &Arc<DeviceState>,
    beq_state: &Option<crate::ezbeq::SharedEzBeqState>,
    preset: Option<u8>,
) -> Result<(), C::Error> {
    if !dev.supports_default_preset_reset() {
        return send_error(req, 501, "default preset reset not supported");
    }

    let reset_result = match preset {
        Some(preset) => dev.reset_preset_to_defaults(preset).map(|()| preset),
        None => dev.reset_active_preset_to_defaults(),
    };

    match reset_result {
        Ok(preset) => {
            note_presets_changed(beq_state, PresetChange::Reset(preset.into()));
            let body = serde_json::to_string(&json!({
                "status": "preset_reset",
                "preset": preset,
            }))
            .unwrap_or_default();
            send_json(req, 200, &body)
        }
        Err(e) => send_usb_error(req, &e),
    }
}
