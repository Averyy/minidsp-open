# ESP32 logging and diagnostics

How the board logs, and the `/debug/*` routes that show its state. Read this to
find out why a board misbehaves. The code is in `app-esp32/src/diagnostics.rs` and
`app-esp32/src/http/debug.rs`.

## Where log lines go

| Source | Serial console | `/debug/log` |
|--------|----------------|--------------|
| Firmware and `protocol` crate (`log` macros) | yes | yes |
| ESP-IDF C components (WiFi, lwIP, USB host, UAC2 driver and so on) | yes | warnings and errors |
| Boot ROM, bootloader, panic handler, Rust panic message | yes | no |

A custom `log::Log` implementation formats each line, appends it to the ring
buffer and passes it to `esp_log_write`:

```
I (12345) minidsp_esp32::wifi: WiFi connected: 192.168.1.100
```

A hook on ESP-IDF's log output copies the C components' warnings and errors
into the same buffer, up to 160 characters each. They keep their own tags, such
as `USB HOST` and `uac2-host`.

Serial output uses ESP-IDF's default UART console at 115200 baud, on the board's
UART bridge port. The other USB port is in host mode for the MiniDSP.

The letter is the level (`E`, `W`, `I`, `D`, `V` for trace). The number is
milliseconds since boot. The tag is the Rust module path.

## Ring buffer

- 16 KB of PSRAM, about 150 lines at info level.
- The oldest whole lines are dropped to make room. A line longer than the buffer
  is skipped.
- It does not survive a reset. Use the serial console to see what led to one.

## Log levels

The level is `info` after every boot. Change it at runtime; the change is not
saved.

```bash
curl -X POST http://BOARD:5380/debug/level -d '{"level":"debug"}'
```

- The body is `{"level": "..."}` or the bare word.
- Levels: `error`, `warn`, `info`, `debug`, `trace`. Case does not matter.
- The reply is `{"level":"debug"}`. An unknown level answers 400.
- It sets the Rust logger and the ESP-IDF level for all tags.
- The web server library's info lines, one per route, count as debug.
- Rust `debug` and `trace` lines are compiled into every build. ESP-IDF C
  components are built with info as their maximum, so their debug lines cannot
  be turned on this way.

## Heap lines

The main loop checks the heap every 5 s. It logs a `heap: ...` line when the
total or internal minimum moves, and otherwise once an hour, so the ring keeps
room for real events. Startup also logs internal RAM at each step and every
task's unused stack once ready. At debug level the ezBEQ WebSocket handler logs
internal RAM at each step of a new connection.

## Routes

The routes are served on port 5380, or port 80 on the setup access point. If a
board password is set, they need it. A POST from a foreign browser origin gets
403. The desktop daemon has no `/debug/*` routes.

