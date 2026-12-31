use super::*;
use crate::resume::{status_after_writes, Stopped};

pub(super) fn register_master_routes(
    server: &mut EspHttpServer<'static>,
    state: &SharedDeviceState,
    audio_state: &usb_audio::SharedAudioState,
    nvs: &EspDefaultNvsPartition,
    port: u16,
    ap_ip: Option<std::net::Ipv4Addr>,
) -> Result<(), esp_idf_svc::sys::EspError> {
    // Registered normally so the global Origin guard covers POST /settings.
    server.fn_handler("/settings", Method::Get, |req| {
        let settings = *crate::settings::SETTINGS
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        send_json(req, 200, &serde_json::to_string(&settings).unwrap())
    })?;
    {
        let st = state.clone();
        let audio = audio_state.clone();
        let partition = nvs.clone();
        server.fn_handler("/settings", Method::Post, move |req| {
            let Some(mut req) = reject_hid_during_playback(req, &audio)? else {
                return Ok(());
            };
            let body = match read_request_body(&mut req, 512) {
                Ok(body) => body,
                Err((status, message)) => return send_error(req, status, message),
            };
            let settings: Settings = match parse_json(&body) {
                Ok(settings) => settings,
                Err(err) => return send_error(req, 400, &format!("invalid settings: {err}")),
            };
            let dev = get_device(&st);
            let operation = dev
                .as_ref()
                .map(|dev| dev.begin_operation_with_wait(OPERATION_WAIT));
            let mut current = crate::settings::SETTINGS
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            let connected = get_device(&st);
            let is_replaced = dev.as_ref().map(Arc::as_ptr) != connected.as_ref().map(Arc::as_ptr);
            if matches!(operation, Some(None)) || is_replaced {
                return send_error(req, 409, DEVICE_BUSY);
            }
            *current = settings;
            let persistence = crate::settings::save(&partition, settings);
            let lowering = dev
                .as_ref()
                .map(|dev| dev.enforce_volume_settings(settings))
                .transpose();
            if let Err(err) = persistence {
                return send_error(
                    req,
                    500,
                    &format!("settings active but persistence failed: {err}"),
                );
            }
            if let Err(err) = lowering {
                return send_error(
                    req,
                    500,
                    &format!("settings saved but lowering master volume failed: {err}"),
                );
            }
            send_json(req, 200, &serde_json::to_string(&settings).unwrap())
        })?;
    }

    // GET /devices — list connected devices
    {
        let st = state.clone();
        let port_copy = port;
        let ap_ip_copy = ap_ip;
        server.fn_handler("/devices", Method::Get, move |req| {
            let body = match get_device(&st) {
                Some(dev) => {
                    let info = dev.device_info();
                    let ws_url = esp32_device_ws_url(port_copy, ap_ip_copy);
                    serde_json::to_string(&serde_json::json!([{
                        "url": ws_url,
                        "product_name": info.product_name,
                        "version": {
                            "hw_id": info.version.hw_id,
                            "fw_major": info.version.fw_major,
                            "fw_minor": info.version.fw_minor,
                            "dsp_version": info.version.dsp_version,
                            "serial": info.version.serial,
                        }
                    }]))
                    .unwrap_or_else(|_| "[]".into())
                }
                None => "[]".into(),
            };
            send_json(req, 200, &body)
        })?;
    }

    // GET /devices/0 — device status (+ WebSocket compat polling when WS enabled)
    // When WS is enabled, this path is registered as ws_handler in register_ws_routes
    // to support both regular GET and WebSocket upgrade on the same path.
    #[cfg(not(esp_idf_httpd_ws_support))]
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.get_status_summary() {
                Ok(status) => send_json(req, 200, &device_status_json(&dev, &status)),
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /devices/0 — set master status
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0", Method::Post, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let body = match read_request_body(&mut req, 1024) {
                Ok(b) => b,
                Err((status, message)) => return send_error(req, status, message),
            };
            let request: MasterStatusPostJson = match parse_json(&body) {
                Ok(request) => request,
                Err(error) => {
                    return send_error(req, 400, &format!("invalid master status: {error}"))
                }
            };
            let request = ConfigWriteJson {
                master_status: Some(request),
                ..Default::default()
            };
            let steps = match config_api::plan(&request, dev.profile()) {
                Ok(steps) => steps,
                Err(error) => return send_error(req, plan_status(error.kind), &error.to_string()),
            };
            let dev = match run_steps(&st, &audio, &dev, &steps, "master status update") {
                Ok(dev) => dev,
                Err((status, message)) => return send_error(req, status, &message),
            };
            let status = match dev.begin_operation_with_wait(OPERATION_WAIT) {
                Some(_op) => dev.get_status_summary(),
                None if steps.is_empty() => return send_error(req, 409, DEVICE_BUSY),
                None => return send_error(req, status_after_writes(409), DEVICE_BUSY),
            };
            match status {
                Ok(status) => send_json(req, 200, &master_status_json(&status)),
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }
    Ok(())
}

