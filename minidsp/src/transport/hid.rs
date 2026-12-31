//! USB HID transport using hidapi.

use super::{ReconnectFuture, Transport, TransportError, ask_flash};
use crate::queue::is_replay_safe;
use minidsp_protocol::device::STARTUP_TIME;
use minidsp_protocol::device::probe::is_official_usb_device;
use minidsp_protocol::{eeprom, packet};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// A write to a MiniDSP that takes no data only fails after seconds, so the
/// time counts and not the number of attempts. On Windows, hidapi doesn't cancel the write
/// when it gives up, so there the device can get both.
const WRITE_RETRY_TIME: Duration = Duration::from_millis(2500);
const WRITE_RETRY_PAUSE: Duration = Duration::from_millis(250);

/// Discovered USB HID device.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HidDeviceInfo {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial_number: Option<String>,
    pub product_string: Option<String>,
}

/// Enumerate all connected MiniDSP USB HID devices.
pub fn enumerate() -> Result<Vec<HidDeviceInfo>, TransportError> {
    let api = hidapi::HidApi::new().map_err(|e| TransportError::Hid(e.to_string()))?;
    let mut devices = Vec::new();

    for info in api.device_list() {
        let vid = info.vendor_id();
        let pid = info.product_id();
        if is_official_usb_device(vid, pid) {
            devices.push(HidDeviceInfo {
                path: info.path().to_string_lossy().into_owned(),
                vendor_id: vid,
                product_id: pid,
                serial_number: usb_serial(info),
                product_string: info.product_string().map(|s| s.to_string()),
            });
        }
    }
    Ok(devices)
}

/// hidapi reports a missing serial string as an empty one.
fn usb_serial(info: &hidapi::DeviceInfo) -> Option<String> {
    info.serial_number()
        .filter(|serial| !serial.is_empty())
        .map(str::to_owned)
}

/// Linux lets one program open a device twice, and both handles would then
/// receive every reply.
static OPEN_PATHS: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

struct OpenPath(String);

impl OpenPath {
    fn claim(path: &str) -> Option<Self> {
        OPEN_PATHS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_owned())
            .then(|| Self(path.to_owned()))
    }
}

