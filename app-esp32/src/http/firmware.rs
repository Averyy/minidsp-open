use super::*;

pub(super) const FIRMWARE_PAGE_HTML: &str = include_str!("../../static/firmware.html");

pub(super) fn register_firmware_routes(
    server: &mut EspHttpServer<'static>,
    audio_state: usb_audio::SharedAudioState,
    provisioning: bool,
) -> Result<(), esp_idf_svc::sys::EspError> {
    const FIRMWARE_TASK_STACK_BYTES: usize = 12 * 1024;

    server.fn_handler("/firmware", Method::Get, |req| match serde_json::to_string(
        &crate::ota::status(),
    ) {
        Ok(json) => send_json(req, 200, &json),
        Err(_) => send_error(req, 500, "failed to serialize response"),
    })?;

    server.fn_handler("/update", Method::Get, |req| {
        send_html(req, FIRMWARE_PAGE_HTML)
    })?;

    // Raw app image upload: `curl --data-binary @app.bin
    // 'http://BOARD/firmware?sha256=<hex>'`. The image streams straight into
    // the inactive slot; the board reboots into it once ESP-IDF verifies it.
    if !provisioning {
        let audio = audio_state.clone();
        server.fn_handler("/firmware", Method::Post, move |mut req| {
            if audio.is_playing() {
                return send_error(req, 409, "playback in progress; retry when it finishes");
            }
            // httpd's 5 s limit aborts an upload on a short WiFi stall.
            let socket = socket_of(&mut req);
            unsafe { set_socket_timeout(socket, esp_idf_svc::sys::SO_RCVTIMEO, 30) };
            let Some(total) = req
                .header("Content-Length")
                .and_then(|value| value.parse::<usize>().ok())
            else {
                return send_error(req, 411, "Content-Length required");
            };
            let sha256 = parse_query_param(req.uri(), "sha256")
                .or_else(|| req.header("X-Firmware-SHA256").map(str::to_string));
            let result = crate::ota::write_image("upload", total, sha256.as_deref(), |buf| {
                req.read(buf).map_err(|e| format!("read upload: {e:?}"))
            });
            match result {
                Ok(()) => {
                    crate::ota::schedule_reboot();
                    send_json(
                        req,
                        200,
                        &json!({ "status": "rebooting", "from": crate::ota::FIRMWARE_VERSION })
                            .to_string(),
                    )
                }
                Err(err @ crate::ota::OtaError::Busy) => send_error(req, 409, &err.to_string()),
                Err(err @ crate::ota::OtaError::Rejected(_)) => {
                    send_error(req, 400, &err.to_string())
                }
                Err(err) => send_error(req, 500, &err.to_string()),
            }
        })?;
    }

    // Ask GitHub for the latest release; poll GET /firmware for `latest`.
    server.fn_handler(
        "/firmware/check",
        Method::Post,
        |req| match crate::ota::request_check() {
            Ok(()) => send_json(req, 202, r#"{"status":"checking"}"#),
            Err(message) => send_error(req, 409, message),
        },
    )?;

    // Install the latest GitHub release; poll GET /firmware for `progress`.
    {
        let audio = audio_state;
        server.fn_handler("/firmware/update", Method::Post, move |req| {
            if audio.is_playing() {
                return send_error(req, 409, "playback in progress; retry when it finishes");
            }
            match crate::ota::spawn_release_install(FIRMWARE_TASK_STACK_BYTES) {
                Ok(()) => send_json(req, 202, r#"{"status":"installing"}"#),
                Err(err @ crate::ota::OtaError::Busy) => send_error(req, 409, &err.to_string()),
                Err(err) => send_error(req, 500, &err.to_string()),
            }
        })?;
    }

    Ok(())
}
