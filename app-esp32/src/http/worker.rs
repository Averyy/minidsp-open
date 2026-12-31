use super::*;
use crate::threads::Queue;
use core::ffi::CStr;
use esp_idf_svc::sys;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

const WORKER_STACK_BYTES: usize = 20 * 1024;
const MOST_CHANGES: usize = 5;
const MOST_READS: usize = 6;
const MOST_RAW_COMMANDS: usize = 128;
/// How long httpd waits for more of a request.
const RECEIVE_SECS: u32 = 5;
/// While flash is written, the board loses packets, and clients send them again after
/// longer and longer pauses.
const RECEIVE_BODY_SECS: u32 = 15;
const RECEIVE_IMAGE_SECS: u32 = 30;
const DEVICE_READS: [&str; 8] = [
    "/devices/0",
    "/devices/0/bm",
    "/devices/0/config",
    "/devices/0/display",
    "/devices/0/dre",
    "/devices/0/tokens",
    "/devices/0/verify-program",
    "/api/1/devices/master/levels",
];

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Short = 0,
    Long = 1,
    Playback = 2,
    /// Long, but the MiniDSP is free meanwhile.
    Download = 3,
}

enum Work {
    Request {
        request: *mut sys::httpd_req_t,
        /// httpd keeps only pointers to response header values.
        _headers: [Option<CString>; 2],
    },
    RawCommand(Box<dyn FnOnce() + Send>),
}

unsafe impl Send for Work {}

struct Job {
    work: Work,
    kind: Kind,
    pending: &'static AtomicUsize,
}

type Refusal = (&'static CStr, &'static CStr);
const CONFLICT: &CStr = c"409 Conflict";
const UNAVAILABLE: &CStr = c"503 Service Unavailable";

static JOBS: Queue<Job> = Queue::new();
static RUNNING: AtomicBool = AtomicBool::new(false);
static CHANGES: AtomicUsize = AtomicUsize::new(0);
static READS: AtomicUsize = AtomicUsize::new(0);
static RAW_COMMANDS: AtomicUsize = AtomicUsize::new(0);
static BLOCKING: AtomicU8 = AtomicU8::new(Kind::Short as u8);
static CLOSED: AtomicBool = AtomicBool::new(false);
static WAITING_FOR_DEVICE: AtomicBool = AtomicBool::new(false);

/// Flash writes need an internal stack.
pub(super) fn start_worker() {
    if RUNNING.load(Ordering::SeqCst) {
        return;
    }
    let spawned = crate::threads::spawn_internal_thread(
        c"http_work",
        "http_work",
        WORKER_STACK_BYTES,
        || {
            if !crate::psram::prefer_for_task(c"http_work") {
                warn!("the HTTP worker allocates in internal RAM");
            }
            loop {
                run(JOBS.pop());
            }
        },
    );
    match spawned {
        Ok(_) => RUNNING.store(true, Ordering::SeqCst),
        Err(err) => log::error!("HTTP worker not started, its routes answer 503: {err}"),
    }
}

