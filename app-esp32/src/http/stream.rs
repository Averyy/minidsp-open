use super::*;

pub(super) const STOPPED_BEFORE_START: &str = "stopped before it started";

pub(super) const PLAYBACK_STREAM_TARGET_CHUNK_MS: usize = 2;

pub(super) const PLAYBACK_PROGRESS_LOG_EVERY_WRITES: usize = 500;

pub(super) static PLAYBACK_STREAM_BUF: Mutex<[u8; 2880]> = Mutex::new([0u8; 2880]);

// /play retains exact percentiles. Long rattle sessions use constant space:
// 100-us histogram bins through 25.5 ms, with overflow represented by max.
pub(super) struct WriteLatencyStats {
    pub(super) exact: Option<Vec<i64>>,
    pub(super) bins: [u32; 256],
    pub(super) count: usize,
    pub(super) sum: i64,
    pub(super) min: i64,
    pub(super) max: i64,
}

impl WriteLatencyStats {
    pub(super) fn new(bounded: bool, first: i64) -> Self {
        let mut stats = Self {
            exact: (!bounded).then(Vec::new),
            bins: [0; 256],
            count: 0,
            sum: 0,
            min: i64::MAX,
            max: 0,
        };
        stats.push(first);
        stats
    }
    pub(super) fn push(&mut self, value: i64) {
        if let Some(exact) = self.exact.as_mut() {
            exact.push(value);
        }
        self.bins[(value.max(0) as usize / 100).min(255)] += 1;
        self.count += 1;
        self.sum += value;
        self.min = self.min.min(value);
        self.max = self.max.max(value);
    }
    pub(super) fn len(&self) -> usize {
        self.count
    }
    pub(super) fn summary(&self) -> (i64, i64, i64, i64, i64, i64) {
        if let Some(exact) = &self.exact {
            return summarize_write_latencies(exact);
        }
        let percentile = |percent: usize| {
            let index = (self.count - 1) * percent / 100;
            let mut count = 0;
            for (bin, &n) in self.bins.iter().enumerate() {
                count += n as usize;
                if count > index {
                    return if bin == 255 {
                        self.max
                    } else {
                        (bin as i64 * 100 + 50).clamp(self.min, self.max)
                    };
                }
            }
            self.max
        };
        (
            self.min,
            self.max,
            self.sum / self.count as i64,
            percentile(50),
            percentile(95),
            percentile(99),
        )
    }
}

// Shared write, drain, error detection, stop/recovery and timing path for
// pre-generated /play and streaming rattle PCM. No per-chunk PCM allocation.
pub(super) struct StreamPlaybackOutcome {
    pub(super) error: Option<String>,
    pub(super) stopped: bool,
}

pub(super) struct StreamPlaybackConfig {
    pub(super) format: StreamFormat,
    pub(super) total_bytes: u64,
    pub(super) gen_elapsed_ms: i64,
    pub(super) rattle: bool,
}

