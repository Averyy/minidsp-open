//! HTTP server for ESP32-S3 using EspHttpServer (ESP-IDF httpd).
//!
//! Serves the same API as the desktop daemon. All handlers are blocking
//! (EspHttpServer runs in its own FreeRTOS task pool).
//!
//! Debug endpoints:
//!   GET  /debug/info  — JSON system diagnostics
//!   GET  /debug/log   — ring buffer log snapshot
//!   POST /debug/level — change runtime log level

use crate::device::{unfinished, DeviceState};
use crate::diagnostics;
use crate::operation::Operation;
use crate::playback_cleanup;
use crate::preset_watch::PresetWatch;
use crate::restores::{self, Restore, VolumeRestore};
use crate::service_input::{parse_json, setup_error_page, setup_page, setup_saved_page};
use crate::threads::Worker;
use crate::usb_audio;
use crate::usb_hid::UsbHidError;
use esp_idf_svc::handle::RawHandle;
use esp_idf_svc::http::server::{
    Configuration, EspHttpConnection as ServerConnection, EspHttpServer, KeepAlive, Request,
};
use esp_idf_svc::http::Method;
use esp_idf_svc::io::{EspIOError, Write};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys::{esp, httpd_queue_work};
use log::{debug, info, warn};
use minidsp_protocol::commands;
use minidsp_protocol::config_api::{
    self, ConfigOp, ConfigWriteJson, MasterStatusPostJson, PlanErrorKind,
};
use minidsp_protocol::device::dsp::BmMixer;
use minidsp_protocol::playback::{
    BitDepth, PlayRequest, PlayResponse, PlaybackPlan, SyncRequest, SyncResponse,
};
use minidsp_protocol::programs::BridgeProgram;
use minidsp_protocol::rattle::{RattlePlan, RattleRequest, RattleResponse};
use minidsp_protocol::settings::Settings;
use minidsp_protocol::source::Source;
use minidsp_protocol::status::{
    BmChannelPatch, BmMixerCellPatch, ConfigReadback, ConfigReadbackSource, DeviceConfig,
    DeviceStatus, StatusSummary,
};
use serde_json::json;
use std::collections::VecDeque;
use std::io::{Read as _, Seek as _};
use std::sync::mpsc;
use std::sync::{Arc, Barrier, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

pub(crate) const OPERATION_WAIT: Duration = Duration::from_secs(1);
const UPDATE_IN_PROGRESS: &str = "firmware update in progress";
pub(crate) const DEVICE_BUSY: &str = "device busy";
pub(crate) const HID_BUSY_DURING_PLAYBACK: &str = "device busy during playback";
/// Shared device state — None when USB disconnected, Some when connected.
pub type SharedDeviceState = Arc<Mutex<Option<Arc<DeviceState>>>>;
/// Extract the current device from shared state.
pub fn get_device(state: &SharedDeviceState) -> Option<Arc<DeviceState>> {
    state.lock().unwrap_or_else(|e| e.into_inner()).clone()
}
const OPENAPI_JSON: &str = include_str!("../../../openapi.json");

macro_rules! try_device_operation_or_409 {
    ($req:expr, $dev:expr) => {
        match $dev.begin_operation_with_wait(OPERATION_WAIT) {
            Some(op) => op,
            None => return send_error($req, 409, DEVICE_BUSY),
        }
    };
}

mod body;
mod debug;
mod device;
mod features;
mod firmware;
mod gather;
mod origin;
mod playback;
mod provision;
mod respond;
mod snapshot;
mod source_switch;
mod static_files;
mod stream;
mod worker;
mod ws;

use debug::*;
use device::*;
use features::*;
use firmware::*;
use gather::*;
use origin::*;
use playback::*;
use provision::*;
use respond::*;
use source_switch::*;
use static_files::*;
use stream::*;
use ws::*;

pub(crate) use body::read_request_body;
pub(crate) use features::{
    change_preset, write_surviving_stall, write_surviving_stall_if, StoppedWrite,
};
pub(crate) use gather::read_rest;
pub(crate) use respond::{reject_hid_during_playback, send_error, send_json, usb_status};
pub(crate) use source_switch::{end_bridge_session, tcp_bridge_command_with_audio_coordination};
pub(crate) use worker::{finish_requests, is_changing_device};
pub(crate) use ws::refresh_catalogue_meta;

/// Holds the web server's task until the routes are complete. ESP-IDF answers
/// requests from the start and reads the list of routes while it grows: one that
/// came in between would get a 404, or meet a half-written entry and crash.
fn pause_server(server: &EspHttpServer) -> MutexGuard<'static, ()> {
    static REGISTERING: Mutex<()> = Mutex::new(());
    static PAUSED: Barrier = Barrier::new(2);

    unsafe extern "C" fn wait_for_routes(_: *mut core::ffi::c_void) {
        PAUSED.wait();
        drop(REGISTERING.lock());
    }

    let registering = REGISTERING.lock().unwrap_or_else(|err| err.into_inner());
    let server = server.handle();
    match esp!(unsafe { httpd_queue_work(server, Some(wait_for_routes), core::ptr::null_mut()) }) {
        Ok(()) => drop(PAUSED.wait()),
        Err(err) => warn!("the web server runs while its routes are added: {err}"),
    }
    registering
}

