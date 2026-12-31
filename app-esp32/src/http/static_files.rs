use super::*;
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(super) fn register_asset_routes(
    server: &mut EspHttpServer<'static>,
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

    #[allow(clippy::redundant_closure)]
    server.fn_handler("/database.json", Method::Get, |req| send_catalogue(req))?;
    Ok(())
}

pub(super) fn register_ui_root(
    server: &mut EspHttpServer<'static>,
) -> Result<(), esp_idf_svc::sys::EspError> {
    server.fn_handler("/", Method::Get, |req| {
        // Serve ezBEQ UI index.html if available, otherwise redirect to API
        let index = crate::storage::full_path("ui/index.html");
        if std::path::Path::new(&index).exists() {
            send_static_file(req, &index)
        } else {
            let started = crate::updater::trigger_background_refresh("ui/index.html missing");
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
) -> Result<(), esp_idf_svc::sys::EspError> {
    server.fn_handler("/*", Method::Get, |req| {
        let uri = req.uri();
        // Strip query string for file path lookup
        let path = uri.split('?').next().unwrap_or(uri);

        // Never serve HTML for API paths — return 404 JSON instead
        if path.starts_with("/api/") || path.starts_with("/devices") || path.starts_with("/debug") {
            return send_json(req, 404, r#"{"error":"not found"}"#);
        }
        if escapes_storage(path) {
            return send_json(req, 400, r#"{"error":"bad path"}"#);
        }

        if let Some(file_path) = stored_file(path) {
            send_static_file(req, &file_path)
        } else if path.trim_start_matches('/').contains('.') {
            send_json(req, 404, r#"{"error":"not found"}"#)
        } else {
            // SPA fallback: serve index.html for client-side routing
            let index = crate::storage::full_path("ui/index.html");
            if std::path::Path::new(&index).exists() {
                send_static_file(req, &index)
            } else {
                let started = crate::updater::trigger_background_refresh("ui asset missing");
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

fn escapes_storage(path: &str) -> bool {
    ["..", "%2e", "%2E", "\0", "%00"]
        .iter()
        .any(|part| path.contains(part))
}

fn stored_file(path: &str) -> Option<String> {
    let relative = path.trim_start_matches('/');
    if relative.is_empty() || escapes_storage(path) {
        return None;
    }
    [relative.to_string(), format!("ui{path}")]
        .iter()
        .map(|name| crate::storage::full_path(name))
        .find(|file| std::path::Path::new(file).is_file())
}

pub(super) const FILE_CHUNK_BYTES: usize = 8 * 1024;

pub(super) const EZBEQ_SHIM_JS: &str = include_str!("../../static/ezbeq-shim.js");

/// Prepended to the board UI shim while password protection is on.
pub(super) const AUTH_UI_JS: &str = include_str!("../../static/auth-ui.js");

fn catalogue_etag(file: &mut std::fs::File) -> std::io::Result<String> {
    let mut trailer = [0u8; 8];
    file.seek(std::io::SeekFrom::End(-8))?;
    file.read_exact(&mut trailer)?;
    file.rewind()?;
    Ok(format!("\"{:016x}\"", u64::from_le_bytes(trailer)))
}

pub(super) fn send_catalogue(req: Request<&mut ServerConnection<'_>>) -> Result<(), EspIOError> {
    let path = crate::storage::full_path("database.json.gz");
    let Ok(mut file) = std::fs::File::open(&path) else {
        crate::updater::trigger_background_refresh("film list missing");
        return send_error(req, 503, "the film list is being updated");
    };
    let etag = match catalogue_etag(&mut file) {
        Ok(etag) => etag,
        Err(e) => {
            warn!("catalogue read failed for {path}: {e}");
            return send_error(req, 500, "catalogue unreadable");
        }
    };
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
    send_file(req, file, &path, &headers, b"")
}

static SENDER: Worker = Worker::new(c"http_send", "http_send", 6 * 1024);
const APART_FROM_BYTES: usize = 64 * 1024;
const APART_MAX_BYTES: usize = 4 * 1024 * 1024;
static APART_BYTES: AtomicUsize = AtomicUsize::new(0);

struct Download {
    request: *mut esp_idf_svc::sys::httpd_req_t,
    body: Vec<u8>,
    content_type: &'static CStr,
    cache_control: &'static CStr,
    etag: Option<CString>,
    _headers_httpd_points_to: [Option<CString>; 2],
}

unsafe impl Send for Download {}

impl Drop for Download {
    fn drop(&mut self) {
        APART_BYTES.fetch_sub(self.body.len(), Ordering::Relaxed);
    }
}

impl Download {
    unsafe fn send(self) {
        use esp_idf_svc::sys::*;
        let req = self.request;
        let is_last = asked_to_close(req);
        httpd_resp_set_type(req, self.content_type.as_ptr());
        httpd_resp_set_hdr(req, c"Server".as_ptr(), c"miniDSP-Open".as_ptr());
        httpd_resp_set_hdr(req, c"Cache-Control".as_ptr(), self.cache_control.as_ptr());
        if let Some(etag) = &self.etag {
            httpd_resp_set_hdr(req, c"Content-Encoding".as_ptr(), c"gzip".as_ptr());
            httpd_resp_set_hdr(req, c"ETag".as_ptr(), etag.as_ptr());
        }
        let cut_off =
            httpd_resp_send(req, self.body.as_ptr().cast(), self.body.len() as isize) != ESP_OK;
        if cut_off {
            warn!("a download of {} bytes was cut off", self.body.len());
        }
        let is_read = !cut_off && read_rest(req, DRAIN_DEADLINE);
        hand_back(req, is_last || !is_read);
    }
}

pub(super) unsafe fn send_large_file_apart(
    req: *mut esp_idf_svc::sys::httpd_req_t,
    path: &str,
    headers: &mut [Option<CString>; 2],
) -> Option<()> {
    use esp_idf_svc::sys::*;
    let catalogue = path == "/database.json";
    let file_path = if catalogue {
        crate::storage::full_path("database.json.gz")
    } else if path.contains('.') {
        stored_file(path)?
    } else {
        return None;
    };
    let size = std::fs::metadata(&file_path).ok()?.len() as usize;
    if size < APART_FROM_BYTES {
        return None;
    }
    let mut file = std::fs::File::open(&file_path).ok()?;
    let mut etag = None;
    if catalogue {
        let current = CString::new(catalogue_etag(&mut file).ok()?).ok()?;
        if request_header(req, c"If-None-Match")
            .ok()
            .flatten()
            .as_ref()
            == Some(&current)
        {
            return None;
        }
        etag = Some(current);
    }
    if APART_BYTES.load(Ordering::Relaxed) + size > APART_MAX_BYTES {
        return None;
    }
    let mut body = Vec::new();
    body.try_reserve_exact(size).ok()?;
    body.resize(size, 0);
    file.read_exact(&mut body).ok()?;
    let sender = SENDER.start();
    let sender = sender.inspect_err(|e| warn!("file sender not started: {e}"));
    let sender = sender.ok()?;
    let mut request = core::ptr::null_mut();
    if httpd_req_async_handler_begin(req, &mut request) != ESP_OK {
        return None;
    }
    APART_BYTES.fetch_add(size, Ordering::Relaxed);
    let (content_type, cache_control) = if catalogue {
        (c"application/json", c"no-cache")
    } else {
        file_headers(&file_path)
    };
    let download = Download {
        request,
        body,
        content_type,
        cache_control,
        etag,
        _headers_httpd_points_to: std::mem::take(headers),
    };
    sender.push(Box::new(move || unsafe { download.send() }));
    Some(())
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

fn file_headers(path: &str) -> (&'static CStr, &'static CStr) {
    let content_type = match path.rsplit('.').next() {
        Some("html") => c"text/html",
        Some("js") => c"application/javascript",
        Some("css") => c"text/css",
        Some("json") => c"application/json",
        Some("txt") => c"text/plain; charset=utf-8",
        Some("webmanifest") => c"application/manifest+json",
        Some("xml") => c"application/xml",
        Some("png") => c"image/png",
        Some("svg") => c"image/svg+xml",
        Some("ico") => c"image/x-icon",
        Some("woff2") => c"font/woff2",
        Some("woff") => c"font/woff",
        Some("ttf") => c"font/ttf",
        Some("map") => c"application/json",
        _ => c"application/octet-stream",
    };
    let cache_control = if path.ends_with("index.html")
        || path.ends_with("ezbeq-shim.js")
        || path.ends_with("version.txt")
    {
        c"no-store"
    } else if path.contains("/ui/assets/") {
        c"public, max-age=31536000, immutable"
    } else {
        c"public, max-age=3600"
    };
    (content_type, cache_control)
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
    let (content_type, cache_control) = file_headers(path);
    let headers = [
        ("Server", "miniDSP-Open"),
        ("Content-Type", content_type.to_str().unwrap_or_default()),
        ("Cache-Control", cache_control.to_str().unwrap_or_default()),
    ];
    send_file(req, file, path, &headers, prefix)
}
