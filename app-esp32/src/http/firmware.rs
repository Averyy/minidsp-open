use super::*;

pub(super) const FIRMWARE_PAGE_HTML: &str = include_str!("../../static/firmware.html");

pub(super) fn register_firmware_routes(
    server: &mut EspHttpServer<'static>,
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
        server.fn_handler("/firmware", Method::Post, |mut req| {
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
                Err(err) => send_ota_error(req, &err),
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
    server.fn_handler("/firmware/update", Method::Post, |req| {
        match crate::ota::spawn_release_install(FIRMWARE_TASK_STACK_BYTES) {
            Ok(()) => send_json(req, 202, r#"{"status":"installing"}"#),
            Err(err) => send_ota_error(req, &err),
        }
    })?;

    Ok(())
}

fn send_ota_error<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    err: &crate::ota::OtaError,
) -> Result<(), C::Error> {
    use crate::ota::OtaError;
    let status = match err {
        OtaError::Busy | OtaError::Playing | OtaError::DeviceUpdating => 409,
        OtaError::Rejected(_) => 400,
        OtaError::Failed(_) => 500,
    };
    send_error(req, status, &err.to_string())
}
