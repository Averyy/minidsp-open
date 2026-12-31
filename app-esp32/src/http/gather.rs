use crate::threads::Worker;
use core::cell::RefCell;
use core::ffi::{c_char, c_int};
use esp_idf_svc::sys::*;
use std::time::{Duration, Instant};

const SEGMENT_BYTES: usize = 1440;
pub(super) const DRAIN_DEADLINE: Duration = Duration::from_secs(5);
/// A browser shows why an image was refused only after it has sent all of it.
pub(super) const DRAIN_IMAGE_DEADLINE: Duration = Duration::from_secs(60);
/// More than any request but a backup or a firmware image has.
const LONG_BODY_BYTES: usize = 64 * 1024;

static REST: Worker = Worker::new(c"http_rest", "http_rest", 6 * 1024);

struct Gathered {
    socket: c_int,
    bytes: Vec<u8>,
}

thread_local! {
    #[allow(clippy::missing_const_for_thread_local)]
    static GATHERED: RefCell<Option<Gathered>> = const { RefCell::new(None) };
}

extern "C" {
    fn __real_httpd_resp_send(req: *mut httpd_req_t, buf: *const c_char, len: isize) -> esp_err_t;
    fn __real_httpd_resp_send_chunk(
        req: *mut httpd_req_t,
        buf: *const c_char,
        len: isize,
    ) -> esp_err_t;
}

#[no_mangle]
unsafe extern "C" fn __wrap_httpd_resp_send(
    req: *mut httpd_req_t,
    buf: *const c_char,
    len: isize,
) -> esp_err_t {
    gathering(req, || __real_httpd_resp_send(req, buf, len))
}

#[no_mangle]
unsafe extern "C" fn __wrap_httpd_resp_send_chunk(
    req: *mut httpd_req_t,
    buf: *const c_char,
    len: isize,
) -> esp_err_t {
    gathering(req, || __real_httpd_resp_send_chunk(req, buf, len))
}

pub(super) unsafe fn send_without_delay(socket: c_int) {
    let on: c_int = 1;
    lwip_setsockopt(
        socket,
        IPPROTO_TCP as _,
        TCP_NODELAY as _,
        (&on as *const c_int).cast(),
        core::mem::size_of::<c_int>() as _,
    );
}

/// Only before the answer: httpd forgets the headers of an answered request.
pub(super) unsafe fn asked_to_close(req: *mut httpd_req_t) -> bool {
    let Ok(Some(value)) = super::origin::request_header(req, c"Connection") else {
        return false;
    };
    value.to_str().is_ok_and(|options| {
        options
            .split(',')
            .any(|option| option.trim().eq_ignore_ascii_case("close"))
    })
}

pub(super) unsafe fn gathering(
    req: *mut httpd_req_t,
    send: impl FnOnce() -> esp_err_t,
) -> esp_err_t {
    let mut bytes = Vec::new();
    if req.is_null()
        || GATHERED.with_borrow(Option::is_some)
        || bytes.try_reserve_exact(SEGMENT_BYTES).is_err()
    {
        return send();
    }
    let socket = httpd_req_to_sockfd(req);
    send_without_delay(socket);
    if httpd_sess_set_send_override((*req).handle, socket, Some(gather)) != ESP_OK {
        return send();
    }
    if asked_to_close(req) {
        httpd_resp_set_hdr(req, c"Connection".as_ptr(), c"close".as_ptr());
    }
    GATHERED.set(Some(Gathered { socket, bytes }));
    let result = send();
    let rest = GATHERED
        .take()
        .map_or(Vec::new(), |gathered| gathered.bytes);
    if !send_all(socket, &rest) && result == ESP_OK {
        return ESP_ERR_HTTPD_RESP_SEND;
    }
    result
}

/// Read what an answered request left unread. httpd would take it for the next
/// request, and a connection that ends with data unread is reset, which can cost
/// the client the answer.
#[inline(never)]
pub(crate) unsafe fn read_rest(req: *mut httpd_req_t, deadline: Duration) -> bool {
    let started = Instant::now();
    let mut chunk = [0u8; 1024];
    loop {
        let n = httpd_req_recv(req, chunk.as_mut_ptr().cast(), chunk.len());
        if n <= 0 || started.elapsed() >= deadline {
            return n == 0;
        }
    }
}