pub(super) fn register_config_routes(
    server: &mut EspHttpServer<'static>,
    state: &SharedDeviceState,
    audio_state: &usb_audio::SharedAudioState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    // GET /devices/0/config — full config read-back
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/config", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let _op = try_device_operation_or_409!(req, dev);
            match dev.read_device_config() {
                Ok(config) => {
                    let body = config_json(&dev, config);
                    send_json(req, 200, &body)
                }
                Err(e) if e.to_string().contains("unsupported") => {
                    send_error(req, 501, "config read unsupported")
                }
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // Dedicated conditional endpoint: legacy firmware must fail the URI,
    // never ignore a new precondition field on the old unconditional endpoint.
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler(
            "/devices/0/config/restore-mutes",
            Method::Post,
            move |mut req| {
                req = match reject_hid_during_playback(req, &audio)? {
                    Some(req) => req,
                    None => return Ok(()),
                };
                let dev = match get_device(&st) {
                    Some(d) => d,
                    None => return send_json(req, 503, r#"{"error":"no device"}"#),
                };
                let body = match read_request_body(&mut req, 128 * 1024) {
                    Ok(body) => body,
                    Err((status, message)) => return send_error(req, status, message),
                };

                let json: serde_json::Value = match parse_json(&body) {
                    Ok(v) => v,
                    Err(_) => return send_error(req, 400, "invalid JSON"),
                };

                // Validate the entire conditional shape before acquiring the
                // mutation lock or issuing any device write.
                let (token, outputs) = match conditional_mute_patch(
                    &json,
                    dev.profile()
                        .dsp_table
                        .map(|t| t.outputs.len())
                        .unwrap_or(0),
                ) {
                    Ok(patch) => patch,
                    Err(error) => return send_error(req, 400, error),
                };
                let _op = try_device_operation_or_409!(req, dev);
                if let Err(error) = dev.assert_snapshot_token(token) {
                    return send_error(req, token_status(&error), &error.to_string());
                }
                let table = dev
                    .profile()
                    .dsp_table
                    .expect("conditional output validation requires table");
                for (index, mute) in outputs {
                    if let Err(error) = dev.assert_snapshot_token(token) {
                        return send_error(req, token_status(&error), &error.to_string());
                    }
                    if let Err(error) = dev.set_channel_mute(table.outputs[index].mute, mute) {
                        return send_usb_error(req, &error);
                    }
                }
                if let Err(error) = dev.assert_snapshot_token(token) {
                    return send_error(req, token_status(&error), &error.to_string());
                }
                send_json(req, 200, r#"{"status":"ok"}"#)
            },
        )?;
    }

    // POST /devices/0/config — full config write (PEQ, gain, mute, delay, polarity, master)
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/config", Method::Post, move |mut req| {
            req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            let body = match read_request_body(&mut req, 128 * 1024) {
                Ok(body) => body,
                Err((status, message)) => return send_error(req, status, message),
            };

            info!("POST /devices/0/config start: {} bytes", body.len());
            let request: ConfigWriteJson = match parse_json(&body) {
                Ok(request) => request,
                Err(error) => return send_error(req, 400, &format!("invalid config: {error}")),
            };
            drop(body);
            let profile = dev.profile().clone();
            let steps = match config_api::plan(&request, &profile) {
                Ok(steps) => steps,
                Err(error) => {
                    let status = plan_status(error.kind);
                    return send_error(req, status, &error.to_string());
                }
            };

            match write_config(&st, &audio, dev, &steps) {
                Ok(()) => {
                    info!("POST /devices/0/config completed");
                    send_empty_200(req)
                }
                Err((status, message)) => {
                    warn!("POST /devices/0/config failed at {message}");
                    send_error(req, status, &message)
                }
            }
        })?;
    }
    Ok(())
}