impl Drop for OpenPath {
    fn drop(&mut self) {
        OPEN_PATHS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

struct OpenDevice {
    handle: hidapi::HidDevice,
    _path: OpenPath,
}

impl OpenDevice {
    fn open(path: &str) -> Result<Self, TransportError> {
        let api = hidapi::HidApi::new().map_err(|e| TransportError::Hid(e.to_string()))?;
        let cpath = std::ffi::CString::new(path)
            .map_err(|e| TransportError::Hid(format!("invalid HID path (NUL byte): {e}")))?;
        let claimed = OpenPath::claim(path)
            .ok_or_else(|| TransportError::Hid("already open in this program".into()))?;
        let handle = api
            .open_path(&cpath)
            .map_err(|e| TransportError::Hid(e.to_string()))?;
        Ok(Self {
            handle,
            _path: claimed,
        })
    }

    fn is_attached(&self) -> bool {
        let mut buf = [0u8; packet::HID_REPORT_SIZE];
        self.handle.read_timeout(&mut buf, 0).is_ok()
    }
}

struct Opened<D> {
    device: D,
    started: Option<Instant>,
}

impl<D> Opened<D> {
    fn again(
        last: Option<Self>,
        is_attached: impl FnOnce(&D) -> bool,
        open: impl FnOnce() -> Result<D, TransportError>,
        now: Instant,
    ) -> Result<Self, TransportError> {
        let started = last
            .filter(|last| is_attached(&last.device))
            .map_or(Some(now), |last| last.started);
        Ok(Self {
            device: open()?,
            started,
        })
    }

    fn has_started(&self, now: Instant) -> bool {
        self.started
            .is_none_or(|started| now.duration_since(started) >= STARTUP_TIME)
    }
}

type SharedDevice = Arc<Mutex<Option<Opened<OpenDevice>>>>;

/// USB HID transport.
pub struct HidTransport {
    device: SharedDevice,
    reopened: Arc<Mutex<HashMap<String, SharedDevice>>>,
    path: String,
    vid: u16,
    pid: u16,
    serial_number: Option<String>,
}

impl HidTransport {
    /// Open a HID device by path.
    pub fn open(path: &str) -> Result<Self, TransportError> {
        Self::from_opened(
            path,
            Opened {
                device: OpenDevice::open(path)?,
                started: None,
            },
        )
    }

    fn from_opened(path: &str, opened: Opened<OpenDevice>) -> Result<Self, TransportError> {
        let info = opened
            .device
            .handle
            .get_device_info()
            .map_err(|e| TransportError::Hid(e.to_string()))?;
        Ok(Self {
            vid: info.vendor_id(),
            pid: info.product_id(),
            serial_number: usb_serial(&info),
            device: Arc::new(Mutex::new(Some(opened))),
            reopened: Arc::default(),
            path: path.to_string(),
        })
    }
}

fn map_hid_error(message: String) -> TransportError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("device disconnected")
        || lower.contains("disconnected")
        || lower.contains("no such device")
        || lower.contains("device not found")
        || lower.contains("not connected")
    {
        TransportError::Disconnected
    } else {
        TransportError::Hid(message)
    }
}

/// The paths this unit may be at now, its last one first. Paths change and get
/// reused after a hotplug, and a 2x4 HD has no USB serial, so there can be
/// several.
fn candidate_paths(devices: Vec<HidDeviceInfo>, last: &HidDeviceInfo) -> Vec<String> {
    let mut paths: Vec<_> = devices
        .into_iter()
        .filter(|device| {
            device.vendor_id == last.vendor_id
                && device.product_id == last.product_id
                && device.serial_number == last.serial_number
        })
        .map(|device| device.path)
        .collect();
    paths.sort_by_key(|path| *path != last.path);
    paths
}

/// Open the first of `paths` that is the unit with `serial`. A path that is
/// already open belongs to another unit of this program.
async fn open_unit(
    paths: Vec<String>,
    serial: Option<u32>,
    open: impl AsyncFn(String) -> Result<Box<dyn Transport>, TransportError>,
) -> Result<Box<dyn Transport>, TransportError> {
    if serial.is_none() && paths.len() > 1 {
        return Err(TransportError::Io(
            "several MiniDSP units without a USB serial are connected".into(),
        ));
    }
    let mut failure = TransportError::NotFound;
    for path in paths {
        let transport = match open(path).await {
            Ok(transport) => transport,
            Err(err) => {
                failure = err;
                continue;
            }
        };
        let Some(expected) = serial else {
            return Ok(transport);
        };
        let serial = ask_flash(&*transport, eeprom::SERIAL_ADDR, 2, eeprom::parse_serial);
        failure = match serial.await {
            Ok(found) if found == expected => return Ok(transport),
            Ok(found) => {
                let _ = transport.close().await;
                TransportError::Io(format!("found serial {found} instead of {expected}"))
            }
            Err(err) => err,
        };
    }
    Err(failure)
}

fn reopen(
    reopened: &Mutex<HashMap<String, SharedDevice>>,
    path: &str,
) -> Result<HidTransport, TransportError> {
    let mut reopened = reopened.lock().unwrap_or_else(|e| e.into_inner());
    let last = reopened
        .remove(path)
        .and_then(|device| device.lock().unwrap_or_else(|e| e.into_inner()).take());
    let opened = Opened::again(
        last,
        OpenDevice::is_attached,
        || OpenDevice::open(path),
        Instant::now(),
    )?;
    let has_started = opened.has_started(Instant::now());
    let transport = HidTransport::from_opened(path, opened)?;
    reopened.insert(path.to_owned(), transport.device.clone());
    if has_started {
        Ok(transport)
    } else {
        Err(TransportError::Io(format!(
            "the MiniDSP has just started; giving it {} s",
            STARTUP_TIME.as_secs()
        )))
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, TransportError> + Send + 'static,
) -> Result<T, TransportError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| TransportError::Io(err.to_string()))?
}

