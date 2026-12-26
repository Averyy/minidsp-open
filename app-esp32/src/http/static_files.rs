use super::*;

pub(super) fn register_asset_routes(
    server: &mut EspHttpServer<'static>,
    nvs: &EspDefaultNvsPartition,
) -> Result<(), esp_idf_svc::sys::EspError> {
    server.fn_handler("/ezbeq-shim.js", Method::Get, |req| {
        let prefix = if crate::auth::protected() {
            AUTH_UI_JS
        } else {
            ""
        };
        let path = crate::storage::full_path("ui/ezbeq-shim.js");
        if std::path::Path::new(&path).exists() {
            send_static_file_with_prefix(req, &path, prefix.as_bytes())
        } else if prefix.is_empty() {
            send_javascript(req, EZBEQ_SHIM_JS)
        } else {
            send_javascript(req, &format!("{prefix}\n{EZBEQ_SHIM_JS}"))
        }
    })?;

    // GET /database.json — same-origin browser catalogue for the hosted ezBEQ UI.
    // Newer bundles store a gzipped metadata snapshot locally so fresh browsers
    // do not depend on the upstream site being reachable. Older bundles fall
    // back to the proxy path below.
    {
        let nvs_catalogue = nvs.clone();
        server.fn_handler("/database.json", Method::Get, move |req| {
            let local_catalogue = crate::storage::full_path("database.json.gz");
            if std::path::Path::new(&local_catalogue).exists() {
                send_catalogue(req, &local_catalogue)
            } else {
                proxy_catalogue_file(req, &nvs_catalogue, "database.json", "application/json")
            }
        })?;
    }
    Ok(())
}

pub(super) fn register_ui_root(
    server: &mut EspHttpServer<'static>,
    nvs: &EspDefaultNvsPartition,
) -> Result<(), esp_idf_svc::sys::EspError> {
    let nvs_root = nvs.clone();
    server.fn_handler("/", Method::Get, move |req| {
        // Serve ezBEQ UI index.html if available, otherwise redirect to API
        let index = crate::storage::full_path("ui/index.html");
        if std::path::Path::new(&index).exists() {
            send_static_file(req, &index)
        } else {
            let started = crate::updater::trigger_background_refresh(
                nvs_root.clone(),
                "ui/index.html missing",
            );
            let body = if started {
                r#"{"status":"initializing","error":"ui not ready; refresh started"}"#
            } else {
                r#"{"status":"initializing","error":"ui not ready"}"#
            };
            send_json(req, 503, body)
        }
    })?;
    Ok(())
}

pub(super) fn register_ui_fallback(
    server: &mut EspHttpServer<'static>,
    nvs: &EspDefaultNvsPartition,
) -> Result<(), esp_idf_svc::sys::EspError> {
    let nvs_static = nvs.clone();
    server.fn_handler("/*", Method::Get, move |req| {
        let uri = req.uri();
        // Strip query string for file path lookup
        let path = uri.split('?').next().unwrap_or(uri);
        let relative = path.trim_start_matches('/');

        // Never serve HTML for API paths — return 404 JSON instead
        if path.starts_with("/api/") || path.starts_with("/devices") || path.starts_with("/debug") {
            return send_json(req, 404, r#"{"error":"not found"}"#);
        }

        // Path traversal protection: reject ".." in any encoding
        if path.contains("..")
            || path.contains("%2e")
            || path.contains("%2E")
            || path.contains('\0')
            || path.contains("%00")
        {
            return send_json(req, 400, r#"{"error":"bad path"}"#);
        }

        if !relative.is_empty() {
            let storage_path = crate::storage::full_path(relative);
            if std::path::Path::new(&storage_path).is_file() {
                return send_static_file(req, &storage_path);
            }
        }

        let file_path = crate::storage::full_path(&format!("ui{path}"));

        if std::path::Path::new(&file_path).is_file() {
            send_static_file(req, &file_path)
        } else if relative.contains('.') {
            send_json(req, 404, r#"{"error":"not found"}"#)
        } else {
            // SPA fallback: serve index.html for client-side routing
            let index = crate::storage::full_path("ui/index.html");
            if std::path::Path::new(&index).exists() {
                send_static_file(req, &index)
            } else {
                let started = crate::updater::trigger_background_refresh(
                    nvs_static.clone(),
                    "ui asset missing",
                );
                let body = if started {
                    r#"{"status":"initializing","error":"ui assets missing; refresh started"}"#
                } else {
                    r#"{"status":"initializing","error":"ui assets missing"}"#
                };
                send_json(req, 503, body)
            }
        }
    })?;
    Ok(())
}

pub(super) const FILE_CHUNK_BYTES: usize = 8 * 1024;

pub(super) const EZBEQ_SHIM_JS: &str = include_str!("../../static/ezbeq-shim.js");

/// Prepended to the board UI shim while password protection is on.
pub(super) const AUTH_UI_JS: &str = include_str!("../../static/auth-ui.js");

pub(super) fn send_catalogue(
    req: Request<&mut ServerConnection<'_>>,
    path: &str,
) -> Result<(), EspIOError> {
    let Ok(mut file) = std::fs::File::open(path) else {
        return send_json(req, 404, r#"{"error":"not found"}"#);
    };
    // A gzip file ends with the CRC and length of its content.
    let mut trailer = [0u8; 8];
    let read = file
        .seek(std::io::SeekFrom::End(-8))
        .and_then(|_| file.read_exact(&mut trailer))
        .and_then(|()| file.rewind());
    if let Err(e) = read {
        warn!("catalogue read failed for {path}: {e}");
        return send_error(req, 500, "catalogue unreadable");
    }
    let etag = format!("\"{:016x}\"", u64::from_le_bytes(trailer));
    if req.header("If-None-Match") == Some(etag.as_str()) {
        let headers = [("ETag", etag.as_str()), ("Cache-Control", "no-cache")];
        req.into_response(304, Some("Not Modified"), &headers)?;
        return Ok(());
    }
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Content-Type", "application/json"),
        ("Content-Encoding", "gzip"),
        ("Cache-Control", "no-cache"),
        ("ETag", etag.as_str()),
    ];
    send_file(req, file, path, &headers, b"")
}

pub(super) fn abort_response(socket: i32) {
    unsafe { esp_idf_svc::sys::lwip_shutdown(socket, esp_idf_svc::sys::SHUT_RDWR as i32) };
}

pub(super) fn socket_of(req: &mut Request<&mut ServerConnection<'_>>) -> i32 {
    unsafe { esp_idf_svc::sys::httpd_req_to_sockfd(req.connection().handle()) }
}

pub(super) fn send_file(
    mut req: Request<&mut ServerConnection<'_>>,
    mut file: std::fs::File,
    path: &str,
    headers: &[(&str, &str)],
    prefix: &[u8],
) -> Result<(), EspIOError> {
    let socket = socket_of(&mut req);
    let mut resp = req.into_response(200, None, headers)?;
    if !prefix.is_empty() {
        resp.write_all(prefix)?;
        resp.write_all(b"\n")?;
    }
    let mut buf = vec![0u8; FILE_CHUNK_BYTES];
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) => {
                warn!("file read failed for {path}: {err}");
                abort_response(socket);
                break;
            }
        };
        if let Err(err) = resp.write_all(&buf[..n]) {
            warn!("file write failed for {path}: {err}");
            break;
        }
    }
    Ok(())
}