pub(super) fn esp32_device_ws_url(port: u16, ap_ip: Option<std::net::Ipv4Addr>) -> String {
    let host = if let Some(ip) = ap_ip {
        ip.to_string()
    } else if let Some(ip) = get_sta_ip_string() {
        ip
    } else {
        "127.0.0.1".to_string()
    };
    format!("ws://{host}:{port}/devices/0/ws")
}

pub(super) fn get_sta_ip_string() -> Option<String> {
    use esp_idf_svc::sys::{
        esp_netif_get_handle_from_ifkey, esp_netif_get_ip_info, esp_netif_ip_info_t,
    };

    unsafe {
        let netif = esp_netif_get_handle_from_ifkey(c"WIFI_STA_DEF".as_ptr());
        if netif.is_null() {
            return None;
        }
        let mut info = esp_netif_ip_info_t::default();
        if esp_netif_get_ip_info(netif, &mut info) != 0 {
            return None;
        }
        let octets = info.ip.addr.to_le_bytes();
        Some(format!(
            "{}.{}.{}.{}",
            octets[0], octets[1], octets[2], octets[3]
        ))
    }
}

pub(super) fn register_volume_routes(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    let st = state.clone();
    let audio = audio_state.clone();
    server.fn_handler("/devices/0/volume/*", Method::Post, move |req| {
        let req = match reject_hid_during_playback(req, &audio)? {
            Some(req) => req,
            None => return Ok(()),
        };
        let dev = match get_device(&st) {
            Some(d) => d,
            None => return send_json(req, 503, r#"{"error":"no device"}"#),
        };
        let uri = req.uri().to_string();
        let Some(direction) = parse_volume_path(&uri) else {
            return send_error(req, 400, "invalid volume path");
        };
        let _op = try_device_operation_or_409!(req, dev);
        let ms = match dev.get_master_status() {
            Ok(ms) => ms,
            Err(e) => return send_usb_error(req, &e),
        };
        let result = match direction.as_str() {
            "up" => dev.set_volume(Settings::OFF.relative_steps(ms.volume, 1)),
            "down" => dev.set_volume(Settings::OFF.relative_steps(ms.volume, -1)),
            "toggle_mute" => dev.set_mute(!ms.is_muted()),
            _ => return send_error(req, 400, "unknown volume direction"),
        };
        if let Err(e) = result {
            return send_usb_error(req, &e);
        }
        match dev.get_status_summary() {
            Ok(status) => send_json(req, 200, &master_status_json(&status)),
            Err(e) => send_usb_error(req, &e),
        }
    })?;
    Ok(())
}

/// Register a wildcard source route. The source name is parsed from the URI
/// at request time so PascalCase names and device-specific sources (bluetooth,
/// rca/xlr, lan, etc.) work even though the connected device is unknown at
/// boot.
pub(super) fn register_source_routes(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    let st = state.clone();
    let audio = audio_state.clone();
    server.fn_handler("/devices/0/source/*", Method::Post, move |req| {
        let req = match reject_hid_during_playback(req, &audio)? {
            Some(req) => req,
            None => return Ok(()),
        };
        let dev = match get_device(&st) {
            Some(d) => d,
            None => return send_json(req, 503, r#"{"error":"no device"}"#),
        };
        let uri = req.uri().to_string();
        let Some(source_name) = parse_source_path(&uri) else {
            return send_error(req, 400, "invalid source path");
        };
        let src = match Source::from_str_lowercase(&source_name)
            .or_else(|| Source::from_str_pascal(&source_name))
        {
            Some(s) => s,
            None => return send_error(req, 400, "unknown source"),
        };
        match set_source_with_audio_coordination(
            &st,
            &audio,
            &dev,
            src,
            SOURCE_SWITCH_RECOVERY_TIMEOUT,
            "manual source change",
        ) {
            Ok((_, status)) => send_json(req, 200, &master_status_json(&status)),
            Err((status, err)) => send_error(req, status, &err),
        }
    })?;
    Ok(())
}

pub(super) fn register_preset_routes(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    for preset in 0..=3u8 {
        let st = state.clone();
        let audio = audio_state.clone();
        let path = format!("/devices/0/preset/{preset}");
        server.fn_handler(&path, Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            match change_preset(&st, dev, preset, DeviceState::get_status_summary) {
                Ok(status) => send_json(req, 200, &master_status_json(&status)),
                Err(stopped) => send_stopped(req, &stopped),
            }
        })?;
    }
    Ok(())
}

pub(super) fn register_device_api_fallbacks(
    server: &mut EspHttpServer<'static>,
) -> Result<(), esp_idf_svc::sys::EspError> {
    for method in [Method::Post, Method::Put, Method::Patch, Method::Delete] {
        server.fn_handler("/devices/*", method, move |req| {
            let (status, message) = match parse_device_index(req.uri()) {
                Some(0) if method == Method::Post && names_unknown_preset(req.uri()) => {
                    (400, "preset must be 0 to 3")
                }
                Some(0) => (405, "method not allowed"),
                _ => (404, "not found"),
            };
            send_error(req, status, message)
        })?;
    }
    Ok(())
}

/// Only presets that exist have a route.
fn names_unknown_preset(uri: &str) -> bool {
    match path_segments(uri).as_slice() {
        ["devices", _, "preset", preset] | ["devices", _, "preset", preset, "reset"] => {
            preset.parse::<u32>().is_ok_and(|preset| preset > 3)
        }
        _ => false,
    }
}

pub(super) fn parse_device_index(uri: &str) -> Option<usize> {
    let parts = path_segments(uri);
    match parts.as_slice() {
        ["devices", idx, ..] => idx.parse().ok(),
        _ => None,
    }
}

pub(super) fn path_segments(uri: &str) -> Vec<&str> {
    uri.split('?')
        .next()
        .unwrap_or(uri)
        .trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

pub(super) fn parse_source_path(uri: &str) -> Option<String> {
    let parts = path_segments(uri);
    match parts.as_slice() {
        ["devices", "0", "source", source] => Some((*source).to_string()),
        _ => None,
    }
}

pub(super) fn parse_volume_path(uri: &str) -> Option<String> {
    let parts = path_segments(uri);
    match parts.as_slice() {
        ["devices", "0", "volume", direction] => Some((*direction).to_string()),
        _ => None,
    }
}

/// The token and the (output index, mute) pairs of a conditional mute restore.
pub(super) type ConditionalMutePatch<'a> = (&'a str, Vec<(usize, bool)>);

pub(super) fn conditional_mute_patch(
    json: &serde_json::Value,
    output_count: usize,
) -> Result<ConditionalMutePatch<'_>, &'static str> {
    let object = json
        .as_object()
        .ok_or("conditional config must be an object")?;
    if object.len() != 2
        || object
            .keys()
            .any(|key| key != "if_snapshot_token" && key != "outputs")
    {
        return Err("conditional config accepts only if_snapshot_token and output mute fields");
    }
    let token = object
        .get("if_snapshot_token")
        .and_then(|v| v.as_str())
        .ok_or("if_snapshot_token must be a string")?;
    if token.is_empty() || token.len() > 256 || !token.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err("invalid snapshot token");
    }
    let outputs = object
        .get("outputs")
        .and_then(|v| v.as_array())
        .ok_or("conditional outputs must be an array")?;
    if outputs.is_empty() {
        return Err("conditional outputs must not be empty");
    }
    let mut seen = std::collections::HashSet::new();
    let mut patch = Vec::with_capacity(outputs.len());
    for output in outputs {
        let fields = output
            .as_object()
            .ok_or("conditional output must be an object")?;
        if fields.len() != 2 || fields.keys().any(|key| key != "index" && key != "mute") {
            return Err("conditional output accepts only index and mute");
        }
        let index = fields
            .get("index")
            .and_then(|v| v.as_u64())
            .and_then(|v| usize::try_from(v).ok())
            .ok_or("invalid output index")?;
        if index >= output_count || !seen.insert(index) {
            return Err("duplicate or out-of-range conditional output index");
        }
        let mute = fields
            .get("mute")
            .and_then(|v| v.as_bool())
            .ok_or("conditional mute must be boolean")?;
        patch.push((index, mute));
    }
    Ok((token, patch))
}

