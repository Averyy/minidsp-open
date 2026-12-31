use super::*;

pub(super) type NativeHttpHandler =
    unsafe extern "C" fn(*mut esp_idf_svc::sys::httpd_req_t) -> esp_idf_svc::sys::esp_err_t;

pub(super) static NATIVE_HTTP_HANDLER: std::sync::OnceLock<NativeHttpHandler> =
    std::sync::OnceLock::new();

pub(super) unsafe fn request_header(
    req: *mut esp_idf_svc::sys::httpd_req_t,
    name: &std::ffi::CStr,
) -> Result<Option<std::ffi::CString>, ()> {
    use esp_idf_svc::sys::*;
    let len = httpd_req_get_hdr_value_len(req, name.as_ptr());
    let mut value = vec![0u8; len + 1];
    let result =
        httpd_req_get_hdr_value_str(req, name.as_ptr(), value.as_mut_ptr().cast(), value.len());
    if result == ESP_ERR_NOT_FOUND {
        return Ok(None);
    }
    if result != ESP_OK {
        return Err(());
    }
    std::ffi::CString::from_vec_with_nul(value)
        .map(Some)
        .map_err(|_| ())
}

pub(super) unsafe fn request_origin_allowed(req: *mut esp_idf_svc::sys::httpd_req_t) -> bool {
    let Ok(origin) = request_header(req, c"Origin") else {
        return false;
    };
    let Ok(host) = request_header(req, c"Host") else {
        return false;
    };
    minidsp_protocol::http_origin::origin_allowed(
        origin.as_ref().map(|v| v.to_str().unwrap_or("")),
        host.as_ref().and_then(|v| v.to_str().ok()),
        None,
    )
}

pub(super) unsafe fn reject_origin(
    req: *mut esp_idf_svc::sys::httpd_req_t,
) -> esp_idf_svc::sys::esp_err_t {
    use esp_idf_svc::sys::*;
    httpd_resp_set_status(req, c"403 Forbidden".as_ptr());
    httpd_resp_set_type(req, c"application/json".as_ptr());
    let body = br#"{"error":"origin not allowed"}"#;
    httpd_resp_send(req, body.as_ptr().cast(), body.len() as isize);
    // Close rejected requests rather than trying to drain an untrusted body.
    ESP_FAIL
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) unsafe extern "C" fn ws_check_origin(
    req: *mut esp_idf_svc::sys::httpd_req_t,
) -> esp_idf_svc::sys::esp_err_t {
    if !request_origin_allowed(req) {
        reject_origin(req)
    } else if crate::auth::gate(req, true).is_ok() {
        if ws_is_upgrade(req) {
            bound_ws_sends(req);
        }
        esp_idf_svc::sys::ESP_OK
    } else {
        // The gate already sent its 401/429; any non-OK result stops IDF
        // from sending the 101 handshake after it.
        esp_idf_svc::sys::ESP_FAIL
    }
}

pub(super) unsafe fn set_socket_timeout(socket: i32, option: u32, seconds: u32) {
    use esp_idf_svc::sys::*;
    let timeout = timeval {
        tv_sec: seconds as _,
        tv_usec: 0,
    };
    lwip_setsockopt(
        socket,
        SOL_SOCKET as _,
        option as _,
        (&timeout as *const timeval).cast(),
        std::mem::size_of::<timeval>() as _,
    );
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) const WS_SEND_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(esp_idf_httpd_ws_support)]
pub(super) unsafe fn bound_ws_sends(req: *mut esp_idf_svc::sys::httpd_req_t) {
    use esp_idf_svc::sys::*;
    let socket = httpd_req_to_sockfd(req);
    send_without_delay(socket);
    set_socket_timeout(socket, SO_SNDTIMEO, WS_SEND_TIMEOUT.as_secs() as u32);
    httpd_sess_set_send_override((*req).handle, socket, Some(send_whole));
}

/// httpd's WebSocket framing calls send once and takes a partial write for
/// success, which a send timeout makes possible.
#[cfg(esp_idf_httpd_ws_support)]
pub(super) unsafe extern "C" fn send_whole(
    _server: esp_idf_svc::sys::httpd_handle_t,
    socket: core::ffi::c_int,
    buf: *const core::ffi::c_char,
    len: usize,
    flags: core::ffi::c_int,
) -> core::ffi::c_int {
    use esp_idf_svc::sys::*;
    let started = Instant::now();
    let mut sent = 0;
    while sent < len {
        let count = lwip_send(socket, buf.add(sent).cast(), len - sent, flags);
        if count < 0 || started.elapsed() >= WS_SEND_TIMEOUT * 2 {
            return HTTPD_SOCK_ERR_FAIL;
        }
        sent += count as usize;
    }
    len as core::ffi::c_int
}

/// Runs before every HTTP handler, including simple text/form mutations.
/// Header storage stays alive until the blocking handler has sent its response.
pub(super) unsafe extern "C" fn origin_checked_handler(
    req: *mut esp_idf_svc::sys::httpd_req_t,
) -> esp_idf_svc::sys::esp_err_t {
    use esp_idf_svc::sys::*;
    #[cfg(esp_idf_httpd_ws_support)]
    if httpd_ws_get_fd_info((*req).handle, httpd_req_to_sockfd(req))
        == httpd_ws_client_info_t_HTTPD_WS_CLIENT_WEBSOCKET
    {
        if !crate::auth::websocket_allowed(httpd_req_to_sockfd(req)) {
            httpd_sess_trigger_close((*req).handle, httpd_req_to_sockfd(req));
            return ESP_FAIL;
        }
        return NATIVE_HTTP_HANDLER
            .get()
            .map_or(ESP_FAIL, |handler| handler(req));
    }
    let is_last = asked_to_close(req);
    match answer(req) {
        Some(status) => finish(req, status, is_last),
        None => ESP_OK,
    }
}

