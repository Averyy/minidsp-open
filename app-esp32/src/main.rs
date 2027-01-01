//! minidsp-open ESP32-S3 firmware
//!
//! USB Host HID -> MiniDSP protocol -> WiFi HTTP API.
//! Blocking architecture on ESP-IDF std.
//!
//! Boot sequence: docs/ref-esp32-boot.md. HTTP starts before USB, so a stuck
//! MiniDSP can't keep the board off the network.

use esp_idf_svc::sys;
use log::{error, info, warn};
use minidsp_protocol::preset_care::PresetCare;
use minidsp_protocol::programs::BridgeProgram;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[global_allocator]
static ALLOCATOR: psram::Allocator = psram::Allocator;

/// Main-loop heartbeat for the stall supervisor, in seconds since boot.
static MAIN_LOOP_ALIVE: AtomicU32 = AtomicU32::new(0);
/// When the main loop entered device-loss cleanup; 0 when it isn't in it.
static USB_CLEANUP_SINCE: AtomicU32 = AtomicU32::new(0);
/// Discovery plus interrupted-stream recovery can hold one pass about three minutes.
const MAIN_LOOP_STALL_SECS: u32 = 300;
/// Cleanup normally finishes in under ten seconds.
const USB_CLEANUP_STALL_SECS: u32 = 30;
/// A healthy endpoint halt finishes within a frame or two.
const HALT_DUMP_AFTER_MS: u32 = 2_000;

/// Longer than a snapshot restore that has to wait for the MiniDSP once.
const RESTART_WAIT: Duration = Duration::from_secs(180);
const LAST_ANSWER_TIME: Duration = Duration::from_secs(1);
const NETWORK_RETRY: Duration = Duration::from_secs(5 * 60);
const NVS_RETRY: Duration = Duration::from_secs(10);
const USB_OPEN_FAILURES_BEFORE_RESTART: u32 = 4;

static RUNTIME: OnceLock<(
    http::SharedDeviceState,
    usb_audio::SharedAudioState,
    ezbeq::SharedEzBeqState,
)> = OnceLock::new();
static USB_HOST_STARTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn usb_host_started() -> bool {
    USB_HOST_STARTED.load(Ordering::Acquire)
}

static MAIN_THREAD: OnceLock<std::thread::Thread> = OnceLock::new();

pub(crate) fn wake_main_loop() {
    if let Some(main) = MAIN_THREAD.get() {
        main.unpark();
    }
}

pub(crate) fn is_playing() -> bool {
    RUNTIME
        .get()
        .is_some_and(|(_, audio, _)| audio.is_playing())
}

