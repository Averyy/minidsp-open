use super::*;

pub(super) const WS_COMPAT_THREAD_STACK_BYTES: usize = 8 * 1024;

pub(super) const EZBEQ_LEVELS_THREAD_STACK_BYTES: usize = 12 * 1024;

pub(super) static WS_COMPAT_WORKER: Worker =
    Worker::new(c"ws_compat", "ws_compat", WS_COMPAT_THREAD_STACK_BYTES);

pub(super) static EZBEQ_LEVELS_WORKER: Worker =
    Worker::new(c"beq_lvl", "beq_lvl", EZBEQ_LEVELS_THREAD_STACK_BYTES);

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn register_ws_routes(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    use esp_idf_svc::http::server::ws::EspHttpWsConnection;
    use esp_idf_svc::ws::FrameType;
    use std::sync::atomic::{AtomicBool, Ordering};

    // -- Compat endpoint: /devices/0 (regular GET + WebSocket state/levels polling) --
    // ezBEQ and ecosystem clients connect here with ?levels=true&poll=true
    {
        let clients: Arc<Mutex<Vec<CompatClient>>> = Arc::new(Mutex::new(Vec::new()));
        let running = Arc::new(AtomicBool::new(false));

        let st = state.clone();
        let audio = audio_state.clone();

        server.ws_handler("/devices/0", None, move |ws| {
            if ws.is_new() {
                // Extract the raw request pointer for header inspection and HTTP response
                let raw_req = match ws {
                    EspHttpWsConnection::New(_, req) => *req,
                    _ => return Ok::<(), esp_idf_svc::sys::EspError>(()),
                };

                // Detect WebSocket upgrade vs regular GET by checking for WS handshake header.
                // ESP-IDF httpd calls our handler for BOTH — with handshake (WS) or without (GET).
                if !unsafe { ws_is_upgrade(raw_req) } {
                    // Regular GET — send JSON status response via raw httpd API
                    let (status, json) = if audio.is_playing() {
                        (409, playback_busy_json())
                    } else {
                        match get_device(&st) {
                            Some(dev) => {
                                if let Some(_op) = dev.begin_operation_with_wait(OPERATION_WAIT) {
                                    match dev.get_status_summary() {
                                        Ok(s) => (200, device_status_json(&dev, &s)),
                                        Err(e) => (
                                            500,
                                            format!(
                                                r#"{{"error":"{}"}}"#,
                                                e.to_string().replace('"', "\\\"")
                                            ),
                                        ),
                                    }
                                } else {
                                    (409, device_busy_json())
                                }
                            }
                            None => (503, r#"{"error":"no device"}"#.to_string()),
                        }
                    };
                    unsafe { ws_send_http_json(raw_req, status, &json) };
                    return Ok(());
                }

                // WebSocket upgrade — parse query params for poll interval
                let (poll, levels) = unsafe { ws_parse_query(raw_req) };
                let interval_ms: u64 = if levels {
                    250
                } else if poll {
                    1000
                } else {
                    0
                };

                if interval_ms > 0 {
                    // Create detached sender for push-based streaming
                    let sender = match ws.create_detached_sender() {
                        Ok(sender) => sender,
                        Err(e) => {
                            log::warn!("WebSocket compat: failed to create sender: {e:?}");
                            return Ok(());
                        }
                    };
                    let fd = ws.session();
                    let mut active = clients.lock().unwrap_or_else(|e| e.into_inner());
                    active.retain(|c| !c.sender.is_closed() && c.sender.session() != fd);
                    if active.len() >= MAX_WS_CLIENTS {
                        ws_refuse(ws);
                        return Ok(());
                    }
                    active.push(CompatClient {
                        server: ws_server(ws),
                        sender,
                        interval: Duration::from_millis(interval_ms),
                        due: Instant::now(),
                    });
                    if !running.swap(true, Ordering::Relaxed) {
                        let dev_state = st.clone();
                        let audio_state = audio.clone();
                        let shared = clients.clone();
                        let worker_running = running.clone();
                        if let Err(e) = WS_COMPAT_WORKER.run(move || {
                            ws_poll_loop(dev_state, audio_state, shared, worker_running);
                        }) {
                            log::warn!("WebSocket compat: failed to spawn poll thread: {e}");
                            running.store(false, Ordering::Relaxed);
                            active.clear();
                            ws_close(ws);
                        }
                    }
                }
                return Ok(());
            }

            if ws.is_closed() {
                let fd = ws.session();
                clients
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|c| c.sender.session() != fd);
                return Ok(());
            }

            // Handle incoming WebSocket frames
            match ws_recv_frame(ws, "WebSocket compat", 512)? {
                Some((FrameType::Text(_), _)) | Some((FrameType::Binary(_), _)) => {
                    let json = if audio.is_playing() {
                        playback_busy_json()
                    } else {
                        match get_device(&st) {
                            Some(dev) => {
                                if let Some(_op) = dev.begin_operation_with_wait(OPERATION_WAIT) {
                                    match dev.get_status_summary() {
                                        Ok(status) => status_json(&status),
                                        Err(_) => r#"{"error":"device read failed"}"#.to_string(),
                                    }
                                } else {
                                    device_busy_json()
                                }
                            }
                            None => r#"{"error":"no device"}"#.to_string(),
                        }
                    };
                    ws_send_logged(
                        ws,
                        "WebSocket compat",
                        FrameType::Text(false),
                        json.as_bytes(),
                    )?;
                }
                Some((FrameType::Ping, _))
                | Some((FrameType::Pong, _))
                | Some((FrameType::Close, _))
                | Some((FrameType::SocketClose, _))
                | Some((FrameType::Continue(_), _))
                | None => {}
            }
            Ok(())
        })?;

        info!("WebSocket compat endpoint registered: /devices/0");
    }

    // -- Raw frame bridge: /devices/0/ws --
    {
        let st = state.clone();
        let audio = audio_state.clone();

        server.ws_handler("/devices/0/ws", None, move |ws| {
            // Raw frame bridge — NO status polling thread. Only responds to binary frames.
            if ws.is_new() {
                log::debug!("WS raw bridge: client connected (fd={})", ws.session());
                return Ok::<(), esp_idf_svc::sys::EspError>(());
            }

            if ws.is_closed() {
                log::debug!("WS raw bridge: client disconnected (fd={})", ws.session());
                return Ok(());
            }

            match ws_recv_frame(ws, "WS raw bridge", 512)? {
                Some((FrameType::Binary(_), frame)) => {
                    if audio.is_playing() {
                        log::warn!("WS raw bridge: rejecting command during playback");
                        let busy = minidsp_protocol::packet::encode_frame(&[
                            minidsp_protocol::commands::RESP_ERROR,
                        ]);
                        ws_send_logged(ws, "WS raw bridge", FrameType::Binary(false), &busy)?;
                        return Ok(());
                    }
                    // Raw frame bridge: decode framed packet, forward payload to device
                    if let Some(payload) = minidsp_protocol::packet::decode_frame(&frame) {
                        let response = match get_device(&st) {
                            Some(dev) => raw_bridge_command_with_audio_coordination(
                                &st, &audio, &dev, &payload,
                            )
                            .map_err(|e| e.to_string()),
                            None => Err("no device connected".to_string()),
                        };
                        let response = response.unwrap_or_else(|e| {
                            log::warn!("WS raw bridge: {e}");
                            vec![minidsp_protocol::commands::RESP_ERROR]
                        });
                        ws_send_logged(
                            ws,
                            "WS raw bridge",
                            FrameType::Binary(false),
                            &minidsp_protocol::packet::encode_frame(&response),
                        )?;
                    } else {
                        log::warn!("WS raw bridge: invalid frame ({} bytes)", frame.len());
                    }
                }
                Some((FrameType::Text(_), frame)) => {
                    log::info!(
                        "WS raw bridge: ignoring unexpected text frame ({} bytes)",
                        frame.len()
                    );
                }
                Some((FrameType::Ping, _))
                | Some((FrameType::Pong, _))
                | Some((FrameType::Close, _))
                | Some((FrameType::SocketClose, _))
                | Some((FrameType::Continue(_), _))
                | None => {}
            }
            Ok(())
        })?;

        info!("WebSocket raw bridge registered: /devices/0/ws");
    }

    Ok(())
}

