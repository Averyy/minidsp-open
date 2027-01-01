# minidsp-open: architecture and protocol

How the two builds are put together, and the MiniDSP protocol they share. Read it
before you change `protocol/`, add a command or work on the firmware. Other topics
have [their own documents](README.md#documentation). What is tested and open is in
[PROGRESS.md](PROGRESS.md).

minidsp-open controls MiniDSP processors over an HTTP API and a CLI. One Rust codebase
builds a server for Linux, macOS and Windows, and firmware for an ESP32-S3 that
controls a MiniDSP over USB without a computer.

It is an original implementation, not a fork. Protocol knowledge comes from
[minidsp-rs](https://github.com/mrene/minidsp-rs) and from MiniDSP's own desktop
and Android apps. Provenance notices are in [NOTICE](NOTICE) and the asset
READMEs.

## Goals

- **Replace minidsp-rs without changes elsewhere.** CLI scripts and HTTP, WebSocket and TCP clients keep working ([contract](docs/ref-compatibility.md)).
- **Every device in MiniDSP's apps**, older units included.
- **Desktop and ESP32**, with shared protocol and device logic.
- **Replace a Wi-DG** with a cheap ESP32-S3 board that also serves the HTTP API and the ezBEQ UI.
- **Survive daily use:** reconnect after unplugging, standby and restarts, keep the commands of several clients apart, and apply the limits of each model.
- **Read state back**, and say where each value came from.
- **Control stays available** when the ezBEQ catalogue or UI is old or missing.

The desktop build has no UI. The board serves the ezBEQ UI and a few pages of its own.

## Architecture

| Crate | Contents | Used by |
|-------|----------|---------|
| `protocol/` | Device profiles, DSP address tables, command encoding, packet framing, dialects, discovery packet, snapshot and `/config` planning, playback and rattle plans | both builds |
| `minidsp/` | Client library: USB (hidapi), TCP and WebSocket transports, command queue, reconnect, snapshots | desktop |
| `daemon/` | axum HTTP and WebSocket API, TCP bridge, UDP discovery, mDNS, audio playback | desktop |
| `app-desktop/` | The `minidsp` binary: CLI and `minidsp server` | desktop |
| `app-esp32/` | The firmware. Built separately, outside the workspace | ESP32 |
| `atv-companion-spike/` | Apple TV experiment ([plan](docs/TODO2-ATV-Companion.md)) | neither |

The builds share `protocol/` only. The firmware has its own device layer, USB host code
and HTTP handlers in place of `minidsp/` and `daemon/`
([plan to share more](docs/TODO3-shared-arch-codebase.md)). Platform differences in shared
code use `cfg(target_os = "espidf")`.

| | Desktop | ESP32-S3 |
|---|---------|----------|
| Runtime | tokio | Blocking `std` on ESP-IDF, no async |
| HTTP | axum | EspHttpServer (ESP-IDF httpd) |
| USB HID | hidapi | ESP-IDF USB Host Library through FFI |
| One command at a time | Priority queue per device ([pacing](docs/ref-command-pacing.md)) | One command lock |
| Devices | Several | One |
| USB audio playback | System audio | `usb_host_uac2` component |
| Storage | Files | NVS and a LittleFS partition |

### Network surfaces

| Surface | Port | Contract |
|---------|------|----------|
| HTTP and WebSocket | 5380 (80 on the board's setup access point) | [HTTP](docs/ref-compatibility.md#http-api-contract), [WebSocket](docs/ref-compatibility.md#websocket-contract) |
| TCP bridge | 5333 | [TCP](docs/ref-compatibility.md#tcp-bridge-contract) |
| UDP discovery | 3999 | [UDP](docs/ref-compatibility.md#udp-discovery-contract) |
| mDNS | 5353 | [mDNS](docs/ref-compatibility.md#mdns) |
| Unix socket (desktop) | | [Unix socket](docs/ref-compatibility.md#unix-socket-contract) |

Both builds serve `/openapi.json` and `/llms.txt`.

## Device data

- Models, IDs and sources: [ref-devices.md](docs/ref-devices.md), older ones: [ref-legacy-devices.md](docs/ref-legacy-devices.md). DSP addresses: [ref-address-tables.md](docs/ref-address-tables.md).
- Addresses come from MiniDSP's files: `DSP_default_parameters.xml` for current models, SigmaStudio `config.xml` for older ones. Where they disagree with minidsp-rs, MiniDSP's files win.
- `uv run python tools/extract_device_support_matrix.py APP_DIR` reads them from an unpacked Device Console and writes `docs/generated/device-support-matrix.json`, the [coverage report](docs/ref-device-coverage.md) and `protocol/src/device/generated_official.rs`. Tests in `protocol/tests/` compare the address tables in `protocol/src/device/dsp.rs` with that JSON file.

## Protocol reference

The code is in `protocol/src/`: `packet.rs`, `commands.rs`, `dialect.rs`,
`eeprom.rs`, `source.rs` and `device/probe.rs`.

### USB HID

- Vendor ID `0x2752`, or `0x04D8` with product ID `0x003F` on PIC-based units. Only the [pairs in MiniDSP's app](docs/ref-devices.md#usb-vidpid-registry) are accepted.
- Reports are 64 bytes, padded with `0xFF`. On desktop the first byte is report ID `0x00`, which leaves 63 bytes. The board sends the frame from byte 0.
- A command payload is at most 61 bytes.

### Framing

A request is:

```
[len] [payload ...] [checksum]
len      = payload length + 1 (it counts itself)
checksum = sum of all preceding bytes & 0xFF
```

A reply is `[len][payload]` without a checksum, over USB and from the TCP bridge. `len`
counts itself, so a single `0x01` means done and `0x00` refused. A USB report goes on after
the reply with the request or an older reply, which `decode_hid_response` cuts off.

### Opcodes

Multi-byte addresses are big-endian. The layouts are those of the current (float32)
models unless noted.

| Byte | Command | Payload after the opcode |
|------|---------|--------------------------|
| `0x03` | Reset | none. Completion is `0xAA` |
| `0x04` | WriteFlash | `hi lo data...` |
| `0x05` | ReadFlash | `hi lo count` |
| `0x06` | WriteFlashBlock | `block data` (at most 32 bytes; bit 7 of `block` marks a continuation) |
| `0x07` | FinishFlashBlock | `block` |
| `0x13` | WriteDSP | `ctrl hi lo value[4]`; `ctrl` `0x80` saves, `0xA0` is working memory only. More values go to the addresses after it |
| `0x14` | ReadFloats | `hi lo count` (at most 14) |
| `0x17` | SetMute (master) | `1` muted, `0` unmuted |
| `0x19` | BypassFilter | `0x80`/`0x00` (bypass on/off), `hi lo 00 00`, or the addresses of up to 29 filters |
| `0x1A` | SetDisplayBrightness | `level` |
| `0x1B` | SetDisplayIdleTime | `seconds` |
| `0x1E` | SetDRE | `00`, then `1` on or `0` off |
| `0x25` | SetConfig (preset) | `preset mode`. Mode `0x00` only selects where the next writes are stored (preset import), `0x01` and `0x02` load the preset ([difference](docs/ref-command-pacing.md#loading-a-preset)) |
| `0x27` | CopyPreset | `00` for synchronous, none for asynchronous. Copies preset 0 to the others, whichever is active |
| `0x30` | WriteBiquad | `80 hi lo`, the address of a second filter or `00 00`, and five float32 LE coefficients `b0 b1 b2 a1 a2` for both |
| `0x30` | Linked write | `0x80+n`, `hi lo`, `n` linked addresses (one zero word if none), then a u32 LE value, or several for consecutive addresses |
| `0x31` | ReadHardwareId | none. Reply `31 fw_major fw_minor hw_id` |
| `0x34` | SetSource | `source` |
| `0x39` | GetNumFirTaps | `channel`. Reply `39 count_u16`. Also starts a FIR load |
| `0x3A` | FirLoadData | `index`, then up to 14 float32 LE. [Nothing may come between two of them](docs/ref-command-pacing.md#loading-a-fir-filter) |
| `0x3B` | ReloadDspParam | none. Also ends a FIR load |
| `0x3D` | ReadFlashFullAddr | 3-byte address, `count` (at most `0x3A`). Reads [stored presets](docs/ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset) |
| `0x3E` | EnterBootloader | none. Used to restart the unit |
| `0x3F` | DiracBypass | `0` enabled, `1` bypassed |
| `0x42` | SetVolume | `value`: `dB = -0.5 x value`, so `0` is 0 dB |
| `0x45` | DiracDelayGain (read) | `A1 channel_mask` |
| `0x46` | ReadDFlashId | `page` |
| `0x49` | WriteDFlashId | `page` and 32 bytes. Not a source switch |
| `0x54` | LogControl | `1` on, `0` off |

The bridge also passes these through: `0x11` load DSP program, `0x21` Bluetooth AT
command, `0x24` reload EEPROM header, `0x3C` write flash by full address, `0x40` read DSP
version, `0x50` erase flash, `0x52` firmware upgrade, `0x53` eARC, `0xF0` WiSA.

| First byte of a reply | Meaning |
|------------|---------|
| `0x00` | Refused, or an unknown command. Nothing was done |
| `0x01` | Done |
| `0x02` | One byte follows. `AA`: reset complete. `AB`: preset loaded. After `0x07` the number of the block, which is `00` for a DSP firmware. After `0x3B` `01` for done or `00` for refused |
| `0xFF` | A preset couldn't be loaded. `F1` or `F2`, the preset, the mode and the preset before follow |
| any other | The length. The opcode and the data follow |

The device can also send `05 ff a9 {source}` on its own when the source changes. The
[numbers of the sources](docs/ref-devices.md#source-mappings-idx--name-per-hw_id) depend on
the hardware ID.

### Flash map

Page `0xFF`, read with ReadFlash.

| Address | Size | Contents |
|---------|------|----------|
| `0xFFA1` | 1 | DSP ID |
| `0xFFA3` | 1 | Status of the last preset save; `0x0D` or lower is success |
| `0xFFA9` | 1 | Address used in the source-changed message |
| `0xFFC8` | 16 | Modification tokens: four presets, u32 BE each. The device never changes one by itself; the controller does ([rules](docs/ref-compatibility.md#modification-tokens)) |
| `0xFFD8` | 4 | Master status: preset, source, volume, mute |
| `0xFFE0` | 1 | Dirac or master FIR bypass (`0` active) |
| `0xFFE8` | 2 | Display idle time, brightness |
| `0xFFEA` | 1 to 4 | Selectable sources, little-endian bitmap by source ID. Decoded in code but not yet read from devices |
| `0xFFED` | 1 | DRE state |
| `0xFFFE` | 2 | Serial number, u16 BE. The serial is this plus 900000 |

The volume offsets per source are not read or written, and their address is unverified:
notes give both `0xFE00` and `0xFFCA`, and `0xFFCA` falls inside the token range.

### Dialects

Older units with a fixed-point DSP (miniDSP 2x4, 4x10 HD, 10x10 HD, NanoDigi 2x8,
nanoAVR and nanoAVR HDA) use 2-byte addresses and 5.23 fixed-point values. All others
use a control byte with 2-byte addresses, and float32 little-endian values. That
includes three older units: miniSHARC 4x8, DDRC-88BM and C-DSP 8x12 v2. How gains,
mutes, polarity and delays differ is in the
[dialect table](docs/ref-legacy-devices.md#dialect-system).

### Write constraints

- A command that names several addresses does the same to each of them. Device Console uses this for linked channels and to switch many filters at once. Measured on a 2x4 HD in December 2026.
- `0xA0` works for gains, delays, route switches, mutes and polarity. The value applies at once, and the saved one is back after `0x3B` or a preset change.
- A 2x4 HD doesn't mute itself while a FIR filter is loaded. `0x3B` at the end of the load reads the whole preset again, so unsaved values are gone.
- DSP writes carry no preset number. They are stored in the selected preset and also reach what plays, so another one has to be selected first: loading it interrupts the sound for about 3 s, and without loading it (mode `0x00`) the device should be muted.
- There is no transaction. A batch that fails partway leaves the earlier writes in place. That's why a snapshot restore [mutes the device](docs/ref-device-state-recovery.md#what-a-restore-does).
- The device doesn't check values. A filter that runs away or a wrong compressor value silences an output until the unit is restarted, so both builds [refuse those](docs/ref-compatibility.md#values-a-minidsp-cant-take).

### Device identification

1. `ReadHardwareId` (`0x31`) gives the firmware version and `hw_id`.
2. `ReadFlash` at `0xFFA1` gives the DSP ID, and `0xFFFE` the serial.
3. `identify(hw_id, dsp_version)` picks a profile: dialect, sources, channel counts, sample rate, feature flags and address table. A few `hw_id` values match whatever the DSP ID is.

An unknown pair gets a generic profile without an address table: volume, mute, preset and
source only. A known DSP ID on an unknown `hw_id` does not get that DSP's table.

On desktop, `--force-kind` overrides detection. `--force-device` and `--force-dsp` are
accepted and ignored.

## Device behaviour notes

- There is no standby or power command over USB or TCP. The Flex's standby works with the remote only and takes the unit off USB; the 2x4 HD has no standby.
- The sample rate is fixed per profile: 48 or 96 kHz, or 192 kHz on the C-DSP 8x12. It decides how many samples a delay in milliseconds becomes.
- Level meters are read with `ReadFloats` and can fail. A failed reading shows as -140 dB.
- A 2x4 HD doesn't report the filters, route switches, FIR lengths and most compressor values it plays with, but its [stored presets](docs/ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset) can be read. On other models `GET /config` shows what this controller wrote ([provenance](docs/ref-compatibility.md#config-readback-provenance)). Gains are reported rounded down, and both builds undo that ([rule](docs/ref-command-pacing.md#what-the-device-reports)).

## ESP32-S3 constraints

The target is an N16R8 module: 16 MB flash and 8 MB PSRAM. The board is the USB host and
needs its own power cable beside the cable to the MiniDSP
([hardware](docs/ref-esp32-hardware.md)).

- **Toolchain:** ESP-IDF v6.0.3 through `esp-idf-sys`, `esp-idf-svc` and `esp-idf-hal`, built with `tools/esp-cargo`. Newlib, not PicolibC.
- **Internal RAM is scarce.** Task stacks, USB DMA and FreeRTOS objects need it. Allocations of 16 KB or less go there first, so the HTTP server, its worker and the TCP bridge are told to allocate in PSRAM. Static WiFi buffers are kept small.
- **Atomics in PSRAM** need a compiler flag to be atomic ([why](docs/bug-psram-atomics.md)).
- **No `std::sync::mpsc`:** creating a channel can corrupt the caller's registers. The firmware build checks for it ([why](docs/bug-stack-realignment.md)).
- **Flash writes need a task with a stack in internal RAM**, and they hold up the USB interrupt, so background jobs that write flash wait until no audio plays.
- **HTTP:** 13 open sockets and a server task with a 12 KB stack. A route above the limit of 128 handlers keeps the server from starting. Requests that need the MiniDSP run on one worker with a 20 KB stack ([what waits and what gets 409](docs/ref-compatibility.md#errors)).
- **USB:** HID and audio share one bus, and HID control answers 409 during playback. A HID write that isn't completed resets the bus ([why](docs/bug-usb-hid-write-stall.md)).
- **New devices:** the first request sets their USB clock to 48 kHz, because a 2x4 HD that was used at a higher rate freezes otherwise ([why](docs/bug-usb-clock-freeze.md)).
- **Playback:** the signal is generated while it plays, so its length doesn't matter for memory. The audio driver's task has the highest priority ([why](docs/bug-usb-audio-stall.md#gaps-of-3-to-6-ms)).
- **Network:** IPv4 only. mDNS is a patched local copy of `espressif/mdns` ([why](app-esp32/components/mdns/README-minidsp-open.md)).

Partitions, updates, WiFi setup and the optional password:
[firmware updates](docs/ref-firmware-updates.md), [boot and WiFi](docs/ref-esp32-boot.md),
[security](SECURITY.md).

## Ideas not yet planned

- MQTT discovery and state for Home Assistant.
- Live log streaming and syslog from the ESP32.
- Preset import and export in Device Console XML format.
- Per-source volume offsets.
- A simulated device for editing presets offline.
- An MCP server.
- WiSA speaker management.
- A custom board in a USB stick form factor.

Planned, not built: the routes of the [12 V trigger](docs/TODO4-12v-trigger.md).
