use super::*;

pub(super) fn register_debug_routes(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
    nvs: EspDefaultNvsPartition,
    #[cfg_attr(not(feature = "dev-updater-override"), allow(unused_variables))] provisioning: bool,
) -> Result<(), esp_idf_svc::sys::EspError> {
    // GET /debug/info — JSON system diagnostics
    {
        let st = state.clone();
        server.fn_handler("/debug/info", Method::Get, move |req| {
            let dev = get_device(&st);
            let info = diagnostics::SystemInfo::collect(dev.as_deref());
            let body = serde_json::to_string(&info).unwrap_or_default();
            send_json(req, 200, &body)
        })?;
    }

    // GET /debug/usb — USB OTG controller registers (FIFO levels, channels)
    server.fn_handler("/debug/usb", Method::Get, |req| {
        if !crate::usb_host_started() {
            return send_error(req, 503, "USB host not started");
        }
        send_json(
            req,
            200,
            &crate::usb_dwc::controller_state_json().to_string(),
        )
    })?;

    // POST /debug/usb/reset-bus — power-cycle the root port as a stalled
    // HID write does, to check the recovery without waiting for a stall
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/debug/usb/reset-bus", Method::Post, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = get_device(&st);
            let operation = dev.as_deref().map(try_begin_operation_or_busy);
            if let Some(Err(message)) = &operation {
                return send_error(req, 409, message);
            }
            match crate::usb_hid::reset_bus_global("debug request") {
                Ok(()) => send_json(req, 200, r#"{"status":"reset"}"#),
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    {
        let st = state.clone();
        server.fn_handler("/debug/usb/restart-minidsp", Method::Post, move |req| {
            if get_device(&st).is_some() {
                return send_error(
                    req,
                    409,
                    "the MiniDSP answers; use POST /devices/0/reboot to restart it",
                );
            }
            match crate::usb_hid::request_device_restart() {
                Ok(()) => send_json(req, 202, r#"{"status":"restarting"}"#),
                Err(e) => send_usb_error(req, &e),
            }
        })?;
    }

    // POST /debug/usb/stall {"afterCommands": N} — make the Nth next HID
    // command behave as a stalled write (bus reset, then a timeout), to test
    // recovery without waiting for a real stall. 0 disarms.
    server.fn_handler("/debug/usb/stall", Method::Post, |mut req| {
        let body = match read_request_body(&mut req, 256) {
            Ok(body) => body,
            Err(_) => return send_error(req, 400, "failed to read request body"),
        };
        let after = parse_json::<serde_json::Value>(&body)
            .ok()
            .and_then(|json| json.get("afterCommands").and_then(|n| n.as_u64()))
            .and_then(|n| u32::try_from(n).ok());
        match after {
            Some(after) => {
                crate::usb_hid::inject_stall_after(after);
                send_json(req, 200, &json!({ "armed": after }).to_string())
            }
            None => send_error(req, 400, "afterCommands must be a non-negative integer"),
        }
    })?;

    // GET /debug/log — ring buffer log snapshot
    server.fn_handler("/debug/log", Method::Get, |req| {
        let snapshot = diagnostics::log_snapshot();
        send_text(req, &snapshot)
    })?;

    // GET /debug/dsp?addr=0x20&count=4&format=floats|words
    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/debug/dsp", Method::Get, move |req| {
            let req = match reject_hid_during_playback(req, &audio)? {
                Some(req) => req,
                None => return Ok(()),
            };
            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };

            let uri = req.uri().to_string();
            let query = uri.split_once('?').map(|(_, q)| q).unwrap_or("");
            let mut addr: Option<u16> = None;
            let mut count: u8 = 1;
            let mut format: Option<&str> = None;

            for part in query.split('&') {
                let Some((key, value)) = part.split_once('=') else {
                    continue;
                };
                match key {
                    "addr" => {
                        addr = if let Some(hex) = value
                            .strip_prefix("0x")
                            .or_else(|| value.strip_prefix("0X"))
                        {
                            u16::from_str_radix(hex, 16).ok()
                        } else {
                            value.parse::<u16>().ok()
                        };
                    }
                    "count" => {
                        if let Ok(parsed) = value.parse::<u8>() {
                            count = parsed.clamp(1, 14);
                        }
                    }
                    "format" if value == "words" || value == "floats" => {
                        format = Some(value);
                    }
                    _ => {}
                }
            }

            let Some(addr) = addr else {
                return send_error(req, 400, "missing addr query parameter");
            };
            let _op = try_device_operation_or_409!(req, dev);

            let body = match format {
                Some("words") => match dev.read_param_words(addr, count) {
                    Ok(values) => serde_json::to_string(&json!({
                        "addr": addr,
                        "count": count,
                        "format": "words",
                        "values": values,
                    }))
                    .unwrap_or_default(),
                    Err(e) => return send_usb_error(req, &e),
                },
                Some("floats") => match dev.read_floats(addr, count) {
                    Ok(values) => serde_json::to_string(&json!({
                        "addr": addr,
                        "count": count,
                        "format": "floats",
                        "values": values,
                    }))
                    .unwrap_or_default(),
                    Err(e) => return send_usb_error(req, &e),
                },
                None => {
                    // Auto-pick: float decode is strict and rejects anything that
                    // doesn't look like a plausible DSP parameter (EEPROM pages,
                    // unused addresses, etc.). Try floats first, then fall back to
                    // words so /debug/dsp can inspect any address.
                    match dev.read_floats(addr, count) {
                        Ok(values) => serde_json::to_string(&json!({
                            "addr": addr,
                            "count": count,
                            "format": "floats",
                            "values": values,
                        }))
                        .unwrap_or_default(),
                        Err(_) => match dev.read_param_words(addr, count) {
                            Ok(values) => serde_json::to_string(&json!({
                                "addr": addr,
                                "count": count,
                                "format": "words",
                                "values": values,
                            }))
                            .unwrap_or_default(),
                            Err(e) => return send_usb_error(req, &e),
                        },
                    }
                }
                _ => unreachable!(),
            };

            send_json(req, 200, &body)
        })?;
    }

    // POST /debug/level — change runtime log level
    server.fn_handler("/debug/level", Method::Post, |mut req| {
        let body = match read_request_body(&mut req, 256) {
            Ok(b) => b,
            Err((status, message)) => return send_error(req, status, message),
        };

        let level_str = if let Ok(json) = parse_json::<serde_json::Value>(&body) {
            json.get("level")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            // Try plain text body
            std::str::from_utf8(&body).unwrap_or("").trim().to_string()
        };

        match diagnostics::set_log_level(&level_str) {
            Some(name) => {
                let body = format!(r#"{{"level":"{name}"}}"#);
                send_json(req, 200, &body)
            }
            None => send_error(
                req,
                400,
                "invalid level (use: error, warn, info, debug, trace)",
            ),
        }
    })?;

    // POST /debug/heap/reset-min — restart minimum-free tracking from now
    server.fn_handler("/debug/heap/reset-min", Method::Post, |req| {
        let restarted = diagnostics::restart_heap_minimum();
        let body = serde_json::to_string(&serde_json::json!({
            "restarted": restarted,
            "internal_heap": diagnostics::internal_heap(),
        }))
        .unwrap_or_default();
        send_json(req, 200, &body)
    })?;

    // POST /debug/heaptrace/{start,stop} — leak tracing (heap-trace builds only)
    #[cfg(esp_idf_heap_tracing_standalone)]
    {
        server.fn_handler("/debug/heaptrace/start", Method::Post, |req| {
            match diagnostics::heap_trace::start() {
                Ok(()) => send_json(req, 200, r#"{"tracing":true}"#),
                Err(msg) => send_error(req, 500, &msg),
            }
        })?;
        server.fn_handler("/debug/heaptrace/stop", Method::Post, |req| {
            match diagnostics::heap_trace::stop_and_dump() {
                Ok(()) => send_json(req, 200, r#"{"tracing":false,"dump":"console"}"#),
                Err(msg) => send_error(req, 500, &msg),
            }
        })?;
    }

    // GET /debug/updater — current updater config/status
    {
        let nvs = nvs.clone();
        server.fn_handler("/debug/updater", Method::Get, move |req| {
            let body = serde_json::to_string(&serde_json::json!({
                "updaterBaseUrl": crate::updater::base_url(&nvs),
                "installedVersion": crate::updater::installed_version(&nvs),
                "hasCatalogueData": crate::updater::has_catalogue_data(),
                "isUpdating": crate::updater::is_updating(),
            }))
            .unwrap_or_default();
            send_json(req, 200, &body)
        })?;
    }

    // POST /debug/updater — set or clear updater base URL override
    #[cfg(feature = "dev-updater-override")]
    if !provisioning {
        let nvs = nvs.clone();
        server.fn_handler("/debug/updater", Method::Post, move |mut req| {
            let body = match read_request_body(&mut req, 512) {
                Ok(b) => b,
                Err((status, message)) => return send_error(req, status, message),
            };
            let json: serde_json::Value = match parse_json(&body) {
                Ok(v) => v,
                Err(_) => return send_error(req, 400, "invalid JSON"),
            };

            let url = json
                .get("baseUrl")
                .or_else(|| json.get("base_url"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            match crate::updater::set_base_url(&nvs, url) {
                Ok(active_url) => {
                    let body = serde_json::to_string(&serde_json::json!({
                        "status": "ok",
                        "updaterBaseUrl": active_url,
                    }))
                    .unwrap_or_default();
                    send_json(req, 200, &body)
                }
                Err(e) => send_error(req, 400, &e.to_string()),
            }
        })?;
    }

    // POST /debug/updater/check — run update check immediately
    {
        let nvs = nvs.clone();
        server.fn_handler("/debug/updater/check", Method::Post, move |req| {
            match crate::updater::try_check_and_update(&nvs) {
                crate::updater::UpdateAttempt::Busy => {
                    let body = serde_json::json!({
                        "status": "busy",
                        "updaterBaseUrl": crate::updater::base_url(&nvs),
                    });
                    send_json(req, 409, &serde_json::to_string(&body).unwrap_or_default())
                }
                crate::updater::UpdateAttempt::Completed(result) => {
                    let body = match result {
                        crate::updater::UpdateResult::Current => serde_json::json!({
                            "status": "current",
                            "updaterBaseUrl": crate::updater::base_url(&nvs),
                        }),
                        crate::updater::UpdateResult::Updated { version, files } => {
                            serde_json::json!({
                                "status": "updated",
                                "updaterBaseUrl": crate::updater::base_url(&nvs),
                                "version": version,
                                "files": files,
                            })
                        }
                        crate::updater::UpdateResult::NoStorage => serde_json::json!({
                            "status": "no_storage",
                            "updaterBaseUrl": crate::updater::base_url(&nvs),
                        }),
                        crate::updater::UpdateResult::Error(error) => serde_json::json!({
                            "status": "error",
                            "updaterBaseUrl": crate::updater::base_url(&nvs),
                            "error": error,
                        }),
                    };
                    send_json(req, 200, &serde_json::to_string(&body).unwrap_or_default())
                }
            }
        })?;
    }

    Ok(())
}