pub(super) fn stream_playback(
    state: &SharedDeviceState,
    dev: &Arc<DeviceState>,
    audio_state: &usb_audio::SharedAudioState,
    audio_device: &mut Option<Arc<usb_audio::Uac2Device>>,
    start: &PlaybackStart,
    config: StreamPlaybackConfig,
    mut fill: impl FnMut(&mut [u8]) -> usize,
) -> StreamPlaybackOutcome {
    let StreamPlaybackConfig {
        format,
        total_bytes,
        gen_elapsed_ms,
        rattle,
    } = config;
    let device = audio_device.clone().expect("started stream has a device");
    let playback_started_us = usb_audio::server_time_us();
    let mut write_time_us = start.first_write_time_us;
    let mut gen_time_us = gen_elapsed_ms * 1000;
    let mut total_bytes_written = start.first_write_bytes as u64;
    let mut last_write_bytes = start.first_write_bytes;
    let mut last_write_return_us = start.first_write_return_us;
    let mut write_latencies_us = WriteLatencyStats::new(rattle, start.first_write_time_us);

    let chunk_bytes = start.chunk_bytes;
    // /play copies from PSRAM; rattle generates directly into SRAM.
    // xRingbufferSend holds a critical section during memcpy, so PSRAM
    // latency there can block the USB host task. Keep the scratch buffer
    // off the worker's PSRAM stack and reuse it without allocating.
    let mut sram_buf = PLAYBACK_STREAM_BUF
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut stream_error = None;
    loop {
        let gen_started_us = rattle.then(usb_audio::server_time_us);
        let len = fill(&mut sram_buf[..chunk_bytes]);
        if let Some(started) = gen_started_us {
            gen_time_us += usb_audio::server_time_us() - started;
        }
        if len == 0 {
            break;
        }
        let write_started_us = usb_audio::server_time_us();
        if let Err(err) = device.write(&sram_buf[..len], 250) {
            warn!("playback stream failed: {err}");
            stream_error = Some(err.to_string());
            break;
        }
        let write_elapsed_us = usb_audio::server_time_us() - write_started_us;
        write_time_us += write_elapsed_us;
        write_latencies_us.push(write_elapsed_us);
        let written = len;
        total_bytes_written += written as u64;
        last_write_bytes = written;
        last_write_return_us = usb_audio::server_time_us();
        if write_latencies_us
            .len()
            .is_multiple_of(PLAYBACK_PROGRESS_LOG_EVERY_WRITES)
        {
            info!(
                "playback progress: {} / {} bytes, write={} ms",
                total_bytes_written,
                total_bytes,
                write_time_us / 1000
            );
        }
    }
    drop(sram_buf);
    let underrun_bytes = device.underrun_bytes().unwrap_or(0);

    if stream_error.is_none() {
        wait_for_queued_audio_to_play(&device, format.sample_rate as usize * format.frame_bytes);
    }
    let stream_connected = device.is_connected();
    let (stream_errors, transfer_errors) = device.error_counts();
    let mut run_error = match stream_error {
        Some(err) => Some(format!(
            "playback stopped after {} of {} bytes: {err}",
            total_bytes_written, total_bytes
        )),
        None if !stream_connected => {
            Some("USB audio device disconnected during playback".to_string())
        }
        None if stream_errors > 0 => {
            Some("USB audio driver reported a stream error during playback".to_string())
        }
        // Each failed isochronous transfer drops the audio it carried,
        // so the measurement has a gap even though every write landed.
        None if transfer_errors > 0 => Some(format!(
            "{transfer_errors} USB audio transfer error(s) during playback; audio dropped out"
        )),
        None if underrun_bytes > 0 => Some(format!(
            "playback ran out of audio: {underrun_bytes} bytes of silence were inserted"
        )),
        None => None,
    };
    log_audio_feedback_if_connected(&device, "playback");
    let stop_started_us = usb_audio::server_time_us();
    let mut stopped = stop_audio_stream_if_connected(&device, "playback");
    let stop_finished_us = usb_audio::server_time_us();
    drop(device);
    if rattle {
        // Hide current as soon as audio ends, even if USB recovery or HID
        // restoration keeps the overall session busy for longer.
        audio_state.mark_rattle_audio_ended();
    }
    if !stopped {
        // A stream left running makes the next start fail with
        // "stream already active"; close and reopen the interface
        // (close stops the stream) before releasing playback.
        let recovered = refresh_audio_device_for_playback(
            audio_state,
            audio_device,
            "playback stop failure recovery",
        )
        .or_else(|err| {
            // A close stuck behind a hung device blocks every later
            // open; only a disconnect clears it.
            warn!("{err}; recycling the USB root port");
            recycle_root_port_for_playback(
                state,
                audio_state,
                dev,
                audio_device,
                "playback stop failure root-port recovery",
            )
        });
        match recovered {
            Ok(device) => {
                *audio_device = Some(device);
                stopped = true;
            }
            Err(err) => {
                warn!("{err}");
                run_error = playback_cleanup::teardown_error(run_error, err);
                // Failed reopen can still follow a confirmed close. Never
                // infer closure just from a missing Option or is_connected.
                stopped = audio_state.wait_for_cleanup_complete(Duration::ZERO);
            }
        }
    }
    let (write_min_us, write_max_us, write_avg_us, write_p50_us, write_p95_us, write_p99_us) =
        write_latencies_us.summary();
    info!(
        "playback completed in {} ms (gen={} ms, write={} ms, expected_bytes={}, actual_bytes={}, writes={}, last_write_bytes={}, tx_need_data={}, transfer_errors={}, stream_errors={}, last_write_after_start={} ms, stop_time={} ms, write_min={} us, write_max={} us, write_avg={} us, write_p50={} us, write_p95={} us, write_p99={} us)",
        (usb_audio::server_time_us() - playback_started_us) / 1000,
        gen_time_us / 1000,
        write_time_us / 1000,
        total_bytes,
        total_bytes_written,
        write_latencies_us.len(),
        last_write_bytes,
        usb_audio::tx_need_data_count(),
        transfer_errors,
        stream_errors,
        (last_write_return_us - playback_started_us) / 1000,
        (stop_finished_us - stop_started_us) / 1000,
        write_min_us,
        write_max_us,
        write_avg_us,
        write_p50_us,
        write_p95_us,
        write_p99_us,
    );
    StreamPlaybackOutcome {
        error: run_error,
        stopped,
    }
}

