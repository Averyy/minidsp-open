# minidsp-open

A MiniDSP controller with an HTTP API and a CLI. One Rust codebase builds a
daemon for Linux, macOS and Windows, and firmware for an ESP32-S3 that controls a
MiniDSP over USB without a computer.

It is an original implementation, not a fork. Protocol knowledge comes from
[minidsp-rs](https://github.com/mrene/minidsp-rs) and from MiniDSP's own desktop
and Android apps. Provenance notices are in [NOTICE](NOTICE) and the asset
READMEs.

Current status and open work are in [PROGRESS.md](PROGRESS.md). Changes are in
[CHANGELOG.md](CHANGELOG.md).

## Goals

- **Drop-in replacement for minidsp-rs.** Existing CLI scripts, HTTP, WebSocket
  and TCP clients keep working. The contract is
  [ref-compatibility.md](docs/ref-compatibility.md).
- **Every device in MiniDSP's apps**, including the older units, not only those
  minidsp-rs models.
- **Desktop and ESP32 from the start**, with protocol and device logic shared.
- **Replace a Wi-DG** with a cheap ESP32-S3 board that also serves the HTTP API
  and the ezBEQ UI.
- **Survive real use:** reconnect after unplug, standby and reboot; keep commands
  from several clients from mixing; apply limits per device.
- **Read state back**, and say where each value came from.
- **Control stays available** when the ezBEQ catalogue or UI data is stale or
  missing.

The desktop build has no UI. The ESP32 serves the ezBEQ web UI and a few pages of
its own from flash.

## Architecture

| Crate | Contents | Used by |
|-------|----------|---------|
| `protocol/` | Device profiles, DSP address tables, command encoding, packet framing, dialects, discovery packet, snapshot and `/config` planning, playback and rattle plans | both builds |
| `minidsp/` | Client library: USB (hidapi), TCP and WebSocket transports, command queue, reconnect, snapshots | desktop |
| `daemon/` | axum HTTP and WebSocket API, TCP bridge, UDP discovery, mDNS, audio playback | desktop |
| `app-desktop/` | The `minidsp` binary: CLI and `minidsp server` | desktop |
| `atv-companion-spike/` | Disposable Apple TV experiment ([research](docs/TODO2-ATV-Companion.md)) | neither |
| `app-esp32/` | The firmware. Built separately, outside the workspace | ESP32 |

The two builds share `protocol/` only. The firmware has its own device layer, USB
host code and HTTP handlers instead of using `minidsp/` and `daemon/`. Reducing
that duplication is [planned](docs/TODO3-shared-arch-codebase.md). Platform
differences inside shared code use `cfg(target_os = "espidf")`.

| | Desktop | ESP32-S3 |
|---|---------|----------|
| Runtime | tokio | Blocking `std` on ESP-IDF, no async |
| HTTP | axum | EspHttpServer (ESP-IDF httpd) |
| USB HID | hidapi | ESP-IDF USB Host Library through FFI |
| One command at a time | Priority queue per device ([pacing](docs/ref-command-pacing.md)) | One command lock |
| Devices | Several | One |
| USB audio playback | System audio | `usb_host_uac2` component |
| Persistence | Files | NVS and a LittleFS partition |

### Network surfaces

| Surface | Port | Reference |
|---------|------|-----------|
| HTTP and WebSocket | 5380 (80 on the ESP32 setup access point) | [compatibility](docs/ref-compatibility.md#http-api-contract) |
| TCP bridge | 5333 | [compatibility](docs/ref-compatibility.md#tcp-bridge-contract) |
| UDP discovery | 3999 | [compatibility](docs/ref-compatibility.md#udp-discovery-contract) |
| Unix socket (desktop) | | [compatibility](docs/ref-compatibility.md#unix-socket-contract) |

Both builds serve `/openapi.json` and `/llms.txt`.

mDNS differs between the builds:

| | Host name | Services | TXT |
|---|-----------|----------|-----|
| Desktop | `minidsp.local` | `_http._tcp`, `_minidsp._tcp` | `path=/` |
| ESP32 | `minidsp-{serial}.local`, or `minidsp.local` before a MiniDSP is found | `_minidsp._tcp` | `hw_id`, `dsp_version`, `serial`, `product` |

### Related documents

| Topic | Document |
|-------|----------|
| Snapshots and reset to defaults | [ref-device-state-recovery.md](docs/ref-device-state-recovery.md) |
| Playback and rattle finder | [ref-playback.md](docs/ref-playback.md) |
| ezBEQ | [ref-ezbeq.md](docs/ref-ezbeq.md) |
| ESP32 boot, WiFi setup, data partition | [ref-esp32-boot.md](docs/ref-esp32-boot.md) |
| ESP32 logging and diagnostics | [ref-esp32-logging.md](docs/ref-esp32-logging.md) |
| Firmware updates | [ref-firmware-updates.md](docs/ref-firmware-updates.md) |
| Board and wiring | [ref-esp32-hardware.md](docs/ref-esp32-hardware.md) |
| Status LED | [ref-rgb-led.md](docs/ref-rgb-led.md) |

## Device data

- Addresses come from MiniDSP's files: `DSP_default_parameters.xml` for current
  devices, SigmaStudio `config.xml` for older ones. Where they disagree with
  minidsp-rs, MiniDSP's files win.
- `uv run python tools/extract_device_support_matrix.py` regenerates the
  [coverage report](docs/ref-device-coverage.md) and
  `protocol/src/device/generated_official.rs`. Tests in `protocol/tests/` check
  the tables against the source files.
- Only the 2x4 HD has been tested on hardware.

Device tables are not repeated here. See
[ref-devices.md](docs/ref-devices.md),
[ref-address-tables.md](docs/ref-address-tables.md) and
[ref-legacy-devices.md](docs/ref-legacy-devices.md).

## Protocol reference

The code is in `protocol/src/`: `packet.rs`, `commands.rs`, `dialect.rs`,
`eeprom.rs`, `source.rs` and `device/probe.rs`.

### USB HID

- Vendor ID `0x2752`, or `0x04D8` with product ID `0x003F` on PIC-based units.
  Only the VID and PID pairs listed in MiniDSP's app are accepted.
- Reports are 64 bytes, padded with `0xFF`. On desktop the first byte is report
  ID `0x00`, which leaves 63 bytes. The ESP32 sends the frame from byte 0.
- A command payload is at most 61 bytes.

### Framing

A request is:

```
[len] [payload ...] [checksum]
len      = payload length + 1 (it counts itself)
checksum = sum of all preceding bytes & 0xFF
```

A reply is `[len][payload]` with no checksum, both over USB and from the TCP
bridge. Bytes after the frame in a USB report are junk and are ignored. Real
devices also prefix some reports with `0x00`, `0x01` or `0xFF`, and echo write
commands instead of answering `0x01`; `decode_hid_response` handles these.

### Opcodes

Multi-byte addresses are big-endian. Layouts below are for current (float32)
devices unless noted.

| Byte | Command | Payload after the opcode |
|------|---------|--------------------------|
| `0x03` | Reset | none. Completion is `0xAA` |
| `0x04` | WriteFlash | `hi lo data...` |
| `0x05` | ReadFlash | `hi lo count` |
| `0x06` | WriteFlashBlock | `block data` (at most 32 bytes; bit 7 of `block` marks a continuation) |
| `0x07` | FinishFlashBlock | `block` |
| `0x13` | WriteDSP | `ctrl hi lo value[4]`; `ctrl` `0x80` saves, `0xA0` is working memory only |
| `0x14` | ReadFloats | `hi lo count` (at most 14) |
| `0x17` | SetMute (master) | `1` muted, `0` unmuted |
| `0x19` | BypassFilter | `0x80`/`0x00` (bypass on/off), `hi lo 00 00` |
| `0x1A` | SetDisplayBrightness | `level` |
| `0x1B` | SetDisplayIdleTime | `seconds` |
| `0x1E` | SetDRE | `00`, then `1` on or `0` off |
| `0x25` | SetConfig (preset) | `preset mode` |
| `0x27` | CopyPreset | `00` for synchronous, none for asynchronous |
| `0x30` | WriteBiquad | `80 hi lo 00 00` and five float32 LE coefficients `b0 b1 b2 a1 a2` |
| `0x30` | Linked integer write | `0x80+n`, `hi lo`, `n` linked addresses (one zero word if none), value u32 LE |
| `0x31` | ReadHardwareId | none. Reply `31 fw_major fw_minor hw_id` |
| `0x34` | SetSource | `source` |
| `0x39` | GetNumFirTaps | `channel`. Reply `39 count_u16`. Also starts a FIR load |
| `0x3A` | FirLoadData | `index`, then up to 14 float32 LE |
| `0x3B` | ReloadDspParam | none. Also ends a FIR load |
| `0x3D` | ReadFlashFullAddr | 3-byte address, `count` (at most `0x3A`) |
| `0x3E` | EnterBootloader | none. Used to reboot the unit |
| `0x3F` | DiracBypass | `0` enabled, `1` bypassed |
| `0x42` | SetVolume | `value` |
| `0x45` | DiracDelayGain (read) | `A1 channel_mask` |
| `0x46` | ReadDFlashId | `page` |
| `0x49` | WriteDFlashId | `page` and 32 bytes. Not a source switch |
| `0x54` | LogControl | `1` on, `0` off |

These are also recognised, so the bridge can pass them through: `0x11` load DSP
program, `0x21` Bluetooth AT command, `0x24` reload EEPROM header, `0x3C` write
flash by full address, `0x40` read DSP version, `0x50` erase flash, `0x52`
firmware upgrade, `0x53` eARC, `0xF0` WiSA.

`SetConfig` modes: `0x00` without reset (preset import), `0x01` reload the active
slot, `0x02` normal change.

| Reply byte | Meaning |
|------------|---------|
| `0x00` | Error |
| `0x01` | OK |
| `0x02` | Event |
| `0xAA` | Reset complete |
| `0xAB` | Preset change complete |
| `0xFF` | Overflow |

The device can also send `05 ff a9 {source}` on its own when the source changes.

### Flash map

Page `0xFF`, read with ReadFlash.

| Address | Size | Contents |
|---------|------|----------|
| `0xFFA1` | 1 | DSP ID |
| `0xFFA3` | 1 | Status of the last preset save; `0x0D` or lower is success |
| `0xFFA9` | 1 | Address used in the source-changed message |
| `0xFFC8` | 16 | Modification tokens: four presets, u32 BE each |
| `0xFFD8` | 4 | Master status: preset, source, volume, mute |
| `0xFFE0` | 1 | Dirac or master FIR bypass (`0` active) |
| `0xFFE8` | 2 | Display idle time, brightness |
| `0xFFEA` | 1 to 4 | Selectable sources, little-endian bitmap by source ID. Decoded in code but not yet read from devices |
| `0xFFED` | 1 | DRE state |
| `0xFFFE` | 2 | Serial number, u16 BE. The serial is this plus 900000 |

Per-source volume offsets are not read or written, and their address is
unverified: notes give both `0xFE00` and `0xFFCA`, and `0xFFCA` falls inside the
token range.

The device does not advance a preset's token on DSP writes. The controller writes
it, as Device Console does.

### Dialects

| | Older units (2x4, 4x10 HD, 10x10 HD, NanoDigi 2x8) | All others |
|---|---|---|
| Write address | 2 bytes, top bit set on writes | `ctrl hi lo` |
| Values | 5.23 fixed point in 28 bits, big-endian | float32 little-endian |
| Channel mute (muted / unmuted) | `0x00000000` / `0x00800000` | `1` / `2` |
| Polarity (inverted / normal) | `-1.0` / `1.0` | `1` / `0` |
| Delay, in samples | u32 big-endian | u16 little-endian, padded to 4 bytes |
| Working-memory-only writes | no control byte for it | `ctrl` `0xA0` |

The miniSHARC 4x8, DDRC-88BM and C-DSP 8x12 v2 are old units that use the current
dialect.

### Volume and source

- Volume is one byte: `dB = -0.5 x value`, so `0` is 0 dB.
- Sources are one byte. The numbering depends on the hardware ID
  ([source maps](docs/ref-devices.md#source-mappings-idx--name-per-hw_id)).

### Write constraints

- DSP writes carry no preset number. They act on the active preset, so writing
  another one means switching first, which interrupts audio.
- A preset change takes about 5 s on a 2x4 HD. Writes sent too early can land in
  the old preset ([pacing](docs/ref-command-pacing.md)).
- Over `/config`, gains, delays and routes are saved only with `"persist": true`
  ([compatibility](docs/ref-compatibility.md#http-api-contract)).
- There is no transaction. A batch that fails part way leaves the earlier writes
  in place. Snapshot restore mutes the device for this reason
  ([recovery](docs/ref-device-state-recovery.md#what-a-restore-does)).
- The device is not known to validate filter coefficients. The desktop client
  logs a warning for an unstable biquad and writes it anyway. The firmware does
  not check.

### Device identification

1. `ReadHardwareId` (`0x31`) gives the firmware version and `hw_id`.
2. `ReadFlash` at `0xFFA1` gives the DSP ID, and `0xFFFE` the serial.
3. `identify(hw_id, dsp_version)` picks a profile: dialect, sources, channel
   counts, sample rate, feature flags and address table. A few `hw_id` values
   match whatever the DSP ID is.

An unrecognised pair gets a generic profile with no address table: volume, mute,
preset and source only. A known DSP ID on an unknown `hw_id` does not get that
DSP's table.

On desktop, `--force-kind` overrides detection. `--force-device` and
`--force-dsp` are accepted and ignored.

## Device behaviour notes

- There is no standby or power command over USB or TCP. Flex standby is IR only
  and the unit leaves the USB bus; the 2x4 HD has no standby
  ([12 V trigger plan](docs/TODO4-12v-trigger.md)).
- Sample rate is fixed per profile: 48 or 96 kHz, or 192 kHz on the C-DSP 8x12. It sets the conversion from
  milliseconds to delay samples, and delay limits are per device.
- Level meters are read with `ReadFloats` and can fail. A failed reading shows as
  -140 dB.
- The 2x4 HD and Flex do not report mutes, routes and bypass switches reliably.
  Those values come from what this controller wrote
  ([readback provenance](docs/ref-compatibility.md#config-readback-provenance)).

## ESP32-S3 constraints

The target is an N16R8 module: 16 MB flash and 8 MB PSRAM. The board is the USB
host and powers itself, so it needs a power cable as well as the cable to the
MiniDSP ([hardware](docs/ref-esp32-hardware.md)).

- **Toolchain:** ESP-IDF v6.0.3 through `esp-idf-sys`, `esp-idf-svc` and
  `esp-idf-hal`, built with `tools/esp-cargo`. Newlib, not PicolibC.
- **Internal RAM is the scarce pool.** Task stacks, USB DMA and FreeRTOS objects
  need it. Allocations of 16 KB or less go there first, so the HTTP server and
  worker tasks are told to allocate in PSRAM. Static WiFi buffers are kept small.
- **Flash writes need a task with an internal-RAM stack.**
- **HTTP:** 13 open sockets, 12 KB server task stack. Long and device-changing
  requests run on a worker with a 20 KB stack, and others get 409 while a long
  one runs. The handler limit must cover every route, or the server fails to
  start.
- **Partitions:** two 3 MB app slots for OTA and about 9.9 MB of LittleFS for the
  UI and catalogue (`app-esp32/partitions.csv`).
- **USB:** HID and audio share one bus. HID control answers 409 during playback.
  A HID write with no completion resets the bus
  ([stall bug](docs/bug-usb-hid-write-stall.md)).
- **Playback buffer:** 4 MB at most per request.
- **WiFi:** IPv4 only. The firmware does its own reconnection. Setup is a SoftAP
  with a captive portal ([boot](docs/ref-esp32-boot.md)).
- **mDNS** is a patched local copy of `espressif/mdns`
  ([why](app-esp32/components/mdns/README-minidsp-open.md)).
- **Password:** optional, off by default. While set, the TCP bridge and UDP
  discovery stop
  ([compatibility](docs/ref-compatibility.md#optional-esp32-password)).

## Ideas not yet planned

- MQTT discovery and state for Home Assistant.
- Live log streaming and syslog from the ESP32.
- Preset import and export in Device Console XML format.
- Per-source volume offsets.
- A simulated device for editing presets offline.
- An MCP server.
- WiSA speaker management.
- A custom board in a USB stick form factor.
- An opt-in strict mode that rejects unstable biquads.

The 12 V trigger routes (`POST /trigger/on`, `POST /trigger/off`,
`GET /trigger/status`) are planned and not built
([plan](docs/TODO4-12v-trigger.md)).
