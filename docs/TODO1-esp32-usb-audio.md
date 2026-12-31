# USB audio on the board: open checks

What isn't checked yet in the ESP32 board's USB playback, and the constraints for
changing it. What passed on a 2x4 HD is in [PROGRESS.md](../PROGRESS.md#checked-on-a-2x4-hd),
the requests and their timing are in [ref-playback.md](ref-playback.md).

## Open checks

- [ ] Other models: packed subslots, missing alternate settings and stepped sample-rate ranges.
- [ ] Unplug the MiniDSP within a second of plugging it in, ten times. Control and audio come back each time without restarting the board. Resets of the USB port at such moments passed.
- [ ] Changing the volume during a rattle session. The firmware refuses all control during playback. Level reads sent between audio packets with a test build caused no gap, so it could allow some.
- [ ] Device Console's view of routes and mutes after a reset, compared with ours.

## For programs that record the sound

What `startedAtUs` and the offsets mean is in [ref-playback.md](ref-playback.md#answer). In
addition: switching the source or a USB recovery can delay the start by seconds. Begin the
recording after the response, or leave room for that. When you search for markers, leave
room for the MiniDSP's output latency.

## Design constraints

- HID and USB audio share one ESP-IDF USB host installation, but each has its own client and interface. The UAC2 driver owns its client and finds the audio interface itself.
- `/play` checks the model (`has_usb_audio`) before the connection: 400 for a model without USB audio, 503 when the audio interface isn't there.
- Sweeps and rattle tones are generated while they play, 2 ms at a time, into a buffer in internal RAM, by the same thread. It runs above the web server and `tcpip` and below the driver's task ([why](bug-usb-audio-stall.md#gaps-of-3-to-6-ms)).
- Audio transfers stay off core 0, where WiFi runs. Internal RAM is kept for USB, WiFi and HTTP. When you test several things at once, watch the heap with [`GET /debug/info`](ref-esp32-logging.md); it leaves out the stacks while audio plays.
- The USB FIFO is divided for playback and its feedback endpoint. Playing and recording at the same time doesn't fit.
- Every run keeps the two seconds of low-level noise before the signal (the MiniDSP's sample-rate converter needs them to lock), a start time from the driver, fixed sample offsets, and puts the source back after success and failure.
- Markers are on by default, and they are audible. `markerCycles: 0` removes them and their gaps.
- The busy flag is cleared on every way out of a run. Keep the check that refuses control during playback, also in tests, until concurrent control has passed on hardware.

## Code

| Part | File |
|---|---|
| Signal plan and generator | [protocol/src/playback.rs](../protocol/src/playback.rs), [rattle.rs](../protocol/src/rattle.rs) |
| Driver calls, formats, closing | [app-esp32/src/usb_audio.rs](../app-esp32/src/usb_audio.rs) |
| Routes, stream, recovery | [app-esp32/src/http/playback.rs](../app-esp32/src/http/playback.rs), [stream.rs](../app-esp32/src/http/stream.rs) |
| Driver and 2x4 HD simulator | [esp-uac2-host](https://github.com/Averyy/esp-uac2-host), used as the registry package `averyy/usb_host_uac2`; [building against a local copy](../CONTRIBUTING.md#usb-audio-driver-development) |