/// Pre-generate the whole /play signal in PSRAM; returns PCM and generation ms.
pub(super) fn pregenerate_playback_pcm(
    plan: &PlaybackPlan,
    total_bytes: usize,
    audio_state: &usb_audio::SharedAudioState,
) -> Result<(Vec<u8>, i64), String> {
    // ESP32 float math (sin/cos/ln) is too slow to keep up with real-time
    // 48 kHz playback, so we generate everything upfront into PSRAM
    // (~1.8 MB for a 9.5 s sweep) and then just blast bytes to the ring
    // buffer during playback.
    info!(
        "pre-generating {} samples ({} bytes) at {} Hz {}-bit",
        plan.offsets().total_samples,
        total_bytes,
        plan.request.sample_rate,
        plan.request.bit_depth.bits()
    );
    let gen_started_us = usb_audio::server_time_us();
    // The size cap does not guarantee a contiguous block on a fragmented
    // PSRAM heap; an infallible allocation would abort the firmware.
    let mut pcm_data = Vec::new();
    pcm_data
        .try_reserve_exact(total_bytes)
        .map_err(|_| format!("not enough memory for {total_bytes} bytes of playback audio"))?;
    pcm_data.resize(total_bytes, 0u8);
    let mut generator = Box::new(plan.generator());
    let mut offset = 0;
    // Generate in 10ms slices so fill_pcm_bytes returns after each chunk
    // instead of consuming the entire remaining buffer in one call.
    // Without this, IDLE starves for the full pre-gen duration (~11s),
    // triggering the task watchdog. yield_now() only yields to equal/
    // higher priority tasks so IDLE never runs — sleep(10ms) crosses a
    // FreeRTOS tick boundary and calls vTaskDelay, letting IDLE reset
    // the watchdog.
    const PREGEN_YIELD_INTERVAL_CHUNKS: u32 = 10;
    const PREGEN_YIELD_DURATION_MS: u64 = 10;
    let gen_chunk_bytes = (plan.request.sample_rate as usize / 100) * plan.layout().frame_bytes();
    let mut yield_counter = 0u32;
    while !generator.is_finished() && offset < pcm_data.len() {
        let end = (offset + gen_chunk_bytes).min(pcm_data.len());
        let written = generator.fill_pcm_bytes(&mut pcm_data[offset..end]);
        if written == 0 {
            break;
        }
        offset += written;
        yield_counter += 1;
        if yield_counter.is_multiple_of(PREGEN_YIELD_INTERVAL_CHUNKS) {
            if audio_state.playback_stop_requested() {
                return Err(STOPPED_BEFORE_START.into());
            }
            // 10ms minimum to cross one FreeRTOS tick boundary and
            // actually call vTaskDelay — sub-tick sleeps busy-wait.
            std::thread::sleep(std::time::Duration::from_millis(PREGEN_YIELD_DURATION_MS));
        }
    }
    pcm_data.truncate(offset);
    let gen_elapsed_ms = (usb_audio::server_time_us() - gen_started_us) / 1000;
    info!(
        "pre-generation complete: {} bytes in {} ms",
        pcm_data.len(),
        gen_elapsed_ms
    );
    Ok((pcm_data, gen_elapsed_ms))
}

