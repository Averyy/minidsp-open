use super::*;

pub(super) fn register_play_routes(
    server: &mut EspHttpServer<'static>,
    state: &SharedDeviceState,
    audio_state: &usb_audio::SharedAudioState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    {
        server.fn_handler("/sync", Method::Post, move |mut req| {
            let body = match read_request_body(&mut req, 512) {
                Ok(body) => body,
                Err((status, message)) => return send_error(req, status, message),
            };
            let sync_req: SyncRequest = match parse_json(&body) {
                Ok(value) => value,
                Err(_) => return send_error(req, 400, "invalid JSON"),
            };
            let response = SyncResponse {
                client_time_us: sync_req.client_time_us,
                server_time_us: usb_audio::server_time_us(),
            };
            match serde_json::to_string(&response) {
                Ok(json) => send_json(req, 200, &json),
                Err(_) => send_error(req, 500, "failed to serialize response"),
            }
        })?;
    }

    {
        let st = state.clone();
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/play", Method::Post, move |mut req| {
            let uri = req.uri().to_string();
            let Some(device_id) = parse_play_path(&uri) else {
                return send_error(req, 404, "not found");
            };
            if device_id != 0 {
                return send_error(req, 404, "not found");
            }

            let dev = match get_device(&st) {
                Some(d) => d,
                None => return send_json(req, 503, r#"{"error":"no device"}"#),
            };
            if !dev.profile().has_usb_audio {
                return send_error(req, 400, "device does not support USB audio playback");
            }
            let test_mode = parse_query_param(&uri, "test");

            let body = match read_request_body(&mut req, 4096) {
                Ok(body) => body,
                Err((status, message)) => {
                    return send_error(req, status, message);
                }
            };
            let play_request = if body.is_empty() {
                PlayRequest::default()
            } else {
                match parse_json::<PlayRequest>(&body) {
                    Ok(value) => value,
                    Err(err) => {
                        return send_error(req, 400, &format!("invalid play request: {err}"));
                    }
                }
            };

            let plan = match test_mode.as_deref() {
                Some("marker") | Some("tail-marker") => {
                    PlaybackPlan::diagnostic_tail_marker(play_request)
                        .map_err(|err| err.to_string())
                }
                Some(other) => Err(format!("unknown play test mode: {other}")),
                None => PlaybackPlan::build(play_request).map_err(|err| err.to_string()),
            };
            let plan = match plan {
                Ok(plan) => plan,
                Err(message) => {
                    return send_error(req, 400, &message);
                }
            };

            // Claim playback before touching the audio interface: a running
            // playback may be mid-recovery with the interface closed, and
            // reopening it here would race that recovery.
            let mut busy = match claim_playback(&audio, &dev, usb_audio::AudioSession::Play) {
                Ok(busy) => busy,
                Err(message) => return send_error(req, 409, &message),
            };
            let audio_device = match audio_device_for_playback(
                &st,
                &audio,
                &dev,
                "play request needs USB audio",
            ) {
                Ok(device) => device,
                Err(message) => {
                    return send_error(req, 503, &message);
                }
            };
            let dev = get_device(&st).unwrap_or(dev);
            if let Err(err @ usb_audio::UsbAudioError::Unsupported(_)) =
                audio_device.check_format(plan.request.sample_rate, plan.request.bit_depth)
            {
                return send_error(req, 400, &err.to_string());
            }

            let (dev_for_thread, source_changed, previous_source, restore_source) =
                match switch_to_usb_source(&st, &audio, &dev) {
                    Ok(result) => result,
                    Err((code, msg)) => {
                        return send_error(req, code, &msg);
                    }
                };

            let (tx, rx) = crate::threads::reply();
            let audio_for_thread = audio.clone();
            let restore_source_for_error = restore_source;
            if let Err(err) = spawn_playback_thread(PlaybackThreadParams {
                state: st.clone(),
                dev: dev_for_thread.clone(),
                audio_state: audio_for_thread,
                audio_device,
                plan: Box::new(plan),
                source_changed,
                previous_source,
                restore_source,
                started_tx: tx,
            }) {
                if let Err(restore_err) = restore_source_after_playback(
                    &st,
                    &audio,
                    &dev_for_thread,
                    restore_source_for_error,
                    "playback spawn failure",
                ) {
                    warn!("{restore_err}");
                }
                return send_error(req, 500, &format!("spawn playback thread: {err}"));
            }

            // From here the playback thread owns the busy flag: it clears it
            // after restoring the source, even on a start failure.
            busy.1 = false;
            match rx.wait() {
                Some(Ok(response)) => match serde_json::to_string(&response) {
                    Ok(json) => send_json(req, 200, &json),
                    Err(_) => send_error(req, 500, "failed to serialize response"),
                },
                Some(Err(message)) => {
                    let status = if message == STOPPED_BEFORE_START {
                        409
                    } else {
                        500
                    };
                    send_error(req, status, &message)
                }
                None => send_error(req, 500, "playback thread ended unexpectedly"),
            }
        })?;
    }

    {
        let audio = audio_state.clone();
        server.fn_handler(
            "/devices/0/play",
            Method::Get,
            move |req| match serde_json::to_string(&audio.playback_status()) {
                Ok(json) => send_json(req, 200, &json),
                Err(_) => send_error(req, 500, "failed to serialize response"),
            },
        )?;
    }
    {
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/play/stop", Method::Post, move |req| {
            if !audio.request_playback_stop() {
                return send_error(req, 409, "no /play signal is running");
            }
            info!("playback stop requested");
            match serde_json::to_string(&audio.playback_status()) {
                Ok(json) => send_json(req, 200, &json),
                Err(_) => send_error(req, 500, "failed to serialize response"),
            }
        })?;
    }
    Ok(())
}