/// Check if a request was a WebSocket upgrade (Sec-WebSocket-Key header present).
/// When ESP-IDF httpd calls a ws_handler for a regular GET (no upgrade), the handshake
/// is NOT performed and this returns false.
#[cfg(esp_idf_httpd_ws_support)]
pub(super) unsafe fn ws_is_upgrade(raw_req: *mut esp_idf_svc::sys::httpd_req_t) -> bool {
    esp_idf_svc::sys::httpd_req_get_hdr_value_len(raw_req, c"Sec-WebSocket-Key".as_ptr()) > 0
}

/// Parse query parameters from the request URI for WebSocket poll configuration.
#[cfg(esp_idf_httpd_ws_support)]
pub(super) unsafe fn ws_parse_query(raw_req: *mut esp_idf_svc::sys::httpd_req_t) -> (bool, bool) {
    let uri = std::ffi::CStr::from_ptr((*raw_req).uri.as_ptr())
        .to_str()
        .unwrap_or("");
    (uri.contains("poll=true"), uri.contains("levels=true"))
}

/// Send a regular HTTP JSON response from within a ws_handler callback.
/// Used when the handler detects a non-WebSocket GET request.
#[cfg(esp_idf_httpd_ws_support)]
pub(super) unsafe fn ws_send_http_json(
    raw_req: *mut esp_idf_svc::sys::httpd_req_t,
    status: u16,
    json: &str,
) {
    use esp_idf_svc::sys::*;

    httpd_resp_set_type(raw_req, c"application/json".as_ptr());

    let status_text = match status {
        200 => b"200 OK\0".as_slice(),
        400 => b"400 Bad Request\0".as_slice(),
        404 => b"404 Not Found\0".as_slice(),
        409 => b"409 Conflict\0".as_slice(),
        500 => b"500 Internal Server Error\0".as_slice(),
        503 => b"503 Service Unavailable\0".as_slice(),
        _ if status >= 500 => b"500 Internal Server Error\0".as_slice(),
        _ if status >= 400 => b"400 Bad Request\0".as_slice(),
        _ => b"200 OK\0".as_slice(),
    };
    httpd_resp_set_status(raw_req, status_text.as_ptr());

    let ret = httpd_resp_send(raw_req, json.as_ptr(), json.len() as isize);
    if ret != ESP_OK {
        log::warn!("ws_send_http_json: httpd_resp_send failed ({ret})");
    }
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn ws_recv_frame(
    ws: &mut esp_idf_svc::http::server::ws::EspHttpWsConnection,
    context: &str,
    max_len: usize,
) -> Result<Option<(esp_idf_svc::ws::FrameType, Vec<u8>)>, esp_idf_svc::sys::EspError> {
    use esp_idf_svc::ws::FrameType;

    let (frame_type, len) = match ws.recv(&mut []) {
        Ok(frame) => frame,
        Err(e) => {
            log::warn!("{context}: recv header failed: {e:?}");
            ws_close(ws);
            return Err(e);
        }
    };

    if len > max_len {
        log::warn!("{context}: frame too large ({len} bytes > {max_len})");
        // The payload stays unread, so the socket can't carry another frame.
        let _ = ws.send(FrameType::Close, &[]);
        ws_close(ws);
        return Ok(None);
    }

    let mut payload = vec![0u8; len];
    if len == 0 {
        return Ok(Some((frame_type, payload)));
    }

    match ws.recv(&mut payload) {
        Ok((confirmed_type, confirmed_len)) => {
            payload.truncate(confirmed_len);
            Ok(Some((confirmed_type, payload)))
        }
        Err(e) => {
            log::warn!("{context}: recv payload failed: {e:?}");
            ws_close(ws);
            Err(e)
        }
    }
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn ws_send_logged(
    ws: &mut esp_idf_svc::http::server::ws::EspHttpWsConnection,
    context: &str,
    frame_type: esp_idf_svc::ws::FrameType,
    payload: &[u8],
) -> Result<(), esp_idf_svc::sys::EspError> {
    match ws.send(frame_type, payload) {
        Ok(()) => Ok(()),
        Err(e) => {
            log::warn!("{context}: send failed: {e:?}");
            ws_close(ws);
            Err(e)
        }
    }
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) const MAX_WS_CLIENTS: usize = 4;

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn ws_server(ws: &esp_idf_svc::http::server::ws::EspHttpWsConnection) -> usize {
    use esp_idf_svc::http::server::ws::EspHttpWsConnection;
    match ws {
        EspHttpWsConnection::New(server, _) | EspHttpWsConnection::Receiving(server, _, _) => {
            *server as usize
        }
        EspHttpWsConnection::Closed(_) => 0,
    }
}

/// Queue closure of a session; returning an error from a svc WebSocket handler
/// leaves it open.
#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn close_session(server: usize, socket: i32) {
    let server = server as esp_idf_svc::sys::httpd_handle_t;
    if server.is_null() {
        return;
    }
    if unsafe { esp_idf_svc::sys::httpd_sess_trigger_close(server, socket) }
        != esp_idf_svc::sys::ESP_OK
    {
        warn!("failed to queue closure of WebSocket session {socket}");
    }
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn ws_close(ws: &esp_idf_svc::http::server::ws::EspHttpWsConnection) {
    close_session(ws_server(ws), ws.session());
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn ws_refuse(ws: &mut esp_idf_svc::http::server::ws::EspHttpWsConnection) {
    let _ = ws.send(esp_idf_svc::ws::FrameType::Close, &[0x03, 0xF5]);
    ws_close(ws);
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) struct WsJob<'a> {
    pub(super) server: esp_idf_svc::sys::httpd_handle_t,
    pub(super) sender: &'a esp_idf_svc::http::server::ws::EspHttpWsDetachedSender,
    pub(super) frame: esp_idf_svc::sys::httpd_ws_frame_t,
    pub(super) sent: Mutex<Option<bool>>,
    pub(super) done: std::sync::Condvar,
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) unsafe extern "C" fn run_ws_job(job: *mut core::ffi::c_void) {
    use esp_idf_svc::sys::*;
    let job = &*job.cast::<WsJob>();
    // Checked on the httpd task, where sessions close, so a reused socket
    // can't receive another client's frame.
    let ok = !job.sender.is_closed()
        && httpd_ws_send_frame_async(
            job.server,
            job.sender.session(),
            &job.frame as *const _ as *mut _,
        ) == ESP_OK;
    let mut sent = job.sent.lock().unwrap_or_else(|e| e.into_inner());
    *sent = Some(ok);
    job.done.notify_one();
}

/// it. A full httpd control queue only drops this frame; svc's detached sender
/// reports that the same way as a dead client.
#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn ws_push(
    server: usize,
    sender: &esp_idf_svc::http::server::ws::EspHttpWsDetachedSender,
    text: &str,
) -> bool {
    use esp_idf_svc::sys::*;
    if !crate::auth::push_allowed(sender.session()) {
        return false;
    }
    let job = WsJob {
        server: server as httpd_handle_t,
        sender,
        frame: httpd_ws_frame_t {
            type_: httpd_ws_type_t_HTTPD_WS_TYPE_TEXT,
            payload: text.as_ptr().cast_mut(),
            len: text.len(),
            ..Default::default()
        },
        sent: Mutex::new(None),
        done: std::sync::Condvar::new(),
    };
    let queued = unsafe {
        httpd_queue_work(
            job.server,
            Some(run_ws_job),
            (&job as *const WsJob).cast_mut().cast(),
        )
    };
    if queued != ESP_OK {
        return false;
    }
    let mut sent = job.sent.lock().unwrap_or_else(|e| e.into_inner());
    while sent.is_none() {
        sent = job.done.wait(sent).unwrap_or_else(|e| e.into_inner());
    }
    if *sent == Some(false) {
        close_session(server, sender.session());
        return false;
    }
    true
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) struct CompatClient {
    pub(super) server: usize,
    pub(super) sender: esp_idf_svc::http::server::ws::EspHttpWsDetachedSender,
    pub(super) interval: Duration,
    pub(super) due: Instant,
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn compat_status_message(
    state: &SharedDeviceState,
    audio_state: &usb_audio::SharedAudioState,
) -> Option<String> {
    if audio_state.is_playing() {
        return Some(playback_busy_json());
    }
    let Some(dev) = get_device(state) else {
        return Some(r#"{"error":"no device"}"#.to_string());
    };
    let Some(_op) = dev.try_begin_operation() else {
        return Some(device_busy_json());
    };
    dev.get_status_summary()
        .ok()
        .map(|status| status_json(&status))
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn ws_poll_loop(
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
    clients: Arc<Mutex<Vec<CompatClient>>>,
    running: Arc<std::sync::atomic::AtomicBool>,
) {
    use std::sync::atomic::Ordering;

    loop {
        std::thread::sleep(Duration::from_millis(50));
        let due: Vec<_> = {
            let mut clients = clients.lock().unwrap_or_else(|e| e.into_inner());
            clients.retain(|client| !client.sender.is_closed());
            if clients.is_empty() {
                running.store(false, Ordering::Relaxed);
                return;
            }
            let now = Instant::now();
            clients
                .iter_mut()
                .filter(|client| now >= client.due)
                .map(|client| {
                    client.due = now + client.interval;
                    (client.server, client.sender.clone())
                })
                .collect()
        };
        if due.is_empty() {
            continue;
        }
        let Some(message) = compat_status_message(&state, &audio_state) else {
            continue;
        };
        for (server, sender) in due {
            ws_push(server, &sender, &message);
        }
    }
}

/// Register the ezBEQ WebSocket endpoint at /ws.
///
/// Protocol (from ezBEQ React UI):
///   Server → Client on connect: {"message":"Catalogue","data":{version,count}}
///   Server → Client on connect: {"message":"DeviceState","data":{...}}
///   Client → Server: "load catalogue" → no-op (browser JS shim handles this)
///   Client → Server: "subscribe levels <name>" → periodic Levels messages
#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn register_ezbeq_ws(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
    beq_state: crate::ezbeq::SharedEzBeqState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    use esp_idf_svc::ws::FrameType;
    use std::sync::atomic::Ordering;

    let active_ws: Arc<Mutex<Vec<ActiveWsBeq>>> = Arc::new(Mutex::new(Vec::new()));
    let levels_running = Arc::new(std::sync::atomic::AtomicBool::new(false));

    server.ws_handler("/ws", None, move |ws| {
        let fd = ws.session();
        if ws.is_closed() {
            active_ws
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|client| client.sender.session() != fd);
            return Ok(());
        }
        if ws.is_new() {
            // Keep registration and its initial snapshot in the same registry
            // critical section as the worker's recipient/pending-state snapshot.
            let mut clients = active_ws.lock().unwrap_or_else(|e| e.into_inner());
            clients.retain(|c| !c.sender.is_closed() && c.sender.session() != fd);
            if clients.len() >= MAX_WS_CLIENTS {
                ws_refuse(ws);
                return Ok(());
            }
            diagnostics::trace_internal_heap("ezBEQ WS new");
            let meta = refresh_catalogue_meta();
            ws_send_logged(ws, "ezBEQ WS", FrameType::Text(false), meta.as_bytes())?;
            diagnostics::trace_internal_heap("ezBEQ WS catalogue sent");
            let initial = get_device(&state)
                .filter(|_| !audio_state.is_playing())
                .and_then(|dev| {
                    let _op = dev.begin_operation_with_wait(OPERATION_WAIT)?;
                    Some(crate::ezbeq::device_state_json(
                        &dev,
                        &beq_state.lock().unwrap_or_else(|e| e.into_inner()),
                    ))
                });
            if let Some(json) = &initial {
                diagnostics::trace_internal_heap("ezBEQ WS state built");
                ws_send_logged(ws, "ezBEQ WS", FrameType::Text(false), json.as_bytes())?;
                diagnostics::trace_internal_heap("ezBEQ WS state sent");
            }
            let sender = ws.create_detached_sender()?;
            diagnostics::trace_internal_heap("ezBEQ WS sender created");
            clients.push(ActiveWsBeq {
                server: ws_server(ws),
                sender,
                levels: false,
                needs_state: initial.is_none(),
            });
            beq_state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .has_clients = true;
            // Hold clients while changing running: the retiring worker uses the
            // same lock, so a new session cannot lose its worker in that race.
            if !levels_running.swap(true, Ordering::Relaxed) {
                let st = state.clone();
                let audio = audio_state.clone();
                let active = active_ws.clone();
                let running = levels_running.clone();
                let beq = beq_state.clone();
                if let Err(e) =
                    EZBEQ_LEVELS_WORKER.run(move || push_levels(st, audio, active, running, beq))
                {
                    levels_running.store(false, Ordering::Relaxed);
                    log::warn!("failed to spawn ezBEQ WS worker: {e}");
                    clients.clear();
                    ws_close(ws);
                }
            }
            drop(clients);
            return Ok::<(), esp_idf_svc::sys::EspError>(());
        }

        if let Some((ft, frame)) = ws_recv_frame(ws, "ezBEQ WS", 512)? {
            match ft {
                FrameType::Text(_) => {
                    let msg = std::str::from_utf8(&frame)
                        .unwrap_or("")
                        .trim_end_matches('\0')
                        .trim();
                    if msg == "ping" {
                        ws_send_logged(
                            ws,
                            "ezBEQ WS",
                            FrameType::Text(false),
                            br#"{"message":"Pong"}"#,
                        )?;
                    } else if msg == "load catalogue" {
                        // The shim supplies the listing; metadata remains a server broadcast.
                        let meta = refresh_catalogue_meta();
                        ws_send_logged(ws, "ezBEQ WS", FrameType::Text(false), meta.as_bytes())?;
                    } else if msg == "subscribe levels master" {
                        let mut clients = active_ws.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(client) = clients
                            .iter_mut()
                            .find(|client| client.sender.session() == fd)
                        {
                            client.levels = true;
                            client.needs_state = false;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    })?;
    info!("ezBEQ WebSocket registered: /ws ({MAX_WS_CLIENTS} clients)");
    Ok(())
}

/// The last Catalogue meta message read from storage. The levels worker runs
/// on a PSRAM stack, where a LittleFS read trips the flash driver's
/// internal-stack assert, so it only compares this copy; WebSocket handlers
/// and the bundle updater (internal stacks) refresh it.
pub(super) static CATALOGUE_META: Mutex<String> = Mutex::new(String::new());

/// Re-read the Catalogue meta message from storage and cache it. Call only
/// from internal-stack tasks.
pub fn refresh_catalogue_meta() -> String {
    let meta = build_catalogue_meta();
    *CATALOGUE_META.lock().unwrap_or_else(|e| e.into_inner()) = meta.clone();
    meta
}

#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn cached_catalogue_meta() -> String {
    CATALOGUE_META
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Build the Catalogue meta message sent on WebSocket connect.
pub(super) fn build_catalogue_meta() -> String {
    // Read installed version from data partition
    let version = crate::storage::read_file("version.txt")
        .and_then(|b| String::from_utf8(b).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| "0".to_string());

    // Count entries from the binary index header
    let count = match std::fs::File::open(crate::storage::full_path("catalogue.bin")) {
        Ok(mut f) => {
            let mut header = [0u8; 12];
            if std::io::Read::read_exact(&mut f, &mut header).is_ok()
                && (&header[0..4] == b"BEQ\x02" || &header[0..4] == b"BEQ\x03")
            {
                u32::from_le_bytes(header[4..8].try_into().unwrap())
            } else {
                0
            }
        }
        Err(_) => 0,
    };

    let loaded = crate::storage::read_file("catalogue-built-at.txt")
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| text.trim().parse::<u64>().ok())
        .unwrap_or(0);
    serde_json::to_string(&serde_json::json!({
        "message": "Catalogue",
        "data": {
            "version": version,
            "loaded": loaded,
            "count": count,
        }
    }))
    .unwrap_or_default()
}

/// Active WebSocket session tracker for ezBEQ (module-level for push_levels access).
#[cfg(esp_idf_httpd_ws_support)]
pub(super) struct ActiveWsBeq {
    pub(super) server: usize,
    pub(super) sender: esp_idf_svc::http::server::ws::EspHttpWsDetachedSender,
    pub(super) levels: bool,
    pub(super) needs_state: bool,
}

/// One shared 4 Hz worker for state, catalogue metadata and Levels.
/// Detached sends happen here, never on the single httpd task.
#[cfg(esp_idf_httpd_ws_support)]
pub(super) fn push_levels(
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
    active_ws: Arc<Mutex<Vec<ActiveWsBeq>>>,
    running: Arc<std::sync::atomic::AtomicBool>,
    beq_state: crate::ezbeq::SharedEzBeqState,
) {
    use std::sync::atomic::Ordering;
    let mut previous_meta = String::new();
    let mut ticks = 0u8;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        diagnostics::trace_internal_heap("ezBEQ levels tick");
        let state_wanted = {
            let mut clients = active_ws.lock().unwrap_or_else(|e| e.into_inner());
            clients.retain(|client| !client.sender.is_closed());
            let mut beq = beq_state.lock().unwrap_or_else(|e| e.into_inner());
            if clients.is_empty() {
                beq.has_clients = false;
                beq.pending_state = None;
                beq.pending_error = None;
                running.store(false, Ordering::Relaxed);
                return;
            }
            if std::mem::take(&mut beq.refresh) {
                for client in clients.iter_mut().filter(|client| !client.levels) {
                    client.needs_state = true;
                }
            }
            clients.iter().any(|client| client.needs_state)
        };
        // The device operation lock is released before any send: a send waits
        // for the httpd task, which may be waiting for the lock.
        let fresh = get_device(&state)
            .filter(|_| state_wanted && !audio_state.is_playing())
            .and_then(|dev| {
                let _op = dev.try_begin_operation()?;
                Some(crate::ezbeq::device_state_json(
                    &dev,
                    &beq_state.lock().unwrap_or_else(|e| e.into_inner()),
                ))
            });
        let (clients, pending, error) = {
            let mut clients = active_ws.lock().unwrap_or_else(|e| e.into_inner());
            let recipients: Vec<_> = clients
                .iter_mut()
                .map(|c| {
                    let owed = fresh.is_some() && std::mem::take(&mut c.needs_state);
                    (c.server, c.sender.clone(), c.levels, owed)
                })
                .collect();
            let mut beq = beq_state.lock().unwrap_or_else(|e| e.into_inner());
            beq.has_clients = recipients.iter().any(|(_, _, levels, _)| !levels);
            (
                recipients,
                beq.pending_state.take(),
                beq.pending_error.take(),
            )
        };
        ticks = (ticks + 1) % 20;
        let meta = if ticks == 0 {
            let meta = cached_catalogue_meta();
            if meta != previous_meta {
                previous_meta = meta.clone();
                Some(meta)
            } else {
                None
            }
        } else {
            None
        };
        let levels = if clients.iter().any(|(_, _, levels, _)| *levels) && !audio_state.is_playing()
        {
            get_device(&state).and_then(|dev| {
                let _op = dev.try_begin_operation()?;
                let status = dev.get_status_summary().ok()?;
                Some(format!(
                    "{{\"message\":\"Levels\",\"data\":{}}}",
                    crate::ezbeq::levels_json("master", &status)
                ))
            })
        } else {
            None
        };
        for (server, sender, subscriber, owed) in clients {
            let messages = if subscriber {
                [levels.as_ref(), None, None, None]
            } else {
                [
                    meta.as_ref(),
                    fresh.as_ref().filter(|_| owed),
                    pending.as_ref(),
                    error.as_ref(),
                ]
            };
            for json in messages.into_iter().flatten() {
                if !ws_push(server, &sender, json) {
                    break;
                }
            }
        }
    }
}