/// Start the HTTP server with all routes.
/// `port` should be 80 for SoftAP provisioning (captive portal), 5380 for normal STA mode.
/// `ap_ip` is the SoftAP IP for captive portal redirects (None in STA mode).
/// `beq_state` is the shared ezBEQ slot state (None in SoftAP mode).
pub fn start(
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
    port: u16,
    nvs: EspDefaultNvsPartition,
    ap_ip: Option<std::net::Ipv4Addr>,
    beq_state: Option<crate::ezbeq::SharedEzBeqState>,
) -> Result<EspHttpServer<'static>, Box<dyn std::error::Error>> {
    let config = Configuration {
        http_port: port,
        // STA mode with WebSockets and ezBEQ registers ~90 handlers: core
        // device routes, debug routes, firmware/OTA, WS endpoints, the ezBEQ
        // API, UI/static routes, and CORS/catch-all handlers. One more than
        // this limit fails registration and takes the whole HTTP server down
        // (and makes a fresh OTA image roll back). Each slot is just a table
        // entry, so keep generous headroom.
        max_uri_handlers: 128,
        // Leave room for the origin policy's response headers too.
        max_resp_headers: 12,
        stack_size: 12 * 1024,
        max_open_sockets: 13,
        keep_alive: Some(KeepAlive {
            idle_secs: 10,
            interval_secs: 5,
            probe_count: 3,
        }),
        uri_match_wildcard: true,
        ..Default::default()
    };
    let mut server = EspHttpServer::new(&config)?;
    let _registering = pause_server(&server);
    worker::start_worker();

    use esp_idf_svc::handle::RawHandle;
    crate::auth::server_started(server.handle(), ap_ip.is_some());
    server.fn_handler("/login", Method::Get, |req| {
        send_html(req, include_str!("../../static/login.html"))
    })?;
    // Registered so httpd dispatches these URIs through the origin wrapper,
    // where `auth::route` answers them before this placeholder runs.
    for (path, method) in [
        ("/login", Method::Post),
        ("/logout", Method::Post),
        ("/settings/password", Method::Get),
        ("/settings/password", Method::Post),
    ] {
        server.fn_handler(path, method, |req| {
            send_json(req, 500, r#"{"error":"auth route not handled"}"#)
        })?;
    }

    device::register_master_routes(&mut server, &state, &audio_state, &nvs, port, ap_ip)?;

    // Compatibility routes: volume direction
    register_volume_routes(&mut server, state.clone(), audio_state.clone())?;

    // Source and preset routes
    register_source_routes(&mut server, state.clone(), audio_state.clone())?;
    register_preset_routes(&mut server, state.clone(), audio_state.clone())?;

    register_firmware_routes(&mut server, ap_ip.is_some())?;
    register_rattle_routes(&mut server, state.clone(), audio_state.clone())?;

    playback::register_play_routes(&mut server, &state, &audio_state)?;
    device::register_config_routes(&mut server, &state, &audio_state)?;
    snapshot::register_snapshot_routes(&mut server, &state, &audio_state, beq_state.clone())?;

    // Display, DRE, tokens, preset copy, measurement-mode
    register_device_feature_routes(
        &mut server,
        state.clone(),
        audio_state.clone(),
        beq_state.clone(),
    )?;

    // Debug / diagnostics endpoints
    register_debug_routes(
        &mut server,
        state.clone(),
        audio_state.clone(),
        nvs.clone(),
        ap_ip.is_some(),
    )?;

    // WebSocket for status streaming (gated on ESP-IDF httpd WS support)
    #[cfg(esp_idf_httpd_ws_support)]
    register_ws_routes(&mut server, state.clone(), audio_state.clone())?;

    // ezBEQ REST API + WebSocket (only in STA mode with beq_state)
    if let Some(ref beq) = beq_state {
        crate::ezbeq::register_routes(
            &mut server,
            state.clone(),
            audio_state.clone(),
            beq.clone(),
            nvs.clone(),
        )?;
        #[cfg(esp_idf_httpd_ws_support)]
        register_ezbeq_ws(&mut server, state.clone(), audio_state.clone(), beq.clone())?;
    }

    // GET /openapi.json
    server.fn_handler("/openapi.json", Method::Get, |req| {
        send_json(
            req,
            200,
            &OPENAPI_JSON.replace("{{version}}", env!("CARGO_PKG_VERSION")),
        )
    })?;

    // GET /llms.txt: the repository's API reference for LLM clients.
    server.fn_handler("/llms.txt", Method::Get, |req| {
        send_text(req, include_str!("../../../llms.txt"))
    })?;

    static_files::register_asset_routes(&mut server)?;

    // CORS preflight handler — responds to OPTIONS on any path
    // The closure supplies the higher-ranked request lifetimes required by fn_handler.
    #[allow(clippy::redundant_closure)]
    server.fn_handler("/*", Method::Options, |req| send_cors_preflight(req))?;

    if ap_ip.is_some() {
        provision::register_setup_routes(&mut server, &state, &nvs)?;
        provision::register_portal_redirect(&mut server, ap_ip)?;
    } else {
        static_files::register_ui_root(&mut server)?;
        static_files::register_ui_fallback(&mut server)?;
    }

    // JSON fallback for unsupported /devices/* mutations. Register after all
    // concrete device routes so exact handlers and more-specific wildcard
    // routes win before the generic catch-all does.
    register_device_api_fallbacks(&mut server)?;

    info!("HTTP routes registered");
    Ok(server)
}

