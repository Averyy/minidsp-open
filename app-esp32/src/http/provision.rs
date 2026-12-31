use super::*;

const SETUP_HTML: &str = include_str!("../../static/setup.html");
const SETUP_SAVED_HTML: &str = include_str!("../../static/setup-saved.html");
const SETUP_ERROR_HTML: &str = include_str!("../../static/setup-error.html");

pub(super) fn register_setup_routes(
    server: &mut EspHttpServer<'static>,
    state: &SharedDeviceState,
    nvs: &EspDefaultNvsPartition,
) -> Result<(), esp_idf_svc::sys::EspError> {
    server.fn_handler("/", Method::Get, |req| {
        info!("serving provisioning page");
        let page = setup_page(
            SETUP_HTML,
            &crate::wifi::networks(),
            crate::wifi::not_joined().as_ref(),
            crate::auth::protected(),
        );
        send_html(req, &page)
    })?;
    // POST /api/wifi/connect — WiFi provisioning form handler
    let nvs_wifi = nvs.clone();
    let st = state.clone();
    server.fn_handler("/api/wifi/connect", Method::Post, move |mut req| {
        let body_bytes = match read_request_body(&mut req, 1024) {
            Ok(b) => b,
            Err((_, message)) => return send_provision_error(req, message),
        };
        let body = std::str::from_utf8(&body_bytes).unwrap_or("");

        // Parse form-encoded body: ssid=...&password=...
        let mut ssid = String::new();
        let mut password = String::new();
        let mut board_password = String::new();
        for pair in body.split('&') {
            if let Some((key, value)) = pair.split_once('=') {
                let decoded = urldecode(value);
                match key {
                    "ssid" => ssid = decoded,
                    "password" => password = decoded,
                    "board_password" => board_password = decoded,
                    _ => {}
                }
            }
        }

        if let Some(message) = crate::service_input::wifi_credentials_error(&ssid, &password) {
            return send_provision_error(req, message);
        }

        // A protected board can only change its password through /settings/password.
        if !crate::auth::protected() && !board_password.is_empty() {
            if let Err(e) = crate::auth::set_password(Some(&board_password)) {
                return send_provision_error(req, &e);
            }
        }
        // Save credentials to NVS (partition passed from main — not ::take())
        if let Err(e) = crate::wifi::save_credentials(&nvs_wifi, &ssid, &password) {
            return send_provision_error(req, &format!("Save failed: {e}"));
        }

        let serial = get_device(&st).map(|dev| dev.serial());
        send_html(req, &setup_saved_page(SETUP_SAVED_HTML, serial))?;
        crate::ota::schedule_reboot();
        Ok(())
    })?;
    Ok(())
}

pub(super) fn register_portal_redirect(
    server: &mut EspHttpServer<'static>,
    ap_ip: Option<std::net::Ipv4Addr>,
) -> Result<(), esp_idf_svc::sys::EspError> {
    let Some(ip) = ap_ip else {
        return Ok(());
    };
    let portal_url = format!("http://{ip}/");
    server.fn_handler("/*", Method::Get, move |req| {
        let uri = req.uri().to_string();
        info!("captive portal redirect: {uri} → {portal_url}");
        send_redirect(req, &portal_url)
    })?;
    Ok(())
}

pub(super) fn send_provision_error<C: esp_idf_svc::http::server::Connection>(
    req: esp_idf_svc::http::server::Request<C>,
    message: &str,
) -> Result<(), C::Error> {
    let headers = [("Server", "miniDSP-Open"), ("Content-Type", "text/html")];
    let mut resp = req.into_response(400, None, &headers)?;
    resp.write_all(setup_error_page(SETUP_ERROR_HTML, message).as_bytes())?;
    Ok(())
}

/// Simple percent-decoding for form values.
pub(super) fn urldecode(s: &str) -> String {
    // Decode to bytes first: a non-ASCII SSID or password arrives as several
    // %XX escapes that together form one UTF-8 character.
    let bytes = s.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => decoded.push(b' '),
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .filter(|pair| pair.iter().all(u8::is_ascii_hexdigit))
                    .and_then(|pair| std::str::from_utf8(pair).ok())
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok());
                match hex {
                    Some(byte) => {
                        decoded.push(byte);
                        i += 2;
                    }
                    // Not an escape; keep the '%' literally.
                    None => decoded.push(b'%'),
                }
            }
            byte => decoded.push(byte),
        }
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