/// Take no more requests and wait for the accepted ones. A snapshot restore
/// lets go of the device while it waits for it to come back, so its lock
/// doesn't tell.
pub(crate) fn finish_requests(deadline: Instant) {
    CLOSED.store(true, Ordering::SeqCst);
    let pending = || {
        let all = [&CHANGES, &READS, &RAW_COMMANDS];
        all.iter().any(|count| count.load(Ordering::SeqCst) > 0)
    };
    while pending() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether a request that changes something waits or runs. It may let go of the
/// MiniDSP in between and go on later.
pub(crate) fn is_changing_device() -> bool {
    CHANGES.load(Ordering::SeqCst) > 0
}

/// Refuses new changes at once while `work` runs, however short its request
/// was meant to be.
pub(super) fn refusing_requests<T>(work: impl FnOnce() -> T) -> T {
    WAITING_FOR_DEVICE.store(true, Ordering::Release);
    let done = work();
    WAITING_FOR_DEVICE.store(false, Ordering::Release);
    done
}

pub(super) fn route_kind(method: u32, path: &str) -> Option<Kind> {
    let get = method == sys::http_method_HTTP_GET;
    let post = method == sys::http_method_HTTP_POST;
    let put = method == sys::http_method_HTTP_PUT;
    let delete = method == sys::http_method_HTTP_DELETE;
    let patch = method == sys::http_method_HTTP_PATCH;
    let device = path.strip_prefix("/devices/0");
    let kind = match (path, device) {
        ("/debug/updater/check" | "/firmware", _) if post => Kind::Download,
        ("/debug/usb/reset-bus" | "/settings" | "/settings/beq-outputs", _) if post => Kind::Short,
        (_, Some("/snapshot")) if get || post => Kind::Long,
        (_, Some("/snapshot/learn" | "/reboot" | "/peq/reset")) if post => Kind::Long,
        (_, Some("/play" | "/rattle")) if post => Kind::Playback,
        (
            _,
            Some(
                ""
                | "/config"
                | "/config/restore-mutes"
                | "/display"
                | "/dre"
                | "/measurement-mode"
                | "/measurement-mode/restore",
            ),
        ) if post => Kind::Short,
        (_, Some(rest))
            if post
                && ["/source/", "/volume/", "/bm/"]
                    .iter()
                    .any(|start| rest.starts_with(start)) =>
        {
            Kind::Short
        }
        (_, Some(rest)) if post && rest.starts_with("/preset/") => {
            if rest.ends_with("/copy") || rest.ends_with("/reset") || rest.ends_with("/reset-all") {
                Kind::Long
            } else {
                Kind::Short
            }
        }
        ("/api/3/devices/master", _) if patch => Kind::Short,
        ("/api/1/devices/master/commands", _) if put => Kind::Short,
        _ if (put || delete) && path.starts_with("/api/1/devices/master/filter/") => Kind::Short,
        _ if put && path.starts_with("/api/1/devices/master/config/") => Kind::Short,
        _ => return None,
    };
    Some(kind)
}

pub(super) fn is_device_read(method: u32, path: &str) -> bool {
    method == sys::http_method_HTTP_GET && DEVICE_READS.contains(&path)
}

unsafe fn refuse(req: *mut sys::httpd_req_t, status: &CStr, body: &CStr) -> sys::esp_err_t {
    sys::httpd_resp_set_status(req, status.as_ptr());
    sys::httpd_resp_set_type(req, c"application/json".as_ptr());
    let body = body.to_bytes();
    sys::httpd_resp_send(req, body.as_ptr().cast(), body.len() as isize)
}

/// Counted before CLOSED is read, so a restart either waits for this work or it
/// is refused.
fn admit(pending: &AtomicUsize, limit: usize) -> Result<(), Refusal> {
    let waiting = pending.fetch_add(1, Ordering::SeqCst);
    let blocking = BLOCKING.load(Ordering::Acquire);
    let refusal: Refusal = if !RUNNING.load(Ordering::SeqCst) {
        (UNAVAILABLE, cr#"{"error":"request worker not running"}"#)
    } else if CLOSED.load(Ordering::SeqCst) {
        (CONFLICT, cr#"{"error":"the board is restarting"}"#)
    } else if blocking == Kind::Playback as u8 {
        (CONFLICT, cr#"{"error":"device busy during playback"}"#)
    } else if blocking != Kind::Short as u8
        || WAITING_FOR_DEVICE.load(Ordering::Acquire)
        || waiting >= limit
    {
        (CONFLICT, cr#"{"error":"device busy"}"#)
    } else {
        return Ok(());
    };
    pending.fetch_sub(1, Ordering::SeqCst);
    Err(refusal)
}

unsafe fn hand_over(
    req: *mut sys::httpd_req_t,
    kind: Kind,
    (pending, limit): (&'static AtomicUsize, usize),
    headers: &mut [Option<CString>; 2],
) -> Option<sys::esp_err_t> {
    if let Err((status, body)) = admit(pending, limit) {
        return Some(refuse(req, status, body));
    }
    let mut request = core::ptr::null_mut();
    if sys::httpd_req_async_handler_begin(req, &mut request) != sys::ESP_OK {
        pending.fetch_sub(1, Ordering::SeqCst);
        return Some(refuse(req, UNAVAILABLE, cr#"{"error":"out of memory"}"#));
    }
    if kind != Kind::Short {
        BLOCKING.store(kind as u8, Ordering::Release);
    }
    JOBS.push(Job {
        work: Work::Request {
            request,
            _headers: std::mem::take(headers),
        },
        kind,
        pending,
    });
    None
}

/// Make room for a new connection by closing the one unused for longest. ESP-IDF
/// does that later, after the work already queued for its task. If a request came
/// in on that connection meanwhile and was handed over, the client that got its
/// place would get the answer.
#[no_mangle]
unsafe extern "C" fn __wrap_httpd_sess_close_lru(server: *mut core::ffi::c_void) -> sys::esp_err_t {
    extern "C" {
        fn httpd_sess_close_lru_direct(server: *mut core::ffi::c_void) -> sys::esp_err_t;
    }
    httpd_sess_close_lru_direct(server)
}

/// Hand a request that changes something to the worker. A refusal is answered
/// here.
pub(super) unsafe fn submit(
    req: *mut sys::httpd_req_t,
    kind: Kind,
    headers: &mut [Option<CString>; 2],
) -> Option<sys::esp_err_t> {
    hand_over(req, kind, (&CHANGES, MOST_CHANGES), headers)
}

/// Hand a read of the MiniDSP to the worker. It can take seconds to answer, and
/// the web server's own task has every other request to serve meanwhile.
pub(super) unsafe fn submit_read(
    req: *mut sys::httpd_req_t,
    headers: &mut [Option<CString>; 2],
) -> Option<sys::esp_err_t> {
    let is_worker_away =
        !RUNNING.load(Ordering::SeqCst) || BLOCKING.load(Ordering::Acquire) == Kind::Download as u8;
    if is_worker_away || READS.load(Ordering::SeqCst) >= MOST_READS {
        return Some(native_handler(req));
    }
    hand_over(req, Kind::Short, (&READS, MOST_READS), headers)
}

/// Run a command of a raw WebSocket client after everything accepted before it.
/// It isn't run if this returns false.
pub(super) fn submit_raw_command(run: impl FnOnce() + Send + 'static) -> bool {
    let admitted = admit(&RAW_COMMANDS, MOST_RAW_COMMANDS).is_ok();
    if admitted {
        JOBS.push(Job {
            work: Work::RawCommand(Box::new(run)),
            kind: Kind::Short,
            pending: &RAW_COMMANDS,
        });
    }
    admitted
}

fn run(job: Job) {
    let (request, _headers) = match job.work {
        Work::Request { request, _headers } => (request, _headers),
        Work::RawCommand(run) => {
            run();
            job.pending.fetch_sub(1, Ordering::SeqCst);
            return;
        }
    };
    unsafe {
        let is_last = asked_to_close(request);
        let socket = sys::httpd_req_to_sockfd(request);
        let wait_for_data = |seconds| set_socket_timeout(socket, sys::SO_RCVTIMEO, seconds);
        let is_image = job.kind == Kind::Download;
        wait_for_data(if is_image {
            RECEIVE_IMAGE_SECS
        } else {
            RECEIVE_BODY_SECS
        });
        let status = native_handler(request);
        let is_read = if is_image {
            read_rest(request, DRAIN_IMAGE_DEADLINE)
        } else {
            wait_for_data(RECEIVE_SECS);
            read_rest(request, DRAIN_DEADLINE)
        };
        wait_for_data(RECEIVE_SECS);
        if job.kind != Kind::Short {
            BLOCKING.store(Kind::Short as u8, Ordering::Release);
        }
        job.pending.fetch_sub(1, Ordering::SeqCst);
        hand_back(request, is_last || status != sys::ESP_OK || !is_read);
    }
}