/// Recovery for a failed stream start, from least to most disruptive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum AudioRecoveryStep {
    ReopenInterface,
    RestartDriver,
    RecycleRootPort,
}

impl AudioRecoveryStep {
    pub(super) fn for_error(err: &usb_audio::UsbAudioError) -> &'static [Self] {
        match err.esp_code() {
            // The driver could not allocate stream resources; a fresh
            // interface or driver usually frees them.
            Some(code) if code == esp_idf_sys::ESP_ERR_NO_MEM as esp_idf_sys::esp_err_t => &[
                Self::ReopenInterface,
                Self::RestartDriver,
                Self::RecycleRootPort,
            ],
            // A control request the miniDSP never answered, or a stream it
            // stopped consuming. The driver refuses to reopen the interface
            // or uninstall until the pending request completes, which only a
            // disconnect forces, so skip straight to the root-port recycle.
            Some(code) if code == esp_idf_sys::ESP_ERR_TIMEOUT as esp_idf_sys::esp_err_t => {
                &[Self::RecycleRootPort]
            }
            Some(code)
                if code == esp_idf_sys::ESP_ERR_INVALID_STATE as esp_idf_sys::esp_err_t
                    && err.driver_call() == Some(usb_audio::SAMPLE_RATE_RANGE_CALL) =>
            {
                &[Self::RecycleRootPort]
            }
            // start() refuses while a stream from an earlier run whose stop
            // failed is still active; closing the interface stops it.
            Some(code)
                if code == esp_idf_sys::ESP_ERR_INVALID_STATE as esp_idf_sys::esp_err_t
                    && err.driver_call() == Some("uac2_host_device_start") =>
            {
                &[Self::ReopenInterface]
            }
            _ => &[],
        }
    }

    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::ReopenInterface => "playback start reopen recovery",
            Self::RestartDriver => "playback start driver restart recovery",
            Self::RecycleRootPort => "playback start root-port recovery",
        }
    }
}

pub(super) fn start_playback_with_recovery(
    state: &SharedDeviceState,
    audio_state: &usb_audio::SharedAudioState,
    dev: &Arc<DeviceState>,
    audio_device: &mut Option<Arc<usb_audio::Uac2Device>>,
    format: StreamFormat,
    prefill: &mut impl FnMut(usize, &mut [u8]) -> usize,
) -> Result<PlaybackStart, String> {
    if audio_state.playback_stop_requested() {
        return Err(STOPPED_BEFORE_START.into());
    }
    // A source switch that drops USB closes the interface taken before it.
    if !audio_device
        .as_ref()
        .is_some_and(|device| device.is_connected())
    {
        *audio_device = Some(audio_device_for_playback(
            state,
            audio_state,
            dev,
            "playback start needs USB audio",
        )?);
    }
    let mut result = start_playback_pregenerated(
        audio_device
            .as_ref()
            .expect("playback thread should hold an audio device"),
        format,
        prefill,
    );
    let mut last_step: Option<AudioRecoveryStep> = None;
    let mut history = Vec::new();
    if let Err(err) = &result {
        history.push(err.to_string());
    }

    loop {
        let err = match result {
            Ok(start) => return Ok(start),
            Err(err) => err,
        };

        let next_step = AudioRecoveryStep::for_error(&err)
            .iter()
            .copied()
            .find(|step| last_step.is_none_or(|last| *step > last));
        let Some(step) = next_step else {
            return Err(history.join("; "));
        };
        last_step = Some(step);
        warn!("playback start failed: {err}; trying {}", step.reason());

        let recovered = match step {
            AudioRecoveryStep::ReopenInterface => {
                refresh_audio_device_for_playback(audio_state, audio_device, step.reason())
            }
            AudioRecoveryStep::RestartDriver => {
                restart_audio_driver_for_playback(audio_state, audio_device, step.reason())
            }
            AudioRecoveryStep::RecycleRootPort => {
                recycle_root_port_for_playback(state, audio_state, dev, audio_device, step.reason())
            }
        };
        result = match recovered {
            Ok(device) => {
                if audio_state.playback_stop_requested() {
                    *audio_device = Some(device);
                    return Err(STOPPED_BEFORE_START.into());
                }
                let start = start_playback_pregenerated(&device, format, prefill);
                if let Err(retry_err) = &start {
                    history.push(format!("after {}: {retry_err}", step.reason()));
                }
                *audio_device = Some(device);
                start
            }
            Err(recover_err) => {
                history.push(format!("{} failed: {recover_err}", step.reason()));
                // Escalate to the next step on the same start error; each
                // step reacquires its own interface.
                Err(err)
            }
        };
    }
}