pub(super) const PLAYBACK_THREAD_STACK_BYTES: usize = 18 * 1024;

pub(super) const STATUS_PAGE_HTML: &str = include_str!("../../static/status.html");

pub(super) fn parse_play_path(uri: &str) -> Option<usize> {
    let parts = path_segments(uri);
    match parts.as_slice() {
        ["devices", idx, "play"] => idx.parse().ok(),
        _ => None,
    }
}

pub(super) fn parse_query_param(uri: &str, key: &str) -> Option<String> {
    uri.split_once('?').and_then(|(_, query)| {
        query.split('&').find_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (name == key).then(|| urldecode(value))
        })
    })
}

pub(super) fn format_previous_source(source: Source) -> String {
    source.pascal_case().to_string()
}

pub(super) static PLAYBACK_WORKER: Worker =
    Worker::new(c"playback", "playback", PLAYBACK_THREAD_STACK_BYTES);

/// Register the additive rattle/status surface before wildcard UI routes.
pub(super) fn register_rattle_routes(
    server: &mut EspHttpServer<'static>,
    state: SharedDeviceState,
    audio_state: usb_audio::SharedAudioState,
) -> Result<(), esp_idf_svc::sys::EspError> {
    server.fn_handler("/status", Method::Get, |req| {
        send_html(req, STATUS_PAGE_HTML)
    })?;
    {
        let audio = audio_state.clone();
        server.fn_handler(
            "/devices/0/rattle",
            Method::Get,
            move |req| match serde_json::to_string(&audio.rattle_status()) {
                Ok(json) => send_json(req, 200, &json),
                Err(_) => send_error(req, 500, "failed to serialize response"),
            },
        )?;
    }
    {
        let audio = audio_state.clone();
        server.fn_handler("/devices/0/rattle/stop", Method::Post, move |req| {
            if !audio.request_rattle_stop() {
                return send_error(req, 409, "no rattle session running");
            }
            info!("rattle stop requested");
            match serde_json::to_string(&audio.rattle_status()) {
                Ok(json) => send_json(req, 200, &json),
                Err(_) => send_error(req, 500, "failed to serialize response"),
            }
        })?;
    }
    server.fn_handler("/devices/0/rattle", Method::Post, move |mut req| {
        let dev = match get_device(&state) {
            Some(dev) if dev.profile().has_usb_audio => dev,
            Some(_) => return send_error(req, 503, "device does not support USB audio playback"),
            None => return send_error(req, 503, "no device"),
        };
        let body = match read_request_body(&mut req, 4096) {
            Ok(body) => body,
            Err((status, message)) => return send_error(req, status, message),
        };
        let request = if body.is_empty() {
            RattleRequest::default()
        } else {
            match parse_json::<RattleRequest>(&body) {
                Ok(request) => request,
                Err(err) => return send_error(req, 400, &format!("invalid rattle request: {err}")),
            }
        };
        if let Err(err) = crate::settings::SETTINGS
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .validate_rattle_volumes(&request.volumes_db)
        {
            return send_error(req, 400, &err);
        }
        let plan = match RattlePlan::build(request) {
            Ok(plan) => plan,
            Err(err) => return send_error(req, 400, &err.to_string()),
        };
        // The handler owns this until the worker accepts the job.
        let mut busy = match claim_playback(&audio_state, &dev, usb_audio::AudioSession::Rattle) {
            Ok(busy) => busy,
            Err(message) => return send_error(req, 409, &message),
        };
        let device =
            match audio_device_for_playback(&state, &audio_state, &dev, "rattle needs USB audio") {
                Ok(device) => device,
                Err(err) => return send_error(req, 503, &err),
            };
        if let Err(err @ usb_audio::UsbAudioError::Unsupported(_)) =
            device.check_format(plan.sample_rate(), plan.layout().bit_depth)
        {
            return send_error(req, 400, &err.to_string());
        }
        let dev = get_device(&state).unwrap_or(dev);
        let (tx, rx) = crate::threads::reply();
        let st = state.clone();
        let audio = audio_state.clone();
        if let Err(err) = PLAYBACK_WORKER.run(move || {
            run_rattle_thread(st, dev, audio, device, plan, tx);
        }) {
            return send_error(req, 500, &format!("start rattle worker: {err}"));
        }
        // Transfer ownership without clearing the busy flag. The worker's
        // guard releases it after volume and source restoration.
        busy.1 = false;
        drop(busy);
        match rx.wait() {
            Some(Ok(response)) => match serde_json::to_string(&response) {
                Ok(json) => send_json(req, 200, &json),
                Err(_) => send_error(req, 500, "failed to serialize response"),
            },
            Some(Err(err)) => match serde_json::to_string(&err) {
                Ok(json) => send_json(req, 500, &json),
                Err(_) => send_error(req, 500, "failed to serialize start error"),
            },
            None => send_error(req, 500, "rattle worker ended unexpectedly"),
        }
    })?;
    Ok(())
}