/// After an answer on httpd's own task. httpd closes the connection of a request
/// that fails.
pub(super) unsafe fn finish(req: *mut httpd_req_t, status: esp_err_t, is_last: bool) -> esp_err_t {
    if status != ESP_OK {
        return status;
    }
    if (*req).content_len > LONG_BODY_BYTES && finish_apart(req, is_last) {
        return ESP_OK;
    }
    if !read_rest(req, DRAIN_DEADLINE) {
        return ESP_FAIL;
    }
    if is_last {
        end_connection(req);
    }
    ESP_OK
}

/// The rest of a refused upload can take many seconds to arrive, and httpd's own task
/// has everyone else to serve. False if it has to read it itself.
unsafe fn finish_apart(req: *mut httpd_req_t, is_last: bool) -> bool {
    struct Answered(*mut httpd_req_t);
    unsafe impl Send for Answered {}
    impl Answered {
        unsafe fn finish(self, is_last: bool) {
            let is_read = read_rest(self.0, DRAIN_IMAGE_DEADLINE);
            hand_back(self.0, is_last || !is_read);
        }
    }

    let Ok(rest) = REST.start() else {
        return false;
    };
    let mut request = core::ptr::null_mut();
    if httpd_req_async_handler_begin(req, &mut request) != ESP_OK {
        return false;
    }
    let request = Answered(request);
    rest.push(Box::new(move || unsafe { request.finish(is_last) }));
    true
}

/// Give a request that another task has answered and read to its end back to httpd.
pub(super) unsafe fn hand_back(req: *mut httpd_req_t, is_last: bool) {
    if is_last {
        end_connection(req);
    }
    httpd_req_async_handler_complete(req);
}

/// httpd finds nothing more to read and closes the socket. Never end only the
/// sending side: when the client leaves then, lwIP frees the connection without
/// telling the socket, and closing the socket frees it again.
unsafe fn end_connection(req: *mut httpd_req_t) {
    let socket = httpd_req_to_sockfd(req);
    httpd_sess_set_recv_override((*req).handle, socket, Some(nothing_more));
    lwip_shutdown(socket, SHUT_RDWR as _);
}

unsafe extern "C" fn nothing_more(
    _server: httpd_handle_t,
    _socket: c_int,
    _buf: *mut c_char,
    _len: usize,
    _flags: c_int,
) -> c_int {
    0
}

unsafe extern "C" fn gather(
    _server: httpd_handle_t,
    socket: c_int,
    buf: *const c_char,
    len: usize,
    flags: c_int,
) -> c_int {
    let data = core::slice::from_raw_parts(buf.cast::<u8>(), len);
    let sent = GATHERED.with_borrow_mut(|gathered| {
        let bytes = match gathered {
            Some(gathered) if gathered.socket == socket => &mut gathered.bytes,
            _ => return None,
        };
        if bytes.is_empty() && len >= SEGMENT_BYTES {
            return None;
        }
        let taken = len.min(SEGMENT_BYTES - bytes.len());
        bytes.extend_from_slice(&data[..taken]);
        if bytes.len() == SEGMENT_BYTES {
            let sent = send_all(socket, bytes);
            bytes.clear();
            if !sent {
                return Some(HTTPD_SOCK_ERR_FAIL);
            }
        }
        Some(taken as c_int)
    });
    sent.unwrap_or_else(|| match send_some(socket, data, flags) {
        Some(sent) => sent as c_int,
        None => HTTPD_SOCK_ERR_FAIL,
    })
}

unsafe fn send_all(socket: c_int, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let Some(sent) = send_some(socket, data, 0) else {
            return false;
        };
        data = &data[sent..];
    }
    true
}

/// A failure ends the connection: the client could take the next answer for the
/// rest of this one.
unsafe fn send_some(socket: c_int, data: &[u8], flags: c_int) -> Option<usize> {
    let sent = lwip_send(socket, data.as_ptr().cast(), data.len(), flags);
    if sent <= 0 && !data.is_empty() {
        lwip_shutdown(socket, SHUT_RDWR as _);
        return None;
    }
    Some(sent as usize)
}