/// None if another task answers.
unsafe fn answer(req: *mut esp_idf_svc::sys::httpd_req_t) -> Option<esp_idf_svc::sys::esp_err_t> {
    use esp_idf_svc::sys::*;
    let allowed = request_origin_allowed(req);
    let protected = [
        http_method_HTTP_POST,
        http_method_HTTP_PUT,
        http_method_HTTP_PATCH,
        http_method_HTTP_DELETE,
        http_method_HTTP_OPTIONS,
    ]
    .contains(&((*req).method as u32));
    if protected && !allowed {
        return Some(reject_origin(req));
    }
    let origin = if allowed {
        request_header(req, c"Origin").ok().flatten()
    } else {
        None
    };
    let preflight_headers = if (*req).method as u32 == http_method_HTTP_OPTIONS {
        request_header(req, c"Access-Control-Request-Headers")
            .ok()
            .flatten()
    } else {
        None
    };
    httpd_resp_set_hdr(
        req,
        c"Vary".as_ptr(),
        c"Origin, Access-Control-Request-Headers".as_ptr(),
    );
    if let Some(origin) = &origin {
        httpd_resp_set_hdr(
            req,
            c"Access-Control-Allow-Origin".as_ptr(),
            origin.as_ptr(),
        );
        if let Some(headers) = &preflight_headers {
            httpd_resp_set_hdr(
                req,
                c"Access-Control-Allow-Headers".as_ptr(),
                headers.as_ptr(),
            );
        }
    }
    // httpd reads a chunked body as empty and then parses the chunks as the
    // next request.
    if httpd_req_get_hdr_value_len(req, c"Transfer-Encoding".as_ptr()) > 0 {
        httpd_resp_set_status(req, c"411 Length Required".as_ptr());
        httpd_resp_set_type(req, c"application/json".as_ptr());
        let body = br#"{"error":"Content-Length required"}"#;
        httpd_resp_send(req, body.as_ptr().cast(), body.len() as isize);
        return Some(ESP_FAIL);
    }
    // After the CORS headers, so allowed cross-origin pages can read 401, 429
    // and login replies.
    if let Err(result) = crate::auth::gate(req, false) {
        return Some(result);
    }
    if let Some(result) = crate::auth::route(req) {
        return Some(result);
    }
    let uri = core::ffi::CStr::from_ptr((*req).uri.as_ptr())
        .to_str()
        .unwrap_or_default();
    let path = uri.split('?').next().unwrap_or_default();
    let mut headers = [origin, preflight_headers];
    if (*req).method as u32 == http_method_HTTP_GET {
        if let Some(()) = send_large_file_apart(req, path, &mut headers) {
            return None;
        }
    }
    let method = (*req).method as u32;
    if let Some(kind) = worker::route_kind(method, path) {
        return worker::submit(req, kind, &mut headers);
    }
    if worker::is_device_read(method, path) && !ws_is_upgrade(req) {
        return worker::submit_read(req, &mut headers);
    }
    Some(native_handler(req))
}

pub(super) unsafe fn native_handler(
    req: *mut esp_idf_svc::sys::httpd_req_t,
) -> esp_idf_svc::sys::esp_err_t {
    gathering(req, || {
        NATIVE_HTTP_HANDLER
            .get()
            .map_or(esp_idf_svc::sys::ESP_FAIL, |handler| handler(req))
    })
}

/// Adapt svc's single request trampoline, preserving its user context and
/// IDF 6's post-handshake callback. The pre-handshake check rejects upgrades
/// before IDF sends 101; checking only the New event would be too late.
#[no_mangle]
pub(super) unsafe extern "C" fn __wrap_httpd_register_uri_handler(
    handle: esp_idf_svc::sys::httpd_handle_t,
    registration: *const esp_idf_svc::sys::httpd_uri_t,
) -> esp_idf_svc::sys::esp_err_t {
    extern "C" {
        fn __real_httpd_register_uri_handler(
            handle: esp_idf_svc::sys::httpd_handle_t,
            registration: *const esp_idf_svc::sys::httpd_uri_t,
        ) -> esp_idf_svc::sys::esp_err_t;
    }
    if registration.is_null() {
        return __real_httpd_register_uri_handler(handle, registration);
    }
    let mut adapted = *registration;
    let Some(handler) = adapted.handler else {
        return esp_idf_svc::sys::ESP_FAIL;
    };
    let original = NATIVE_HTTP_HANDLER.get_or_init(|| handler);
    if *original as usize != handler as usize {
        return esp_idf_svc::sys::ESP_FAIL;
    }
    adapted.handler = Some(origin_checked_handler);
    #[cfg(esp_idf_httpd_ws_support)]
    if adapted.is_websocket {
        adapted.ws_pre_handshake_cb = Some(ws_check_origin);
        if adapted.ws_post_handshake_cb.is_none() {
            adapted.ws_post_handshake_cb = Some(handler);
        }
    }
    __real_httpd_register_uri_handler(handle, &adapted)
}