/// Serve a static file from LittleFS with correct Content-Type.
pub(super) fn send_static_file(
    req: Request<&mut ServerConnection<'_>>,
    path: &str,
) -> Result<(), EspIOError> {
    send_static_file_with_prefix(req, path, b"")
}

pub(super) fn send_static_file_with_prefix(
    req: Request<&mut ServerConnection<'_>>,
    path: &str,
    prefix: &[u8],
) -> Result<(), EspIOError> {
    // Open file BEFORE sending 200 — if it fails, return 404
    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return send_json(req, 404, r#"{"error":"not found"}"#);
        }
    };
    let content_type = match path.rsplit('.').next() {
        Some("html") => "text/html",
        Some("js") => "application/javascript",
        Some("css") => "text/css",
        Some("json") => "application/json",
        Some("txt") => "text/plain; charset=utf-8",
        Some("webmanifest") => "application/manifest+json",
        Some("xml") => "application/xml",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("map") => "application/json",
        _ => "application/octet-stream",
    };
    let cache_control = if path.ends_with("index.html")
        || path.ends_with("ezbeq-shim.js")
        || path.ends_with("version.txt")
    {
        "no-store"
    } else if path.contains("/ui/assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Content-Type", content_type),
        ("Cache-Control", cache_control),
    ];
    send_file(req, file, path, &headers, prefix)
}

pub(super) fn proxy_catalogue_file(
    mut req: Request<&mut ServerConnection<'_>>,
    nvs: &EspDefaultNvsPartition,
    relative_path: &str,
    content_type: &str,
) -> Result<(), EspIOError> {
    let base_url = crate::updater::base_url(nvs);
    let url = format!("{base_url}/{relative_path}");
    let config = HttpClientConfiguration {
        buffer_size: Some(4096),
        timeout: Some(Duration::from_secs(120)),
        crt_bundle_attach: Some(esp_idf_svc::sys::esp_crt_bundle_attach),
        ..Default::default()
    };
    let mut conn = match EspHttpConnection::new(&config) {
        Ok(conn) => conn,
        Err(e) => {
            warn!("catalogue proxy: failed to create client for {url}: {e}");
            return send_error(req, 502, "catalogue proxy unavailable");
        }
    };
    if let Err(e) = conn.initiate_request(Method::Get, &url, &[]) {
        warn!("catalogue proxy: request start failed for {url}: {e}");
        return send_error(req, 502, "catalogue proxy request failed");
    }
    if let Err(e) = conn.initiate_response() {
        warn!("catalogue proxy: response start failed for {url}: {e}");
        return send_error(req, 502, "catalogue proxy response failed");
    }

    let status = conn.status();
    if status != 200 {
        warn!("catalogue proxy: upstream {url} returned HTTP {status}");
        return send_error(req, 502, &format!("catalogue upstream HTTP {status}"));
    }
    let expected_len = conn
        .header("Content-Length")
        .and_then(|len| len.parse::<usize>().ok());
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Content-Type", content_type),
        ("Cache-Control", "no-store"),
    ];
    let socket = socket_of(&mut req);
    let mut resp = req.into_response(200, None, &headers)?;
    let mut buf = vec![0u8; FILE_CHUNK_BYTES];
    let mut total_sent = 0usize;
    loop {
        let n = match conn.read(&mut buf) {
            Ok(0) => {
                if expected_len.is_some_and(|len| total_sent < len) {
                    abort_response(socket);
                }
                break;
            }
            Ok(n) => n,
            Err(e) => {
                warn!("catalogue proxy: upstream read failed for {url}: {e}");
                abort_response(socket);
                break;
            }
        };
        total_sent = total_sent.saturating_add(n);
        if let Err(e) = resp.write_all(&buf[..n]) {
            warn!("catalogue proxy: downstream write failed for {url}: {e}");
            break;
        }
        if expected_len.is_some_and(|len| total_sent >= len) {
            break;
        }
    }
    Ok(())
}