/// With `now` false, the volume stays unless the MiniDSP is gone.
pub(super) fn restore_rattle_volume(
    state: &SharedDeviceState,
    dev: &Arc<DeviceState>,
    restore: Option<VolumeRestore>,
    now: bool,
) -> Option<String> {
    let restore = restore?;
    let volume = restore.previous_db;
    let dev = get_device(state)
        .filter(|current| same_device_identity(current, dev))
        .unwrap_or_else(|| dev.clone());
    let set = || {
        let _op = try_begin_operation_or_busy(&dev)?;
        dev.set_volume_db(volume).map_err(|err| err.to_string())
    };
    let error = if now {
        match set().or_else(|_| set()) {
            Ok(()) => {
                info!("rattle restored volume to {volume} dB");
                return None;
            }
            Err(err) => format!("failed to restore rattle volume to {volume} dB: {err}"),
        }
    } else {
        "skipped: stream may still be running".to_string()
    };
    restore_if_gone(
        state,
        &dev,
        Restore {
            volume: Some(restore),
            ..Default::default()
        },
    );
    Some(error)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RattleStartError {
    pub(super) error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) volume_restore_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) source_restore_error: Option<String>,
}

#[derive(Clone)]
pub(super) struct RattleCleanup {
    pub(super) state: SharedDeviceState,
    pub(super) dev: Arc<DeviceState>,
    pub(super) audio_state: usb_audio::SharedAudioState,
    pub(super) audio_device: Option<Arc<usb_audio::Uac2Device>>,
    pub(super) restore_volume: Option<VolumeRestore>,
    pub(super) restore_source: Option<Source>,
    pub(super) stream_stopped: bool,
    pub(super) recorded: Arc<std::sync::atomic::AtomicBool>,
    pub(super) start_error: Option<String>,
    pub(super) started_tx: crate::threads::ReplySender<Result<RattleResponse, RattleStartError>>,
}

