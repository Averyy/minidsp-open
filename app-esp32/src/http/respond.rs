use super::*;

pub fn send_json<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    status: u16,
    body: &str,
) -> Result<(), C::Error> {
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Content-Type", "application/json"),
    ];
    let mut resp = req.into_response(status, None, &headers)?;
    resp.write_all(body.as_bytes())?;
    Ok(())
}

pub(crate) fn reject_hid_during_playback<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    audio: &usb_audio::SharedAudioState,
) -> Result<Option<esp_idf_svc::http::server::Request<C>>, C::Error> {
    if audio.is_playing() {
        send_error(req, 409, HID_BUSY_DURING_PLAYBACK)?;
        Ok(None)
    } else {
        Ok(Some(req))
    }
}

pub(super) fn playback_busy_json() -> String {
    format!(r#"{{"error":"{HID_BUSY_DURING_PLAYBACK}"}}"#)
}

pub(super) fn device_busy_json() -> String {
    format!(r#"{{"error":"{DEVICE_BUSY}"}}"#)
}

fn is_device_busy_error(err: &UsbHidError) -> bool {
    matches!(err, UsbHidError::Protocol(message) if message == DEVICE_BUSY)
}

pub(super) fn send_text<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    text: &str,
) -> Result<(), C::Error> {
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Content-Type", "text/plain; charset=utf-8"),
    ];
    let mut resp = req.into_response(200, None, &headers)?;
    resp.write_all(text.as_bytes())?;
    Ok(())
}

pub(crate) fn usb_status(err: &UsbHidError) -> u16 {
    match err {
        _ if is_device_busy_error(err) => 409,
        UsbHidError::Conflict(_) => 409,
        UsbHidError::OutOfRange(_) => 400,
        UsbHidError::Protocol(message) if message.contains("unsupported") => 501,
        UsbHidError::Timeout => 504,
        UsbHidError::Disconnected | UsbHidError::DeviceNotFound | UsbHidError::Transfer(_) => 503,
        _ => 500,
    }
}

pub(super) fn send_usb_error<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    err: &UsbHidError,
) -> Result<(), C::Error> {
    let message = if is_device_busy_error(err) {
        DEVICE_BUSY.to_string()
    } else {
        err.to_string()
    };
    send_error(req, usb_status(err), &message)
}

pub(super) fn send_javascript<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    text: &str,
) -> Result<(), C::Error> {
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Content-Type", "application/javascript"),
        ("Cache-Control", "no-store"),
    ];
    let mut resp = req.into_response(200, None, &headers)?;
    resp.write_all(text.as_bytes())?;
    Ok(())
}

pub(super) fn send_html<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    html: &str,
) -> Result<(), C::Error> {
    let headers = [("Server", "miniDSP-Open"), ("Content-Type", "text/html")];
    let mut resp = req.into_response(200, None, &headers)?;
    resp.write_all(html.as_bytes())?;
    Ok(())
}

pub(super) fn send_redirect<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    location: &str,
) -> Result<(), C::Error> {
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Location", location),
        ("Content-Type", "text/html"),
        ("Cache-Control", "no-store"),
    ];
    // iOS requires a non-empty body to trigger captive portal detection.
    // Do NOT include the word "Success" — iOS treats it as a connectivity check pass.
    let body = format!(
        "<html><body>Redirecting to <a href=\"{loc}\">setup page</a></body></html>",
        loc = location
    );
    let mut resp = req.into_response(302, Some("Found"), &headers)?;
    resp.write_all(body.as_bytes())?;
    Ok(())
}

pub(super) fn send_cors_preflight<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
) -> Result<(), C::Error> {
    let headers = [
        ("Server", "miniDSP-Open"),
        (
            "Access-Control-Allow-Methods",
            "GET, POST, PUT, DELETE, PATCH, OPTIONS",
        ),
        ("Access-Control-Max-Age", "86400"),
    ];
    let mut resp = req.into_response(204, None, &headers)?;
    resp.write_all(b"")?;
    Ok(())
}

pub(super) fn send_empty_200<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
) -> Result<(), C::Error> {
    let headers = [("Server", "miniDSP-Open")];
    let mut resp = req.into_response(200, None, &headers)?;
    resp.write_all(b"")?;
    Ok(())
}

pub fn send_error<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    status: u16,
    message: &str,
) -> Result<(), C::Error> {
    let body = serde_json::to_string(&json!({ "error": message }))
        .unwrap_or_else(|_| r#"{"error":"internal error"}"#.to_string());
    send_json(req, status, &body)
}

/// Build the GET status JSON — uses StatusSummary's Serialize for correct f32 precision
/// and skip_serializing_if on dirac (omitted for non-Dirac devices).
pub(super) fn status_json(status: &StatusSummary) -> String {
    serde_json::to_string(status).unwrap_or_default()
}

pub(super) fn device_status_json(dev: &DeviceState, status: &StatusSummary) -> String {
    serde_json::to_string(&DeviceStatus {
        status,
        dsp: dev.profile().dsp_info(),
    })
    .unwrap_or_default()
}

/// Build the POST response JSON — flat object with dirac:null included (per compat contract).
/// Note: POST responses must include dirac:null for non-Dirac devices, which differs from
/// GET responses that omit the field. This is why we can't use StatusSummary's Serialize here.
pub(super) fn master_status_json(status: &StatusSummary) -> String {
    // Build JSON manually to preserve f32 precision (not f64 via json!())
    // and include dirac as null when absent
    let mut map = serde_json::Map::new();
    map.insert("preset".into(), serde_json::json!(status.master.preset));
    map.insert(
        "source".into(),
        serde_json::Value::String(status.master.source.clone()),
    );
    map.insert(
        "volume".into(),
        serde_json::to_value(status.master.volume).unwrap_or_default(),
    );
    map.insert("mute".into(), serde_json::json!(status.master.mute));
    map.insert(
        "dirac".into(),
        match status.master.dirac {
            Some(d) => serde_json::json!(d),
            None => serde_json::Value::Null,
        },
    );
    serde_json::to_string(&map).unwrap_or_default()
}