| Route | Returns |
|-------|---------|
| `GET /debug/info` | System state as JSON, below |
| `GET /debug/log` | The ring buffer as `text/plain`, oldest first. No query parameters |
| `POST /debug/level` | Sets the log level |
| `POST /debug/heap/reset-min` | Restarts minimum-free tracking. `{"restarted":true,"internal_heap":{...}}` |
| `GET /debug/dsp` | Reads DSP memory from the MiniDSP |
| `GET /debug/usb` | USB OTG controller registers. 503 before the USB host starts |
| `POST /debug/usb/reset-bus` | Power-cycles the USB root port. `{"status":"reset"}`; 409 during playback or a long job, such as a snapshot restore |
| `POST /debug/usb/restart-minidsp` | Restarts a MiniDSP that [takes no commands](ref-device-state-recovery.md#a-minidsp-that-takes-no-commands). 202 `{"status":"restarting"}`; 409 while it answers, 503 when none is on USB |
| `POST /debug/usb/stall` | Fakes a stalled HID write. Body `{"afterCommands":N}`, reply `{"armed":N}` |
| `GET /debug/updater` | UI and catalogue updater state |
| `POST /debug/updater/check` | Runs the bundle update check now |
| `POST /debug/updater` | Sets the updater URL. Only in `dev-updater-override` builds, not on the setup AP |
| `POST /debug/heaptrace/start`, `/stop` | Only in heap-tracing builds |

### `/debug/info`

| Field | Meaning |
|-------|---------|
| `firmware` | Firmware version |
| `uptime_secs` | Seconds since boot. A small value you did not expect means a reset |
| `heap_free`, `heap_min` | Free bytes and low-water mark over all heaps, PSRAM included |
| `internal_heap.free`, `.min`, `.largest_block` | Internal RAM that DMA can use. This is the pool that runs out: USB, WiFi, task stacks and FreeRTOS objects need it. About 7.6 KB of RTC RAM isn't counted, because DMA can't use it |
| `task_stacks[]` | `task_number`, `name`, `free_bytes` (stack never used). Tasks created after startup show as `task-N`. Empty during playback, which the measurement would disturb |
| `wifi.connected` | Joined to a network as a station. False on the setup AP |
| `wifi.ssid`, `.rssi`, `.ip`, `.channel` | Omitted when not connected |
| `wifi.transmitDbm` | Transmit power in use. 18 normally, less if the network didn't hear the board ([why](ref-esp32-boot.md#transmit-power)) |
| `wifi.lastWifiDisconnectReason` | ESP-IDF disconnect reason code. 0 when none, and reset on reconnect |
| `usb.connected` | A MiniDSP has been probed and is in use |
| `usb.device`, `.hw_id`, `.serial` | Omitted when not connected |
| `log_level` | Current level |
| `log_buffer_used`, `log_buffer_size` | Ring buffer bytes |

To measure what one request costs in RAM: `POST /debug/heap/reset-min`, make the
request, then read `internal_heap.min`.

### `/debug/dsp`

`GET /debug/dsp?addr=0x20&count=4&format=floats`

- `addr` is required, hex with `0x` or decimal.
- `count` is 1 to 14, default 1.
- `format` is `floats` or `words`. Without it, floats are tried first and words
  are returned if the values do not decode as floats.
- Reply: `{"addr":32,"count":4,"format":"floats","values":[...]}`
- 400 without `addr`, 409 during playback or while the device is busy, 503 with
  no device.

### USB routes

`/debug/usb` returns `gintsts`, `hprt`, `hfnum`, `hptxsts`,
`periodicTxFifoFreeWords`, `periodicTxQueueFree`, `gnptxsts` and `channels[]`
(`hcchar`, `hcint`, `hctsiz`, `hcdma`). Register values are hex strings.

The registers, plus frame-list slots and descriptors, are logged as
`USB DWC ...` lines when a HID write gets no completion, and again if an
endpoint halt is still waiting after 2 s.

`reset-bus` runs the recovery that a stalled write uses, so the MiniDSP
re-enumerates. `stall` makes the Nth next HID command reset the bus and time
out, to test recovery during a snapshot restore. `0` disarms it. See
[the stall bug](bug-usb-hid-write-stall.md).

### Updater routes

`GET /debug/updater` covers the UI and catalogue bundle, not firmware
([firmware updates](ref-firmware-updates.md)):

```json
{
  "updaterBaseUrl": "https://averyy.github.io/minidsp-open",
  "installedVersion": "<bundle version>",
  "hasCatalogueData": true,
  "isUpdating": false
}
```

`POST /debug/updater/check` answers with `updaterBaseUrl` and a `status`:
`current`, `updated` (with `version` and `files`), `no_storage`, `error` (with
`error`), or `busy` with HTTP 409.

## Crashes and resets

The first line each boot logs carries the reset reason:

```
minidsp-open v<version> (<build>) starting (reset reason: 4 / panic)
```

It is in `/debug/log` until newer lines push it out. It is not a field of
`/debug/info`.

| Label | Likely cause |
|-------|--------------|
| `power-on` | Power applied |
| `software` | The firmware restarted itself: update, setup AP retry, stall supervisor and so on |
| `panic` | Rust panic (builds abort) or a CPU exception |
| `interrupt-watchdog`, `task-watchdog`, `watchdog` | A watchdog fired |
| `brownout`, `power-glitch` | Power supply problem |
| `external-pin`, `usb`, `jtag` | Reset from outside, for example while flashing |

`unknown`, `deep-sleep`, `sdio`, `efuse`, `cpu-lockup` and `other` also exist.

- For a panic, capture the serial console. It prints the message and a backtrace
  of addresses. Decode them with
  `xtensa-esp32s3-elf-addr2line -pfiaC -e <elf>`. No core dump is saved.
- Stack overflows trap on a watchpoint at the end of each stack.
- The [stall supervisor](ref-esp32-boot.md#restarts) logs `... stalled for N s`
  before it restarts a board that hangs. Only the serial console keeps that line
  across the restart.
- A firmware image that never becomes reachable
  [rolls back](ref-firmware-updates.md#rollback).

## Heap tracing

For leak hunts, build the heap-tracing profile:

```bash
CARGO_TARGET_DIR=target-heaptrace \
ESP_IDF_SDKCONFIG_DEFAULTS="sdkconfig.defaults;sdkconfig.heaptrace.defaults" \
tools/esp-cargo build --release
```

The target directory must sit directly in `app-esp32/`. esp-idf-sys treats its
parent as the project, and resolves the extra components, sdkconfig defaults and
`partitions.csv` against it.

Send `POST /debug/heaptrace/start`, use the board, then send
`POST /debug/heaptrace/stop`. Stop logs each internal allocation still held, with
its call stack, to the console and the ring buffer.

## Overwritten memory

For crashes in `tlsf_`, `heap_caps_` or lwIP functions, or whose backtrace makes no
sense, build the same way with `sdkconfig.heapguard.defaults`. ESP-IDF then puts guards
around each block, fills freed blocks with `0xfe`, and checks both at every `malloc` and
`free`. The serial console shows the damage:

- `CORRUPT HEAP: Bad head` or `Bad tail`: something wrote past the end of a block.
- `CORRUPT HEAP: Invalid data at 0x… Expected 0xfefefefe`: something wrote to a freed
  block. The offsets of the changed words tell which structure it was.
- `Required to run in TCPIP context!`: lwIP was called from the wrong task.

Audio can drop out in this build.

## Desktop

The desktop binary uses `tracing` and logs to the console at warn. `-v`, `-vv`
and `-vvv` raise it to info, debug and trace, and `RUST_LOG` overrides it.
`--log <file>` or `MINIDSP_LOG` also writes trace logs to a file.
