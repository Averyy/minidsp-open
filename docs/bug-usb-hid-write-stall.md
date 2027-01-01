# USB transfers lost at a frame boundary

Why the board (ESP32-S3) sometimes lost a USB transfer for good, the fix, and what the
firmware does when the MiniDSP stops answering. Read it before you change
`app-esp32/src/usb_dwc.rs`, `usb_hid.rs` or a route that writes many values. Fixed on
2026-12-28. The desktop build isn't affected.

## What happened

During a long burst of HID writes, usually a snapshot restore, one write from
the ESP32 to the MiniDSP never completed. From then on the MiniDSP answered
nothing over HID until the USB port was power-cycled. It hit about one restore
in 25 to 60. USB audio had the same fault: playback stopped, and the board
stayed busy until it was restarted.

## Cause

The ESP32-S3's USB controller (Synopsys DWC2) loses the transfer, not the
MiniDSP. USB time is divided into 1 ms frames. To start an interrupt or
isochronous transfer, ESP-IDF fills in a channel's registers and then sets its
enable bit. If a frame ends in the middle of that, the controller sometimes
never serves the channel: it stays enabled with its descriptor active, no packet
goes out, and no error or interrupt follows. This is
[esp-usb#627](https://github.com/espressif/esp-usb/issues/627), which was still
open in espressif/usb 1.7.0 (2026-12-17), which we use.

Measured on a 2x4 HD with a test build that starts transfers at a chosen moment:

| Starts | Crossed a frame boundary | Transfers lost |
|---|---|---|
| About 16,000 aimed at the last 1-2 µs of a frame | most | about 7 |
| 51,394 aimed the same way, with the guard | 0 | 0 |
| 200,606 at ordinary timing under network load, with the guard | 0 | 0 |

Audio transfers aimed the same way stopped playback within 0.3 s. While a
transfer was lost, 10 ms of watching the FIFO and the DMA pointer showed no
attempt to send it, so it isn't the MiniDSP that refuses it. The multi count field, a
suggested workaround, made no difference.

## Fix

`app-esp32/src/usb_dwc.rs` wraps ESP-IDF's `usb_dwc_hal_chan_activate()` with the
linker's `--wrap` option. For interrupt and isochronous channels it first waits
until the current frame has at least 100 µs left and is at least 20 µs old. The
wait is at most about 120 µs, and most starts don't wait at all. The slowest
start measured under heavy network load took 38 µs, so 100 µs leaves room.

The USB audio driver has the same guard for other applications. It is off here
(`CONFIG_UAC2_USB_START_GUARD=n`), because the wrapper also
[handles late audio](bug-usb-audio-stall.md#fix).

If espressif/usb gets its own fix, remove the wrapper, its linker argument in
`app-esp32/build.rs` and the HAL include in `app-esp32/usb_host_bindings.h`.

## Recovery

It stays in place for anything else that stops the MiniDSP from answering. A MiniDSP
whose own command side is stuck isn't cured by it and gets
[restarted over USB](ref-device-state-recovery.md#a-minidsp-that-takes-no-commands).

1. A write that gets no completion within its timeout (5 s by default) powers
   the root port off, cleans up and powers it on. Power-on is retried every
   250 ms for up to 10 s. The board stays on WiFi and keeps serving HTTP.
   - If a device is just being connected, the board first waits until the host library
     has read it, 3 s at most. A port that goes off in the 0.4 s before that can't be
     switched on again, because the library never recovers it (3 of 5 tries on purpose;
     0 of 12 with the wait).
   - If the port can't be switched on, the board restarts after four tries, which take
     about a minute, provided a MiniDSP has worked since its start.
2. A response that never arrives (the IN side) resets the bus the same way. The
   exception is a preset or source change, where the session is kept and the
   caller checks what happened.
3. A transfer that fails to submit or completes with an error ends the session,
   and the main loop reconnects.
4. A snapshot restore, or a preset copy that has begun to write, waits up to 60 s for
   the lost MiniDSP, then resumes on the new connection from the preset that failed.
   The presets written before the stall are recorded as written; the writes are absolute
   values, so redoing a partly written preset is safe. It recovers once. If it can't,
   the device stays muted.
5. ezBEQ loads, clears, slot edits and coefficient uploads, preset resets,
   `peq/reset`, measurement mode and `POST /config` wait the same way, then start
   over once from the beginning. Their filter, gain and route values are absolute,
   so writing them twice is safe.
   - During the wait every new request for the MiniDSP gets 409 at once.
   - Volume and mute are never written a second time, because someone may have
     turned the device down since. A request whose volume or mute wasn't set yet
     fails instead of starting over.
   - A request that means the active preset stops with 500 if the MiniDSP comes back
     on another one: the first try may have written part of it, and 409 would say
     that nothing was.
6. The stall supervisor restarts the board if an endpoint halt, or a driver call
   that stops or closes USB audio, still waits past 30 s, from any task. Both can
   wait forever: ESP-IDF's host library has no timeout there
   ([esp-usb#633](https://github.com/espressif/esp-usb/issues/633)).

These still fail on a stall, though the board recovers: `/config` with a source
change or a FIR filter (a failed FIR load leaves the device muted on purpose),
switching a slot without loading anything, backups, a preset copy that is still
reading or that the MiniDSP makes [by itself](ref-device-state-recovery.md#copying-a-preset),
and writes through the TCP bridge.

## Diagnostics

- The board logs the controller's registers when a write gets no completion, and
  again if a halt or an audio stop is still waiting after 2 s (`USB DWC ...`
  lines). `GET /debug/usb` reads the same registers.
- `POST /debug/usb/reset-bus` runs recovery step 1 on demand. It is refused
  during playback.
- `POST /debug/usb/stall {"afterCommands": N}` makes the Nth next HID command
  behave as a stall: bus reset, then a timeout. `0` disarms it.
