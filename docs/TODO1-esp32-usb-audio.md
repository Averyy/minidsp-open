# ESP32 USB audio validation

Playback is implemented. The completed bring-up and fixes are in
[CHANGELOG.md](../CHANGELOG.md); [PROGRESS.md](../PROGRESS.md) holds current
status. The stable request, timing, marker, and rattle contracts are in
[ref-playback.md](ref-playback.md).

## Open checks

These belong to steps 4 and 5 of the [hardware session](TODO1-hardware-session.md):
run them with the released USB driver first, and repeat the failure and recovery
ones with the updated driver. Unplugs, hung requests, failed restarts and missed
disconnects have passed in a one-off simulation of the firmware's playback code
(2026-12-27), not on hardware.

Timing and formats:

- [ ] Measure physical analog output duration against the shared sample plan. Software enqueue completion includes ring-buffer backpressure and isn't an output-clock measurement.
- [ ] Confirm default and marker-enabled startup latency against the earlier measured window: about 0.35 s already on USB and 0.4-0.5 s after switching from Toslink. Check the real start timestamp and offsets together.
- [ ] Measure `POST /sync` latency against the under-5-ms target.
- [ ] Exercise non-default formats and back-to-back 48 kHz/44.1 kHz plays: reopen, clock configuration, packet pacing and marker timing. Include devices with packed subslots, missing alternate settings and stepped sample-rate ranges.
- [ ] Use a short `decaySec` to confirm queued audio drains before stop and the tail marker isn't cut short.

Failure and recovery:

- [ ] Interrupt active playback with a USB disconnect, confirm bounded cleanup without a crash, then replug and check control and audio recovery.
- [ ] Exercise a failed audio close and confirm the cleanup worker retains the handle and retries until the interface is released.
- [ ] Force a hung control endpoint and confirm root-port recycle works while the open gate is held, including failure paths that must allow later reopening. Do it with the hang starting before `/play`, during it, and as it stops with another source to switch back to.
- [ ] Unplug the MiniDSP within a second of plugging it in, ten times. Control and audio come back each time without restarting the board.
- [ ] 50 short `/play` runs in a row. None fails with "playback ran out of audio" at a few hundred bytes.
- [ ] Run cold-boot `Toslink -> /play -> Toslink`. Warm source switching and restoration already passed.

Control:

- [ ] Sign off concurrent HID control while audio streams. Post-play HID recovery already passed; the firmware returns 409 during playback, which also blocks live master-volume changes in the rattle finder.
- [ ] Finish the official-app comparison for modern routing/mute after reset. DSP100 runtime selector reads aren't authoritative; compare controller state and audible behavior rather than treating collapsed words as truth.

Default playback, audible sweep quality, marker-only and combined playback, build
and boot, repeated plays, post-play HID, heap stability and idle hotplug were
verified on the 2x4 HD. Repeat the malformed-request and HID-only-device checks
on hardware where possible; broader device claims still need a bench.

## Timing constraint for callers

`startedAtUs` marks the driver's first URB submission, not analog output. Initial
ESP32 URBs carry silence; PCM sample zero follows about 9 ms later, plus the
MiniDSP's output latency. Callers must leave room for those delays when searching
for markers. See [ref-playback.md](ref-playback.md).

Playback offsets count samples at the response's `sampleRate`. A caller that
records at another rate has to convert them. Generating the signal, switching
the source or a USB recovery can delay the start by seconds, so begin a
recording after the response, or leave room for that.

## Design constraints for the remaining work

- HID and UAC2 share one ESP-IDF USB host installation but own separate clients/interfaces. The UAC2 driver owns its client and audio discovery callbacks.
- Check profile `has_usb_audio` before runtime availability: unsupported devices return 400; a supported profile without a connected audio interface returns 503.
- ESP32 sweeps are pre-generated in PSRAM because real-time sweep math is too slow. Stream via an internal-SRAM buffer and yield across FreeRTOS ticks during generation. Rattle tones use the same worker but generate incrementally.
- Keep audio transfer work off the WiFi-heavy core and preserve internal SRAM for USB, WiFi, and HTTP. Use the current heap/stack diagnostics when testing concurrency.
- The ESP32-S3 full-speed USB/FIFO configuration is for playback plus feedback, not simultaneous playback and capture.
- Preserve the two-second low-level preamble for MiniDSP ASRC lock, a real driver start timestamp, deterministic sample offsets, and source restoration on success and failure.
- Timing markers stay on by default. They are audible signals; `markerCycles=0` removes markers and their gaps. Use the current shared fade envelope rather than the retired measurement-bundle design.
- WiFi power-save state and the playback busy flag must recover on every exit path. Don't bypass the HID busy guard to test concurrent control before it's signed off.

## Evidence and verification

- Shared plan/generator: [protocol/src/playback.rs](../protocol/src/playback.rs).
- FFI, lifecycle, drain/format rules: [app-esp32/src/usb_audio.rs](../app-esp32/src/usb_audio.rs) (`Uac2Device::close_with_retry`, `validate_stream`, `sample_rate_in_range`).
- Playback worker, recovery and routes: [app-esp32/src/http/playback.rs](../app-esp32/src/http/playback.rs) and [stream.rs](../app-esp32/src/http/stream.rs) (`wait_for_queued_audio_to_play`, `AudioRecoveryStep`).
- Build/boot integration: [Cargo.toml](../app-esp32/Cargo.toml), [build.rs](../app-esp32/build.rs), and [main.rs](../app-esp32/src/main.rs).
- Driver API and simulator: [esp-uac2-host](https://github.com/Averyy/esp-uac2-host). Firmware uses the registry package `averyy/usb_host_uac2`; local driver development is described in [CONTRIBUTING.md](../CONTRIBUTING.md#usb-audio-driver-development).
- Host verification: `cargo test -p minidsp-protocol` and `cargo test`.
- Firmware build: `tools/esp-cargo build --release`.
- Live checks: [ref-live-validation.md](ref-live-validation.md), with audio explicitly enabled.