pub(crate) fn wait_until_silent() {
    while is_playing() {
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(crate) fn restart_when_idle() -> ! {
    let deadline = Instant::now() + RESTART_WAIT;
    let mut device = None;
    http::finish_requests(deadline);
    if let Some((devices, audio, _)) = RUNTIME.get() {
        while audio.is_playing() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        device = http::get_device(devices);
    }
    let _operation = device.as_ref().and_then(|dev| {
        dev.begin_operation_after_programs(deadline.saturating_duration_since(Instant::now()))
    });
    if let Some(dev) = &device {
        psram::external(|| dev.save_changed_presets());
    }
    if let Some((_, _, beq)) = RUNTIME.get() {
        psram::external(|| ezbeq::save_films(beq));
    }
    std::thread::sleep(LAST_ANSWER_TIME);
    unsafe { sys::esp_restart() };
}

fn uptime_secs() -> u32 {
    (unsafe { sys::esp_timer_get_time() } / 1_000_000) as u32
}

fn current_stall() -> Option<(&'static str, u32)> {
    let now = uptime_secs();
    let cleanup_since = USB_CLEANUP_SINCE.load(Ordering::Relaxed);
    let cleanup_secs = now.saturating_sub(cleanup_since);
    if cleanup_since != 0 && cleanup_secs > USB_CLEANUP_STALL_SECS {
        return Some(("USB cleanup", cleanup_secs));
    }
    // Either can hang on any task, not only in the main loop's cleanup: an
    // HTTP handler stuck in a halt takes the server down, and a playback
    // stuck in one keeps the board busy.
    for (what, started) in pending_usb_calls() {
        let secs = started.map_or(0, ms_since) / 1000;
        if secs > USB_CLEANUP_STALL_SECS {
            return Some((what, secs));
        }
    }
    let secs = now.saturating_sub(MAIN_LOOP_ALIVE.load(Ordering::Relaxed));
    (secs > MAIN_LOOP_STALL_SECS).then_some(("the main loop", secs))
}

fn pending_usb_calls() -> [(&'static str, Option<u32>); 2] {
    [
        ("a USB endpoint halt", usb_hid::halt_started_ms()),
        ("closing USB audio", usb_audio::teardown_started_ms()),
    ]
}

fn ms_since(started: u32) -> u32 {
    ((unsafe { sys::esp_timer_get_time() } / 1000) as u32).wrapping_sub(started)
}

/// Log the controller registers once per USB call that outlives a healthy one.
fn dump_pending_halt(dumped: &mut [u32; 2]) {
    for ((what, started), dumped) in pending_usb_calls().into_iter().zip(dumped) {
        let Some(started) = started else { continue };
        if started != *dumped && ms_since(started) >= HALT_DUMP_AFTER_MS {
            *dumped = started;
            usb_dwc::log_controller_state(&format!("{what} pending"));
        }
    }
}

/// A USB host call that never returns (a channel halt whose interrupt never
/// comes) leaves its task holding the HID bus lock, and the main loop then
/// waits on that lock forever. Restart instead of hanging; the boot flags
/// cover a stream it interrupts.
fn start_stall_supervisor() -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("stall_sup".into())
        .stack_size(4 * 1024)
        .spawn(|| {
            let mut halt_dumped = [0; 2];
            loop {
                std::thread::sleep(Duration::from_secs(5));
                dump_pending_halt(&mut halt_dumped);
                if let Some((what, secs)) = current_stall() {
                    error!("{what} stalled for {secs} s, likely on a USB host call that never returned; restarting");
                    std::thread::sleep(Duration::from_millis(200));
                    unsafe { sys::esp_restart() };
                }
            }
        })?;
    Ok(())
}

mod auth;
mod device;
mod diagnostics;
mod ezbeq;
mod fir;
mod http;
mod known_presets;
mod led;
mod operation;
mod ota;
mod playback_cleanup;
mod preset_care;
mod preset_watch;
mod psram;
mod restores;
mod resume;
mod service_input;
mod settings;
mod snapshot;
mod storage;
mod tcp_bridge;
mod threads;
mod updater;
mod usb_audio;
mod usb_dwc;
mod usb_hid;
mod usb_schedule;
mod wifi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UsbState {
    Absent,
    ProtocolReady,
}

fn reset_reason_label(reason: sys::esp_reset_reason_t) -> &'static str {
    match reason {
        sys::esp_reset_reason_t_ESP_RST_UNKNOWN => "unknown",
        sys::esp_reset_reason_t_ESP_RST_POWERON => "power-on",
        sys::esp_reset_reason_t_ESP_RST_EXT => "external-pin",
        sys::esp_reset_reason_t_ESP_RST_SW => "software",
        sys::esp_reset_reason_t_ESP_RST_PANIC => "panic",
        sys::esp_reset_reason_t_ESP_RST_INT_WDT => "interrupt-watchdog",
        sys::esp_reset_reason_t_ESP_RST_TASK_WDT => "task-watchdog",
        sys::esp_reset_reason_t_ESP_RST_WDT => "watchdog",
        sys::esp_reset_reason_t_ESP_RST_DEEPSLEEP => "deep-sleep",
        sys::esp_reset_reason_t_ESP_RST_BROWNOUT => "brownout",
        sys::esp_reset_reason_t_ESP_RST_SDIO => "sdio",
        sys::esp_reset_reason_t_ESP_RST_USB => "usb",
        sys::esp_reset_reason_t_ESP_RST_JTAG => "jtag",
        sys::esp_reset_reason_t_ESP_RST_EFUSE => "efuse",
        sys::esp_reset_reason_t_ESP_RST_PWR_GLITCH => "power-glitch",
        sys::esp_reset_reason_t_ESP_RST_CPU_LOCKUP => "cpu-lockup",
        _ => "other",
    }
}

fn main() {
    sys::link_patches();

    // Initialize ring buffer logger (before EspLogger so we capture everything)
    diagnostics::init_logger();

    if let Err(e) = led::start() {
        warn!("LED thread not started: {e}");
    }

    let reset_reason = unsafe { sys::esp_reset_reason() };
    info!(
        "minidsp-open v{} ({}) starting (reset reason: {} / {})",
        ota::FIRMWARE_VERSION,
        ota::FIRMWARE_BUILD,
        reset_reason as i32,
        reset_reason_label(reset_reason)
    );

    // Initialize NVS (required for WiFi credentials)
    let nvs = esp_idf_svc::nvs::EspDefaultNvsPartition::take().expect("failed to initialize NVS");
    settings::load(&nvs);
    usb_audio::load_stream_flag(&nvs);

    // Mount LittleFS data partition (ezBEQ catalogue, UI, config)
    match storage::mount() {
        Ok(info) => info!(
            "storage: {:.1}MB total, {:.1}KB used",
            info.total_bytes as f64 / (1024.0 * 1024.0),
            info.used_bytes as f64 / 1024.0,
        ),
        Err(e) => error!("LittleFS mount failed: {e} — data partition unavailable"),
    }

    // WiFi connection (or provisioning)
    diagnostics::log_internal_heap("before WiFi");
    info!("WiFi setup");
    led::set_mode(led::LedMode::WifiConnecting);
    let wifi_handle = match wifi::connect_or_provision(nvs.clone()) {
        Ok(handle) => {
            if handle.is_sta {
                info!("WiFi connected (STA mode)");
                led::set_mode(led::LedMode::Operational);
            } else {
                info!("WiFi in SoftAP provisioning mode");
                led::set_mode(led::LedMode::ProvisioningAp);
            }
            Some(handle)
        }
        Err(e) => {
            error!("WiFi failed: {e} — continuing without network");
            led::set_mode(led::LedMode::Fatal);
            None
        }
    };

    auth::network_ready();

    let wifi_is_sta = wifi_handle.as_ref().is_some_and(|h| h.is_sta);

    // A freshly OTA-updated image must prove it's reachable or roll back.
    if let Err(e) = ota::start_health_check(wifi::has_saved_credentials(&nvs)) {
        error!("failed to spawn OTA health check: {e}");
    }

    // Shared device state (None until USB device is probed)
    let device_state: http::SharedDeviceState = Arc::new(Mutex::new(None));
    let audio_state = usb_audio::AudioState::new();

    // Shared ezBEQ slot state (initialized when device is probed, used in STA mode only)
    let beq_state: ezbeq::SharedEzBeqState = Arc::new(Mutex::new(ezbeq::EzBeqState::new()));

    let _ = RUNTIME.set((device_state.clone(), audio_state.clone(), beq_state.clone()));
    let setup_ap = wifi_handle.as_ref().is_some_and(|h| !h.is_sta);
    let retry_from_setup_ap = setup_ap && wifi::has_saved_credentials(&nvs);
    let mut network_failed = wifi_handle.is_none();

    // HTTP server, before USB init: phone captive portal detection has
    // a ~5s timeout, and USB discovery can block far longer.
    if wifi_handle.is_some() {
        diagnostics::log_internal_heap("before HTTP");
        let ap_ip = setup_ap.then(|| {
            let ap_ip = wifi::get_softap_ip();
            wifi::configure_dhcp_for_captive_portal(ap_ip);
            wifi::start_captive_dns(ap_ip);
            ap_ip
        });
        let port = if setup_ap { 80 } else { 5380 };
        info!("starting HTTP server on port {port}");
        match http::start(
            device_state.clone(),
            audio_state.clone(),
            port,
            nvs.clone(),
            ap_ip,
            (!setup_ap).then(|| beq_state.clone()),
        ) {
            Ok(server) => {
                info!("HTTP server running on port {port}");
                // Handlers build large structures from small allocations.
                if !psram::prefer_for_task(c"httpd") {
                    warn!("HTTP handlers allocate in internal RAM: no httpd task to move to PSRAM");
                }
                Box::leak(Box::new(server));
                ota::mark_http_ready();
            }
            Err(e) => {
                error!("HTTP server failed: {e}");
                network_failed = true;
            }
        }
    }

    if let Some(handle) = wifi_handle {
        if handle.is_sta {
            if let Err(e) = wifi::start_monitor(handle) {
                error!("failed to spawn WiFi monitor thread: {e}");
            }
        } else {
            Box::leak(Box::new(handle));
        }
    }

    // USB Host HID initialization (sets up host library + background threads)
    diagnostics::log_internal_heap("after HTTP");
    info!("USB Host HID setup");
    MAIN_LOOP_ALIVE.store(uptime_secs(), Ordering::Relaxed);
    if let Err(e) = start_stall_supervisor() {
        error!("failed to spawn the stall supervisor: {e}");
    }
    let bus = match usb_hid::UsbHidBus::init() {
        Ok(bus) => {
            USB_HOST_STARTED.store(true, Ordering::Release);
            Some(Arc::new(bus))
        }
        Err(e) => {
            error!("USB HID init failed: {e} — USB will not be available");
            led::set_mode(led::LedMode::Fatal);
            None
        }
    };
    // Wait for MiniDSP device (up to 30s)
    let mut usb_state = UsbState::Absent;
    let mut care = PresetCare::default();
    if bus.is_some() {
        // Register the UAC2 client before the first HID attach/probe pass so
        // a MiniDSP already present at boot still delivers the audio connect
        // callback without needing a second physical reconnect.
        ensure_audio_driver_installed(&audio_state);
    }
    if let Some(ref bus) = bus {
        usb_hid::register_global_bus(bus.clone());
        match attach_device(
            bus,
            Duration::from_secs(30),
            &device_state,
            &beq_state,
            &nvs,
            &mut care,
        ) {
            Ok(()) => {
                usb_state = UsbState::ProtocolReady;
                ensure_audio_driver_installed(&audio_state);
                audio_state.resume_opening("initial HID attach complete");
                led::set_device_ready(true);
            }
            Err(e) => {
                usb_state = UsbState::Absent;
                warn!("No MiniDSP device found: {e} — will retry in background");
                audio_state.pause_opening("initial HID attach failed");
                led::set_device_ready(false);
            }
        }
    }

    // mDNS advertisement (only in STA mode)
    #[cfg(any(esp_idf_comp_mdns_enabled, esp_idf_comp_espressif__mdns_enabled))]
    let mut mdns = wifi_is_sta.then(Mdns::start).flatten();
    #[cfg(any(esp_idf_comp_mdns_enabled, esp_idf_comp_espressif__mdns_enabled))]
    if let Some(mdns) = mdns.as_mut() {
        mdns.advertise(&device_state);
    }
    #[cfg(not(any(esp_idf_comp_mdns_enabled, esp_idf_comp_espressif__mdns_enabled)))]
    if wifi_is_sta {
        warn!("mDNS not available (component not enabled in ESP-IDF build)");
    }

    // TCP bridge (port 5333) — Device Console compatibility
    if wifi_is_sta {
        let tcp_state = device_state.clone();
        let tcp_audio = audio_state.clone();
        if let Err(e) = std::thread::Builder::new()
            .name("tcp_brg".into())
            .stack_size(8 * 1024)
            .spawn(move || {
                psram::external(|| run_tcp_bridge(tcp_state, tcp_audio));
            })
        {
            error!("failed to spawn TCP bridge: {e}");
        }
    }

    // UDP discovery broadcast (port 3999)
    if wifi_is_sta {
        let udp_state = device_state.clone();
        // Sockets only, never flash: its stack can live in PSRAM.
        if let Err(e) = threads::spawn_psram_thread(c"udp_disc", "udp_disc", 8192, move || {
            udp_discovery(udp_state);
        }) {
            error!("failed to spawn UDP discovery: {e}");
        }
    }

    // Background updaters. They start after the WiFi monitor, which
    // reconnect stability depends on, has claimed its task.
    if wifi_is_sta {
        if let Err(e) = updater::start_background_updater(nvs.clone()) {
            error!("failed to spawn update thread: {e}");
        }
        if let Err(e) = ota::start_background_checker() {
            error!("failed to spawn firmware check thread: {e}");
        }
    }

    diagnostics::log_internal_heap("ready");
    diagnostics::capture_boot_task_names();
    diagnostics::log_task_stacks();
    info!("minidsp-open ready");

    auth::recovery_ready();
    // Main loop: diagnostics tick + USB device detection/reconnection
    let mut usb_backoff = Duration::from_secs(5);
    let mut usb_open_failures = 0;
    let mut scanned_attach = bus.as_ref().map_or(0, |bus| bus.attach_generation());
    let mut device_worked = device_state.lock().unwrap().is_some();
    let mut next_diagnostics = Instant::now();
    let mut next_usb_scan = Instant::now();
    let mut setup_ap_idle_since = Instant::now();
    let mut audio_close_pending = false;
    let mut audio_closed_with_hid = false;
    let mut next_nvs_save = Instant::now();
    let _ = MAIN_THREAD.set(std::thread::current());
    loop {
        MAIN_LOOP_ALIVE.store(uptime_secs(), Ordering::Relaxed);
        auth::maintenance();
        if Instant::now() >= next_nvs_save {
            let saved = usb_audio::persist_stream_flag(&nvs) & restores::save(&nvs);
            if !saved {
                next_nvs_save = Instant::now() + NVS_RETRY;
            }
        }
        #[cfg(any(esp_idf_comp_mdns_enabled, esp_idf_comp_espressif__mdns_enabled))]
        if let Some(mdns) = mdns.as_mut() {
            mdns.advertise(&device_state);
        }
        if Instant::now() >= next_diagnostics {
            diagnostics::tick();
            next_diagnostics = Instant::now() + Duration::from_secs(5);
        }

        if network_failed && uptime_secs() >= NETWORK_RETRY.as_secs() as u32 {
            warn!("WiFi or the web server did not start; restarting to try again");
            restart_when_idle();
        }
        if retry_from_setup_ap {
            if wifi::softap_station_count() > 0 {
                setup_ap_idle_since = Instant::now();
            } else if setup_ap_idle_since.elapsed() >= NETWORK_RETRY {
                info!("WiFi: nobody on the setup AP; restarting to retry the saved network");
                restart_when_idle();
            }
        }

        // Check for USB device — handles both initial detection and reconnection
        if let Some(ref bus) = bus {
            let has_device = device_state.lock().unwrap().is_some();
            let lost = has_device && !bus.is_connected();

            if lost {
                warn!("USB device lost — clearing device state");
                audio_state.pause_opening("HID session lost");
                audio_close_pending = true;
            }
            // An unplug during an open can go unreported to the audio side,
            // and the port stays dead until every client closes the device.
            // A playback session still owns its interface, so wait for it.
            if audio_close_pending && !audio_state.is_playing() {
                audio_close_pending = false;
                audio_closed_with_hid |= audio_state.pause_and_close_current("HID session lost");
            }
            if lost {
                USB_CLEANUP_SINCE.store(uptime_secs().max(1), Ordering::Relaxed);
                bus.cleanup_after_expected_disconnect("main loop device loss");
                USB_CLEANUP_SINCE.store(0, Ordering::Relaxed);
                if let Some(dev) = http::get_device(&device_state) {
                    let _operation = dev.begin_operation_after_programs(http::OPERATION_WAIT);
                    psram::external(|| dev.save_changed_presets());
                }
                *device_state.lock().unwrap() = None;
                // Until here a request could still find the device and resume.
                audio_state.pause_opening("HID session lost");
                usb_state = UsbState::Absent;
                led::set_device_ready(false);
                next_usb_scan = Instant::now();
            }

            if !audio_state.is_playing() {
                if let Some(dev) = http::get_device(&device_state) {
                    psram::external(|| {
                        dev.poll_active_preset();
                        preset_care::look_after(&mut care, &dev);
                        if dev.save_changed_presets_when_due() || dev.has_replaced_presets() {
                            ezbeq::show_known_presets(&beq_state, &dev);
                        }
                    });
                }
                psram::external(|| ezbeq::save_films(&beq_state));
            }

            // Scan if we don't have a working device (regardless of is_connected,
            // since non-MiniDSP devices can set the flag)
            let new_attach = bus.attach_generation() != scanned_attach;
            if device_state.lock().unwrap().is_none()
                && (new_attach || Instant::now() >= next_usb_scan)
            {
                scanned_attach = bus.attach_generation();
                if new_attach {
                    usb_backoff = Duration::from_secs(5);
                }
                log_usb_state_transition(&mut usb_state, UsbState::Absent, "device missing");
                info!("USB: scanning for device (timeout: {usb_backoff:?})");
                let scan_started = Instant::now();
                let attached =
                    attach_device(bus, usb_backoff, &device_state, &beq_state, &nvs, &mut care);
                match attached {
                    Ok(()) => {
                        usb_backoff = Duration::from_secs(5);
                        usb_open_failures = 0;
                        device_worked = true;
                        next_usb_scan = Instant::now();
                        usb_state = UsbState::ProtocolReady;
                        ensure_audio_driver_installed(&audio_state);
                        audio_state.resume_opening("HID protocol ready");
                        audio_close_pending = false;
                        if std::mem::take(&mut audio_closed_with_hid) {
                            audio_state.reopen_last_known("HID protocol ready");
                        }
                        led::set_device_ready(true);
                    }
                    Err(err) => {
                        // No device found within timeout — back off
                        audio_state.pause_opening("HID scan failed");
                        led::set_device_ready(false);
                        let retry_wait = usb_backoff.saturating_sub(scan_started.elapsed());
                        next_usb_scan = Instant::now() + retry_wait;
                        usb_backoff = (usb_backoff * 2).min(Duration::from_secs(60));
                        let found_nothing = matches!(err, usb_hid::UsbHidError::DeviceNotFound);
                        if matches!(err, usb_hid::UsbHidError::Init(_))
                            || bus.root_port_is_off()
                            || found_nothing && bus.has_present_device().unwrap_or(false)
                        {
                            usb_open_failures += 1;
                            warn!("USB: can't open the MiniDSP ({usb_open_failures}): {err}");
                        } else {
                            usb_open_failures = 0;
                        }
                        if matches!(err, usb_hid::UsbHidError::Unreadable) {
                            warn!("USB: {err}");
                        }
                        if device_worked && usb_open_failures >= USB_OPEN_FAILURES_BEFORE_RESTART {
                            error!("USB: restarting the board to open the MiniDSP again");
                            restart_when_idle();
                        }
                    }
                }
            }
        }

        std::thread::park_timeout(Duration::from_millis(250));
    }
}

fn ensure_audio_driver_installed(audio_state: &usb_audio::SharedAudioState) {
    if let Err(e) = usb_audio::install(audio_state.clone()) {
        error!("UAC2 audio init failed: {e} — audio playback unavailable");
    }
}

fn open_error_is_root_port_recoverable(err: &usb_hid::UsbHidError) -> bool {
    match err {
        usb_hid::UsbHidError::Timeout | usb_hid::UsbHidError::Transfer(_) => true,
        usb_hid::UsbHidError::Init(message) => {
            message.contains("interface_claim") || message.contains("alloc xfer")
        }
        _ => false,
    }
}

/// If the previous run reset mid-stream, the MiniDSP may be accepting USB
/// audio but silent (see `usb_audio::stream_was_interrupted`). Its own reboot
/// clears that, so reboot it before publishing it or opening audio.
fn recover_interrupted_stream(
    bus: &Arc<usb_hid::UsbHidBus>,
    state: Arc<device::DeviceState>,
    nvs: &esp_idf_svc::nvs::EspDefaultNvsPartition,
) -> Result<Arc<device::DeviceState>, usb_hid::UsbHidError> {
    if !usb_audio::stream_was_interrupted() {
        return Ok(state);
    }
    const MOST_ATTEMPTS: u32 = 3;
    static ATTEMPTS: AtomicU32 = AtomicU32::new(0);
    warn!("USB audio: the previous run reset mid-stream; rebooting the MiniDSP to clear a silent output");
    let rebooted = state.reboot_device();
    if rebooted.is_ok() || ATTEMPTS.fetch_add(1, Ordering::Relaxed) + 1 >= MOST_ATTEMPTS {
        usb_audio::clear_interrupted_stream(nvs);
    }
    if let Err(e) = rebooted {
        warn!("USB audio: MiniDSP reboot after an interrupted stream failed: {e}");
        return state.assert_connection_current().map(|()| state);
    }
    drop(state);
    // Let the reboot's disconnect land before looking for the device again.
    let deadline = Instant::now() + Duration::from_secs(10);
    while bus.is_connected() && Instant::now() < deadline {
        auth::responsive_sleep(Duration::from_millis(100));
    }
    discover_and_activate_device(bus, Duration::from_secs(60))
}

/// Nobody changes a preset before it is known that all are in order.
fn attach_device(
    bus: &Arc<usb_hid::UsbHidBus>,
    timeout: Duration,
    device_state: &http::SharedDeviceState,
    beq_state: &ezbeq::SharedEzBeqState,
    nvs: &esp_idf_svc::nvs::EspDefaultNvsPartition,
    care: &mut PresetCare,
) -> Result<(), usb_hid::UsbHidError> {
    psram::external(|| {
        let state = discover_and_activate_device(bus, timeout)
            .and_then(|state| recover_interrupted_stream(bus, state, nvs))?;
        restores::load_once(nvs);
        state.apply_pending_restore();
        let operation = state.try_begin_operation();
        activate_device(&state, device_state, beq_state, nvs)?;
        if operation.is_some() && preset_care::is_due(care, &state) {
            preset_care::check(care, &state);
        }
        Ok(())
    })
}

fn discover_and_activate_device(
    bus: &Arc<usb_hid::UsbHidBus>,
    timeout: Duration,
) -> Result<Arc<device::DeviceState>, usb_hid::UsbHidError> {
    info!("USB state: waiting for HID attach");
    match open_and_probe(bus, timeout) {
        Err(usb_hid::UsbHidError::Unreadable) => {
            bus.expect_device_start();
            bus.recycle_unreadable_device()?;
            open_and_probe(bus, timeout)
        }
        Err(err)
            if open_error_is_root_port_recoverable(&err)
                && bus.has_present_device().unwrap_or(false) =>
        {
            warn!("USB state: {err} with a device still present; recycling root port");
            bus.recycle_root_port("open recovery")?;
            info!("USB state: waiting for HID attach after root-port recycle");
            open_and_probe(bus, timeout)
        }
        result => result,
    }
}

fn open_and_probe(
    bus: &Arc<usb_hid::UsbHidBus>,
    timeout: Duration,
) -> Result<Arc<device::DeviceState>, usb_hid::UsbHidError> {
    bus.wait_for_device(timeout)?;
    info!("USB state: HID session ready");
    if usb_hid::restart_is_due() {
        bus.restart_device()?;
        return Err(usb_hid::UsbHidError::Disconnected);
    }
    let result = probe_device_with_retries(bus.clone(), Duration::from_secs(20));
    let start = bus.device_started_at().filter(|_| result.is_ok());
    if let Some(start) = start {
        device::unfinished().note_start_at(start);
    }
    if result.is_ok() || !device::unfinished().is_updating(Instant::now()) {
        bus.note_probe(result.as_ref().map(|_| ()));
    }
    result
}

fn probe_device_with_retries(
    bus: Arc<usb_hid::UsbHidBus>,
    warmup_window: Duration,
) -> Result<Arc<device::DeviceState>, usb_hid::UsbHidError> {
    const PROBE_COMMAND_TIMEOUT: Duration = Duration::from_secs(20);
    const RETRY_DELAY: Duration = Duration::from_millis(500);

    let deadline = Instant::now() + warmup_window;
    let mut attempt = 0usize;

    let final_err = loop {
        attempt += 1;
        info!("USB state: probing protocol (attempt {attempt})");
        let err = match device::DeviceState::probe_with_timeout(bus.clone(), PROBE_COMMAND_TIMEOUT)
        {
            Ok(state) => {
                info!("USB state: protocol ready after {attempt} attempt(s)");
                return Ok(state);
            }
            Err(usb_hid::UsbHidError::Protocol(msg)) => {
                warn!("USB state: protocol not ready on attempt {attempt}: {msg}");
                usb_hid::UsbHidError::Protocol(msg)
            }
            Err(usb_hid::UsbHidError::Timeout) => {
                warn!("USB state: timeout during probe attempt {attempt}");
                usb_hid::UsbHidError::Timeout
            }
            Err(usb_hid::UsbHidError::Transfer(msg)) => {
                warn!("USB state: transport failure during probe attempt {attempt}: {msg}");
                if bus.is_connected() {
                    match bus.reopen_present_device() {
                        Ok(Some((_vid, _pid))) => info!("USB state: reopened HID session"),
                        Ok(None) => warn!("USB state: no present device found while reopening HID"),
                        Err(err) => warn!("USB state: HID reopen failed: {err}"),
                    }
                } else {
                    return Err(usb_hid::UsbHidError::Disconnected);
                }
                usb_hid::UsbHidError::Transfer(msg)
            }
            Err(usb_hid::UsbHidError::Disconnected) => {
                warn!("USB state: device disconnected during probe");
                return Err(usb_hid::UsbHidError::Disconnected);
            }
            Err(err) => return Err(err),
        };

        if Instant::now() >= deadline || usb_hid::restart_is_due() {
            break err;
        }
        if !(bus.is_connected() || bus.has_present_device().unwrap_or(false)) {
            return Err(usb_hid::UsbHidError::Disconnected);
        }
        auth::responsive_sleep(RETRY_DELAY);
    };

    Err(final_err)
}

/// The settings stay locked until the device can be found, so whoever changes them
/// next applies them to it.
fn activate_device(
    state: &Arc<device::DeviceState>,
    device_state: &http::SharedDeviceState,
    beq_state: &ezbeq::SharedEzBeqState,
    nvs: &esp_idf_svc::nvs::EspDefaultNvsPartition,
) -> Result<(), usb_hid::UsbHidError> {
    info!(
        "device: {} (hw_id={}, dsp={})",
        state.product_name(),
        state.hw_id().hw_id,
        state.dsp_version()
    );

    state.load_known_presets(nvs);
    ezbeq::device_connected(beq_state, state);

    let settings = settings::SETTINGS
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if let Err(err) = state.enforce_volume_settings(*settings) {
        error!("cannot enforce maximum volume on connected device: {err}");
        return Err(err);
    }
    *device_state.lock().unwrap() = Some(state.clone());
    Ok(())
}

fn log_usb_state_transition(current: &mut UsbState, next: UsbState, reason: &str) {
    if *current != next {
        info!("USB state: {current:?} -> {next:?} ({reason})");
        *current = next;
    }
}

#[cfg(any(esp_idf_comp_mdns_enabled, esp_idf_comp_espressif__mdns_enabled))]
struct Mdns {
    mdns: esp_idf_svc::mdns::EspMdns,
    hostname: String,
    advertised_at: Instant,
}

#[cfg(any(esp_idf_comp_mdns_enabled, esp_idf_comp_espressif__mdns_enabled))]
impl Mdns {
    fn start() -> Option<Self> {
        match esp_idf_svc::mdns::EspMdns::take() {
            Ok(mdns) => Some(Self {
                mdns,
                hostname: String::new(),
                advertised_at: Instant::now(),
            }),
            Err(e) => {
                warn!("mDNS init failed: {e}");
                None
            }
        }
    }

    fn advertise(&mut self, device_state: &http::SharedDeviceState) {
        const ANNOUNCED_AFTER: Duration = Duration::from_secs(6);
        let device = http::get_device(device_state);
        let hostname = match &device {
            Some(dev) => format!("minidsp-{}", dev.serial()),
            None if self.hostname.is_empty() => "minidsp".to_string(),
            None => return,
        };
        if hostname == self.hostname {
            return;
        }
        if !self.hostname.is_empty() {
            if self.advertised_at.elapsed() < ANNOUNCED_AFTER {
                return;
            }
            if let Err(e) = self.mdns.remove_service("_minidsp", "_tcp") {
                warn!("mDNS remove_service failed: {e}");
            }
        }
        if let Err(e) = self.mdns.set_hostname(&hostname) {
            warn!("mDNS set_hostname failed: {e}");
            return;
        }
        let txt_records = device.map_or(vec![], |dev| {
            vec![
                ("hw_id", dev.hw_id().hw_id.to_string()),
                ("dsp_version", dev.dsp_version().to_string()),
                ("serial", dev.serial().to_string()),
                ("product", dev.product_name().to_string()),
            ]
        });
        let txt: Vec<(&str, &str)> = txt_records.iter().map(|(k, v)| (*k, v.as_str())).collect();
        match self.mdns.add_service(
            Some(&format!("{hostname}-http")),
            "_minidsp",
            "_tcp",
            5380,
            &txt,
        ) {
            Ok(()) => info!("mDNS: advertising {hostname}.local _minidsp._tcp:5380"),
            Err(e) => warn!("mDNS add_service failed: {e}"),
        }
        self.hostname = hostname;
        self.advertised_at = Instant::now();
    }
}

fn run_tcp_bridge(state: http::SharedDeviceState, audio_state: usb_audio::SharedAudioState) {
    const ERROR_REPLY: [u8; 1] = [minidsp_protocol::commands::RESP_ERROR];

    let answer = |program: &mut BridgeProgram, payload: &[u8]| {
        if audio_state.is_playing() {
            warn!("TCP bridge: rejecting command during playback");
            return ERROR_REPLY.to_vec();
        }
        let Some(dev) = http::get_device(&state) else {
            warn!("TCP bridge: no device connected");
            return ERROR_REPLY.to_vec();
        };
        http::tcp_bridge_command_with_audio_coordination(
            &state,
            &audio_state,
            &dev,
            program,
            payload,
        )
        .unwrap_or_else(|err| {
            warn!("TCP bridge: device error: {err}");
            ERROR_REPLY.to_vec()
        })
    };
    // The optional password has no TCP equivalent, so the bridge stops
    // listening while one is set.
    loop {
        while auth::protected() {
            std::thread::sleep(Duration::from_millis(250));
        }
        let listener = std::net::TcpListener::bind("0.0.0.0:5333").and_then(|listener| {
            listener.set_nonblocking(true)?;
            Ok(listener)
        });
        match listener {
            Ok(listener) => {
                info!("TCP bridge listening on port 5333");
                tcp_bridge::serve(
                    &listener,
                    auth::protected,
                    configure_bridge_client,
                    answer,
                    |program| http::end_bridge_session(&state, program),
                );
                info!("TCP bridge: stopped while password protection is on");
            }
            Err(e) => {
                error!("TCP bridge: failed to bind port 5333: {e}");
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    }
}

fn configure_bridge_client(stream: &std::net::TcpStream) {
    use std::os::fd::AsRawFd;

    let _ = stream.set_nodelay(true);
    for (level, option, value) in [
        (libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1),
        (libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 10),
        (libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 5),
        (libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3),
    ] {
        let value: libc::c_int = value;
        let result = unsafe {
            libc::setsockopt(
                stream.as_raw_fd(),
                level,
                option,
                (&raw const value).cast(),
                core::mem::size_of_val(&value) as libc::socklen_t,
            )
        };
        if result != 0 {
            warn!("TCP bridge: cannot set socket option {option}");
        }
    }
}

/// UDP discovery broadcaster on port 3999.
/// Broadcasts device info every 1 second, matching minidsp-rs format.
fn udp_discovery(state: http::SharedDeviceState) {
    use std::net::UdpSocket;

    let socket = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            log::error!("UDP discovery: failed to bind: {e}");
            return;
        }
    };
    if let Err(e) = socket.set_broadcast(true) {
        log::error!("UDP discovery: set_broadcast failed: {e}");
        return;
    }

    log::info!("UDP discovery broadcaster started");

    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));

        if auth::protected() {
            continue;
        }
        let Some(packet) = discovery_packet_for_state(&state) else {
            continue;
        };
        let pkt = packet.encode();

        if let Err(e) = socket.send_to(&pkt, "255.255.255.255:3999") {
            log::debug!("UDP discovery send failed: {e}");
        }
        let _ = socket.send_to(&pkt, "224.0.0.250:3999");
    }
}

