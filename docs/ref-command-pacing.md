# Command pacing and serialization

The device answers one command at a time and its replies carry no request ID, so
two commands in flight can be answered in the wrong place. Everything that
talks to one MiniDSP therefore goes through one queue per device. The desktop
queue is `minidsp/src/queue.rs`; the ESP32 has one command lock in
`app-esp32/src/usb_hid.rs`. A CLI run with direct USB access has its own queue
and knows nothing about other programs on the same device.

## How the desktop queue behaves

| Priority | Used for |
|---|---|
| Low | Level meters |
| Normal | Status reads, TCP bridge |
| High | Settings writes |
| Critical | Preset changes, FIR loads, measurement mode |

When 64 commands are queued, a new request at Normal or Low is refused as busy,
and the level poller skips a cycle. High and Critical always get in, so a mute
can't be refused because a long batch is running.

- One executor owns the transport: send, wait for the matching reply, take the
  next command. There is no added delay between commands.
- A batch runs contiguously, and level meters pause during batches and long
  operations.
- A command already sent runs to the end when its caller goes away. One still
  queued is dropped, also when its caller gives up during an outage: a volume
  or preset change must not land when the device comes back later.
- After a timeout the stream is reopened before the next command, because the
  late reply would otherwise answer it.
- **Preset switches exclude writes.** `hold_preset_writes` keeps filter, gain,
  routing, FIR, flash-block and preset-copy writes from every caller, including the TCP bridge, queued until
  the switch is confirmed and settled. A write sent right after the
  acknowledgement can land in the old preset. Reads and master controls continue.
- After a lost connection, commands wait up to 10 s for it to return, then fail
  at once until it does. Only reads and absolute-value writes are repeated, at
  most twice. Bridge requests and stateful commands are never repeated.
- A reopened device must have the same serial number. A unit without a USB
  serial string is asked for its own serial before anything else is sent. With
  several such units, each free one of the same model is tried until the serial
  matches.
- An interrupted FIR load restarts from `FirLoadStart` once.

Default reply timeouts are 10 s, or 35 s for preset copy, reset and flash
blocks. Commands in a batch get 30 s. Meter and DSP reads, and the daemon's
own status check every second, use 5 s: a 2x4 HD can be silent for 3.3 s while it
loads a preset, and giving up too early costs a reconnect, after which routes,
mutes and gains count as unknown. Level data that doesn't fit the request ends
the wait after another 750 ms. After a level read without a usable answer, the
next one, and that same read from then on, wait only 750 ms until it succeeds, so
a device without readable levels doesn't hold up a mute.

## Timing measured on a 2x4 HD (DSP 100)

| Operation | Time |
|---|---|
| Simple command or read | About 3 ms |
| Source change | 5 to 8 ms |
| Preset change over HTTP, CLI or TCP | 5.0 to 5.4 s |
| Reset (`0x03`) | About 6.7 s until it answers again |
| Preset copy (`0x27`) | 23 s |
| FIR load end (`0x3B`) | The acknowledgement can take several seconds |

- `SetConfig` (`0x25`) is acknowledged at once and the preset number changes
  almost immediately, but the device is still loading. In a Device Console
  capture the next status reply came 3.3 s after the acknowledgement.
  minidsp-open confirms the new preset by reading the status, then waits 1 s.
- `SetSource` can be followed by a late `05 ff a9 {source}` message, which must
  not be taken as the answer to the next read.
- A successful write can come back as an echo of the command instead of a plain
  `0x01`.
- Level reads can fail or come back malformed. They're best effort: a failed
  meter shows as -140 dB and doesn't fail the status request.
- DSP writes don't advance the preset's modification token at `0xFFC8`. The
  controller writes it after changing a preset, as Device Console does.
- Saving a preset is a flash operation (`0x06`/`0x07` blocks, a check of
  `0xFFA3`, the token, then `0x25` for the same slot).

`minidsp-rs` users reported 4 to 5 s for a preset change on the Flex as well
(issue #383). ezBEQ has a `slotChangeDelay` setting for the same reason; it isn't
needed here because the request returns after the switch has finished.

## Problems in other clients that this design avoids

- Level polling that starves preset changes (minidsp-rs #570).
- Two programs whose commands and replies get mixed up on one TCP bridge
  (minidsp-rs #699). Device Console itself keeps one command in flight.
- No recovery after the device leaves standby (minidsp-rs #765).
