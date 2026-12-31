//! WiFi connection, SoftAP provisioning, and auto-reconnection for ESP32-S3.
//!
//! Boot sequence:
//! 1. Check NVS for saved WiFi credentials
//! 2. If credentials exist: connect with exponential backoff
//! 3. If there are none, or every attempt failed: start SoftAP captive portal
//! 4. User enters WiFi credentials via web page
//! 5. Save to NVS, restart into STA mode
//!
//! Only the user clears saved credentials. While the portal is up with
//! credentials saved and nobody joined, the main loop restarts to retry them.
//! After connection, a monitor thread reconnects with exponential backoff and
//! restarts into the same boot path after a long outage.
//!
//! A board can garble what it sends while it still receives well, the more so
//! the more power it uses. So it never uses the last 2 dB, every attempt goes on
//! at less power, a connected board lowers its power when the network doesn't
//! acknowledge what it sends, and the setup network uses the middle.

use crate::service_input::{network_list, Network, NotJoined};
use esp_idf_svc::eventloop::{EspSubscription, EspSystemEventLoop, System};
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use esp_idf_svc::sys::EspError;
use esp_idf_svc::wifi::{
    AccessPointConfiguration, AuthMethod, BlockingWifi, ClientConfiguration, Configuration,
    EspWifi, WifiEvent,
};
use log::{info, warn};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const NVS_NAMESPACE: &str = "wifi";
const NVS_KEY_SSID: &str = "ssid";
const NVS_KEY_PASS: &str = "pass";
const OUTAGE_RESTART: Duration = Duration::from_secs(10 * 60);

/// Transmit power in quarters of a dBm, as the driver counts: 18, 13 and 8.5 dBm.
const POWERS: [i8; 3] = [72, 52, 34];

/// Network hostname used on every netif (DHCP option 12 + mDNS A-record)
/// — matches the Wi-DG-style identity expected by Device Console.
pub const NETIF_HOSTNAME: &str = "miniDSP-Open";

/// SoftAP LAN address of the setup network.
/// Chosen to match the Wi-DG /24 default so users with Wi-DG recipes don't
/// have to memorize a new address.
pub const SOFTAP_LAN_IP: (u8, u8, u8, u8) = (192, 168, 100, 1);

/// SoftAP SSID prefix; real SSID appends the last 3 bytes of the MAC so
/// each device is uniquely identifiable on the 2.4 GHz band.
const SOFTAP_SSID_PREFIX: &str = "miniDSP-Open-";

/// WiFi connection error.
#[derive(Debug)]
pub enum WifiError {
    Init(String),
    Connect(String),
    Provision(String),
}

impl std::fmt::Display for WifiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Init(s) => write!(f, "WiFi init: {s}"),
            Self::Connect(s) => write!(f, "WiFi connect: {s}"),
            Self::Provision(s) => write!(f, "WiFi provision: {s}"),
        }
    }
}

/// Shared flag indicating whether WiFi is currently connected (STA mode).
static WIFI_CONNECTED: AtomicBool = AtomicBool::new(false);
static LAST_DISCONNECT_REASON: AtomicU32 = AtomicU32::new(0);
/// The saved network, if it couldn't be joined at this start.
static NOT_JOINED: Mutex<Option<(String, NotJoined)>> = Mutex::new(None);
/// Frames sent since the last look, and those of them that nobody acknowledged.
static SENT: AtomicU32 = AtomicU32::new(0);
static UNHEARD: AtomicU32 = AtomicU32::new(0);

const WIFI_REASON_UNSPECIFIED: u32 = 1;
const WIFI_REASON_AUTH_EXPIRE: u32 = 2;
const WIFI_REASON_ASSOC_EXPIRE: u32 = 4;
const WIFI_REASON_MIC_FAILURE: u32 = 14;
const WIFI_REASON_4WAY_HANDSHAKE_TIMEOUT: u32 = 15;
const WIFI_REASON_MISSING_ACKS: u32 = 34;
const WIFI_REASON_BEACON_TIMEOUT: u32 = 200;
const WIFI_REASON_NO_AP_FOUND: u32 = 201;
const WIFI_REASON_AUTH_FAIL: u32 = 202;
const WIFI_REASON_HANDSHAKE_TIMEOUT: u32 = 204;
const WIFI_REASON_NO_AP_FOUND_W_COMPATIBLE_SECURITY: u32 = 210;
const WIFI_REASON_NO_AP_FOUND_IN_AUTHMODE_THRESHOLD: u32 = 211;
const WIFI_REASON_NO_AP_FOUND_IN_RSSI_THRESHOLD: u32 = 212;