impl playback_cleanup::Cleanup for RattleCleanup {
    fn stop(&mut self) -> bool {
        if !self.stream_stopped {
            let device = self
                .audio_device
                .clone()
                .or_else(|| self.audio_state.current_device());
            let stopped = device.as_ref().is_some_and(|device| {
                stop_audio_stream_if_connected(device, "rattle exit cleanup").is_ok()
            });
            drop(device);
            // A missing device can mean a close is still pending, not that it stopped.
            self.stream_stopped = stopped
                || close_audio_device_for_recovery(
                    &self.audio_state,
                    &mut self.audio_device,
                    "rattle exit cleanup",
                    AUDIO_CLOSE_TIMEOUT,
                )
                .is_ok();
            if !stopped {
                self.audio_state.resume_opening("rattle exit cleanup");
            }
        }
        self.stream_stopped
    }

    fn raises_volume(&self) -> bool {
        self.restore_volume
            .is_some_and(|volume| volume.previous_db > volume.session_db)
    }

    fn restore_volume(&mut self, now: bool) -> Option<String> {
        restore_rattle_volume(&self.state, &self.dev, self.restore_volume, now)
    }

    fn restore_source(&mut self, now: bool) -> Option<String> {
        drop(self.audio_device.take());
        if !now {
            let source = self.restore_source?;
            restore_source_if_gone(&self.state, &self.dev, source);
            return Some("skipped: the volume is still the session's".into());
        }
        restore_source_after_playback(
            &self.state,
            &self.audio_state,
            &self.dev,
            self.restore_source,
            "rattle",
        )
        .err()
    }

    fn report(&mut self, volume: Option<String>, source: Option<String>) {
        for error in [&volume, &source].into_iter().flatten() {
            warn!("{error}");
        }
        let error = self
            .start_error
            .take()
            .or_else(|| std::thread::panicking().then(|| "rattle worker panicked".to_string()));
        if self.recorded.load(std::sync::atomic::Ordering::SeqCst) {
            if error.is_some() {
                self.audio_state.finish_rattle_run(error, false);
            }
            self.audio_state.set_rattle_restore_errors(volume, source);
        } else if let Some(error) = error {
            self.started_tx.send(Err(RattleStartError {
                error,
                volume_restore_error: volume,
                source_restore_error: source,
            }));
        }
    }
}