fn discovery_packet_for_state(
    state: &http::SharedDeviceState,
) -> Option<minidsp_protocol::discovery::DiscoveryPacket> {
    let ip = get_sta_ip()?;
    let mac = get_sta_mac().unwrap_or([0; 6]);

    if let Some(dev) = http::get_device(state) {
        let hw = dev.hw_id();
        return Some(minidsp_protocol::discovery::DiscoveryPacket::from_device(
            mac,
            ip,
            hw.hw_id,
            hw.fw_major,
            hw.fw_minor,
            dev.dsp_version(),
            minidsp_protocol::discovery::serial_to_u16(dev.serial()),
            format!("minidsp-{:08x}", dev.serial()),
        ));
    }

    let serial = fallback_discovery_serial();
    Some(minidsp_protocol::discovery::DiscoveryPacket::from_device(
        mac,
        ip,
        0,
        0,
        1,
        0,
        serial,
        format!("minidsp-bridge-{serial:04x}"),
    ))
}

fn fallback_discovery_serial() -> u16 {
    let mac = get_sta_mac().unwrap_or([0, 0, 0, 0, 0, 0]);
    u16::from_be_bytes([mac[4], mac[5]])
}

/// Get the ESP32's STA IP address.
fn get_sta_ip() -> Option<[u8; 4]> {
    unsafe {
        let netif = esp_idf_svc::sys::esp_netif_get_handle_from_ifkey(c"WIFI_STA_DEF".as_ptr());
        if netif.is_null() {
            return None;
        }
        let mut ip_info: esp_idf_svc::sys::esp_netif_ip_info_t = std::mem::zeroed();
        if esp_idf_svc::sys::esp_netif_get_ip_info(netif, &mut ip_info) != esp_idf_svc::sys::ESP_OK
        {
            return None;
        }
        let ip = ip_info.ip.addr.to_le_bytes();
        Some(ip)
    }
}

fn get_sta_mac() -> Option<[u8; 6]> {
    use esp_idf_svc::sys::{esp_wifi_get_mac, wifi_interface_t_WIFI_IF_STA, ESP_OK};

    unsafe {
        let mut mac = [0u8; 6];
        if esp_wifi_get_mac(wifi_interface_t_WIFI_IF_STA, mac.as_mut_ptr()) != ESP_OK {
            return None;
        }
        Some(mac)
    }
}