/// Check if WiFi STA is connected (safe to call from any thread).
pub fn is_connected() -> bool {
    WIFI_CONNECTED.load(Ordering::Relaxed)
}

pub fn last_disconnect_reason() -> u32 {
    LAST_DISCONNECT_REASON.load(Ordering::Relaxed)
}

/// Result of WiFi initialization.
pub struct WifiHandle {
    pub wifi: BlockingWifi<EspWifi<'static>>,
    pub is_sta: bool,
    _disconnect_subscription: EspSubscription<'static, System>,
}

/// Attempt to connect to saved WiFi, or start provisioning.
/// Returns the WiFi handle (must be kept alive for WiFi to stay connected).
pub fn connect_or_provision(nvs: EspDefaultNvsPartition) -> Result<WifiHandle, WifiError> {
    let sysloop =
        EspSystemEventLoop::take().map_err(|e| WifiError::Init(format!("eventloop: {e}")))?;
    let modem = unsafe { Modem::steal() };

    let mut wifi = BlockingWifi::wrap(
        EspWifi::new(modem, sysloop.clone(), Some(nvs.clone()))
            .map_err(|e| WifiError::Init(format!("EspWifi: {e}")))?,
        sysloop.clone(),
    )
    .map_err(|e| WifiError::Init(format!("BlockingWifi: {e}")))?;
    let disconnect_subscription = register_disconnect_reason_handler(&sysloop)?;

    // Set DHCP option 12 / mDNS-friendly hostname on both STA and AP netifs
    // BEFORE wifi.connect() so the first DHCP DISCOVER already carries it.
    // Router admin pages will then list the device as "miniDSP-Open" rather
    // than a synthetic espressif_<mac> hostname.
    set_netif_hostname(b"WIFI_STA_DEF\0", NETIF_HOSTNAME);
    set_netif_hostname(b"WIFI_AP_DEF\0", NETIF_HOSTNAME);

    // Try to read saved credentials from NVS
    if let Some((ssid, password)) = read_credentials(&nvs) {
        info!("WiFi: connecting to '{ssid}'");
        match connect_sta(&mut wifi, &ssid, &password) {
            Ok(()) => {
                let ip = wifi
                    .wifi()
                    .sta_netif()
                    .get_ip_info()
                    .map(|info| format!("{}", info.ip))
                    .unwrap_or_else(|_| "unknown".into());
                info!("WiFi connected: {ip}");
                LAST_DISCONNECT_REASON.store(0, Ordering::Relaxed);
                WIFI_CONNECTED.store(true, Ordering::Relaxed);
                return Ok(WifiHandle {
                    wifi,
                    is_sta: true,
                    _disconnect_subscription: disconnect_subscription,
                });
            }
            Err(e) => {
                warn!("WiFi connection failed: {e}");
                // Fall through to provisioning
            }
        }
    } else {
        info!("WiFi: no saved credentials");
    }

    scan_networks(&mut wifi);

    // Start SoftAP for provisioning
    let ssid = softap_ssid();
    info!("WiFi: starting SoftAP '{ssid}' for provisioning");
    start_softap(&mut wifi, &ssid)?;

    Ok(WifiHandle {
        wifi,
        is_sta: false,
        _disconnect_subscription: disconnect_subscription,
    })
}