impl HidTransport {
    async fn with_device<T: Send + 'static>(
        &self,
        work: impl FnOnce(&hidapi::HidDevice) -> Result<T, TransportError> + Send + 'static,
    ) -> Result<T, TransportError> {
        let device = self.device.clone();
        tokio::task::spawn_blocking(move || {
            let device = device
                .lock()
                .map_err(|e| TransportError::Hid(e.to_string()))?;
            let opened = device.as_ref().ok_or(TransportError::Disconnected)?;
            work(&opened.device.handle)
        })
        .await
        .map_err(|e| TransportError::Io(e.to_string()))?
    }
}

impl Transport for HidTransport {
    fn send_frame(
        &self,
        payload: &[u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
        let Some(hid_report) = packet::encode_hid(payload) else {
            let len = payload.len();
            return Box::pin(async move {
                Err(TransportError::Hid(format!(
                    "payload of {len} bytes exceeds one HID report"
                )))
            });
        };
        tracing::debug!("HID OUT payload: {:02x?}", payload);
        tracing::trace!("HID OUT report: {:02x?}", hid_report);
        let may_be_repeated = !cfg!(windows) || is_replay_safe(payload);
        Box::pin(self.with_device(move |device| {
            let give_up = Instant::now() + WRITE_RETRY_TIME;
            loop {
                let Err(err) = device.write(&hid_report) else {
                    return Ok(());
                };
                let err = map_hid_error(err.to_string());
                let is_over = !may_be_repeated || Instant::now() >= give_up;
                if is_over || matches!(err, TransportError::Disconnected) {
                    return Err(err);
                }
                tracing::warn!("HID write failed, trying again: {err}");
                std::thread::sleep(WRITE_RETRY_PAUSE);
            }
        }))
    }

    fn recv_frame(
        &self,
        timeout_ms: u64,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
        Box::pin(self.with_device(move |device| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
            loop {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(TransportError::Timeout);
                }
                let mut buf = [0u8; packet::HID_REPORT_SIZE];
                let timeout = remaining.as_millis().min(i32::MAX as u128) as i32;
                let n = device
                    .read_timeout(&mut buf, timeout)
                    .map_err(|e| map_hid_error(e.to_string()))?;
                if n == 0 {
                    return Err(TransportError::Timeout);
                }
                tracing::debug!("HID IN raw ({}): {:02x?}", n, &buf[..n]);
                if let Some(payload) = packet::decode_hid_response(&buf[..n]) {
                    tracing::debug!("HID IN payload: {:02x?}", payload);
                    return Ok(payload);
                }
                tracing::warn!("HID: undecodable input packet ({} bytes), skipping", n);
            }
        }))
    }

    fn take_pending(&self) -> Pin<Box<dyn Future<Output = Vec<Vec<u8>>> + Send + '_>> {
        Box::pin(async move {
            self.with_device(|device| {
                let mut pending = Vec::new();
                let mut buf = [0u8; packet::HID_REPORT_SIZE];
                for _ in 0..64 {
                    match device.read_timeout(&mut buf, 0) {
                        Ok(n) if n > 0 => {
                            tracing::debug!("HID IN without a request: {:02x?}", &buf[..n]);
                            pending.extend(packet::decode_hid_response(&buf[..n]));
                        }
                        _ => break,
                    }
                }
                Ok(pending)
            })
            .await
            .unwrap_or_default()
        })
    }

    fn reconnect(&self, expected_serial: Option<u32>) -> ReconnectFuture<'_> {
        Box::pin(async move {
            let last = HidDeviceInfo {
                path: self.path.clone(),
                vendor_id: self.vid,
                product_id: self.pid,
                serial_number: self.serial_number.clone(),
                product_string: None,
            };
            let paths = candidate_paths(blocking(enumerate).await?, &last);
            {
                let mut reopened = self.reopened.lock().unwrap_or_else(|e| e.into_inner());
                reopened.retain(|path, _| paths.contains(path));
                reopened
                    .entry(self.path.clone())
                    .or_insert_with(|| self.device.clone());
            }
            let reopened = self.reopened.clone();
            open_unit(paths, expected_serial, move |path: String| {
                let reopened = reopened.clone();
                blocking(move || {
                    reopen(&reopened, &path).map(|unit| Box::new(unit) as Box<dyn Transport>)
                })
            })
            .await
        })
    }

    fn is_connected(&self) -> bool {
        !matches!(self.device.try_lock().as_deref(), Ok(None))
    }

    /// Releases the device: macOS opens HID devices exclusively, so a reopen
    /// fails while this handle exists.
    fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
        let device = self.device.clone();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                device.lock().unwrap_or_else(|e| e.into_inner()).take();
            })
            .await
            .map_err(|e| TransportError::Io(e.to_string()))
        })
    }

    fn url(&self) -> String {
        format!(
            "usb:{}?vid={:04x}&pid={:04x}&serial={}",
            urlencoding::encode(&self.path),
            self.vid,
            self.pid,
            urlencoding::encode(self.serial_number.as_deref().unwrap_or("")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use minidsp_protocol::commands;

    struct Unit(u32);

    impl Transport for Unit {
        fn send_frame(
            &self,
            _: &[u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn recv_frame(
            &self,
            _: u64,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, TransportError>> + Send + '_>> {
            let [.., hi, lo] = (self.0 - 900_000).to_be_bytes();
            Box::pin(async move { Ok(vec![commands::CMD_READ_FLASH, hi, lo]) })
        }
        fn is_connected(&self) -> bool {
            true
        }
        fn close(&self) -> Pin<Box<dyn Future<Output = Result<(), TransportError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn url(&self) -> String {
            self.0.to_string()
        }
    }

    fn device(path: &str, serial: Option<&str>) -> HidDeviceInfo {
        HidDeviceInfo {
            path: path.into(),
            vendor_id: 0x2752,
            product_id: 0x0011,
            serial_number: serial.map(Into::into),
            product_string: None,
        }
    }

    #[tokio::test]
    async fn each_of_two_units_without_a_usb_serial_is_found_again() {
        let reopen = async |last: &str, serial: Option<u32>, taken: &'static str| {
            let devices = vec![
                device("a", None),
                device("b", None),
                device("c", Some("unit C")),
            ];
            let paths = candidate_paths(devices, &device(last, None));
            open_unit(paths, serial, async |path: String| match path.as_str() {
                path if path == taken => Err(TransportError::Hid("already open".into())),
                "a" => Ok(Box::new(Unit(900_001)) as Box<dyn Transport>),
                "b" => Ok(Box::new(Unit(900_002)) as Box<dyn Transport>),
                other => panic!("tried {other}"),
            })
            .await
            .map(|unit| unit.url())
        };
        assert_eq!(reopen("b", Some(900_002), "a").await.unwrap(), "900002");
        assert_eq!(reopen("a", Some(900_002), "").await.unwrap(), "900002");
        assert_eq!(reopen("gone", Some(900_001), "b").await.unwrap(), "900001");
        assert!(reopen("a", Some(900_003), "").await.is_err());
        assert!(reopen("a", Some(900_002), "b").await.is_err());
        assert!(reopen("a", None, "").await.is_err());
    }

    #[test]
    fn a_unit_that_came_back_gets_time_to_start() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let unit = std::rc::Rc::new(());
        let again = |last, attached: bool, secs| {
            let open = || {
                assert_eq!(std::rc::Rc::strong_count(&unit), 1, "opened twice");
                Ok(unit.clone())
            };
            Opened::again(Some(last), |_| attached, open, at(secs)).unwrap()
        };
        let working = Opened {
            device: unit.clone(),
            started: None,
        };
        let never_left = again(working, true, 0);
        assert!(never_left.has_started(at(0)));
        let came_back = again(never_left, false, 3);
        assert!(!came_back.has_started(at(12)));
        let still_there = again(came_back, true, 6);
        assert!(still_there.has_started(at(13)));
        let restarted = again(still_there, false, 20);
        assert!(!restarted.has_started(at(29)));
    }

    #[test]
    fn a_usb_serial_identifies_the_unit_wherever_it_is() {
        let last = device("old", Some("unit A"));
        let devices = vec![device("old", Some("unit B")), device("new", Some("unit A"))];
        assert_eq!(candidate_paths(devices, &last), ["new"]);
        assert!(candidate_paths(vec![device("old", None)], &last).is_empty());
    }
}
