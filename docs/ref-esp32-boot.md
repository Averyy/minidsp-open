# ESP32 Boot, WiFi Setup and Storage

How the ESP32-S3 firmware starts, joins a network and recovers, and what it keeps in flash. Read this when a board doesn't get on the network, restarts by itself, or has to be set up again.

Related: [firmware updates](ref-firmware-updates.md), [logging and diagnostics](ref-esp32-logging.md), [ezBEQ](ref-ezbeq.md), [device state recovery](ref-device-state-recovery.md), [status LED](ref-rgb-led.md), [security](../SECURITY.md).

## Boot sequence

`app-esp32/src/main.rs`, in order:

1. Start the ring buffer logger and the RGB LED.
2. Open NVS. Load the maximum volume, the password record and the interrupted-stream flag.
3. Mount the LittleFS `storage` partition at `/data`. A failed mount formats it. If it still fails, boot continues without it.
4. Connect to your network (STA mode), or start the setup AP (below). This blocks. If WiFi itself fails to initialise, boot continues with no network.
5. Start the OTA health check ([rollback](ref-firmware-updates.md#rollback)).
6. Setup AP only: configure DHCP and start the captive DNS server.
7. Start the HTTP server: port 5380 on your network, port 80 on the setup AP. ESP-IDF's server answers from here on and reads its list of routes while it grows, so its task is held until the list is complete.
8. STA mode only: start the WiFi monitor.
9. Start the stall supervisor, the USB host and the USB audio driver. Wait up to 30 s for a MiniDSP to attach, then probe it.
10. STA mode only: start mDNS, the TCP bridge (5333), UDP discovery (3999), the bundle updater and the firmware checker.
11. Arm BOOT button recovery and enter the main loop.

The HTTP server starts before USB because phones give captive portal detection only about 5 s, and USB discovery can take much longer. It also means that a stuck MiniDSP can't keep the board off the network.

### Main loop

The loop runs every 250 ms, and at once when audio is about to play.

- It expires login grants, checks the BOOT button, and writes diagnostics every 5 s.
- While no audio plays, it saves changed [presets](#preset-files), watches the active preset, and [puts broken presets in order](ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off).
- It notices when the MiniDSP leaves, and looks for one while none is there. The scan backoff starts at 5 s and doubles to 60 s.
- On the setup AP with WiFi saved, it restarts the board to retry the network ([below](#retrying-from-the-setup-ap)).
- If WiFi or the HTTP server failed to start, it restarts the board 5 minutes after boot to try again.

### Finding the MiniDSP

A MiniDSP that has just started gets 10 s before the first command, because an earlier one leaves it [taking no commands](ref-device-state-recovery.md#a-minidsp-that-takes-no-commands). After the board resets its own USB port, or restarts while the MiniDSP keeps running, it gets 1 s. For the second case RTC memory holds whether the MiniDSP was answering. That counts only after a software restart, a crash or a watchdog reset, because power may have been lost with any other. A probe that fails with the device still present can recycle the USB root port once. After two probes of 20 s without an answer the board restarts the MiniDSP over USB.

If a MiniDSP that had worked can't be opened four times in a row, the board restarts itself. USB has probably run out of memory.

If the last run reset during USB audio streaming, the board reboots the MiniDSP before using it, because the MiniDSP can otherwise stay silent. RTC memory holds the exact flag. An EN pin reset or a power loss clears that, so a copy in NVS counts then. The copy is written before a stream starts and cleared after a minute without audio, because a flash write during a stream can leave a [gap in the audio](bug-usb-audio-stall.md).

### Restarts

The stall supervisor checks every 5 s. It restarts the board if the main loop stops for 300 s, or if USB cleanup, an endpoint halt or closing USB audio takes more than 30 s. A USB host call that never returns would otherwise hang the board.

Planned restarts go through `restart_when_idle`. It refuses new changes with 409 (`the board is restarting`) and waits up to 180 s for accepted requests, playback and device operations to finish. That is longer than a snapshot restore that has to wait for the MiniDSP to come back once.

## WiFi

### Connecting at boot

With a saved SSID, the board tries to connect for 2.5 minutes, waiting 1, 2, 4, 8 and then always 15 s between attempts. A saved password requires WPA2 or better. An empty one means an open network.

The board transmits at 18 dBm, not at the chip's maximum of 20 dBm. If the network is there but doesn't answer, the attempt goes on at 13 and then 8.5 dBm ([why](#transmit-power)).

The radio is calibrated fully at every start, which takes 0.1 s longer than ESP-IDF's default of doing it once and keeping the result.

If the network refuses the password at two attempts in a row, the board stops trying.

If there is no saved SSID, or every attempt fails, the board scans and then starts the setup AP, at 13 dBm. A failed connection never clears saved credentials.

The hostname `miniDSP-Open` is set before connecting, so the first DHCP request carries it.

### After connecting

The `wifi_mon` thread checks the link every 5 s. ESP-IDF does not reconnect by itself, so the thread connects again as at boot, with a backoff from 1 s to 60 s. It logs the disconnect reason.

It also counts which of the board's packets the router acknowledges. If more than half of them are lost at two checks in a row, the board goes on at the next lower power, and from 8.5 dBm back to 18.

After 10 minutes without a network it restarts. The board then boots as above, and falls back to the setup AP if the network is still unreachable.

### Transmit power

A board can garble what it sends at high power and still receive well. No router answers it then, or it stays connected for minutes although hardly anything it sends arrives.

Our board did this at 20 dBm on 2026-12-28 and 2026-12-30, both times after its cables had been moved. At 20 dBm 85 to 100 % of its packets were lost, at 18 dBm and below none of 1,900. The likely cause is how the board and its cables lie: after it had been unplugged and plugged in again, reception was 5 dB better and a third of the packets was lost at 20 dBm. It is not the firmware, the saved settings, the radio's calibration or the chip's temperature (tried from 21 to 37 °C), and the 3.3 V supply never dropped below 3.19 V.

So the firmware leaves out the last 2 dB. `wifi.transmitDbm` in `GET /debug/info` shows the power in use. Less than 18 there means that the board had to lower it: check its antenna, and keep it away from metal.

### Retrying from the setup AP

If WiFi is saved and no phone has been joined to the setup AP for 5 minutes, the board restarts and tries the saved network again. So it comes back by itself after a router outage. A board with no saved WiFi stays on the AP.

To move to another network, make the saved one unavailable, restart the board, join the setup AP and pick the new one. WiFi can only be changed in setup mode.

## Setup AP and captive portal

| Item | Value |
|------|-------|
| SSID | `miniDSP-Open-XXXXXX` (last 3 MAC bytes) |
| Security | open, up to 4 clients |
| Address | `192.168.100.1/24` |
| HTTP port | 80 |

The network scan runs before the AP starts, because channel hopping drops connected phones. The page lists up to 16 networks, strongest first, and also accepts a typed SSID. If the saved network couldn't be joined, the page says whether it was missing, refused the password, or failed for another reason.

### Making the portal open by itself

The firmware does all of these:

- A DNS server on UDP 53 answers every A query with the AP address. Other query types get an empty answer.
- DHCP offers the AP address as the DNS server (`esp_netif_set_dns_info`).
- DHCP option 114 (RFC 8910) carries `http://192.168.100.1`. The DHCP server keeps the string pointer, so it is never freed.
- A `GET /*` handler, which needs `uri_match_wildcard`, redirects unknown paths with a `302` to the absolute URL `http://192.168.100.1/`.
- The redirect has a non-empty body, which iOS requires. The body must not contain the word "Success", which iOS reads as a passed connectivity check.

The AP address must be set before `wifi.start()`, or clients get the ESP-IDF default `192.168.4.1` subnet.

### Saving

The form posts `ssid`, `password` and an optional `board_password` to `POST /api/wifi/connect`.

- The SSID is 1 to 32 bytes. The WiFi password is 8 to 64 bytes, or empty.
- `board_password` sets the device password, only if none is set yet.
- The board saves the credentials, shows the address it expects to have, and restarts. It does not test them first. A wrong password brings the setup AP back within a minute.

The address shown is `http://minidsp-<serial>.local:5380`, or `http://minidsp.local:5380` with no MiniDSP attached.

The setup server also serves most of the device API. It does not serve the ezBEQ API or UI, firmware uploads or the catalogue source override. If a password is set, saving WiFi needs a login. The landing page and captive probe paths stay public.

## HTTP server limits

| Limit | Value |
|-------|-------|
| Open HTTP connections | 13. When a 14th client connects, the server drops the connection that was idle longest. A WebSocket counts as used with every message the board sends. |
| Sockets in lwIP | 26 (`CONFIG_LWIP_MAX_SOCKETS`) |
| Active TCP connections in lwIP | 24 (`CONFIG_LWIP_MAX_ACTIVE_TCP`). lwIP must accept the 14th client before the server can drop another. With the default 16, four TCP bridge clients and 12 idle browser connections lock everyone else out. |
| Request headers | 1024 bytes |
| Buffer per connection | 28,800 bytes in each direction (`CONFIG_LWIP_TCP_SND_BUF_DEFAULT`, `CONFIG_LWIP_TCP_WND_DEFAULT`) |

Limits for request bodies are in the [compatibility contract](ref-compatibility.md#http-api-contract).

ESP-IDF's server lacks two things that the firmware adds:

- A request with `Connection: close` has its connection closed after the answer. The firmware reads the rest of the request first, then ends both directions at once. Never end only the sending side (`shutdown(SHUT_WR)`) of a socket that httpd closes later: if the client has left before, lwIP frees the connection without telling the socket, `close()` frees it again, and the board restarts with `tlsf_free … block already marked as free`.
- `app-esp32/src/http/gather.rs` puts an answer's status line, headers and body into one packet instead of several small ones. This cuts a short answer such as `/sync` from 25 ms to about 14 ms (measured on one network).

## mDNS and discovery

mDNS runs in STA mode only. The hostname is `minidsp`, then `minidsp-<serial>` once a MiniDSP is found. The service is `_minidsp._tcp` on port 5380.

A new hostname restarts the responder, and it only sends goodbyes while it is idle. So the old service is removed before the hostname changes, and not within 6 s of the last change. In the other order the goodbye is dropped without an error, and computers keep listing `minidsp-http` for up to 75 minutes.

The firmware is IPv4 only. `app-esp32/components/mdns` is patched to answer AAAA questions with NSEC, because macOS otherwise waits about 5 s before using the IPv4 address ([patch notes](../app-esp32/components/mdns/README-minidsp-open.md)).

While a password is set, the TCP bridge and UDP discovery are off.

## LED states

Breathing blue: the setup AP is on. Breathing amber: no MiniDSP is ready. Dim green: the MiniDSP is ready. Solid red: WiFi or USB failed to initialise. All states are in [status LED](ref-rgb-led.md#states).

## Partitions

`app-esp32/partitions.csv`, 16 MB flash:

| Partition | Offset | Size | Use |
|-----------|--------|------|-----|
| `nvs` | `0x9000` | `0x6000` | settings below |
| `phy_init` | `0xf000` | `0x1000` | RF calibration |
| `otadata` | `0x10000` | `0x2000` | boot slot and verify state |
| `ota_0` | `0x20000` | `0x300000` | app slot A |
| `ota_1` | `0x320000` | `0x300000` | app slot B |
| `storage` | `0x620000` | `0x9E0000` | LittleFS: ezBEQ UI, catalogue and [preset files](#preset-files) |

`nvs` and `phy_init` keep their pre-OTA offsets so saved WiFi survived the layout change. OTA cannot change the partition table or bootloader.

## Stored settings (NVS)

| Namespace | Key | Contents |
|-----------|-----|----------|
| `wifi` | `ssid`, `pass` | WiFi credentials |
| `settings` | `max_vol` | maximum volume, in -0.5 dB steps; 255 is off |
| `settings` | `beq_out` | outputs for BEQ filters, with the serial of the MiniDSP they were chosen for ([details](ref-ezbeq.md#which-channels-get-the-filters)) |
| `settings` | `password` | device password verifier |
| `settings` | `stream_live` | USB audio is streaming, or was within the last minute |
| `beq` | `cat_ver` | copy of the installed bundle version |
| `beq` | `base_url` | catalogue source override, `dev-updater-override` builds only |
| `peqshad` | one per MiniDSP serial | the filters that measurement mode switched off, until it ends |
| `restores` | `by_serial` | volume and source to put back when the power goes during a play or a rattle session ([details](ref-playback.md)) |

An unreadable volume ceiling is logged and treated as off. An unreadable password record keeps the board locked until recovery, so corruption or a rollback to an older record format cannot open it. Neither stops boot.

NVS writes must come from a task with its stack in internal RAM. This is why the main task writes the stream flag and the HTTP worker has an internal stack.

The ezBEQ UI and catalogue in `storage` update by themselves, separately from the firmware ([how](ref-ezbeq.md#how-an-update-is-applied)). Device control works without them.

## Preset files

Most models can't report their filters. The board [reads the stored presets](ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset) of a 2x4 HD from the device itself. For every other model it keeps what it knows about each preset in `/data/presets/<serial>-<preset>.json`: the contents, the preset's modification token, and whether they are complete. At start and when a MiniDSP is attached, a file counts only if the preset still has that token ([rules](ref-compatibility.md#modification-tokens)).

`<serial>-films.json` beside them holds the title, author and kind of coefficients of the film the board loaded into each preset, for the ezBEQ page. It says nothing about the filters themselves.

Changes are saved 2 s after the last one, and before a restart, a firmware update or when the MiniDSP leaves USB. Nothing is saved while audio plays, because a flash write would interrupt it, and a play that begins during a save waits for it (0.1 to 0.2 s per preset). A failed save is tried again after 60 s. What changed in the last 2 s before a power cut isn't known afterwards: the token no longer matches, so the preset counts as unknown rather than wrong.

Versions up to 0.2.1 loaded films without a new token and kept only the last filters, in NVS and without their preset. A board that finds that copy marks every preset as unknown, even one whose token stands for the defaults, and deletes the copy.

## Handing work to another thread

Rules for firmware code. The main task has priority 1 and is pinned to core 0; threads made with `std::thread` have priority 5.

- Don't use `std::sync::mpsc`. Creating a channel can crash the board ([details](bug-stack-realignment.md)), and `tools/esp-cargo build` refuses it. Channels between threads of different priority can also stop both: when a sender is interrupted in the middle of a message, the receiver waits for it in a loop of `yield_now`, which on ESP-IDF is `vTaskDelay(0)` and never lets a lower priority run. On one core both then stop until the board is restarted.
- Use `threads::Queue` (a mutex and a condition variable) for jobs and `threads::reply` for one answer. FreeRTOS raises the priority of a thread that holds a mutex someone waits for. For a state where only the newest value counts, a plain `Mutex` is enough, as in `led.rs`.
- Don't wait in a loop with short sleeps. `std::thread::sleep` for less than a scheduler tick (10 ms) keeps the processor busy, so a lower priority that holds the lock on the same core can't finish. Use a condition variable, as `operation.rs` does for the lock that hands the MiniDSP from one request to the next.
- Locks, `Arc` and other atomics work across the two cores wherever they are, but in PSRAM only because of a compiler flag in `app-esp32/.cargo/config.toml` ([details](bug-psram-atomics.md)).
- Threads that touch flash (NVS, LittleFS, OTA) need their stack in internal RAM, because the cache that PSRAM needs is off meanwhile. `threads::spawn_psram_thread` is for all others.
- For recurring jobs reuse a `threads::Worker`. Every thread that ends leaks about 180 bytes of internal RAM on ESP-IDF.

## Password and WiFi recovery

After boot completes, hold **BOOT (GPIO0) for ten seconds**. The LED flashes red and blue while held, and releasing early cancels. The board clears the device password and saved WiFi, revokes sessions and restarts into the setup AP. DSP settings, the volume ceiling and catalogue data stay.

Do not hold BOOT while pressing RESET or applying power. GPIO0 is a strapping pin, so that starts the ROM downloader instead.

If the gesture is unavailable, erase NVS over USB and restart:

```bash
tools/esptool --chip esp32s3 -p PORT erase-region 0x9000 0x6000
```

This erases every setting in the table above, including the volume ceiling. Reflashing only the app keeps NVS.