fn connect(wifi: &mut BlockingWifi<EspWifi<'static>>) -> Result<(), NotJoined> {
    let mut why = NotJoined::Failed;
    for power in POWERS {
        let Err(e) = connect_at(wifi, power) else {
            return Ok(());
        };
        let reason = last_disconnect_reason();
        warn!(
            "WiFi: no connection at {} dBm: {e} (reason: {reason} {})",
            dbm(power),
            disconnect_reason_name(reason)
        );
        let _ = wifi.wifi_mut().disconnect();
        why = why_not_joined(reason);
        if why == NotJoined::NotFound {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(why)
}

fn why_not_joined(reason: u32) -> NotJoined {
    match reason {
        WIFI_REASON_NO_AP_FOUND | WIFI_REASON_NO_AP_FOUND_IN_RSSI_THRESHOLD => NotJoined::NotFound,
        WIFI_REASON_NO_AP_FOUND_W_COMPATIBLE_SECURITY
        | WIFI_REASON_NO_AP_FOUND_IN_AUTHMODE_THRESHOLD
        | WIFI_REASON_4WAY_HANDSHAKE_TIMEOUT
        | WIFI_REASON_AUTH_FAIL
        | WIFI_REASON_HANDSHAKE_TIMEOUT => NotJoined::Refused,
        _ => NotJoined::Failed,
    }
}

fn connect_at(wifi: &mut BlockingWifi<EspWifi<'static>>, power: i8) -> Result<(), EspError> {
    const LONGEST_ATTEMPT: Duration = Duration::from_secs(45);

    let deadline = Instant::now() + LONGEST_ATTEMPT;
    set_power(power);
    LAST_DISCONNECT_REASON.store(0, Ordering::Relaxed);
    wifi.wifi_mut().connect()?;
    while !wifi.is_connected()? {
        if last_disconnect_reason() != 0 || Instant::now() >= deadline {
            return Err(EspError::from_infallible::<
                { esp_idf_svc::sys::ESP_ERR_TIMEOUT },
            >());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    wifi.wait_netif_up()
}

/// The driver calls this from its own task for every frame it has sent.
unsafe extern "C" fn count_sent(_interface: u8, _data: *mut u8, _length: *mut u16, heard: bool) {
    SENT.fetch_add(1, Ordering::Relaxed);
    if !heard {
        UNHEARD.fetch_add(1, Ordering::Relaxed);
    }
}

/// Whether most of what the board sent since the last look went unacknowledged.
/// None while it has sent too little to tell.
fn is_unheard() -> Option<bool> {
    if SENT.load(Ordering::Relaxed) < 10 {
        return None;
    }
    let (sent, unheard) = (
        SENT.swap(0, Ordering::Relaxed),
        UNHEARD.swap(0, Ordering::Relaxed),
    );
    Some(unheard > sent / 2)
}

fn change_power() {
    let power = transmit_power();
    let next = POWERS
        .into_iter()
        .find(|lower| *lower < power)
        .unwrap_or(POWERS[0]);
    warn!(
        "WiFi: connected, but most of what is sent at {} dBm doesn't arrive; going on at {} dBm",
        dbm(power),
        dbm(next)
    );
    set_power(next);
}

pub fn dbm(power: i8) -> f32 {
    f32::from(power) / 4.0
}

pub fn transmit_power() -> i8 {
    let mut power = 0;
    unsafe { esp_idf_svc::sys::esp_wifi_get_max_tx_power(&mut power) };
    power
}

fn set_power(power: i8) {
    let err = unsafe { esp_idf_svc::sys::esp_wifi_set_max_tx_power(power) };
    if err != esp_idf_svc::sys::ESP_OK {
        warn!("WiFi: transmit power not set: 0x{err:04x}");
    }
}

/// Connect in STA mode with exponential backoff.
fn connect_sta(
    wifi: &mut BlockingWifi<EspWifi<'static>>,
    ssid: &str,
    password: &str,
) -> Result<(), WifiError> {
    const KEEP_TRYING: Duration = Duration::from_secs(150);
    const MOST_REFUSALS: u32 = 2;
    const LONGEST_DELAY: Duration = Duration::from_secs(15);

    wifi.set_configuration(&Configuration::Client(ClientConfiguration {
        ssid: ssid
            .try_into()
            .map_err(|_| WifiError::Connect("SSID too long".into()))?,
        password: password
            .try_into()
            .map_err(|_| WifiError::Connect("password too long".into()))?,
        auth_method: if password.is_empty() {
            AuthMethod::None
        } else {
            AuthMethod::WPA2Personal
        },
        ..Default::default()
    }))
    .map_err(|e| WifiError::Connect(format!("set_config: {e}")))?;

    wifi.start()
        .map_err(|e| WifiError::Connect(format!("start: {e}")))?;

    let err =
        unsafe { esp_idf_svc::sys::esp_wifi_set_ps(esp_idf_svc::sys::wifi_ps_type_t_WIFI_PS_NONE) };
    if err != esp_idf_svc::sys::ESP_OK {
        warn!("WiFi: power saving still on: 0x{err:04x}");
    }
    let err = unsafe { esp_idf_svc::sys::esp_wifi_set_tx_done_cb(Some(count_sent)) };
    if err != esp_idf_svc::sys::ESP_OK {
        warn!("WiFi: acknowledgements can't be counted: 0x{err:04x}");
    }

    let started = Instant::now();
    let mut delay = Duration::from_secs(1);
    let mut attempt = 1;
    let mut refusals = 0;
    loop {
        info!("WiFi: connect attempt {attempt}");
        let Err(why) = connect(wifi) else {
            return Ok(());
        };
        refusals = if why == NotJoined::Refused {
            refusals + 1
        } else {
            0
        };
        if refusals == MOST_REFUSALS || started.elapsed() + delay >= KEEP_TRYING {
            *NOT_JOINED.lock().unwrap() = Some((ssid.into(), why));
            return Err(WifiError::Connect(format!(
                "{why:?} after {attempt} attempts"
            )));
        }
        info!("WiFi: retrying in {delay:?}");
        std::thread::sleep(delay);
        delay = (delay * 2).min(LONGEST_DELAY);
        attempt += 1;
    }
}

pub fn not_joined() -> Option<(String, NotJoined)> {
    NOT_JOINED.lock().unwrap().clone()
}

static NETWORKS: Mutex<Vec<Network>> = Mutex::new(Vec::new());

pub fn networks() -> Vec<Network> {
    NETWORKS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

// Only before the AP is up: the channel hop drops connected phones.
fn scan_networks(wifi: &mut BlockingWifi<EspWifi<'static>>) {
    let found = wifi
        .stop()
        .and_then(|()| {
            wifi.set_configuration(&Configuration::Client(ClientConfiguration::default()))
        })
        .and_then(|()| wifi.start())
        .and_then(|()| wifi.scan());
    if let Err(e) = wifi.stop() {
        warn!("WiFi: stop after scan failed: {e}");
    }
    let found = match found {
        Ok(found) => found,
        Err(e) => {
            warn!("WiFi: network scan failed: {e}");
            return;
        }
    };
    let list = network_list(
        found
            .iter()
            .map(|ap| Network {
                name: ap.ssid.as_str().to_string(),
                secured: ap.auth_method != Some(AuthMethod::None),
                rssi: ap.signal_strength,
            })
            .collect(),
    );
    info!("WiFi: {} networks in range", list.len());
    *NETWORKS.lock().unwrap_or_else(|e| e.into_inner()) = list;
}

/// Start SoftAP mode for WiFi provisioning.
fn start_softap(wifi: &mut BlockingWifi<EspWifi<'static>>, ssid: &str) -> Result<(), WifiError> {
    // Configure the SoftAP netif to use SOFTAP_LAN_IP with a /24 before the
    // radio is started — otherwise the ESP-IDF default 192.168.4.1 is
    // already baked in and clients will pick up the wrong subnet.
    apply_softap_ip_config();

    wifi.set_configuration(&Configuration::AccessPoint(AccessPointConfiguration {
        ssid: ssid
            .try_into()
            .map_err(|_| WifiError::Provision("SSID too long".into()))?,
        auth_method: AuthMethod::None,
        max_connections: 4,
        ..Default::default()
    }))
    .map_err(|e| WifiError::Provision(format!("set_config: {e}")))?;

    wifi.start()
        .map_err(|e| WifiError::Provision(format!("start: {e}")))?;
    set_power(POWERS[1]);

    info!(
        "SoftAP started: SSID='{ssid}' at {}.{}.{}.{}",
        SOFTAP_LAN_IP.0, SOFTAP_LAN_IP.1, SOFTAP_LAN_IP.2, SOFTAP_LAN_IP.3
    );
    Ok(())
}

/// Compose a unique-per-device SoftAP SSID from the last 3 MAC bytes.
/// Falls back to `miniDSP-Open-000000` if the MAC can't be read yet.
fn softap_ssid() -> String {
    let mac = read_any_wifi_mac().unwrap_or([0u8; 6]);
    format!(
        "{SOFTAP_SSID_PREFIX}{:02X}{:02X}{:02X}",
        mac[3], mac[4], mac[5]
    )
}

/// Read the STA MAC if available, otherwise the SoftAP MAC. Returns None if
/// the WiFi driver hasn't initialized yet (e.g. first-boot before NVS).
pub fn read_any_wifi_mac() -> Option<[u8; 6]> {
    use esp_idf_svc::sys::{
        esp_wifi_get_mac, wifi_interface_t_WIFI_IF_AP, wifi_interface_t_WIFI_IF_STA, ESP_OK,
    };
    unsafe {
        let mut mac = [0u8; 6];
        if esp_wifi_get_mac(wifi_interface_t_WIFI_IF_STA, mac.as_mut_ptr()) == ESP_OK {
            return Some(mac);
        }
        let mut mac = [0u8; 6];
        if esp_wifi_get_mac(wifi_interface_t_WIFI_IF_AP, mac.as_mut_ptr()) == ESP_OK {
            return Some(mac);
        }
    }
    None
}

/// Set the esp-netif hostname on the given interface key. Silently no-ops
/// if the interface hasn't been brought up yet (which is fine — the WiFi
/// stack creates them on first use, at which point ESP-IDF will reuse the
/// hostname we stashed on the config we'll reapply here).
fn set_netif_hostname(if_key: &[u8], hostname: &str) {
    use esp_idf_svc::sys::{esp_netif_get_handle_from_ifkey, esp_netif_set_hostname, ESP_OK};
    let cstr = match std::ffi::CString::new(hostname) {
        Ok(s) => s,
        Err(_) => return,
    };
    unsafe {
        let netif = esp_netif_get_handle_from_ifkey(if_key.as_ptr() as *const _);
        if netif.is_null() {
            return;
        }
        let ret = esp_netif_set_hostname(netif, cstr.as_ptr());
        if ret != ESP_OK {
            warn!("esp_netif_set_hostname({hostname}) failed: {ret}");
        } else {
            info!(
                "netif hostname set to '{hostname}' on if_key={}",
                std::str::from_utf8(&if_key[..if_key.len().saturating_sub(1)]).unwrap_or("?")
            );
        }
    }
}

/// Configure the SoftAP IP block (stop DHCPS, set ip_info, restart DHCPS).
/// Must be called BEFORE wifi.start() for the radio's DHCP server to use
/// the new range on first bind.
fn apply_softap_ip_config() {
    use esp_idf_svc::sys::{
        esp_ip4_addr_t, esp_netif_dhcps_start, esp_netif_dhcps_stop,
        esp_netif_get_handle_from_ifkey, esp_netif_ip_info_t, esp_netif_set_ip_info, ESP_OK,
    };
    unsafe {
        let netif = esp_netif_get_handle_from_ifkey(c"WIFI_AP_DEF".as_ptr());
        if netif.is_null() {
            warn!("SoftAP IP config: netif WIFI_AP_DEF not found");
            return;
        }
        // It's OK if dhcps isn't running yet — the stop call is a no-op.
        let _ = esp_netif_dhcps_stop(netif);

        let ip_u32 = (SOFTAP_LAN_IP.0 as u32)
            | ((SOFTAP_LAN_IP.1 as u32) << 8)
            | ((SOFTAP_LAN_IP.2 as u32) << 16)
            | ((SOFTAP_LAN_IP.3 as u32) << 24);
        let gw_u32 = ip_u32; // gateway == the ESP's own address
        let netmask_u32 = 0x00FFFFFFu32; // 255.255.255.0 in little-endian order

        let ip_info = esp_netif_ip_info_t {
            ip: esp_ip4_addr_t { addr: ip_u32 },
            netmask: esp_ip4_addr_t { addr: netmask_u32 },
            gw: esp_ip4_addr_t { addr: gw_u32 },
        };

        let ret = esp_netif_set_ip_info(netif, &ip_info);
        if ret != ESP_OK {
            warn!("esp_netif_set_ip_info failed: {ret}");
        }

        let ret = esp_netif_dhcps_start(netif);
        if ret != ESP_OK {
            warn!("esp_netif_dhcps_start failed: {ret}");
        }
    }
}

fn register_disconnect_reason_handler(
    sysloop: &EspSystemEventLoop,
) -> Result<EspSubscription<'static, System>, WifiError> {
    sysloop
        .subscribe::<WifiEvent, _>(move |event| {
            if let WifiEvent::StaDisconnected(disconnected) = event {
                let reason = disconnected.reason() as u32;
                LAST_DISCONNECT_REASON.store(reason, Ordering::Relaxed);
                WIFI_CONNECTED.store(false, Ordering::Relaxed);
                crate::led::set_mode(crate::led::LedMode::WifiConnecting);
            }
        })
        .map_err(|e| WifiError::Init(format!("wifi disconnect subscription: {e}")))
}

// ---------------------------------------------------------------------------
// WiFi monitor — auto-reconnect background thread
// ---------------------------------------------------------------------------

/// Start a thread that reconnects STA WiFi. It owns the whole handle: dropping
/// the disconnect subscription would unregister the event handler.
pub fn start_monitor(handle: WifiHandle) -> Result<(), std::io::Error> {
    std::thread::Builder::new()
        .name("wifi_mon".into())
        .stack_size(8192)
        .spawn(move || monitor_loop(handle))
        .map(|_| ())
}

fn monitor_loop(mut handle: WifiHandle) {
    const CHECK_INTERVAL: Duration = Duration::from_secs(5);
    const MIN_BACKOFF: Duration = Duration::from_secs(1);
    const MAX_BACKOFF: Duration = Duration::from_secs(60);
    let mut backoff = MIN_BACKOFF;
    let mut down_since: Option<Instant> = None;
    let mut unheard_checks = 0;

    info!("WiFi monitor started");

    loop {
        std::thread::sleep(CHECK_INTERVAL);

        if handle.wifi.wifi().is_up().unwrap_or(false) {
            let was_down = down_since.take().is_some();
            if was_down || !WIFI_CONNECTED.load(Ordering::Relaxed) {
                let ip = handle
                    .wifi
                    .wifi()
                    .sta_netif()
                    .get_ip_info()
                    .map(|info| format!("{}", info.ip))
                    .unwrap_or_else(|_| "unknown".into());
                info!("WiFi reconnected: {ip}");
                LAST_DISCONNECT_REASON.store(0, Ordering::Relaxed);
                WIFI_CONNECTED.store(true, Ordering::Relaxed);
                crate::led::set_mode(crate::led::LedMode::Operational);
                backoff = MIN_BACKOFF;
            }
            if let Some(is_unheard) = is_unheard() {
                unheard_checks = if is_unheard { unheard_checks + 1 } else { 0 };
            }
            if unheard_checks == 2 {
                change_power();
                unheard_checks = 0;
            }
            continue;
        }

        let since = *down_since.get_or_insert_with(|| {
            warn!("WiFi disconnected — starting reconnect loop");
            WIFI_CONNECTED.store(false, Ordering::Relaxed);
            crate::led::set_mode(crate::led::LedMode::WifiConnecting);
            Instant::now()
        });
        if since.elapsed() >= OUTAGE_RESTART {
            warn!("WiFi: no network for {OUTAGE_RESTART:?}; restarting");
            crate::restart_when_idle();
        }

        let reason = last_disconnect_reason();
        info!(
            "WiFi: reconnect attempt (reason: {reason} {}, backoff: {backoff:?})",
            disconnect_reason_name(reason),
        );
        if connect(&mut handle.wifi).is_err() {
            std::thread::sleep(backoff);
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

pub fn softap_station_count() -> i32 {
    let mut list = esp_idf_svc::sys::wifi_sta_list_t::default();
    let err = unsafe { esp_idf_svc::sys::esp_wifi_ap_get_sta_list(&mut list) };
    if err == esp_idf_svc::sys::ESP_OK {
        list.num
    } else {
        0
    }
}

fn disconnect_reason_name(reason: u32) -> &'static str {
    match reason {
        WIFI_REASON_UNSPECIFIED => "unspecified",
        WIFI_REASON_AUTH_EXPIRE => "auth_expire",
        WIFI_REASON_ASSOC_EXPIRE => "assoc_expire",
        WIFI_REASON_MIC_FAILURE => "mic_failure",
        WIFI_REASON_4WAY_HANDSHAKE_TIMEOUT => "4way_handshake_timeout",
        WIFI_REASON_MISSING_ACKS => "missing_acks",
        WIFI_REASON_BEACON_TIMEOUT => "beacon_timeout",
        WIFI_REASON_NO_AP_FOUND => "no_ap_found",
        WIFI_REASON_AUTH_FAIL => "auth_fail",
        WIFI_REASON_HANDSHAKE_TIMEOUT => "handshake_timeout",
        WIFI_REASON_NO_AP_FOUND_W_COMPATIBLE_SECURITY => "no_ap_found_compatible_security",
        WIFI_REASON_NO_AP_FOUND_IN_AUTHMODE_THRESHOLD => "no_ap_found_authmode_threshold",
        WIFI_REASON_NO_AP_FOUND_IN_RSSI_THRESHOLD => "no_ap_found_rssi_threshold",
        _ => "other",
    }
}

// ---------------------------------------------------------------------------
// Captive portal DNS hijack
// ---------------------------------------------------------------------------

/// Start a DNS server that responds to ALL queries with the given IP.
/// This triggers captive portal detection on phones (iOS, Android, Windows).
pub fn start_captive_dns(ip: std::net::Ipv4Addr) {
    std::thread::Builder::new()
        .name("dns_cp".into())
        .stack_size(8192)
        .spawn(move || captive_dns_loop(ip))
        .expect("failed to spawn captive DNS thread");
    info!("Captive portal DNS started (all queries → {ip})");
}

fn captive_dns_loop(ip: std::net::Ipv4Addr) {
    use std::net::UdpSocket;

    let socket = match UdpSocket::bind("0.0.0.0:53") {
        Ok(s) => {
            info!("DNS server bound to 0.0.0.0:53");
            s
        }
        Err(e) => {
            warn!("DNS bind failed: {e}");
            return;
        }
    };

    let mut buf = [0u8; 512];
    let mut query_count: u32 = 0;
    loop {
        let (len, src) = match socket.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e) => {
                warn!("DNS recv error: {e}");
                continue;
            }
        };

        query_count += 1;
        if query_count <= 20 || query_count.is_multiple_of(100) {
            info!("DNS #{query_count} from {src} (len={len}) → {ip}");
        }

        if let Some(reply) = crate::service_input::captive_dns_reply(&buf[..len], ip.octets()) {
            let _ = socket.send_to(&reply, src);
        }
    }
}

// ---------------------------------------------------------------------------
// NVS credentials
// ---------------------------------------------------------------------------

/// True if STA credentials are saved, i.e. SoftAP mode means STA failed
/// rather than that the board was never provisioned.
pub fn has_saved_credentials(nvs: &EspDefaultNvsPartition) -> bool {
    read_credentials(nvs).is_some()
}

fn read_credentials(nvs: &EspDefaultNvsPartition) -> Option<(String, String)> {
    let nvs = EspNvs::<NvsDefault>::new(nvs.clone(), NVS_NAMESPACE, false).ok()?;

    let mut ssid_buf = [0u8; 33];
    let mut pass_buf = [0u8; 65];

    let ssid = nvs.get_str(NVS_KEY_SSID, &mut ssid_buf).ok()??;
    let pass = nvs.get_str(NVS_KEY_PASS, &mut pass_buf).ok()?.unwrap_or("");

    if ssid.is_empty() {
        return None;
    }

    Some((ssid.to_string(), pass.to_string()))
}

/// Save WiFi credentials to NVS.
pub fn save_credentials(
    nvs: &EspDefaultNvsPartition,
    ssid: &str,
    password: &str,
) -> Result<(), WifiError> {
    let nvs = EspNvs::<NvsDefault>::new(nvs.clone(), NVS_NAMESPACE, true)
        .map_err(|e| WifiError::Provision(format!("NVS open: {e}")))?;

    nvs.set_str(NVS_KEY_SSID, ssid)
        .map_err(|e| WifiError::Provision(format!("NVS write ssid: {e}")))?;
    nvs.set_str(NVS_KEY_PASS, password)
        .map_err(|e| WifiError::Provision(format!("NVS write pass: {e}")))?;

    info!("WiFi credentials saved to NVS");
    Ok(())
}

/// Clear saved WiFi credentials from NVS so the next boot falls back to provisioning.
pub fn clear_credentials(nvs: &EspDefaultNvsPartition) -> Result<(), WifiError> {
    let nvs = EspNvs::<NvsDefault>::new(nvs.clone(), NVS_NAMESPACE, true)
        .map_err(|e| WifiError::Provision(format!("NVS open: {e}")))?;

    for key in [NVS_KEY_SSID, NVS_KEY_PASS] {
        nvs.remove(key)
            .map_err(|e| WifiError::Provision(format!("NVS remove {key}: {e}")))?;
    }

    info!("WiFi credentials cleared from NVS");
    Ok(())
}

/// Read the actual SoftAP IP from the ESP-IDF network interface.
/// Falls back to [`SOFTAP_LAN_IP`] if the interface isn't available.
pub fn get_softap_ip() -> std::net::Ipv4Addr {
    unsafe {
        let netif = esp_idf_svc::sys::esp_netif_get_handle_from_ifkey(c"WIFI_AP_DEF".as_ptr());
        if !netif.is_null() {
            let mut ip_info: esp_idf_svc::sys::esp_netif_ip_info_t = core::mem::zeroed();
            if esp_idf_svc::sys::esp_netif_get_ip_info(netif, &mut ip_info)
                == esp_idf_svc::sys::ESP_OK
            {
                let ip = ip_info.ip.addr;
                if ip != 0 {
                    return std::net::Ipv4Addr::new(
                        (ip & 0xFF) as u8,
                        ((ip >> 8) & 0xFF) as u8,
                        ((ip >> 16) & 0xFF) as u8,
                        ((ip >> 24) & 0xFF) as u8,
                    );
                }
            }
        }
    }
    std::net::Ipv4Addr::new(
        SOFTAP_LAN_IP.0,
        SOFTAP_LAN_IP.1,
        SOFTAP_LAN_IP.2,
        SOFTAP_LAN_IP.3,
    )
}

/// Configure DHCP server for captive portal:
/// - Option 6 (DNS server) → AP IP so clients send DNS to us
/// - Option 114 (RFC 8910 captive portal URI) → http://<AP IP>
pub fn configure_dhcp_for_captive_portal(ip: std::net::Ipv4Addr) {
    unsafe {
        let netif = esp_idf_svc::sys::esp_netif_get_handle_from_ifkey(c"WIFI_AP_DEF".as_ptr());
        if netif.is_null() {
            warn!("DHCP captive portal: netif not found");
            return;
        }

        // Stop DHCP server to reconfigure
        esp_idf_svc::sys::esp_netif_dhcps_stop(netif);

        // Set DNS server for the AP interface so DHCP advertises it to clients
        let ip_bytes = ip.octets();
        let dns_info = esp_idf_svc::sys::esp_netif_dns_info_t {
            ip: esp_idf_svc::sys::esp_ip_addr_t {
                u_addr: esp_idf_svc::sys::_ip_addr__bindgen_ty_1 {
                    ip4: esp_idf_svc::sys::esp_ip4_addr_t {
                        addr: u32::from_le_bytes(ip_bytes),
                    },
                },
                type_: 0, // ESP_IPADDR_TYPE_V4
            },
        };
        let ret = esp_idf_svc::sys::esp_netif_set_dns_info(
            netif,
            esp_idf_svc::sys::esp_netif_dns_type_t_ESP_NETIF_DNS_MAIN,
            &dns_info as *const _ as *mut _,
        );
        if ret != esp_idf_svc::sys::ESP_OK {
            warn!("set DNS info failed: {ret}");
        } else {
            info!("DNS server set to {ip} for AP interface");
        }

        // Option 114: Captive portal URI. The DHCP server keeps this pointer
        // and runs strlen on it for every offer, so it is never freed.
        let Ok(uri) = std::ffi::CString::new(format!("http://{ip}")) else {
            return;
        };
        let uri_len = uri.as_bytes().len() as u32;
        let ret = esp_idf_svc::sys::esp_netif_dhcps_option(
            netif,
            esp_idf_svc::sys::esp_netif_dhcp_option_mode_t_ESP_NETIF_OP_SET,
            esp_idf_svc::sys::esp_netif_dhcp_option_id_t_ESP_NETIF_CAPTIVEPORTAL_URI,
            uri.into_raw().cast(),
            uri_len,
        );
        if ret != esp_idf_svc::sys::ESP_OK {
            warn!("DHCP Option 114 failed: {ret}");
        } else {
            info!("DHCP Option 114 set: http://{ip}");
        }

        // Restart DHCP server
        let ret = esp_idf_svc::sys::esp_netif_dhcps_start(netif);
        if ret != esp_idf_svc::sys::ESP_OK {
            warn!("DHCP restart failed: {ret}");
        }
    }
}