pub(super) fn config_json(dev: &DeviceState, config: DeviceConfig) -> String {
    let mut readback = config.readback.clone().unwrap_or_else(|| {
        let mut report = ConfigReadback::default();
        report.record(
            "config",
            ConfigReadbackSource::Unavailable,
            Some("config readback metadata missing".into()),
        );
        report
    });
    if let Err(error) = dev.assert_connection_current() {
        readback.invalidate(&format!(
            "connection changed before config serialization: {error}"
        ));
    }
    let inputs = config
        .inputs
        .into_iter()
        .map(|input| {
            let mut input_obj = serde_json::Map::new();
            input_obj.insert("index".into(), json!(input.index));
            input_obj.insert(
                "peq".into(),
                json!(input
                    .peq
                    .into_iter()
                    .map(|peq| json!({
                        "index": peq.index,
                        "coeff": {
                            "b0": peq.coeff.b0,
                            "b1": peq.coeff.b1,
                            "b2": peq.coeff.b2,
                            "a1": peq.coeff.a1,
                            "a2": peq.coeff.a2,
                        },
                        "bypass": peq.bypass,
                    }))
                    .collect::<Vec<_>>()),
            );
            input_obj.insert(
                "gain".into(),
                input.gain.map_or(serde_json::Value::Null, |v| json!(v)),
            );
            input_obj.insert(
                "mute".into(),
                input.mute.map_or(serde_json::Value::Null, |v| json!(v)),
            );
            input_obj.insert(
                "routing".into(),
                json!(input
                    .routing
                    .into_iter()
                    .map(|route| {
                        let mut route_obj = serde_json::Map::new();
                        route_obj.insert("output".into(), json!(route.output));
                        route_obj.insert("enabled".into(), json!(route.enabled));
                        if let Some(gain) = route.gain_db {
                            route_obj.insert("gain_db".into(), json!(gain));
                        }
                        if let Some(inverted) = route.polarity_inverted {
                            route_obj.insert("polarity_inverted".into(), json!(inverted));
                        }
                        serde_json::Value::Object(route_obj)
                    })
                    .collect::<Vec<_>>()),
            );
            serde_json::Value::Object(input_obj)
        })
        .collect::<Vec<_>>();

    let outputs = config
        .outputs
        .into_iter()
        .map(|output| {
            let mut output_obj = serde_json::Map::new();
            output_obj.insert("index".into(), json!(output.index));
            output_obj.insert(
                "peq".into(),
                json!(output
                    .peq
                    .into_iter()
                    .map(|peq| json!({
                        "index": peq.index,
                        "coeff": {
                            "b0": peq.coeff.b0,
                            "b1": peq.coeff.b1,
                            "b2": peq.coeff.b2,
                            "a1": peq.coeff.a1,
                            "a2": peq.coeff.a2,
                        },
                        "bypass": peq.bypass,
                    }))
                    .collect::<Vec<_>>()),
            );
            output_obj.insert("gain".into(), json!(output.gain));
            output_obj.insert("mute".into(), json!(output.mute));
            output_obj.insert(
                "delay".into(),
                json!(std::time::Duration::from_secs_f32(output.delay / 1000.0)),
            );
            output_obj.insert(
                "invert".into(),
                output.invert.map_or(serde_json::Value::Null, |v| json!(v)),
            );
            if !output.crossover.is_empty() {
                output_obj.insert(
                    "crossover".into(),
                    json!(output
                        .crossover
                        .into_iter()
                        .map(|group| json!({
                            "index": group.index,
                            "filters": group
                                .filters
                                .into_iter()
                                .map(|filter| json!({
                                    "index": filter.index,
                                    "coeff": {
                                        "b0": filter.coeff.b0,
                                        "b1": filter.coeff.b1,
                                        "b2": filter.coeff.b2,
                                        "a1": filter.coeff.a1,
                                        "a2": filter.coeff.a2,
                                    }
                                }))
                                .collect::<Vec<_>>(),
                            "bypass": group.bypass,
                        }))
                        .collect::<Vec<_>>()),
                );
            }
            if let Some(fir) = output.fir {
                output_obj.insert(
                    "fir".into(),
                    json!({
                        "bypass": fir.bypass,
                        "active_taps": fir.active_taps,
                    }),
                );
            }
            if let Some(compressor) = output.compressor {
                output_obj.insert(
                    "compressor".into(),
                    json!({
                        "bypass": compressor.bypass,
                        "threshold": compressor.threshold,
                        "gain": compressor.gain,
                        "ratio": compressor.ratio,
                        "knee": compressor.knee,
                        "attack": compressor.attack,
                        "release": compressor.release,
                    }),
                );
            }
            serde_json::Value::Object(output_obj)
        })
        .collect::<Vec<_>>();

    let master_status = json!({
        "master_status": {
            "preset": config.master_status.preset,
            "source": config.master_status.source,
            "volume": config.master_status.volume,
            "mute": config.master_status.mute,
            "dirac": config.master_status.dirac,
        },
    });

    let mut body = String::with_capacity(8192);
    body.push('{');
    body.push_str("\"master_status\":");
    body.push_str(
        &serde_json::to_string(&master_status["master_status"]).unwrap_or_else(|_| "{}".into()),
    );
    body.push_str(",\"inputs\":[");
    for (idx, input) in inputs.iter().enumerate() {
        if idx > 0 {
            body.push(',');
        }
        body.push_str(&serde_json::to_string(input).unwrap_or_else(|_| "null".into()));
        if idx + 1 < inputs.len() {
            // Cross a FreeRTOS tick so the HTTP worker does not starve IDLE
            // while formatting large config responses.
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    body.push_str("],\"outputs\":[");
    for (idx, output) in outputs.iter().enumerate() {
        if idx > 0 {
            body.push(',');
        }
        body.push_str(&serde_json::to_string(output).unwrap_or_else(|_| "null".into()));
        if idx + 1 < outputs.len() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    match dev.snapshot_token() {
        Ok(token) if readback.snapshot_token.as_deref() == Some(token.as_str()) => {}
        Ok(_) => readback.invalidate("snapshot context changed during config serialization"),
        Err(error) => readback.invalidate(&format!(
            "connection changed during config serialization: {error}"
        )),
    }

    body.push_str("],\"write_options\":");
    body.push_str(
        &serde_json::to_string(config_api::WRITE_OPTIONS).unwrap_or_else(|_| "[]".into()),
    );
    body.push_str(",\"readback\":");
    body.push_str(&serde_json::to_string(&readback).expect("readback metadata serializes"));
    body.push('}');
    body
}

pub(super) fn try_begin_operation_or_busy(dev: &DeviceState) -> Result<Operation<'_>, String> {
    dev.begin_operation_with_wait(OPERATION_WAIT)
        .ok_or_else(|| DEVICE_BUSY.to_string())
}

fn execute_config_step(dev: &DeviceState, op: ConfigOp<'_>) -> Result<(), UsbHidError> {
    match op {
        ConfigOp::Preset(preset) => dev.set_preset(preset),
        ConfigOp::LowerVolume(db) => dev.lower_volume_db(db),
        ConfigOp::Volume(db) => dev.set_volume_db(db),
        ConfigOp::Mute(muted) => dev.set_mute(muted),
        ConfigOp::Source(_) => Ok(()),
        ConfigOp::Dirac(enabled) => dev.set_dirac_bypass(!enabled),
        ConfigOp::Biquad { addr, coeffs } => dev.write_biquad(addr, &coeffs),
        ConfigOp::FilterBypass { addr, bypass } => dev.bypass_filter(addr, bypass),
        ConfigOp::Gain { addr, db, save } => dev.set_channel_gain(addr, db, save),
        ConfigOp::ChannelMute { addr, muted } => dev.set_channel_mute(addr, muted),
        ConfigOp::RouteGain {
            input,
            output,
            db,
            save,
        } => dev.set_routing_gain(input, output, db, save),
        ConfigOp::RouteEnabled {
            input,
            output,
            enabled,
            save,
        } => dev.set_routing_enabled(input, output, enabled, save),
        ConfigOp::Delay {
            addr,
            samples,
            save,
        } => dev.set_channel_delay_samples(addr, samples, save),
        ConfigOp::Invert { addr, inverted } => dev.set_invert(addr, inverted),
        ConfigOp::StatusBypass { addr, bypass } => dev.set_status_bypass(addr, bypass),
        ConfigOp::Parameter { addr, value } => dev.set_compressor_value(addr, value),
        ConfigOp::Fir {
            filter,
            coefficients,
        } => dev.load_fir_coefficients(filter.0, coefficients),
    }
}

fn plan_status(kind: PlanErrorKind) -> u16 {
    match kind {
        PlanErrorKind::Invalid => 400,
        PlanErrorKind::Unsupported => 501,
    }
}

/// A source change recovers by itself, and a FIR load that fails leaves the
/// device muted on purpose. Requests with either aren't started over.
fn write_config(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: Arc<DeviceState>,
    steps: &[config_api::ConfigStep<'_>],
) -> Result<(), Failure> {
    let is_repeatable = |step: &config_api::ConfigStep<'_>| {
        !matches!(step.op, ConfigOp::Source(_) | ConfigOp::Fir { .. })
    };
    if !steps.iter().all(is_repeatable) {
        return run_steps(state, audio, &dev, steps, "config master_status update").map(|_| ());
    }
    let named = named_preset(steps);
    let sets_level = |step: &config_api::ConfigStep<'_>| {
        matches!(
            step.op,
            ConfigOp::Volume(_) | ConfigOp::LowerVolume(_) | ConfigOp::Mute(_)
        )
    };
    let mut active = ActivePreset::of(&dev);
    let mut levels_done = false;
    let result = write_surviving_stall_if(
        state,
        dev,
        "config write",
        |stopped: &StoppedStep| !steps[stopped.at..].iter().any(sets_level),
        |dev| {
            let mut preset = match named {
                Some(preset) => Some(preset),
                None => Some(active.confirm(dev).map_err(|error| StoppedStep {
                    at: 0,
                    failure: (usb_status(&error), error.to_string()),
                })?),
            };
            let skip_levels = std::mem::replace(&mut levels_done, true);
            let wanted = |step: &config_api::ConfigStep<'_>| !(skip_levels && sets_level(step));
            execute_steps(dev, &mut preset, steps, wanted)
        },
    );
    result.map(|_| ()).map_err(|stopped| {
        let status = stopped.status(|step: &StoppedStep| step.failure.0);
        match stopped {
            Stopped::Busy => (status, DEVICE_BUSY.into()),
            Stopped::Failed { error, .. } => (status, error.failure.1),
        }
    })
}

struct StoppedStep {
    at: usize,
    failure: Failure,
}

impl std::fmt::Display for StoppedStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.failure.1)
    }
}

