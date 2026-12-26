use super::*;
use core::ffi::CStr;
use esp_idf_svc::sys;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::OnceLock;

const WORKER_STACK_BYTES: usize = 20 * 1024;
const MAX_QUEUED: usize = 4;
const DRAIN_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Short = 0,
    Long = 1,
    Playback = 2,
}

struct Job {
    request: *mut sys::httpd_req_t,
    kind: Kind,
    /// httpd keeps only pointers to response header values.
    _headers: [Option<CString>; 2],
}

unsafe impl Send for Job {}

static JOBS: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
static PENDING: AtomicUsize = AtomicUsize::new(0);
static BLOCKING: AtomicU8 = AtomicU8::new(Kind::Short as u8);
static CLOSED: AtomicBool = AtomicBool::new(false);
static WAITING_FOR_DEVICE: AtomicBool = AtomicBool::new(false);

/// Flash writes need an internal stack.
pub(super) fn start_worker() {
    if JOBS.get().is_some() {
        return;
    }
    let (tx, rx) = mpsc::channel::<Job>();
    let spawned = crate::threads::spawn_internal_thread(
        c"http_work",
        "http_work",
        WORKER_STACK_BYTES,
        move || {
            if !crate::psram::prefer_for_task(c"http_work") {
                warn!("the HTTP worker allocates in internal RAM");
            }
            for job in rx {
                run(job);
            }
        },
    );
    match spawned {
        Ok(_) => {
            let _ = JOBS.set(tx);
        }
        Err(err) => log::error!("HTTP worker not started, its routes answer 503: {err}"),
    }
}

/// Take no more requests and wait for the accepted ones. A snapshot restore
/// lets go of the device while it waits for it to come back, so its lock
/// doesn't tell.
pub(crate) fn finish_requests(deadline: Instant) {
    CLOSED.store(true, Ordering::SeqCst);
    while PENDING.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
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
        ("/database.json", _) if get => {
            let local = crate::storage::full_path("database.json.gz");
            (!std::path::Path::new(&local).exists()).then_some(Kind::Long)?
        }
        ("/debug/updater/check", _) if post => Kind::Long,
        (_, Some("/snapshot")) if get || post => Kind::Long,
        (_, Some("/snapshot/learn" | "/reboot" | "/peq/reset")) if post => Kind::Long,
        (_, Some("/play" | "/rattle")) if post => Kind::Playback,
        (
            _,
            Some(
                ""
                | "/config"
                | "/config/restore-mutes"
                | "/measurement-mode"
                | "/measurement-mode/restore",
            ),
        ) if post => Kind::Short,
        (_, Some(rest)) if post && rest.starts_with("/source/") => Kind::Short,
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

unsafe fn refuse(req: *mut sys::httpd_req_t, status: &CStr, body: &CStr) -> sys::esp_err_t {
    sys::httpd_resp_set_status(req, status.as_ptr());
    sys::httpd_resp_set_type(req, c"application/json".as_ptr());
    let body = body.to_bytes();
    sys::httpd_resp_send(req, body.as_ptr().cast(), body.len() as isize)
}

pub(super) unsafe fn submit(
    req: *mut sys::httpd_req_t,
    kind: Kind,
    headers: [Option<CString>; 2],
) -> sys::esp_err_t {
    // Counted before CLOSED is read, so a restart either waits for this
    // request or it is refused.
    let queued = PENDING.fetch_add(1, Ordering::SeqCst);
    match accept(req, kind, headers, queued) {
        Ok(()) => sys::ESP_OK,
        Err((status, body)) => {
            PENDING.fetch_sub(1, Ordering::SeqCst);
            refuse(req, status, body)
        }
    }
}

unsafe fn accept(
    req: *mut sys::httpd_req_t,
    kind: Kind,
    headers: [Option<CString>; 2],
    queued: usize,
) -> Result<(), (&'static CStr, &'static CStr)> {
    let unavailable = c"503 Service Unavailable";
    let conflict = c"409 Conflict";
    let Some(jobs) = JOBS.get() else {
        return Err((unavailable, cr#"{"error":"request worker not running"}"#));
    };
    if CLOSED.load(Ordering::SeqCst) {
        return Err((conflict, cr#"{"error":"the board is restarting"}"#));
    }
    let blocking = BLOCKING.load(Ordering::Acquire);
    if blocking == Kind::Playback as u8 {
        return Err((conflict, cr#"{"error":"device busy during playback"}"#));
    }
    if blocking == Kind::Long as u8
        || WAITING_FOR_DEVICE.load(Ordering::Acquire)
        || queued > MAX_QUEUED
    {
        return Err((conflict, cr#"{"error":"device busy"}"#));
    }
    let mut request = core::ptr::null_mut();
    if sys::httpd_req_async_handler_begin(req, &mut request) != sys::ESP_OK {
        return Err((unavailable, cr#"{"error":"out of memory"}"#));
    }
    if kind != Kind::Short {
        BLOCKING.store(kind as u8, Ordering::Release);
    }
    let job = Job {
        request,
        kind,
        _headers: headers,
    };
    if jobs.send(job).is_err() {
        log::error!("HTTP worker stopped");
    }
    Ok(())
}

fn run(job: Job) {
    static STACKS_LOGGED: AtomicBool = AtomicBool::new(false);
    unsafe {
        let status = native_handler(job.request);
        if job.kind != Kind::Short {
            BLOCKING.store(Kind::Short as u8, Ordering::Release);
        }
        PENDING.fetch_sub(1, Ordering::SeqCst);
        // Completing an async request leaves an unread body to be parsed as
        // the next request.
        let started = Instant::now();
        let mut chunk = [0u8; 256];
        let drained = loop {
            let n = sys::httpd_req_recv(job.request, chunk.as_mut_ptr().cast(), chunk.len());
            if n <= 0 || started.elapsed() >= DRAIN_DEADLINE {
                break n == 0;
            }
        };
        if status != sys::ESP_OK || !drained {
            sys::lwip_shutdown(sys::httpd_req_to_sockfd(job.request), sys::SHUT_RDWR as i32);
        }
        sys::httpd_req_async_handler_complete(job.request);
    }
    if job.kind != Kind::Short && !STACKS_LOGGED.swap(true, Ordering::Relaxed) {
        for task in diagnostics::task_stacks() {
            if task.name == "httpd" || task.name == "http_work" {
                info!("{} stack: {} bytes never used", task.name, task.free_bytes);
            }
        }
    }
}
