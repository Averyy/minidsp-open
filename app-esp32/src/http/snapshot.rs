use super::*;
use crate::snapshot::{self, Reply};

pub(super) fn register_snapshot_routes(
    server: &mut EspHttpServer<'static>,
    state: &SharedDeviceState,
    audio_state: &usb_audio::SharedAudioState,
    beq_state: Option<crate::ezbeq::SharedEzBeqState>,
) -> Result<(), esp_idf_svc::sys::EspError> {
    type Read = fn(&DeviceState) -> Reply;
    let reads: [(&str, Method, Read); 2] = [
        ("/devices/0/snapshot", Method::Get, snapshot::export),
        ("/devices/0/snapshot/learn", Method::Post, snapshot::learn),
    ];
    for (path, method, read) in reads {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler(path, method, move |req| {
            let Some(req) = reject_hid_during_playback(req, &audio)? else {
                return Ok(());
            };
            match get_device(&st) {
                Some(dev) => {
                    let reply = read(&dev);
                    send_json(req, reply.status, &reply.body)
                }
                None => send_json(req, 503, r#"{"error":"no device"}"#),
            }
        })?;
    }

    let st = state.clone();
    let audio = audio_state.clone();
    server.fn_handler("/devices/0/snapshot", Method::Post, move |req| {
        let Some(mut req) = reject_hid_during_playback(req, &audio)? else {
            return Ok(());
        };
        let Some(dev) = get_device(&st) else {
            return send_json(req, 503, r#"{"error":"no device"}"#);
        };
        let body = match read_request_body(&mut req, snapshot::MAX_BODY) {
            Ok(body) => body,
            Err((status, message)) => return send_error(req, status, message),
        };
        let wait = |dev| {
            wait_for_rebooted_device(&st, RebootedDevice::of(dev), snapshot::RECOVERY_TIMEOUT)
        };
        let reply = snapshot::restore(dev, wait, &body);
        features::show_presets(&st, &beq_state);
        send_json(req, reply.status, &reply.body)
    })?;
    Ok(())
}
