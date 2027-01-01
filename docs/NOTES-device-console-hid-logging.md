# Device Console's USB traffic

What MiniDSP's Device Console sends to a real 2x4 HD (USB firmware 1.85), how to record
it, and what the unit doesn't report. Read it before you change an encoder, a reply
parser or a readback rule. The layout of each command is in
[PROJECT.md](../PROJECT.md#opcodes).

## Getting Device Console

Open these in a browser, because the links check for one:

- macOS: <https://phpstack-793508-3229840.cloudwaysapps.com/deviceconsole/latest-macmx>
- Windows: <https://phpstack-793508-3229840.cloudwaysapps.com/deviceconsole/latest-win>

`curl` can read the update feed, which names the newest file next to it:
`https://phpstack-793508-3229840.cloudwaysapps.com/deviceconsole/production-mode/ionic_electron/latest-mac.yml`

## The recording

| What | Where |
|---|---|
| Fixture, in the repository | [`minidsp/tests/fixtures/device-console-hid.json`](../minidsp/tests/fixtures/device-console-hid.json) |
| Whole recording | `app/minidsp-console-app-log.jsonl` |
| Older recordings | `app/minidsp-snapshots/` |
| App log of an earlier session | `app/minidsp-snapshots/20260409-151113-device-console-session/device-console-main-session.log` |

`app/` is gitignored: these files exist only on the maintainer's computer.

The fixture has 54 labelled exchanges out of 1,592 requests with 13 opcodes, without the
repeated level reads and flash chunks. Each has the 64-byte reports in both directions,
their line numbers in the recording, the decoded arguments, the expected reply and what
the user did. The user's actions are inferred from the bytes and the DSP 100 addresses.
The app log confirms the names of the commands, but it is from another session.

The reports are cleaned examples, not exact copies:

- Host data and times are left out.
- The serial number is 912345. In flash that is `30 39`, the number minus 900000. The low 16 bits of the full number (`000DEBD9`) are `EB D9`, which is not what the flash holds.
- Modification tokens are replaced, the same token always by the same value.
- Checksums of requests are recalculated. Unused bytes at the end of replies are `FF`. Acknowledgements keep the echoed command, those of flash chunks their first seven bytes.

`cargo test -p minidsp --test device_console_capture` checks:

- each request against the encoder and the framing
- each reply through the HID decoder and the parser, floats bit by bit
- the queue with all 13 opcodes, late source messages, late replies for another address, and both replies to the end of a flash block
- the client's identification, volume, source, PEQ and bypass writes. The client reads the master status in one piece, Device Console in three, so that one reply is put together from the recorded ones

Two requests have no typed support: `0x31` with a selector (`00` or `01`) works as a raw
command only, and the reply to `0x40` isn't parsed.

| Recorded requests | |
|---|---|
| Flash | `0x04` 3, `0x05` 14, `0x06` 1102, `0x07` 2 |
| DSP memory | `0x13` 51, `0x14` 369, `0x19` 2, `0x30` 10 |
| Others | `0x25` 4, `0x31` 8, `0x34` 3, `0x40` 1, `0x42` 23 |

Not in the recording: reset, preset copy, FIR size and upload, flash by full address,
firmware and bootloader, display, DRE, Dirac, Bluetooth, DFlash, eARC and WiSA.

## Record a session

This works on macOS with the copy of Device Console in `app/`, not with an installed one.
It needs `npx` and the unpacked app in `app/app-extracted/`.

All USB traffic of the app goes through `app/app-extracted/node_modules/node-hid/nodehid.js`.
The local copy of that file is patched to write each open, write, read and close to a log.
The patch must never change what is sent or received, and an error while logging is
ignored.

1. Pack the patched files into the app. The script keeps the original `app.asar` and `Info.plist` as `.original`, updates the checksum in `Info.plist` and signs the app ad hoc:

   ```bash
   tools/repack_device_console_with_hid_logging.sh
   ```

2. Start the app and make the change:

   ```bash
   open -na 'app/MiniDSP Device Console.app'
   ```

3. Read the log. `MINIDSP_DC_HID_LOG` sets another path:

   ```bash
   tail -f /tmp/minidsp-device-console-hid.jsonl
   ```

4. Keep a useful recording. This replaces the one in `app/`:

   ```bash
   cp /tmp/minidsp-device-console-hid.jsonl app/minidsp-console-app-log.jsonl
   ```

5. Put the original app back:

   ```bash
   tools/restore_device_console_app.sh
   ```

Each line is a JSON object with the time, the process ID, `dir` (`open`, `tx`,
`tx-result`, `rx`, `rx-error`, `tx-error`, `close`), `device_args` (usually the device
path), `len` and `hex`.

## What Device Console does

**Timing.** It sends one command at a time, the next one 1 ms after a reply (median, at
least 0 ms). Most replies take 1 to 5 ms. A normal preset change takes about 2.8 s, and
one level read took as long.

**Single values.** It writes them with `0x13` and control byte `0x80`, which saves them.
minidsp-open does the same, and uses `0xA0` for gains, delays and routes with
[`"persist": false`](ref-compatibility.md#additions-to-config-writes).

**Compressor.** Threshold (`-35.0` dBFS), ratio (`9.9` for 9.9:1), attack and release
(`30.0` and `220.0` ms) are plain float32 values at the
[known addresses](ref-address-tables.md#dsp-99-and-100-2x4-hd-flex). The bypass word is `2`
for active and `3` for bypassed. It never wrote the knee (default `20.0`) and never read a
compressor value back. The reads of word 70 (`14 00 46 01`) are the compressor's level
meter.

**Saving a whole preset** ("Initialize to default Settings"):

1. `06 01`, then `06 81` for the following chunks: the preset's values, 34,967 bytes. `07 01` ends the block and is answered with `02 01`.
2. `06 02`, then `06 82`: which filters are bypassed, one record of 3 bytes for each of the 68 filters. A record is a type and a u16 big-endian address. Type `01` is PEQ, `04` a crossover filter, and bit 7 is set if it is bypassed. `07 02` ends the block and is answered with `02 02`.
3. `05 ff a3 01` checks the result.
4. `04 ff c8 ...` writes the token.
5. `25 slot 01` loads the preset again.

The image holds the default values, not what was set with `0x13` before.

The acknowledgement of each chunk ends with a u32 little-endian number that grows with
the data: from `0x32000` in the first block and from `0x44C00` in the second, for
preset 1. That's the address in flash, where `0x3D`
[reads the stored preset](ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset).
Device Console uses that command only for Dirac Live's channel setup, from `0x0C0000` on.

**Modification tokens.** It reads the token when it connects and after each preset change,
and compares it with its own file (`device token is the same as XML token` in the app log).
It writes a new token once per preset, after the first changed value, and then none until
it connects again. The app log shows the token saved to the device first, then to the file.
minidsp-open has [its own rules](ref-compatibility.md#modification-tokens).

**FIR.** The number of taps shown comes from the app's own settings file (`_Taps`), never
from the unit. Only before an upload it asks for the space with `0x39` and the channel:
`04 39 08 00` means 2048 taps.

**Preset change.** With mode `00` it waits for the plain acknowledgement, with any other
mode for `02 AB` ([modes and timing](ref-command-pacing.md#loading-a-preset)). A reset ends
with `02 AA`. Whatever follows these two bytes in the report is left over from earlier.

**Default routes** of DSP 100: input 1 to output 1 and input 2 to output 2 are on, the
others off, all route gains are 0 dB.

**Over TCP** it needs exact replies. Which ones is in the
[bridge contract](ref-compatibility.md#tcp-bridge-contract);
`encode_device_console_tcp_response` in
[protocol/src/packet.rs](../protocol/src/packet.rs) produces them for both bridges.

## Names of the commands in Device Console

For searching its code. "Seen" means sent to a real 2x4 HD in one of the recordings.

| Opcode | Name | Seen | Not in PROJECT.md |
|--------|------|------|-------|
| `0x03` | Reset | | |
| `0x04` | WriteFlash | yes | |
| `0x05` | ReadFlash | yes | |
| `0x06` | WriteFlashBlock | yes | The acknowledgement is `06`, the block and four more bytes ([see above](#what-device-console-does)) |
| `0x07` | FinishFlashBlock | yes | |
| `0x11` | LoadDspProgram | | Raw chunk of DSP firmware |
| `0x13` | LoadDspParam | yes | |
| `0x14` | ReadDspParam | yes | The reply repeats the address, not the count. Also used for whole numbers; there is no other command to read memory |
| `0x17` | SetMute | | Only in the old Android app. minidsp-open uses it for the master mute |
| `0x19` | BypassDspFilter | yes | |
| `0x1A` | DreStatus | | minidsp-open sends it as the display's brightness. Neither has been tried on a unit |
| `0x1B` | OledIdleTime | | |
| `0x1E` | SetDreStatus | | |
| `0x21` | BluetoothAtCmd | | AT command as text, such as `ATI0\r`. Models with Bluetooth only |
| `0x24` | ReloadE2promHdr | | No payload |
| `0x25` | ChangePresetSlot | yes | |
| `0x27` | CopyPreset | yes | Copies preset 0, whichever is active. Device Console selects that one first |
| `0x30` | SetDspFilterBiquads | yes | |
| `0x31` | GetHardwareId | yes | Also with selector `00` or `01`. The reply is the same |
| `0x34` | SetDigitalSource | yes | `05 ff a9 source` (AudioSrcChanged) follows the acknowledgement. It is no list of sources |
| `0x39` | GetNumFirTaps | | |
| `0x3C` | WriteFlashFullAddr | | 3-byte address, then at most 32 bytes |
| `0x3D` | ReadFlashFullAddr | | The answer repeats the address and ends with one stray byte |
| `0x3E` | EnterBootloader | | The unit leaves the USB bus |
| `0x3F` | BypassFIR | | Old Android app: bypass of the master FIR filter |
| `0x40` | GetDspVersion | yes | Reply `40 20 00`; `40 00 00` when [the signal processor hangs](ref-device-state-recovery.md#the-whole-signal-processor-hangs). Not the DSP ID, which is at `0xFFA1` |
| `0x42` | SetMasterVolume | yes | |
| `0x45` | DiracDelayGain | | `A1` reads a delay and a gain for each channel |
| `0x46` | ReadDFlashId | | Reads 32 bytes, called OTP |
| `0x49` | WriteDFlashId | | Writes 32 bytes, called OTP |
| `0x50` | EraseFlash | | No payload |
| `0x52` | ComFwUpgrade | | XMOS firmware: the phase and 32 bytes |
| `0xAA` | ResetCompleted | | |
| `0xAB` | PresetChangeCompleted | yes | |

## DSP100 readback and write behaviour (physical 2x4 HD)

Measured on the unit. How it rounds gains and which settings always read the same is in
[ref-command-pacing.md](ref-command-pacing.md#what-the-device-reports).

- The status words of the routes (`6..13`) aren't zero whether a route is on or off. Reading all of the DSP's memory (`0..34959`) before and after switching one route showed no other copy of it, and the tokens at `0xFFC8` didn't change.
- The bypass words of FIR filters and compressors read `1` or `3` for bypassed and `2` for active.
- Status words are whole numbers. Read as floats they mean nothing. Examples: `22..23` read `1, 1`, `24..25` read `2, 1`, `43` read `1`.
- The number of FIR taps at word 84 reads `0` or garbage (`0x4A039901` seen).
- PEQ addresses read zeros. The filters and their bypass switches can only be read from the [stored preset](ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset).
- `0x02` is no usable read command: the request came back without a frame, followed by garbage.
- The end of a FIR load (`0x3B`) is answered with a bare `01`, but only after [2.8 s](ref-command-pacing.md#timing-measured-on-a-2x4-hd-dsp-100-firmware-185). minidsp-rs runs into its timeout on the same unit.
- The compressor's default threshold is -30 dBFS, so a quiet test signal never triggers it. An audible test needs loud material or a lower threshold.