fn named_preset(steps: &[config_api::ConfigStep<'_>]) -> Option<u8> {
    steps.iter().find_map(|step| match step.op {
        ConfigOp::Preset(preset) => Some(preset),
        _ => None,
    })
}

/// The caller holds the device operation guard and handles source changes.
/// `preset` is the one the request means, or gets the one that is active at the
/// first write to it.
fn execute_steps(
    dev: &DeviceState,
    preset: &mut Option<u8>,
    steps: &[config_api::ConfigStep<'_>],
    wanted: impl Fn(&config_api::ConfigStep<'_>) -> bool,
) -> Result<(), StoppedStep> {
    let mut writes = PresetWrites {
        dev,
        preset,
        for_now: false,
        watch: None,
    };
    let failed = |at: usize, error: UsbHidError, may_have_written: bool| {
        let status = usb_status(&error);
        let status = if may_have_written {
            status_after_writes(status)
        } else {
            status
        };
        StoppedStep {
            at,
            failure: (status, format!("{}: {error}", steps[at].path)),
        }
    };
    let mut done = None;
    for (at, step) in steps.iter().enumerate().filter(|(_, step)| wanted(step)) {
        match writes.step(step) {
            Err(error) if !(matches!(step.op, ConfigOp::Dirac(_)) && usb_status(&error) == 501) => {
                let is_refused = done.is_none() && matches!(error, UsbHidError::Conflict(_));
                return Err(failed(at, error, !is_refused));
            }
            _ => done = Some(at),
        }
    }
    writes
        .finish()
        .map_err(|error| failed(done.unwrap_or(0), error, true))
}

/// What one request writes to the preset, all of it to the same one.
struct PresetWrites<'a> {
    dev: &'a DeviceState,
    preset: &'a mut Option<u8>,
    /// The device drops some of it when it loads its preset again.
    for_now: bool,
    watch: Option<PresetWatch<'a>>,
}

impl PresetWrites<'_> {
    /// The master settings after the preset's contents may make it louder, so
    /// they only follow if all of that got there.
    fn step(&mut self, step: &config_api::ConfigStep<'_>) -> Result<(), UsbHidError> {
        if !step.changes_preset() {
            self.finish()?;
            return execute_config_step(self.dev, step.op);
        }
        let watch = match &mut self.watch {
            Some(watch) => watch,
            none => none.insert(self.dev.watch_preset(*self.preset)?),
        };
        *self.preset = Some(watch.preset);
        let written = match step.op {
            ConfigOp::Fir {
                filter,
                coefficients,
            } => watch.load_fir_coefficients(filter.0, coefficients),
            op => execute_config_step(self.dev, op),
        };
        written.map_err(|err| watch.reason_for(err))?;
        self.for_now |= step.is_for_now();
        if self.for_now {
            watch.unbroken()
        } else {
            watch.check()
        }
    }

    fn finish(&mut self) -> Result<(), UsbHidError> {
        self.watch.take().map_or(Ok(()), |watch| watch.confirm())
    }
}

fn run_steps(
    state: &SharedDeviceState,
    audio: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    steps: &[config_api::ConfigStep<'_>],
    context: &str,
) -> Result<Arc<DeviceState>, Failure> {
    let mut dev = dev.clone();
    let mut preset = named_preset(steps);
    let mut rest = steps;
    while let Some(step) = rest.first() {
        let written = rest.len() < steps.len();
        let raised = |(status, error): Failure| {
            let status = if written {
                status_after_writes(status)
            } else {
                status
            };
            (status, error)
        };
        let failed = |(status, error)| raised((status, format!("{}: {error}", step.path)));
        if let ConfigOp::Source(source) = step.op {
            rest = &rest[1..];
            dev = set_source_with_audio_coordination(
                state,
                audio,
                &dev,
                source,
                SOURCE_SWITCH_RECOVERY_TIMEOUT,
                context,
            )
            .map_err(failed)?
            .0;
            continue;
        }
        let until_source = rest
            .iter()
            .position(|step| matches!(step.op, ConfigOp::Source(_)))
            .unwrap_or(rest.len());
        let (now, later) = rest.split_at(until_source);
        let _op = dev
            .begin_operation_with_wait(OPERATION_WAIT)
            .ok_or_else(|| failed((409, DEVICE_BUSY.into())))?;
        execute_steps(&dev, &mut preset, now, |_| true)
            .map_err(|stopped| raised(stopped.failure))?;
        rest = later;
    }
    Ok(dev)
}

fn token_status(error: &UsbHidError) -> u16 {
    match error {
        UsbHidError::Protocol(_) => 409,
        other => usb_status(other),
    }
}
