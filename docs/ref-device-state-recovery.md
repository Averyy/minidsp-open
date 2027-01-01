# Device state recovery

Ways to get a MiniDSP back to a known state:

- **Snapshots:** export every preset and the master settings to a file, and
  restore it later.
- **Reset to defaults:** rebuild presets from MiniDSP's own default images.
- **Restart over USB:** get a MiniDSP that [takes no commands](#a-minidsp-that-takes-no-commands)
  going again.
- **Restart or reset:** revive one that [answers but makes no sound](#a-minidsp-that-answers-but-makes-no-sound).

A reset or another write of a whole preset that broke off is
[put in order](#when-the-write-of-a-preset-breaks-off) by itself.

## Snapshots

A backup of every preset and the master settings. On a 2x4 HD the presets are read
from the MiniDSP's [flash memory](#how-the-2x4-hd-stores-a-preset), without loading
one, so the snapshot is complete and exact whoever changed them. On other models it
combines what can be read with what the controller knows.

The format is `DeviceSnapshot` in
[protocol/src/snapshot.rs](../protocol/src/snapshot.rs), `formatVersion` 1. Both
builds use the same capture, validation and restore plan.

Each preset has a `slot`, `token`, `complete`, `provenance`, `completeness`,
`shadow` and `firBlocks`. The file also holds the device identity, the master
settings and notes.

### Where a preset's contents come from

From the MiniDSP's flash memory, if its presets can be read there. At each connection
minidsp-open checks whether preset 0 is stored as on a 2x4 HD. The rest of this section
is for models where it isn't.

In order of trust:

1. What this controller wrote, or read where reads are reliable.
2. Device Console's own `setting*.xml` file on the same computer (desktop only,
   under `~/Documents/miniDSP/MiniDSP Device Console`). It counts if its `timestamp`
   is the preset's token and its `dspversion` the device's DSP ID. Crossovers,
   polarity and FIR filters are included.
3. The bundled default image, for a preset whose token says it was reset:
   `FE EF 8F CF`, or `FE ED BE AF` from Device Console.

The miniDSP 2x4, 4x10 HD, 10x10 HD, NanoDigi, C-DSP 8x12 v2, DDRC-88BM and miniSHARC have
neither files nor an image, and report too little. So their backups stay incomplete.

Export refuses with 409 if any preset is incomplete; the answer still holds the
incomplete backup. What is known about a preset counts while the preset has the
same [modification token](ref-compatibility.md#modification-tokens). It survives
preset changes, reloads, reboots, reconnects and a restart of the server or the
board. After a preset copy the other presets are known too, and after a reset the
defaults are, also when Device Console did it over the bridge.

A failed or unacknowledged write, an unfinished flash write or a restore that
fails part way ends that trust, only for the presets it touched. So does a gain,
delay, mute or another value the MiniDSP
[reports](ref-compatibility.md#config-readback-provenance) that another program
changed: those are compared with the device at every export and config read. Changed
filters and routes can't be noticed this way.

The desktop server keeps its copies in its state folder, the board as
`/data/presets/<serial>-<preset>.json`
([details](ref-esp32-boot.md#preset-files)).

`snapshot learn` loads every preset once and reads it; a result it can't trust,
such as filters and routes on the Flex, is kept as an untrusted copy and never replaces
a trusted preset. Where presets can be read, it is the same as an export.

### What a restore does

1. Check the file against the device: same serial number, model and DSP, a known
   format, every value in range. A bad file gets 400 and an incomplete one 409,
   with nothing written. So does a restore while a program on a bridge writes a preset
   or FIR filter.
2. Put in order what [broke off](#when-the-write-of-a-preset-breaks-off) earlier, then
   mute the device. It stays muted until the end.
3. Write every preset, saved to flash, channel mutes last, then its token. Where presets
   can be read, only the settings that differ are written.
4. Load the preset that was active, so that its values play, and restore source,
   volume and Dirac.
5. Read back and compare the active preset, source, volume, mute, Dirac, every
   token, and every setting of every preset. Where presets can't be read, only what the
   MiniDSP [reports](ref-compatibility.md#config-readback-provenance) of the active
   preset is compared; for the rest the acknowledged writes are the only evidence.
6. Unmute, unless the snapshot was taken muted.

If a step fails, the device stays muted and the error says so. On the ESP32, a
restore that loses the MiniDSP to a stalled HID write resumes once from the
preset that failed (see [the stall bug](bug-usb-hid-write-stall.md)).

On the ESP32 a restore of four presets takes 12 s if nothing differs. Each FIR filter
that differs adds 3 s, because the MiniDSP then loads the preset again: 67 s for four new
ones in every preset.

### Commands and routes

| | Desktop CLI | HTTP, both builds (on the ESP32 the id is 0) |
|---|---|---|
| Export | `minidsp snapshot export <file>`, with `--allow-partial` also an incomplete one | `GET /devices/{id}/snapshot` |
| Restore | `minidsp snapshot import <file>` | `POST /devices/{id}/snapshot` |
| Learn | none | `POST /devices/{id}/snapshot/learn` |

### Verified, and not

On a 2x4 HD on the ESP32 on 2026-12-29: four presets with random values in every
setting, among them FIR filters of 6 to 2048 taps, were exported, reset and restored.
Afterwards all 35,174 bytes of each preset in the flash memory were the same. Round
trips over desktop USB passed in 2026-04 with an older restore. No other model has
been tried. The destructive test suite is described in
[ref-live-validation.md](ref-live-validation.md).

## Copying a preset

`POST /devices/{id}/preset/copy` copies the active preset to all others. Volume, source
and Dirac stay as they are.

- Where presets can be read, the settings that differ are written, and the device is muted
  meanwhile, as in a restore. That takes about 6 s on the ESP32, plus 3 s for each FIR filter
  that differs.
- Elsewhere the MiniDSP copies by itself if its first preset is active. Its command `27`
  always copies that one, whichever is active, takes 23 s on a 2x4 HD and answers nothing
  meanwhile. Another preset is copied setting by setting, or refused with 409 if not all of
  its settings are known.

minidsp-open up to 0.2.1 always used the command. With another preset active than the first,
it replaced that one too.

## How the 2x4 HD stores a preset

Measured on 2026-12-29 (DSP firmware 2.0), not on another model. `3D a1 a2 a3 n` reads up
to 58 bytes of the flash memory from the address `a1 a2 a3`; the answer repeats the first
four bytes, then the data and one stray byte. It makes no sound, and also works for presets
that aren't loaded and while the signal processor is stopped.

| Preset | Values from | Bypass switches from |
|---|---|---|
| 0 | `0x32000` | `0x44C00` |
| 1 | `0x4E200` | `0x60E00` |
| 2 | `0x67500` | `0x7A100` |
| 3 | `0x80800` | `0x93400` |

- **Values:** a header of 7 bytes (`04`, the length `88 97`, `13 0F 00 00`), then the word of
  each DSP address from 0 on, 4 bytes, little-endian.
- **Bypass switches:** `05`, the length `00 CF`, then 3 bytes for each filter: `01` for a PEQ
  or `04` for a crossover, plus `80` if it's bypassed, and the DSP address.
- A saved change is there once it's acknowledged. One that isn't saved never is.
- FIR lengths, coefficients and switches are there too, unlike in what the MiniDSP
  [reports](ref-compatibility.md#config-readback-provenance).

minidsp-open reads the settings of a preset in at most 46 reads: 0.25 s on the ESP32, 1 s over
its TCP bridge. The layout is in [protocol/src/stored.rs](../protocol/src/stored.rs). By hand:
`minidsp debug dump-flash 0x32000 58`.

## Reset to defaults

Resets and recovers presets without Device Console.

### Where the defaults come from

`protocol/build.rs` turns
`protocol/assets/audio_firmware/{dsp}/DSP_default_parameters.xml`
([README](../protocol/assets/audio_firmware/README.md)) into compact default
images that both builds embed. Nothing is read from disk at run time. DSP 99, 100,
101, 105, 110, 111, 113 and 115 are covered, including the Dirac block where
there is one. The older units under `third_party/legacy-configs/` aren't.

### Routes

- `POST /devices/{id}/preset/reset`: the active preset
- `POST /devices/{id}/preset/{preset}/reset`: one preset
- `POST /devices/{id}/preset/reset-all`: every preset
- `POST /devices/{id}/reboot`
- `GET /devices/{id}/tokens`: modification tokens at `0xFFC8`
- `GET /devices/{id}/verify-program`: check status at `0xFFA3`

### What the device is told

To reset one preset:

1. end the flash blocks another program may have left open
2. give it the token `FE EF 8F C0`, which says that its reset isn't finished
3. select it without loading it, so that the MiniDSP plays on what it has loaded
4. write the flash block with its values, then the one with its bypass switches
5. check the status byte at `0xFFA3`
6. load it
7. give it a new random token

To reset all presets, all get the token from step 2, and steps 3 to 5 are repeated for each.
Then the first one is loaded, all get the token `FE EF 8F CF`, and the MiniDSP restarts.

If someone selects another preset meanwhile, the reset is finished all the same, and
that preset is loaded at the end. If the MiniDSP refuses the first packet, nothing has
changed. If it refuses a later one, the preset keeps the token from step 2, and the reset is
[made again](#when-the-write-of-a-preset-breaks-off) later.

### Verified, and not

All four operations passed on a 2x4 HD in 2026-04, from the desktop server and
the ESP32, and Device Console's own reset passed through the ESP32's TCP bridge. On
the ESP32 they passed again on 2026-12-29 as described above, also with another preset
selected at different moments of a reset. Only DSP 100 has been tested on hardware.

## When the write of a preset breaks off

A preset is written as two flash blocks. One that was begun and not ended, because the
power failed or a program quit, has effects that Device Console doesn't mention
(measured on a 2x4 HD, DSP firmware 2.0, 2026-12-29):

- No preset can be loaded any more. Selecting one changes the number, but the old values
  play on.
- After its next start the MiniDSP makes no sound at all, whichever preset is active.
  Its [signal processor](#the-whole-signal-processor-hangs) doesn't run.
- Loading a preset gets it to run again, with a thump as loud as the speakers can go, even
  if the MiniDSP is muted. Ending the blocks and restarting the MiniDSP does it without a
  sound (recorded with a microphone, 2026-12-30).
- Every packet is stored at once. So a preset is part old and part new. That can be far
  louder than either, and the filter in which the last packet ended can be torn: we've seen
  one with over 100 dB of gain.

So a preset has a mark in place of its
[modification token](ref-compatibility.md#modification-tokens) until it's whole:

| Token | Meaning |
|---|---|
| `FE EF 8F C0` | its reset isn't finished |
| `FE EF 8F C1` | the MiniDSP is copying its first preset to it |
| `FE EF 8F C2` | a program on a bridge is writing it. That ends with both blocks complete, with the program's own token, or when the program loads the preset |
| `FE EF 8F C3` | a part is missing that only the program knew. That ends when the preset is saved again, restored or reset |

A marked preset is never loaded by minidsp-open, except for the program that is writing it:

- Selecting, playing, copying and changing it gets 409: "preset 2 is only partly written; that
  is being put in order, try again in a minute", or with `C3` "…; save it again, restore a
  backup or reset it". A backup shows it as incomplete.
- If it's the selected one, what it held before plays on.
- If the MiniDSP can be playing it all the same, because it was selected with the remote or
  loaded at a start, the MiniDSP is muted. That ends when the preset is written again,
  another one is selected or someone unmutes. Mute, volume and source keep working.

While the signal processor stands still, no preset is loaded and nothing is set, for
programs on a bridge either: 409, "the signal processor stands still; that is being put in
order, try again in a minute".

The packets of a block don't say where they belong. So a program can't go on with a block
when one of its packets got no answer, or when someone else has ended it: it gets `00` until
it begins the block again.

### How it's put in order

At each connection, and when a program is gone or has sent nothing for 60 s, the board and the
desktop server end open blocks and look for what is left behind. Meanwhile the MiniDSP is
muted, and requests for it get 409 `device busy`.

| Found | What they do | Time on a 2x4 HD |
|---|---|---|
| `C0` | make the reset again | 7 s |
| `C1` on all presets but the first | let the MiniDSP copy again | 26 s |
| `C1` on only some of them, or the first preset isn't whole | the same as for `C2` | |
| `C2`, or a program is gone in the middle of a preset | check its filters. If one is unstable or raises a frequency by over 30 dB, or a FIR filter has fewer than 5 taps, write the preset again with that one flat or switched off. Then `C3` | under 1 s, 7 s with such a filter |
| The signal processor doesn't run | the same check for all presets, also those without a mark, then restart the MiniDSP | 20 to 30 s |

- Without a mark or a torn filter to explain why the signal processor doesn't run, the selected
  preset is the suspect: a program that knows no marks may have been writing it. After 15 s,
  in case the MiniDSP only starts slowly, it's restarted. If it plays then, the preset gets
  `C3`, and the MiniDSP stays muted. If the preset is in order, unmute, and give it any other
  token (below).
- If the signal processor doesn't run after two restarts either, the selected preset stops it.
  Changing that preset gets 409: "the signal processor doesn't run with preset 2; select
  another one or reset it". Both restart the MiniDSP again, which takes about 20 s.
- Where presets can't be read, their filters aren't checked.
- Nothing is done while something plays on the board, or while a program is still at it. If
  another controller could be at work (the desktop server on a MiniDSP behind a bridge), the
  server waits 60 s, unless the MiniDSP is silent.
- An attempt that fails is repeated after 20 s, then after twice as long each time, up to 10
  minutes, and at once after a new connection.
- If the connection breaks during a repair, another preset can be the selected one afterwards.
  If the board or server restarts, the MiniDSP can stay muted.

The `minidsp` command does this too, on USB, when one of its commands is refused for one of
these reasons. By hand, end both blocks and restart the MiniDSP. Don't load a preset first:

```bash
minidsp debug send 0701
minidsp debug send 0702
minidsp debug send 3e
```

To put a preset with `C3` right, reset it, restore a backup (`minidsp snapshot import FILE`) or
save it again with the program. To keep it as it is, give it any other token (`c8`, `cc`, `d0`
and `d4` for presets 0 to 3):

```bash
minidsp debug send 04ffc801020304
```

## A MiniDSP that takes no commands

It's on USB and plays, but answers no command, so every route that needs it
returns 503. Nothing has to be unplugged, except
[after an update of its USB firmware](#after-an-update-of-its-usb-firmware):

```bash
tools/recover-minidsp.sh --board http://BOARD:5380
```

It asks the board to restart the MiniDSP over USB and waits until it answers,
which takes about 20 s. Without it the board does the same by itself after two
unanswered 20-second probes, 83 to 92 s in all.

`POST /debug/usb/restart-minidsp` is the route behind it: 202 when the restart is
requested, 409 while the MiniDSP answers (use `POST /devices/0/reboot`), 503 when
none is on USB.

The desktop build can't do this: unplug the MiniDSP's power for ten seconds. The
CLI on its own can't tell when a MiniDSP was switched on either, so give it ten
seconds before the first command.

### Cause

A 2x4 HD is on USB about 5 s before its command side is ready. A command sent in
that time is accepted, never answered, and leaves the command side stuck for good.
First command after it appeared on USB (DSP firmware 2.0, 2026-12-28):

| First command after | Stuck |
|---|---|
| 0.1 s | 2 of 2 |
| 1.0 s | 1 of 1 |
| 4.0 s | 2 of 2 |
| 5.0 s | 0 of 3 |
| 6.0 s | 0 of 3 |
| 8.0 s | 0 of 3 |

The board and the desktop server therefore wait 10 s after a MiniDSP starts
(`STARTUP_TIME` in [protocol/src/device/mod.rs](../protocol/src/device/mod.rs)). After the board
power-cycles its own USB port, or restarts by itself, the MiniDSP hasn't restarted,
so 1 s is enough.

Resetting the USB port, waiting, and restarting the board don't free a stuck one.
Restarting it does. That's the XMOS class request `0xF0` (RESETDEVICE), a control
transfer `21 F0 00 00 <interface> 00 00 00` to its firmware update interface
(class FE, subclass 01, protocol 01; interface 3 on the 2x4 HD). It's
acknowledged at once, the MiniDSP leaves USB about 6.6 s later and is back 0.7 s
after that. It worked every time but
[after an update](#after-an-update-of-its-usb-firmware).

Never send that interface `0xF1`, `0xF2` or `0xF3`: they go back to the factory
firmware or switch to firmware update mode.

### After an update of its USB firmware

A 2x4 HD can take the last packet and the restart command, and then not restart.
MiniDSP [knows this](https://www.minidsp.com/support/device-console-changelog/454-21-09-2023-rev-1-1-12)
and says to cut its power.

It happened with our update from 1.85 to 1.86 over the board's bridge (2026-12-30).
The MiniDSP took no more commands, and after the `0xF0` restart it was on USB but
[couldn't be read](#a-minidsp-that-cant-be-read). Ten seconds without power brought
it back with 1.86. Every preset, token and setting was as before.

So cut its power for ten seconds, and don't use `tools/recover-minidsp.sh`. The board
itself doesn't restart such a MiniDSP in the first 10 minutes after the last packet.

### A MiniDSP that can't be read

It is connected, but its first answers on USB fail, so the board has no device. The
serial log says `ENUM: CHECK_SHORT_DEV_DESC FAILED`. The board switches its USB port
off and on after 3 s and tries again, then every 5 to 60 s. If the log keeps saying
`what is connected doesn't say what it is`, cut the MiniDSP's power for ten seconds.

Two causes are known: the [update](#after-an-update-of-its-usb-firmware) above, and a
computer that used it above 48 kHz before it was plugged into a board with firmware 0.3.0
or older. Later firmware [prevents that](bug-usb-clock-freeze.md).

### Telling it from a transfer the board lost

`GET /debug/usb` shows `hptxsts` while a command is waiting. A value ending in
`0086` is a packet the MiniDSP refuses to take: this fault. `0096` with an empty
queue is a transfer that never left the board, which a USB port reset cures: see
[the stall bug](bug-usb-hid-write-stall.md).

## A MiniDSP that answers but makes no sound

Some values are acknowledged and then break the sound until the MiniDSP is
restarted. minidsp-open [doesn't send them](ref-compatibility.md#values-a-minidsp-cant-take),
but another program may have. Measured on a 2x4 HD (DSP firmware 2.0, 2026-12-28).

### One output is silent

Its level is -140 in `GET /devices/0`; an output without a signal shows -120. A
filter that runs away causes it within 20 ms, and so do a compressor ratio of 0 and
a negative attack or release time. Writing correct values or changing the preset
doesn't help. Restarting does:

```bash
curl -X POST http://BOARD:5380/devices/0/reboot
```

The bad value may be saved in the preset. Correct it first, or reset that preset.

A compressor ratio between 0 and 1 breaks nothing but makes the signal louder: 47 dB
at 0.5 in our test.

### The whole signal processor hangs

A FIR filter with 0 to 4 taps that is switched on does this, and so does a start after
[the write of a preset broke off](#when-the-write-of-a-preset-breaks-off). Nothing plays then.
Volume, mute, source and the stored presets still answer, but (2x4 HD, 2026-12-30):

| Command | Reply while the signal processor stands still |
|---|---|
| `0x40` (DSP version) | `40 00 00` instead of `40 20 00` |
| `0x39` (length of a FIR filter) | 0 |
| `0x14` (read levels and settings), `0x13` (write gains, delays and switches), `0x3B` | refused, `0x14` after 0.5 s |
| `0x30` (write a filter), `0x19` (filter on or off) | done, but nothing is stored |

`GET /config` shows what is stored in the preset, all levels are -140 dB, and changing the
preset gets 409.

If the filter is saved, the signal processor hangs again at every start with that preset. Where
presets can be read (2x4 HD), the board and the desktop server switch such a filter off by
themselves. The preset then has the mark `C3`, and the MiniDSP stays muted until someone
unmutes, selects another preset or resets this one. On other models select another preset, or
reset this one with `POST /devices/{id}/preset/{n}/reset`. For both, minidsp-open restarts the
MiniDSP. Loading a preset would get the signal processor to run too, in about 7 s, but with a
thump as loud as the speakers can go.

minidsp-rs can cause it: `fir set` with fewer than 5 coefficients writes the length
first and then loads the filter.