pub(super) fn run_rattle_thread(
    state: SharedDeviceState,
    dev: Arc<DeviceState>,
    audio_state: usb_audio::SharedAudioState,
    device: Arc<usb_audio::Uac2Device>,
    plan: RattlePlan,
    started_tx: crate::threads::ReplySender<Result<RattleResponse, RattleStartError>>,
) {
    let _busy = PlaybackBusyGuard(audio_state.clone(), true);
    let mut cleanup = playback_cleanup::CleanupGuard::new(RattleCleanup {
        state: state.clone(),
        dev,
        audio_state: audio_state.clone(),
        audio_device: Some(device),
        restore_volume: None,
        restore_source: None,
        stream_stopped: true,
        recorded: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        start_error: None,
        started_tx: started_tx.clone(),
    });
    let format = StreamFormat {
        sample_rate: plan.sample_rate(),
        bit_depth: plan.layout().bit_depth,
        frame_bytes: plan.layout().frame_bytes(),
    };
    let schedule = plan.schedule();
    info!(
        "rattle session: tones={}, tone_samples={}, gap_samples={}, cycles={}, volumes={:?}, master={} dB, rate={} Hz, depth={}",
        schedule.frequencies_hz.len(),
        schedule.tone_samples,
        schedule.gap_samples,
        schedule.cycles,
        schedule.volumes_db,
        plan.master_volume_db(),
        format.sample_rate,
        format.bit_depth.bits()
    );
    let panic_token = cleanup.token();
    let mut panic_cleanup = None;
    let result: Result<(), String> = (|| {
        let context = &mut cleanup.context;
        let master = {
            let _op = try_begin_operation_or_busy(&context.dev)?;
            context
                .dev
                .get_master_status()
                .map_err(|err| format!("read rattle volume: {err}"))?
        };
        let volume = VolumeRestore {
            session_db: plan.master_volume_db(),
            previous_db: master.volume_db(),
        };
        context.restore_volume = Some(volume);
        // Remember this before switching: the shared source helper attempts
        // its own restore on a failed switch, and we retry on our cleanup
        // path so any remaining failure is reported alongside volume restore.
        context.restore_source = context
            .dev
            .profile()
            .sources
            .source_for_index(master.source)
            .filter(|source| *source != Source::Usb);
        let (current, source_changed, previous_source, source) =
            switch_to_usb_source(&state, &audio_state, &context.dev).map_err(|(_, err)| err)?;
        context.dev = current;
        context.restore_source = source;
        // Snapshot owns independent Arcs and shares the once token. It can
        // close the current interface even if recovery replaced our handle.
        let mut panic_context = context.clone();
        panic_context.audio_device = None;
        panic_context.stream_stopped = false;
        panic_context.start_error = Some("rattle worker panicked".into());
        panic_cleanup = Some(panic_token.arm_on_panic(panic_context));
        restores::after_run(
            context.dev.serial(),
            Restore {
                volume: Some(volume),
                ..Default::default()
            },
        );
        {
            let _op = try_begin_operation_or_busy(&context.dev)?;
            context
                .dev
                .set_volume_db(volume.session_db)
                .map_err(|err| format!("set rattle volume: {err}"))?;
        }
        info!(
            "rattle volume: previous={} dB, session={} dB",
            volume.previous_db, volume.session_db
        );
        let mut generator = plan.generator();
        // Arm before start: even a failed prefill or a panic may leave audio queued.
        context.stream_stopped = false;
        let start = start_playback_with_recovery(
            &state,
            &audio_state,
            &context.dev,
            &mut context.audio_device,
            format,
            &mut |pos, out| {
                // Each recovery attempt starts from sample zero, including
                // the lead-in; only startup retries clone the shared plan.
                if pos == 0 && generator.cursor() != 0 {
                    generator = plan.generator();
                }
                generator.fill_pcm_bytes(out)
            },
        )?;
        let response = RattleResponse {
            started_at_us: start.started_at_us,
            schedule,
            previous_volume_db: Some(volume.previous_db),
            source_changed,
            previous_source,
        };
        audio_state.record_rattle_started(&response);
        context
            .recorded
            .store(true, std::sync::atomic::Ordering::SeqCst);
        started_tx.send(Ok(response));
        info!("rattle streaming started: {} samples", plan.total_samples());
        let mut last_tone = None;
        let outcome = stream_playback(
            &state,
            &context.dev,
            &audio_state,
            &mut context.audio_device,
            &start,
            StreamPlaybackConfig {
                format,
                total_bytes: plan.total_samples() as u64 * format.frame_bytes as u64,
                rattle: true,
            },
            |out| {
                if audio_state.rattle_stop_requested() {
                    generator.request_stop();
                }
                if !generator.is_finished() {
                    if let Some((index, minidsp_protocol::rattle::RattlePhase::Tone { .. })) =
                        plan.step_index_at(generator.cursor())
                    {
                        if last_tone != Some(index) {
                            let step = plan.step(index).expect("validated rattle tone");
                            info!(
                                "rattle tone {}/{} cycle {}: {}",
                                step.index + 1,
                                plan.step_count(),
                                step.cycle + 1,
                                step.label
                            );
                            last_tone = Some(step.index);
                        }
                    }
                }
                generator.fill_pcm_bytes(out)
            },
        );
        context.stream_stopped = outcome.stopped;
        audio_state.finish_rattle_run(outcome.error, generator.was_stopped());
        Ok(())
    })();
    cleanup.context.start_error = result.err();
    cleanup.finish();
    drop(panic_cleanup);
}

pub(super) struct PlaybackThreadParams {
    pub(super) state: SharedDeviceState,
    pub(super) dev: Arc<DeviceState>,
    pub(super) audio_state: usb_audio::SharedAudioState,
    pub(super) audio_device: Arc<usb_audio::Uac2Device>,
    pub(super) plan: Box<PlaybackPlan>,
    pub(super) source_changed: bool,
    pub(super) previous_source: Option<String>,
    pub(super) restore_source: Option<Source>,
    pub(super) started_tx: crate::threads::ReplySender<Result<PlayResponse, String>>,
}

pub(super) fn spawn_playback_thread(params: PlaybackThreadParams) -> Result<(), String> {
    PLAYBACK_WORKER.run(move || run_playback_thread(params))
}

const ALREADY_PLAYING: &str = "playback already in progress";

