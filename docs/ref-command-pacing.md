# Command pacing and serialization

How minidsp-open queues commands to a MiniDSP, how long operations take, and how
exact a 2x4 HD's reports are. Read it before you change the queue, a timeout or a
readback rule.

The device answers one command at a time and its replies carry no request ID, so
the replies to two commands in flight can be mixed up. Everything that talks to one
MiniDSP therefore goes through one queue per device: `minidsp/src/queue.rs` on
desktop, one command lock in `app-esp32/src/usb_hid.rs` on the ESP32. A CLI run with
direct USB access has its own queue and knows nothing about other programs on the
same device.

## How the desktop queue behaves

| Priority | Used for |
|---|---|
| Low | Level meters and the status WebSocket |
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
  routing, FIR, flash-block and preset-copy writes from every caller, including
  the TCP bridge, queued until the switch is confirmed. Reads and master controls
  continue. After a write waited here, its caller compares the active preset
  again, because someone else may have switched in the meantime.
- After a lost connection, commands wait up to 10 s for it to return, then fail
  at once until it does. Only reads and absolute-value writes are repeated, at
  most twice. Bridge requests and stateful commands are never repeated.
- A reopened device must have the same serial number. A unit without a USB
  serial string is asked for its own serial before anything else is sent. With
  several such units, each free one of the same model is tried until the serial
  matches. If its DSP ID changed meanwhile, the server lists it anew under the
  same number, as the model it is now.