/// Let audio already accepted by `write()` play out. `write()` returns once
/// data is queued, and `stop_stream()` discards whatever is still queued, so
/// stopping right after the last write cuts the tail marker and decay.
pub(super) fn wait_for_queued_audio_to_play(
    audio_device: &usb_audio::Uac2Device,
    byte_rate: usize,
) {
    const POLL: Duration = Duration::from_millis(20);
    let deadline = Instant::now() + usb_audio::tx_drain_time(byte_rate);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || !audio_device.is_connected() {
            return;
        }
        std::thread::sleep(remaining.min(POLL));
    }
}

/// Poll for the driver's first-URB timestamp. Returns 0 if the stream
/// stopped or the device went away before one was reported.
pub(super) fn wait_for_stream_start_time(audio_device: &usb_audio::Uac2Device) -> i64 {
    for _ in 0..20 {
        let started_at_us = audio_device.start_time_us();
        if started_at_us != 0 || !audio_device.is_connected() {
            return started_at_us;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    audio_device.start_time_us()
}

pub(super) fn log_audio_feedback_if_connected(audio_device: &usb_audio::Uac2Device, context: &str) {
    if !audio_device.is_connected() {
        warn!("{context}: skipping USB feedback read after disconnect");
        return;
    }

    // 16.16 fixed point, in samples per 1 ms USB frame (48.0000 at 48 kHz).
    let fb_raw = audio_device.feedback_raw();
    let fb_whole = fb_raw >> 16;
    let fb_frac = ((fb_raw & 0xFFFF) as u64 * 10000) / 65536;
    info!(
        "USB feedback at end of {context}: raw=0x{fb_raw:08x} ({fb_whole}.{fb_frac:04} samples/ms)"
    );
}

/// Returns false if the stream may still be running: the device is
/// connected but `stop_stream()` failed.
pub(super) fn stop_audio_stream_if_connected(
    audio_device: &usb_audio::Uac2Device,
    context: &str,
) -> bool {
    if audio_device.is_closed_or_gone() {
        return true;
    }
    if !audio_device.is_connected() {
        // A queued/failed close also clears is_connected. Wait for actual
        // close completion instead of treating that as a physical unplug.
        warn!("{context}: UAC2 close is pending; stream stop is unconfirmed");
        return false;
    }

    match audio_device.stop_stream() {
        Ok(()) => true,
        Err(err) => {
            warn!("UAC2 stop failed after {context}: {err}");
            false
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct StreamFormat {
    pub(super) sample_rate: u32,
    pub(super) bit_depth: BitDepth,
    pub(super) frame_bytes: usize,
}

pub(super) struct PlaybackStart {
    pub(super) started_at_us: i64,
    pub(super) chunk_bytes: usize,
    pub(super) first_write_bytes: usize,
    pub(super) first_write_time_us: i64,
    pub(super) first_write_return_us: i64,
}

pub(super) fn start_playback_pregenerated(
    audio_device: &usb_audio::Uac2Device,
    format: StreamFormat,
    prefill: &mut impl FnMut(usize, &mut [u8]) -> usize,
) -> Result<PlaybackStart, usb_audio::UsbAudioError> {
    const PREFILL_MS: usize = 150;

    usb_audio::reset_tx_need_data_count();
    audio_device.start_stream(format.sample_rate, format.bit_depth)?;

    // Stream in ~2 ms chunks (96 frames at 48 kHz), matching the cadence
    // used by the standalone UAC2 playback harness when it sounds clean.
    let frames_per_chunk = playback_stream_chunk_frames(format.sample_rate);
    // Keep complete frames within the existing internal-SRAM scratch buffer,
    // including higher-rate / 24-bit formats.
    let scratch_bytes = 2880 / format.frame_bytes * format.frame_bytes;
    let chunk_bytes = (frames_per_chunk * format.frame_bytes).min(scratch_bytes);

    // Pre-fill well past the ring buffer's half-full low-watermark so
    // playback starts with enough slack to absorb WiFi/USB jitter across
    // repeated runs. At 48 KiB this keeps the buffer comfortably above the
    // default threshold while still leaving headroom for immediate writes.
    // The stream already runs, so the first write must be longer than one
    // 3 ms URB: a shorter one can be sent before the second arrives, which
    // counts as an underrun and fails the run.
    let prefill_chunks = PREFILL_MS.div_ceil(PLAYBACK_STREAM_TARGET_CHUNK_MS).max(1);
    let prefill_end = chunk_bytes * prefill_chunks;
    let mut prefill_pos = 0;
    let mut prefill_sram = PLAYBACK_STREAM_BUF
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let first_write_started_us = usb_audio::server_time_us();
    while prefill_pos < prefill_end {
        let wanted = scratch_bytes.min(prefill_end - prefill_pos);
        let len = prefill(prefill_pos, &mut prefill_sram[..wanted]);
        if len == 0 {
            break;
        }
        if let Err(err) = audio_device.write(&prefill_sram[..len], 500) {
            let _ = audio_device.stop_stream();
            return Err(err);
        }
        prefill_pos += len;
    }
    let first_write_return_us = usb_audio::server_time_us();
    info!(
        "ring buffer pre-filled: {} bytes in {} ms",
        prefill_pos,
        (first_write_return_us - first_write_started_us) / 1000
    );

    // startedAtUs is the client's alignment anchor; a substitute clock
    // reading would silently misalign the whole capture.
    let started_at_us = wait_for_stream_start_time(audio_device);
    if started_at_us == 0 {
        // A stream left running here is picked up by the next start, which
        // fails with INVALID_STATE and reopens the interface.
        stop_audio_stream_if_connected(audio_device, "playback start without start time");
        return Err(usb_audio::UsbAudioError::NoStartTime);
    }

    Ok(PlaybackStart {
        started_at_us,
        chunk_bytes,
        first_write_bytes: prefill_pos,
        first_write_time_us: first_write_return_us - first_write_started_us,
        first_write_return_us,
    })
}

pub(super) fn playback_stream_chunk_frames(sample_rate: u32) -> usize {
    ((sample_rate as usize) * PLAYBACK_STREAM_TARGET_CHUNK_MS / 1000).max(1)
}

pub(super) fn summarize_write_latencies(samples: &[i64]) -> (i64, i64, i64, i64, i64, i64) {
    if samples.is_empty() {
        return (0, 0, 0, 0, 0, 0);
    }

    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let sum: i64 = sorted.iter().sum();
    let percentile = |n: usize| -> i64 {
        let idx = ((sorted.len() - 1) * n) / 100;
        sorted[idx]
    };

    (
        sorted[0],
        *sorted.last().unwrap_or(&0),
        sum / sorted.len() as i64,
        percentile(50),
        percentile(95),
        percentile(99),
    )
}