#[cfg(test)]
mod tests {
    use super::{
        format_previous_source, parse_bm_channel_path, parse_bm_mixer_path, parse_device_index,
        parse_play_path, parse_query_param, parse_source_path, parse_volume_path, urldecode,
    };

    #[test]
    fn urldecode_reassembles_multibyte_utf8() {
        assert_eq!(urldecode("Caf%C3%A9+5G"), "Café 5G");
        assert_eq!(urldecode("100%25"), "100%");
        assert_eq!(urldecode("50%+off%2"), "50%+off%2".replace('+', " "));
    }
    use minidsp_protocol::source::Source;

    #[test]
    fn parses_bm_channel_path() {
        assert_eq!(parse_bm_channel_path("/devices/0/bm/channel/7"), Some(7));
        assert_eq!(
            parse_bm_channel_path("/devices/0/bm/channel/3?x=1"),
            Some(3)
        );
        assert_eq!(parse_bm_channel_path("/devices/0/bm/channel"), None);
    }

    #[test]
    fn parses_bm_mixer_path() {
        assert_eq!(
            parse_bm_mixer_path("/devices/0/bm/mixer/8/7"),
            Some((BmMixer::Bass, 8, 7))
        );
        assert_eq!(
            parse_bm_mixer_path("/devices/0/bm/output-mixer/1/2?x=1"),
            Some((BmMixer::Output, 1, 2))
        );
        assert_eq!(parse_bm_mixer_path("/devices/0/bm/mixer/1"), None);
    }

    #[test]
    fn parses_device_index() {
        assert_eq!(parse_device_index("/devices/0"), Some(0));
        assert_eq!(parse_device_index("/devices/17/config?x=1"), Some(17));
        assert_eq!(parse_device_index("/devices"), None);
        assert_eq!(parse_device_index("/api/2/devices"), None);
    }

    #[test]
    fn parses_source_path() {
        assert_eq!(
            parse_source_path("/devices/0/source/Usb?x=1"),
            Some("Usb".into())
        );
        assert_eq!(
            parse_source_path("/devices/0/source/bluetooth"),
            Some("bluetooth".into())
        );
        assert_eq!(parse_source_path("/devices/0/source"), None);
    }

    #[test]
    fn parses_play_path() {
        assert_eq!(parse_play_path("/devices/0/play"), Some(0));
        assert_eq!(parse_play_path("/devices/17/play?test=marker"), Some(17));
        assert_eq!(parse_play_path("/devices/0/play/extra"), None);
    }

    #[test]
    fn parses_play_query_param() {
        assert_eq!(
            parse_query_param("/devices/0/play?test=tail-marker&x=1", "test"),
            Some("tail-marker".into())
        );
        assert_eq!(parse_query_param("/devices/0/play?x=1", "test"), None);
    }

    #[test]
    fn parses_volume_path() {
        assert_eq!(
            parse_volume_path("/devices/0/volume/toggle_mute?x=1"),
            Some("toggle_mute".into())
        );
        assert_eq!(parse_volume_path("/devices/0/volume/up"), Some("up".into()));
        assert_eq!(parse_volume_path("/devices/0/volume"), None);
    }

    #[test]
    fn previous_source_stays_pascal_case() {
        assert_eq!(format_previous_source(Source::Toslink), "Toslink");
        assert_eq!(format_previous_source(Source::Usb), "Usb");
    }
}
