# ESP32 Boot, WiFi Setup and Storage

How the ESP32-S3 firmware starts, joins a network, recovers, and what it keeps in flash.

Related references: [firmware updates](ref-firmware-updates.md), [logging and diagnostics](ref-esp32-logging.md), [ezBEQ](ref-ezbeq.md), [device state recovery](ref-device-state-recovery.md), [RGB LED](ref-rgb-led.md), [security](../SECURITY.md).

## Boot sequence

`app-esp32/src/main.rs`, in order:

1. Start the ring buffer logger and the RGB LED.
2. Open NVS. Load the maximum volume, the password record and the interrupted-stream flag.
3. Mount the LittleFS `storage` partition at `/data`. A failed mount formats it. If it still fails, boot continues without it.
4. Connect WiFi, or start the setup AP (below). This blocks. If WiFi itself fails to initialise, boot continues with no network, and the board restarts after 5 minutes to try again.
5. Start the OTA health check ([rollback](ref-firmware-updates.md#rollback)).
6. In setup mode, configure DHCP and start the captive DNS server.
7. Start the HTTP server: port 5380 on your network, port 80 on the setup AP.
8. Start the WiFi monitor (STA only).
9. Start the USB host and the USB audio driver. Wait up to 30 s for a MiniDSP to attach, then probe it.
10. STA only: start mDNS, the TCP bridge (5333), UDP discovery (3999), the bundle updater and the firmware checker.
11. Arm BOOT button recovery, start the stall supervisor and enter the main loop.

The HTTP server starts before USB because phones give captive portal detection only about 5 s, and USB discovery can take much longer. A stuck MiniDSP also cannot keep the board off the network.

### Main loop

The loop runs every 250 ms.

- It expires login grants, checks the BOOT button and writes diagnostics.
- It finds, loses and re-probes the MiniDSP. The scan backoff starts at 5 s and doubles to 60 s.
- On the setup AP with WiFi saved, it restarts to retry the network (below).

A new attach gets 10 s of firmware warmup before the probe. A probe that fails with the device still present can recycle the USB root port once.

If the last run reset during USB audio streaming, the board reboots the MiniDSP before using it, because the MiniDSP can otherwise stay silent. The flag is kept in RTC memory and in NVS, since an EN pin reset clears RTC memory.

The stall supervisor restarts the board if the main loop stops for 300 s, or if USB cleanup or an endpoint halt takes more than 30 s. A USB host call that never returns would otherwise hang the board.

Planned restarts go through `restart_when_idle`. It refuses new changes with 409 (`the board is restarting`) and waits up to 180 s for accepted requests, playback and device operations to finish. That is longer than a snapshot restore that has to wait for the MiniDSP to come back once.

## WiFi

### Connecting at boot

With a saved SSID, the board makes up to 5 attempts, waiting 1, 2, 4 and 8 s between them. A saved password requires WPA2 or better. An empty one means an open network.

If there is no saved SSID, or every attempt fails, the board scans and then starts the setup AP. A failed connection never clears saved credentials.

The hostname `miniDSP-Open` is set before connecting, so the first DHCP request carries it.

### After connecting

The `wifi_mon` thread checks the link every 5 s. ESP-IDF does not reconnect by itself, so the thread calls `connect` again, with a backoff from 1 s to 60 s. It logs the disconnect reason but treats all reasons alike.

After 10 minutes without a network it restarts. The board then boots as above, and falls back to the setup AP if the network is still unreachable.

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

The network scan runs before the AP starts, because channel hopping drops connected phones. The page lists up to 16 networks, strongest first, and also accepts a typed SSID.

### Making the portal open by itself

The firmware does all of these:

- A DNS server on UDP 53 answers every A query with the AP address. Other query types get an empty answer.
- DHCP offers the AP address as the DNS server (`esp_netif_set_dns_info`).
- DHCP option 114 (RFC 8910) carries `http://192.168.100.1`. The DHCP server keeps the string pointer, so it is never freed.
- A `GET /*` handler, which needs `uri_match_wildcard`, redirects unknown paths with a `302` to the absolute URL `http://192.168.100.1/`.
- The redirect has a non-empty body, which iOS requires. The body must not contain the word "Success", which iOS reads as a passed connectivity check.

The AP address must be set before `wifi.start()`, or clients get the ESP-IDF default `192.168.4.1` subnet.

The HTTP server allows 13 open sockets and lwIP allows 24 (`CONFIG_LWIP_MAX_SOCKETS`). Request headers are limited to 1024 bytes.

### Saving

The form posts `ssid`, `password` and an optional `board_password` to `POST /api/wifi/connect`.

- The SSID is 1 to 32 bytes. The WiFi password is 8 to 64 bytes, or empty.
- `board_password` sets the device password, only if none is set yet.
- The board saves the credentials, shows the address it expects to have, and restarts. It does not test them first. Wrong ones bring the setup AP back.

The address shown is `http://minidsp-<serial>.local:5380`, or `http://minidsp.local:5380` with no MiniDSP attached.

The setup server also serves most of the device API. It does not serve the ezBEQ API or UI, firmware uploads or the catalogue source override. If a password is set, saving WiFi needs a login. The landing page and captive probe paths stay public.

## mDNS and discovery

mDNS runs in STA mode only. The hostname is `minidsp`, then `minidsp-<serial>` once a MiniDSP is found. The service is `_minidsp._tcp` on port 5380.

The firmware is IPv4 only. `app-esp32/components/mdns` is patched to answer AAAA questions with NSEC, because macOS otherwise waits about 5 s before using the IPv4 address ([patch notes](../app-esp32/components/mdns/README-minidsp-open.md)).

While a password is set, the TCP bridge and UDP discovery are off.

## LED states

| State | LED |
|-------|-----|
| Booting | solid amber |
| Setup AP | breathing blue |
| Connecting or reconnecting | flashing blue |
| Network up, MiniDSP not ready | breathing amber |
| MiniDSP ready | dim green |
| Bundle download or firmware write, with a MiniDSP ready | breathing green |
| BOOT held for recovery | alternating red and blue |
| WiFi or USB initialisation failed | solid red |

## Partitions

`app-esp32/partitions.csv`, 16 MB flash:

| Partition | Offset | Size | Use |
|-----------|--------|------|-----|
| `nvs` | `0x9000` | `0x6000` | settings below |
| `phy_init` | `0xf000` | `0x1000` | RF calibration |
| `otadata` | `0x10000` | `0x2000` | boot slot and verify state |
| `ota_0` | `0x20000` | `0x300000` | app slot A |
| `ota_1` | `0x320000` | `0x300000` | app slot B |
| `storage` | `0x620000` | `0x9E0000` | LittleFS: ezBEQ UI and catalogue |

`nvs` and `phy_init` keep their pre-OTA offsets so saved WiFi survived the layout change. OTA cannot change the partition table or bootloader.

## Stored settings (NVS)

| Namespace | Key | Contents |
|-----------|-----|----------|
| `wifi` | `ssid`, `pass` | WiFi credentials |
| `settings` | `max_vol` | maximum volume, in -0.5 dB steps; 255 is off |
| `settings` | `password` | device password verifier |
| `settings` | `stream_live` | USB audio was streaming |
| `beq` | `cat_ver` | copy of the installed bundle version |
| `beq` | `base_url` | catalogue source override, `dev-updater-override` builds only |
| `peqshad` | one per MiniDSP serial | saved PEQ values for config read-back |

An unreadable volume ceiling is logged and treated as off. An unreadable password record keeps the board locked until recovery, so corruption or a rollback to an older record format cannot open it. Neither stops boot.

NVS writes to flash must come from a task with its stack in internal RAM. This is why the main task writes the stream flag and the HTTP worker has an internal stack.

## Bundle updater

The ezBEQ UI and catalogue in `storage` update separately from the firmware. File list, size limit and replacement order are in [bundle and storage](ref-ezbeq.md#bundle-and-storage). Manual checks are under [updater routes](ref-esp32-logging.md#updater-routes).

The source is `https://averyy.github.io/minidsp-open`.

- The first check runs 30 s after the updater starts, then every 24 hours.
- A failed check retries after 5 minutes, doubling to 60 minutes. The installed bundle stays in use meanwhile.
- It reads `version.txt` first, and `manifest.json` only when that version calls for an update. It does not downgrade to an older timestamped version.
- Each file is downloaded to `.part`, checked for size and SHA-256, then renamed. Files that already match are skipped, so an interrupted update resumes.
- `.update-incomplete` exists while files are being replaced. The bundle does not count as installed until `version.txt` is committed and the marker is removed.
- Files the new manifest no longer lists are deleted after the commit.

With no `ui/index.html`, UI requests return `503` with `"status":"initializing"` and can start a refresh, at most once every 5 minutes. Device control works without the bundle.

## Password and WiFi recovery

After boot completes, hold **BOOT (GPIO0) for ten seconds**. The LED flashes red and blue while held, and releasing early cancels. The board clears the device password and saved WiFi, revokes sessions and restarts into the setup AP. DSP settings, the volume ceiling and catalogue data stay.

Do not hold BOOT while pressing RESET or applying power. GPIO0 is a strapping pin, so that starts the ROM downloader instead.

If the gesture is unavailable, erase NVS over USB and restart:

```bash
tools/esptool --chip esp32s3 -p PORT erase-region 0x9000 0x6000
```

This erases every setting in the table above, including the volume ceiling. Reflashing only the app keeps NVS.
