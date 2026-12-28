# Bug: the 2x4 HD stops answering HID over the ESP32

Status: open. Recovery is automatic; the cause is unknown.

## What happens

During a long burst of HID writes, usually a snapshot restore, one write from
the ESP32 to the MiniDSP never completes. From then on the MiniDSP answers
nothing over HID. Until 2026-10-30 the board also froze until the stall
supervisor restarted it, and the restore in flight failed.

Seen only on a 2x4 HD driven by the ESP32-S3. The desktop direct-USB path has
not been run against the same workload.

Frequency on 2026-10-30:

- 3 stalls in about 10 snapshot restores during suite runs (one right after a
  MiniDSP reboot, one right after a preset copy, one in a boot that had played no
  audio).
- 2 stalls in about 115 restores across dedicated loops: one right after a short
  `/play` stream, one in the suite right after `POST /preset/copy`.
- 0 in 35 back-to-back restores with nothing else running, 0 in 40 rounds of
  `/play` then restore, 0 in 15 rounds of preset copy then restore.

So it is rare and doesn't reproduce on demand. Every stall so far started at
the first write of a `write_biquad`, but most restore commands are biquad
writes, so that may mean nothing.

## Evidence

The ESP32 logs the USB OTG controller (Synopsys DWC2) registers when a write
gets no completion, and again if an endpoint halt is still waiting after 2 s
(`USB DWC ...` lines; the same controller is readable at `GET /debug/usb`). From
the two dumps captured:

- The HID OUT channel (endpoint 0x02, interrupt) is enabled and scheduled in all
  32 frame-list slots. Its transfer descriptor is still active with all 64 bytes
  pending (`qtd=86000040`), and no channel interrupt is pending (`hcint=0`).
- The DMA address register (`hcdmab`) sits 0x40 past the descriptor's buffer,
  so the controller fetched the packet and tried to send it.
- Frames keep running (the frame number advances 3 per 3 ms), the port is
  enabled at full speed and not suspended, and the periodic TX FIFO and request
  queue are empty.
- In the second stall the board also polled the HID IN endpoint before giving
  up. That channel showed the same state: enabled, descriptor active, nothing
  received within 500 ms.

Read together: the controller keeps offering the transfers and the MiniDSP
NAKs them in both directions. The device side, or the bus state the device sees,
stops making progress.

The board-side freeze is a separate, understood problem. Cleanup halts the
stuck channel, and ESP-IDF's host library waits for the halt interrupt with no
timeout (`_pipe_cmd_halt` in `hcd_dwc.c`). For a periodic channel the device
keeps NAKing in descriptor-DMA mode, that interrupt never comes: with ChEna and
ChDis both set, the channel stayed enabled for as long as we watched. Linux's
dwc2 descriptor-DMA code (`hcd_ddma.c`) notes a similar case, seen on
isochronous dequeue, where no ChHalted interrupt follows and the channel is
released anyway. Linux also leaves descriptor DMA off by default in host mode;
ESP-IDF's host stack uses descriptor DMA. When the root port is off, the same
halt function marks the channel halted without waiting, which is what the
recovery relies on.

Another project reports the same symptom with other hardware: on 2026-11-23 a
[comment on esp-usb#633](https://github.com/espressif/esp-usb/issues/633)
described an ESP32-S31 whose interrupt OUT write to a Stream Deck never
completed, twice in about 45 replugs, until the root port was power-cycled. There
it was the first write after a replug, not a long burst. That points at the ESP32
side, but doesn't prove it. The halt that waits forever is still open there, and
espressif/usb 1.7.0 (2026-12-17) has no fix for either; we use 1.6.0.

## Ruled out

- **Leftover data in the periodic TX FIFO.** The FIFO holds 150 words; the
  dump's 150 free words are its idle state, measured at boot with no audio.
- **The MiniDSP holding a report it wants read first.** Polling IN at the
  timeout returned nothing; the device NAKed IN too.
- **Audio streaming.** One stall happened in a boot that had played nothing.
- **Logging.** The stall happens at WARN level too.

## What the firmware does now

1. A write that gets no completion within its timeout (5 s by default) gets 20 s
   more, and the board logs `USB OUT accepted ... after the 5s timeout` if it
   then completes. No stall has come back within that window yet.
2. If the write is still stuck, the board powers the root port off, cleans up
   and powers it on. Power-on is retried every 250 ms for up to 10 s. The
   MiniDSP re-enumerates and answers about 22 s later. The board stays on WiFi
   and keeps serving HTTP.
3. A response that never arrives (the IN side) resets the bus the same way. The
   exception is a preset or source change, where the session is kept and the
   caller checks what happened.
4. A transfer that fails to submit or completes with an error ends the session,
   and the main loop reconnects.
5. A snapshot restore that loses the MiniDSP waits up to 60 s for it, then
   resumes on the new connection from the preset that failed. The presets written
   before the stall are recorded as restored; the restore's writes are absolute
   values, so redoing a partly written preset is safe. It recovers once per
   restore. If it can't, the device stays muted.
6. The stall supervisor restarts the board if any endpoint halt still waits past
   30 s, from any task, as a last resort.

7. ezBEQ loads, clears, slot edits and coefficient uploads, preset resets,
   `peq/reset`, measurement mode and `POST /config` wait the same way, then start
   over once from the beginning. Their filter, gain and route values are absolute,
   so writing them twice is safe. Volume and mute are never written a second time,
   because someone may have turned the device down since: a request whose volume or
   mute wasn't set yet fails instead of starting over. A request that means the
   active preset stops with 500 if the MiniDSP comes back on another one: the first
   try may have written part of it, and 409 would say that nothing was. During
   the wait other changes get 409, or 503 on the short routes (`volume`, `display`,
   `dre`, `bm`).

These still fail on a stall, though the board recovers: `/config` with a source
change or a FIR filter (a failed FIR load leaves the device muted on purpose),
switching a slot without loading anything, preset copies, and writes through the
TCP bridge.

## Testing the recovery

- `POST /debug/usb/reset-bus` runs step 2 on demand. It is refused during
  playback.
- `POST /debug/usb/stall {"afterCommands": N}` makes the Nth next HID command
  behave as a stall: bus reset, then a timeout. `0` disarms it. With
  `afterCommands: 600` a restore stopped in preset 2 of 4, resumed, and finished
  in 97 s instead of 65 s; a fresh export was strict and matched the baseline
  exactly.

## Next steps

- Run about 170 snapshot restores over direct USB from a computer
  ([hardware session, step 1](TODO1-hardware-session.md#1-desktop-minidsp-on-the-computers-usb)).
  At the rate of the dedicated ESP32 loops (2 in about 115), that many clean ones
  would happen by chance only about 5% of the time. If the MiniDSP
  never stalls there, the trigger is on the ESP32 side (scheduling, timing or
  descriptor-DMA behaviour) and is worth chasing in the host stack. If it stalls
  there too (minidsp-rs retries failed writes up to 10 times, 250 ms apart, which
  could hide it), it's the MiniDSP firmware and recovery is the best we can do.
- Watch for `USB OUT accepted … after the 5s timeout`. If the MiniDSP comes back
  by itself within the grace period, a longer timeout alone avoids the bus reset.
- Try the restarts in step 7 on hardware with `/debug/usb/stall`. They are tested
  only as far as the host tests reach.