/// Clears the playback-busy flag however the playback thread exits, so a
/// panic or early return cannot leave every later `/play` stuck on `409`.
pub(super) struct PlaybackBusyGuard(usb_audio::SharedAudioState, bool);

impl Drop for PlaybackBusyGuard {
    fn drop(&mut self) {
        if self.1 {
            self.0.finish_playback();
        }
    }
}

/// A firmware update claims the board first too and looks for playback
/// afterwards, so of two at the same moment at most one goes on. Programs on the
/// bridge get nothing through during playback, so none may be in the middle of
/// something, not even for the moment that it takes to find that out.
fn claim_playback(
    audio_state: &usb_audio::SharedAudioState,
    dev: &DeviceState,
    session: usb_audio::AudioSession,
) -> Result<PlaybackBusyGuard, String> {
    if audio_state.is_playing() {
        return Err(ALREADY_PLAYING.into());
    }
    let _operation = try_begin_operation_or_busy(dev)?;
    dev.refuse_to_play().map_err(|err| err.to_string())?;
    if !audio_state.try_begin_playback(session) {
        return Err(ALREADY_PLAYING.into());
    }
    let busy = PlaybackBusyGuard(audio_state.clone(), true);
    if crate::ota::update_in_progress() {
        return Err(UPDATE_IN_PROGRESS.into());
    }
    Ok(busy)
}

pub(super) fn run_playback_thread(params: PlaybackThreadParams) {
    let PlaybackThreadParams {
        state,
        dev,
        audio_state,
        audio_device,
        plan,
        source_changed,
        previous_source,
        restore_source,
        started_tx,
    } = params;
    let _busy = PlaybackBusyGuard(audio_state.clone(), true);
    let mut audio_device = Some(audio_device);

    let format = StreamFormat {
        sample_rate: plan.request.sample_rate,
        bit_depth: plan.request.bit_depth,
        frame_bytes: plan.layout().frame_bytes(),
    };
    let mut generator = plan.generator();
    let start_result = start_playback_with_recovery(
        &state,
        &audio_state,
        &dev,
        &mut audio_device,
        format,
        &mut |pos, out| {
            if pos == 0 && generator.cursor() != 0 {
                generator = plan.generator();
            }
            generator.fill_pcm_bytes(out)
        },
    );
    let mut run_recorded = false;

    match start_result {
        Ok(start) => {
            let response = PlayResponse {
                started_at_us: start.started_at_us,
                tone_burst_offset_samples: plan.offsets().tone_burst_offset_samples,
                sweep_offset_samples: plan.offsets().sweep_offset_samples,
                tail_tone_burst_offset_samples: plan.offsets().tail_tone_burst_offset_samples,
                total_samples: plan.offsets().total_samples,
                sample_rate: plan.request.sample_rate,
                source_changed,
                previous_source,
            };
            info!(
                "playback streaming started: {} samples at {} Hz {}-bit",
                plan.offsets().total_samples,
                format.sample_rate,
                format.bit_depth.bits()
            );
            // Record the run before answering so a status poll right after
            // the 200 already sees it.
            audio_state.record_run_started(&response);
            run_recorded = true;
            started_tx.send(Ok(response));
            let run_error = stream_playback(
                &state,
                &dev,
                &audio_state,
                &mut audio_device,
                &start,
                StreamPlaybackConfig {
                    format,
                    total_bytes: plan.offsets().total_samples as u64 * format.frame_bytes as u64,
                    rattle: false,
                },
                |out| {
                    if audio_state.playback_stop_requested() {
                        generator.request_stop();
                    }
                    generator.fill_pcm_bytes(out)
                },
            );
            audio_state.finish_last_run(run_error.error, generator.was_stopped());
        }
        Err(err) => {
            started_tx.send(Err(err));
        }
    }

    // Source restoration may switch away from USB and tear down the UAC2
    // interface. Release the playback thread's Arc first so that close
    // completion really means the interface is gone.
    drop(audio_device.take());
    if let Err(err) =
        restore_source_after_playback(&state, &audio_state, &dev, restore_source, "playback")
    {
        warn!("{err}");
        if run_recorded {
            audio_state.set_last_run_source_restore_error(err);
        }
    }
    // _busy clears the playback flag; _wifi_ps restores WiFi PS on drop
}