- An interrupted FIR load restarts from `FirLoadStart` once.
- While a FIR filter loads, no other command is sent, because it would
  [damage the filter](#loading-a-fir-filter). For a program on a bridge the
  MiniDSP is kept free until its next command, 3 s at most. The board answers
  other requests with 409 meanwhile. If the program takes longer and another
  command was sent, its next packet is refused until it begins the filter again.
- The packets of a firmware (`11`, `52`) are kept together the same way,
  but for up to 30 s, and none is refused. The first one can take long, because
  the MiniDSP erases the old firmware (by XMOS's documentation). The 1,864
  packets of USB firmware 1.86 took a 2x4 HD 43 s over the board's bridge: 1 s
  for the first one, 23 ms for each further one. After the restart command `3E`,
  the board sends nothing more until the MiniDSP has left, 30 s at most.
  [It may not leave](ref-device-state-recovery.md#after-an-update-of-its-usb-firmware).
- With only a part of a firmware, a MiniDSP may not start any more. Until it has
  started and answers, 10 minutes at most after the last packet, only a program
  on a bridge restarts it, no preset is put in order, and the board takes no
  update of its own. The firmware can be sent again from the start.

Default reply timeouts are 10 s, 35 s for preset copy, reset, restart and flash
blocks, 60 s for erasing flash and reloading the EEPROM header, and 240 s for a
packet of a firmware. Commands in a batch get the same. Meter and DSP
reads, and the daemon's own status check every second, use 5 s: a 2x4 HD can be
silent for 3.3 s while it loads a preset, and giving up too early costs a
reconnect, after which routes, mutes and gains count as unknown. Level data that doesn't fit the request ends
the wait after another 750 ms. After a level read without a usable answer, the
next one, and that same read from then on, wait only 750 ms until it succeeds, so
a device without readable levels doesn't hold up a mute.

## Timing measured on a 2x4 HD (DSP 100, firmware 1.85)

| Operation | Time |
|---|---|
| Simple command or read | About 3 ms |
| Source change | 5 to 8 ms |
| Preset change over HTTP, CLI or TCP | About 3 s |
| Reset (`0x03`) | About 6.7 s until it answers again |
| Preset copy (`0x27`) | 23 s, without an answer to anything meanwhile |
| FIR load end (`0x3B`) | 2.8 s |

- `SetSource` can be followed by a late `05 ff a9 {source}` message, which must
  not be taken as the answer to the next read.
- A successful write can come back as an echo of the command instead of a plain
  `0x01`.
- Level reads can fail or come back malformed. They're best effort: a failed
  meter shows as -140 dB and doesn't fail the status request.
- The 2x4 HD makes a faint click in the speakers when it mutes, unmutes or loads a
  preset. That's its own mute circuit: the click is the same at -127 dB without a
  signal (measured with a microphone), so software can't avoid it.

### Loading a preset

The second byte of `0x25` decides how the preset is loaded:

| Mode | What the device does |
|---|---|
| `0x02` | Loads the preset, also the one that is active, and acknowledges after 2.8 s, when it's done. The next answer, at 2.9 s, already has the new values, so no wait is needed. |
| `0x01` | Acknowledges at once and loads the preset when the device is idle. Usually the old preset still answers for about half a second, then nothing does until 3.3 s. After a [preset copy](ref-device-state-recovery.md#copying-a-preset) it waits for as long as commands such as level reads keep coming, and can then override a later selection. |
| `0x00` | Only changes the preset number that saved writes go to. The DSP keeps playing and reporting the old values, except those that are written now. |

None of them loads anything while [a preset is only partly written](ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off).

During the half second after mode `0x01`, reads return the old preset's values
and unsaved writes are lost. Saved writes are kept and go to the new preset.
minidsp-open sends `0x02` to every model that Device Console supports. To the older ones
it sends `0x01` and waits 1 s before it reads or writes (`RELOAD_STARTS_WITHIN`).
minidsp-rs always sends mode `0x01`; the filters that ezBEQ writes are saved, so they
aren't lost. Device Console uses `0x01` for the active preset and `0x02` for the others.

`0x3B` also loads the stored values again, so unsaved changes are gone after a
FIR filter is loaded.

minidsp-rs users report 4 to 5 s for a preset change on the Flex too (issue #383).
ezBEQ's `slotChangeDelay` setting is for that; it isn't needed here, because the
request returns after the switch has finished.

### Loading a FIR filter

`39 index`, the length (`13 80`), packets `3A index` with 14 coefficients each, then `3B`.

The packets have no address. Any other command between two of them, even a level read, makes
the device write the next one to the start of the filter again. Nothing reports that: the
filter is just wrong. Before the first packet and after the last one other commands do no
harm, and neither do they between the packets of a preset image (`06`). Measured on a
2x4 HD on 2026-12-29. minidsp-rs doesn't keep other requests away.

### Saving

- Saving a preset is a flash operation (`0x06`/`0x07` blocks, a check of
  `0xFFA3`, the token, then `0x25` for the same slot). The blocks carry no preset
  number: they replace the active preset.
- `0x27` copies what is stored in preset 0, whichever is active, not its unsaved
  values, and leaves all modification tokens as they are.
- While the signal processor is stopped (`40` answers `40 00 00`), single values are
  acknowledged but not stored. Don't load a preset then: that makes a
  [very loud thump](ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off).
- DSP writes don't advance the preset's modification token at `0xFFC8` either. The
  controller writes it ([rules](ref-compatibility.md#modification-tokens)).

### What the device reports

- **Gains are exact, their report is not.** The device divides a factor of 2
  (6.02 dB) into 32 equal steps in dB, takes the step at or below the gain, and
  reports that step's linear value cut to 5 bits. A report is therefore up to
  0.41 dB too low: -5 dB reads -5.24 dB. The rule predicts all 1,681 values from
  -72 to 12 dB in steps of 0.05 dB. `gain_from_report` turns a report back into
  the roundest gain that fits it: whole and half dB values come back exactly,
  others within 0.4 dB. Without it, each backup and restore of a preset nobody
  knows would make it quieter. `gain_matches` allows 0.42 dB.
- **A channel gain below -100 dB silences the channel but reads +6.29 dB.** Route
  gains read right down to -120 dB.
- **Delays are exact, but end at 7664 samples** (79.83 ms), one 16-sample block
  short of the 80 ms in the official range. Longer ones are cut without an
  error. `delay_matches` accepts a report that is up to 64 samples short of the
  longest delay, in case other models stop a block early too.
- Mutes, polarity, compressor thresholds, and whether a FIR filter or compressor
  is bypassed read as they were set (a bypass reads 1 although 3 is written).
- Route switches always read on. Filters, FIR lengths and the other compressor
  values always read 0, and there is no command that reads a filter's bypass
  switch.
- All of this is about the working memory. What is saved can be
  [read from the stored preset](ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset)
  exactly.

## Problems in other clients that this design avoids

- Level polling that starves preset changes (minidsp-rs #570).
- Two programs whose commands and replies get mixed up on one TCP bridge
  (minidsp-rs #699). Device Console itself keeps one command in flight.
- No recovery after the device leaves standby (minidsp-rs #765).
