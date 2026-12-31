# Wi-DG behaviour

What a MiniDSP Wi-DG does on the network: discovery beacon, TCP bridge, names, WiFi, ports, start-up, web interface, Alexa. Read this before you change discovery, the TCP bridge or the setup access point. What minidsp-open copies, leaves out and still has to build is in [plan-widg-parity.md](plan-widg-parity.md).

Everything here comes from static analysis of firmware v0.9.6, built 2022-08-26. Nothing was compared with a physical Wi-DG ([open questions](#open-questions)). The notes behind it are in `app/widg-re/`, which isn't in the repository. Each section names its files there.

## Discovery beacon

Every 5 s the Wi-DG sends one 72-byte UDP packet from each IPv4 interface to the interface's broadcast address, port 3999. minidsp-open's own beacon is in the [contract](ref-compatibility.md#udp-discovery-contract).

| Offset | Bytes | Field | Value |
|---|---|---|---|
| `0x00` | 4 | Magic | `80 12 05 A0`. What `12` means isn't known |
| `0x04` | 2 | Version | `FF FF`. Device Console 1.2.6 reads the Wi-DG's own firmware version here, major and minor, and takes `FF` for none |
| `0x06` | 6 | MAC address | of the WiFi interface that joins a network (`apcli0`) |
| `0x0C` | 2 | Tag | `14 D5`, fixed in the code. That is 5333 in network byte order, so probably the TCP port |
| `0x0E` | 4 | IPv4 address, network byte order | of the interface the packet leaves from |
| `0x12` | 1 | `hw_id` | byte 4 of the answer to `02 31 33` |
| `0x13` | 2 | XMOS firmware, major and minor | bytes 2 and 3 of the same answer |
| `0x15` | 1 | DSP ID | byte 4 of the answer to `05 05 FF A1 01 AB` |
| `0x16` | 2 | Serial number, big-endian | bytes 4 and 5 of the answer to `05 05 FF FE 02 09` |
| `0x18` | 11 | Unused | `FF`. If the version at `0x04` is 1.13 or newer, Device Console 1.2.6 takes `0x1A` for the MiniDSP's [option bits](ref-devices.md#conversions-options-and-models-left-out) |
| `0x23` | 1 | Length of the name | |
| `0x24` | up to 30 | [Name](#names-and-usb-ids) | the rest up to `0x47` is `FF` |

- Without a MiniDSP the bytes `0x12` to `0x17` and `0x23` to `0x47` stay `FF`.
- The check found in client code covers only bytes 0, 2 and 3 (`80`, `05`, `A0`). By that rule a Wi-DG without a MiniDSP is found too.

Notes: `beacon.md`.

## Identity queries

At its start the bridge sends three commands of its own, and none later. Each is a 64-byte report filled up with zeros, with a timeout of 5 s and up to 5 retries 1 s apart.

| Asks for | Command | Answer |
|---|---|---|
| `hw_id`, XMOS firmware | `02 31 33` | byte 4 is the `hw_id`, 2 and 3 the version |
| Serial number | `05 05 FF FE 02 09` | bytes 4 and 5, high byte first |
| DSP ID | `05 05 FF A1 01 AB` | byte 4 |

`05` reads the MiniDSP's flash: page `FF`, offset `FE` (2 bytes) and `A1` (1 byte).

## TCP bridge

Port 5333 is for Device Console, port 5334 for the [Alexa client](#alexa). Both run the same code. The bridge passes 64-byte USB reports on as they are: it adds and removes no report ID, no length and no checksum.

- **Client to MiniDSP:** `recv` of up to 64 bytes, then one USB interrupt transfer of 64 bytes with a timeout of 5000 ms.
- **MiniDSP to client:** one USB interrupt transfer of 64 bytes, then a `write` of all 64 to every connected client.
- **Sockets:** bound to `0.0.0.0`, with `SO_REUSEADDR`, `TCP_NODELAY` and a backlog of 5. Each port serves one client at a time; the next one waits until that one has gone.
- **No state:** the bridge stores no settings, and nothing is compared or negotiated when a client connects. Filters, crossovers, compressors and presets exist only in the MiniDSP. What Device Console can read back from it is in the [capture notes](NOTES-device-console-hid-logging.md#dsp100-readback-and-write-behaviour-physical-2x4-hd).
- **Identity:** `hw_id`, DSP ID and serial number come from the MiniDSP, so it looks the same behind any transparent bridge.

Weak points: without `SO_KEEPALIVE`, a client that vanishes blocks its port. No lock keeps the commands of the two ports apart. After a USB timeout the bridge loops without a pause. Only `main()` looks for the MiniDSP again.

Notes: `tcp-framing.md`, `binary-audit.md`.

## Names and USB IDs

The name in the beacon is the USB product string, cut to 30 bytes. Every normal MiniDSP has one. If it is empty, the bridge looks up `hw_id` and DSP ID in a table of 24 names. These are 22 of them:

| hw_id | DSP ID and name |
|---|---|
| 1 | 50 `MiniDSP-2x8`, 51 `MiniDSP-8x8` |
| 3 | 52 `C-DSP-6x8` |
| 4 | 60 `OpenDRC-2x2`, 66 `MiniSharc-4x8`, 67 `MiniSharc-4x8-96k` |
| 5 | 61 `DDRC-22` |
| 6 | 94 `DDRC-88`, 95 `DDRC-88-BM` |
| 7 | 94 `nanoAVR-DL` |
| 8 | 96 `nanoAVR-BM` |
| 10 | 100 `MiniDSP-2x4-HD`, 101 `DDRC-24` |
| 11 | 97 `C-DSP-8x12` |
| 12 | 102 `HA-DSP`, 104 `HA-DSP-CF` |
| 14 | 105 `SHD` |
| 27 | 100 `miniDSP Flex` (with a space at the end), 101 `miniDSP Flex DL` |
| 30 | 110 `miniDSP Flex 8`, 111 `miniDSP Flex 8 DL` |
| 31 | 113 `miniDSP Flex HT` |

The bridge opens the first USB device with one of these 12 IDs ([models by USB ID](ref-devices.md#usb-vidpid-registry)):

- `04D8:003F`
- `2752:` with `0011`, `0012`, `0013`, `0040`, `0043`, `0044`, `0045`, `004A` or `004B`
- `2752:0041` and `2752:0042`, which no known model uses

So it doesn't open a C-DSP 8x12 DL (`0047`) or Harmony DSP (`0048`). It opens SHD Studio, SHD Power and Flex HTx, but the table has no name for them, so they depend on their product string.

Places in `/IoT/minidsp`: table of names `0x004140e4` (32 bytes each: `hw_id`, DSP ID, 30 bytes of name), table of USB IDs `0x004143e4`, search for network interfaces `0x00401bf4`, identity queries `0x00401294`.

Notes: `device-table.md`.

## WiFi and LAN

| | |
|---|---|
| Access point | on from the factory, and stays on after the Wi-DG has joined a network |
| SSID | `miniDSP-Wi-DG_XXYYZZ`, the last three bytes of the MAC address in upper-case hex |
| Encryption | none |
| Radio | 2.4 GHz, HT40, automatic channel |
| Address | `192.168.100.1/24` |
| DHCP pool | `192.168.100.100` to `192.168.100.249`, lease 12 h |
| Captive portal | none, and no DNS redirection. Users open `http://192.168.100.1/` themselves |
| Joining a network | interface `apcli0` of MediaTek's own WiFi stack. SSID and password are in UCI `wireless.sta.ssid` and `wireless.sta.key`, in the JFFS2 overlay |
| Name | `miniDSP-Wi-DG.local` over mDNS. It sends no host name when it asks for a DHCP address (option 12), so routers list it without one |
| Firewall | everything from the joined network is accepted |

## Ports

| Port | Program | Use |
|---|---|---|
| 22 TCP | Dropbear | SSH as `root`, without a password until the web interface sets one |
| 53 UDP, TCP | dnsmasq | DNS |
| 67 UDP | dnsmasq | DHCP |
| 80 TCP | uhttpd | `302` to port 443 |
| 443 TCP | uhttpd | [Web interface](#web-interface) |
| 3999 UDP | bridge, Alexa client | The bridge only sends. The Alexa client listens on `127.0.0.1` |
| 5333 TCP | bridge | Device Console |
| 5334 TCP | bridge | Alexa client |
| 5353 UDP | Avahi | mDNS |
| 8080 TCP | Alexa client | Removes the Alexa link, without a login |

All but 3999 are bound to `0.0.0.0`. Device Console needs only 5333 and 3999, the web interface 80, 443, 53 and 67.

**mDNS:** `_http._tcp` (80), `_ssh._tcp` (22) and `_smb._tcp` (445) at `miniDSP-Wi-DG.local`, with names such as `LinkIt Smart7688 WebUI on miniDSP-Wi-DG` and `LinkIt Smart7688 SSH on miniDSP-Wi-DG`. There is no `_minidsp._tcp`.

What only a network scan sees:

| | |
|---|---|
| uhttpd | No `Server` header. `max_connections=100`, `max_requests=3`, `network_timeout=30`, `http_keepalive=20`, `tcp_keepalive=1` |
| Certificate | RSA-1024 with `sha256WithRSAEncryption`, self-signed, 730 days, no SAN. Subject `C=ZZ, ST=Somewhere, L=Uknown, O=OpenWrt, CN=OpenWrt`, spelled like that. Made by `px5g` at the first start in `/etc/uhttpd.crt` and `/etc/uhttpd.key` (DER), and kept through updates |
| Dropbear | `SSH-2.0-dropbear_2017.75`. RSA-1024 host key, made at the first start and kept through updates. Password login for `root`, no banner text |
| dnsmasq | DHCP options 1, 3, 6, 28, 51 and 54, no PXE or TFTP. Domain `lan`, for which it is authoritative; other names are forwarded |
| Kernel | `net.ipv4.tcp_fin_timeout=30`, `net.ipv4.tcp_keepalive_time=120`, `net.netfilter.nf_conntrack_max=16384`, `net.netfilter.nf_conntrack_tcp_timeout_established=7440`, ECN off, TTL 64 |

Notes: `network-stack.md`, `service-identity.md`, `server-fingerprint.md`.

## Start-up

1. U-Boot loads the kernel image from `0x50000` in the flash, unpacks it to `0x80000000` and starts it.
2. The kernel brings up the serial console (`ttyS2`, 57600 baud), the USB host (`ehci-hcd`, `ohci-hcd`) and WiFi (`mt_wifi.ko`, which needs no firmware file).
3. OpenWrt's start scripts run. The last one, `S95done`, runs `/etc/rc.local`, and that starts `/IoT/init.sh`.
4. `init.sh` ends a running `minidsp`, waits 30 s, then starts `/IoT/minidsp` and `node /IoT/alexa-client/app.js`. It links `/www/alexa` to `/IoT/alexa-client/public`.
5. `minidsp` opens the MiniDSP, waits 10 s, sends its [identity queries](#identity-queries) and builds the beacon. Then it starts four threads: USB input, port 5333, port 5334 and the beacon.

- By these waits, the first beacon goes out 45 to 55 s after power on.
- The programs' output is in `/www/log-minidsp.txt` and `/www/log-alexa.txt`, which anyone can read over HTTP.
- Nothing starts a crashed program again until the Wi-DG restarts. The board has a hardware watchdog that no program uses.

Notes: `boot-chain.md`.

## Web interface

A React app in `/www/`. After a login it calls these 15 methods of OpenWrt's `ubus` with `POST /ubus`:

| Method | What it does |
|---|---|
| `session.login`, `session.grant` | Takes user and password and answers with the token for all other calls; gives the session its rights |
| `system.board` | Board, model, release, kernel, uptime |
| `uci.get`, `uci.set` | Reads or writes a setting |
| `uci.apply`, `uci.commit`, `uci.reload_config` | Applies the changes, saves them, reloads the programs concerned |
| `network.interface status` | Address, state, device and route of each interface |
| `iwinfo.scan` | WiFi networks in range |
| `rpc-sys.password_set` | Changes the password of `root` with `/usr/bin/passwd` |
| `rpc-sys.reboot` | `sync`, then a restart |
| `rpc-sys.factory` | Factory reset: `/sbin/jffs2reset -y -r` |
| `rpc-sys.upgrade_test` | `sysupgrade --test /tmp/firmware.bin` |
| `rpc-sys.upgrade_start` | `/sbin/sysupgrade /tmp/firmware.bin` |

- **Rights:** `/usr/share/rpcd/acl.d/linkit_rpc.json` allows a session exactly these methods and the UCI sections the app writes. No `file.exec`, no shell.
- **First start:** the app tries `session.login` with `root` and an empty password. If that works, it asks for a new password, sets it and logs in again.
- **Firmware update:** `POST /cgi-bin/cgi-upload` as multipart with `sessionid`, `filename=/tmp/firmware.bin` and `filedata`. Then `rpc-sys.upgrade_test`, which answers with output and exit code. If that is 0, `rpc-sys.upgrade_start` with `{"keep":1}`; the Wi-DG restarts during the update. `GET /cgi-bin/cgi-download` exists too, but the app doesn't use it.
- **Languages:** separate builds for English (`/`), simplified (`/zh-cn.html`) and traditional Chinese (`/zh-tw.html`), all alike otherwise. The server doesn't choose one.
- **Logout** only deletes the token in the browser. There are no CSRF tokens, CORS headers or rate limits.

Notes: `rpc-surface.md`, `rpcd-plugins.md`, `webui.md`, `www-tree.md`.

## Alexa

`/IoT/alexa-client/app.js` connects a cloud service of MiniDSP with port 5334:

- WebSocket to `wss://dev.earsdb.com/alexa` with the headers `alexa-id: <linkKey>` and `auth-key: <authKey>`. Both are kept in `/IoT/alexa-client/status.json`.
- TCP to `127.0.0.1:5334`, tried again every 2 s.
- UDP on `127.0.0.1:3999`, to read the model from the beacon's name.
- HTTP on port 8080: an address that clears the token and connects again.

It sends `{"type":"RequestId"}` every 2 s. The service sends one of eight messages. Their commands are framed [as usual](../PROJECT.md#framing).

| `type` | What the Wi-DG does |
|---|---|
| `linkKey` | Stores the key and shows it on the pairing page |
| `authKey` | Stores the token |
| `clearLinkKey` | Clears `status.json` and connects again |
| `mute`, `unmute` | Sends `03 17 01 1B` or `03 17 00 1A` |
| `volumeUp` | Reads the volume with `05 05 FF DA 02 E5`, takes 10 off the byte, at least to 0, and sends `03 42 <volume> <checksum>`. The byte counts half decibels below 0 dB, so this is 5 dB louder |
| `volumeDown` | The same with 10 more, at most 255 |
| `setPreset` | Sends `04 25 <preset 0 to 3> 01 <checksum>` |

**Pairing:** the page `http://miniDSP-Wi-DG.local/alexa/` polls `status.json` until the `linkKey` is there and shows it. The user tells it to Alexa ("Alexa, my code is ..."), Amazon passes it to the service, and the service sends the `authKey`.

The service holds the Alexa skill and translates Amazon's requests, so a replacement needs its own skill and service.

Weak points: anyone on the LAN can read the `authKey` at `http://<device>/alexa/status.json` and remove the link through port 8080. A message that isn't valid JSON ends the program.

Notes: `alexa-client.md`, `alexa-protocol.md`.

## Hardware and files

A LinkIt Smart 7688 board: MediaTek MT7628AN, 128 MB DDR2, 32 MB NOR flash (MX25L25635E), 2.4 GHz WiFi, USB host. It runs OpenWrt Chaos Calmer 15.05.1 with an unmodified kernel 3.18.91 (GCC 4.8.3). MiniDSP's own files are these; the rest is the standard image of the board, with Node v0.12.7 and Python 2.7.13.

| File | What it does |
|---|---|
| `/IoT/minidsp` | Bridge and beacon, 17 KB, C for MIPS. It prints `version 1.12` |
| `/IoT/init.sh` | Starts the two programs. `/etc/rc.local` has the line `/IoT/init.sh &` for it |
| `/IoT/alexa-client/` | `app.js` (204 lines), the pairing page in `public/`, and the npm package `ws` |
| `/etc/uci-defaults/51_linkit_config` | At the first start: host name `miniDSP-Wi-DG`, address `192.168.100.1`, and the SSID from the MAC address at offset 7 of `/dev/mtd2` |
| `/etc/uci-defaults/52_linkit_firewall` | At the first start: sets `firewall.@zone[-1].input` from `REJECT` to `ACCEPT` |
| `/etc/uci-defaults/54_linkit_version` | At the first start: sets `system.@system[0].firmware_version` to `v0.9.6_miniDSP`, which the app reads with `uci.get {"config":"system"}` |
| `/usr/share/rpcd/acl.d/linkit_rpc.json` | Rights of the web interface |
| `/www/index.html`, `zh-cn.html`, `zh-tw.html` | Start pages. The script `linkit` copies `index_7688.html` over `index.html` at every start, so LuCI's page in the image never shows |
| `/www/build/` | `en.app.js` (653 KB), `zh-cn.app.js`, `zh-tw.app.js`, `main.css`, and the board maker's fonts (`riona-sans-*.otf`) and pictures (`7688*.png`) |

Not in use: `/IoT/en.app.js` (an older copy of the app), `/IoT/examples/`, `53_linkit_samba` (a share for an SD card that the Wi-DG doesn't have), and the driver `i2c_wm8960.ko` for an audio codec, whose I2S bus is off.

### Flash

| Partition | Size | Content |
|---|---|---|
| `u-boot` | 192 KB, read-only | Bootloader |
| `u-boot-env` | 64 KB | Its settings |
| `factory` | 64 KB, read-only | MAC address at `0x0004` (6 bytes) with a copy for the device tree at `0x0028`, board type as text at `0x0400`, WiFi calibration at `0x8000` |
| `firmware` | about 31.7 MB | Kernel and root file system, 67% full. The JFFS2 overlay uses the rest |

The update file `Wi-DG_v0.9.6.bin` (22.28 MB, sysupgrade) holds the `firmware` partition only:

| Offset | Bytes | Content |
|---|---|---|
| `0x000000` | 64 | uImage header |
| `0x000040` | 1,157,301 | Kernel, LZMA |
| `0x11A9B5` | 20,975,214 | Root file system, SquashFS with xz |
| `0x151B823` | 149,665 | `FF` |

Notes: `firmware-image.md`, `filesystem.md`, `etc-complete.md`, `lib-bin-sbin.md`, `usr-tree.md`, `gap-audit.md`.

## Open questions

They need a physical Wi-DG and Device Console. The steps are in `live-verification-plan.md`, the list of tests in the [parity plan](plan-widg-parity.md#checks-with-a-real-wi-dg).

- Does Device Console check byte `0x01` of the beacon? Until that is known, send `12`.
- Does any client use the tag `14 D5`? Send it as it is.
- Does Device Console need a beacon every 5 s, or is one enough to add a device?
- Does Device Console also look for devices over mDNS? Static analysis found only UDP port 3999.
- How soon does the bridge accept a new client after the last one has gone?
- Does the first beacon go out after 45 s?
