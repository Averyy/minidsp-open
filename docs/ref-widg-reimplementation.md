# Wi-DG Behaviour Reference

**Scope.** What a MiniDSP Wi-DG (firmware v0.9.6, built 2022-08-26) does as
seen by the MiniDSP Device Console and other LAN clients, from static reverse
engineering. It covers discovery, wire format, network services and boot; it has
no DSP protocol content, because the Wi-DG binary is a transparent 64-byte pipe.
What minidsp-open still has to build, and where it deliberately differs, is in
[plan-widg-parity.md](plan-widg-parity.md).

**Confidence.** Every file in the extracted rootfs is classified, every user
function in `/IoT/minidsp` is decompiled and both rpcd plugins are stock. The
items that need a physical Wi-DG are in section 7.

**Interoperability research.** The implementation is original; this is not a
claim of a separated clean-room process. Findings in this spec and its companion docs are derived
from (a) decompiled pseudocode, (b) raw memory/byte reads, and (c)
human-readable config files that are effectively their own source.

This document (`ref-widg-reimplementation.md`) and `plan-widg-parity.md`
record interoperability behavior in independently written descriptions. This
does not grant rights to vendor expressions or data; see the root `NOTICE`. The detailed RE internals under `app/widg-re/` and
`app/ref-widg-firmware.md` live in the **gitignored `app/` directory** and
are not checked in — they contain verbatim excerpts of MiniDSP's firmware
configs, decompiled C pseudocode, and strings from the extracted image,
and are for local developer reference only.

`app/ref-widg-firmware.md` holds an earlier summary, local only.

**Detailed RE companions (22 files under `app/widg-re/`, local-only):**

- `binary-audit.md` · `beacon.md` · `tcp-framing.md` · `device-table.md` — the `/IoT/minidsp` binary
- `boot-chain.md` · `firmware-image.md` · `etc-complete.md` · `lib-bin-sbin.md` · `usr-tree.md` · `filesystem.md` — boot, kernel, rootfs layout
- `network-stack.md` · `service-identity.md` · `server-fingerprint.md` — network & server fingerprint
- `webui.md` · `www-tree.md` · `rpc-surface.md` · `rpcd-plugins.md` — web UI + management RPC
- `alexa-client.md` · `alexa-protocol.md` — Alexa integration
- `live-verification-plan.md` · `gap-audit.md` — residual confidence gaps + final cross-check

---

## 0. Wi-DG at a glance

The Wi-DG is a LinkIt Smart 7688 reference board (MediaTek MT7628AN, 128 MB
DDR2, 32 MB NOR flash, single-band 2.4 GHz WiFi + USB host) running
OpenWrt Chaos Calmer 15.05.1 (kernel 3.18.91). MiniDSP's total customization
is tiny:

| Surface          | Total MiniDSP-authored content                               |
|------------------|--------------------------------------------------------------|
| Binaries         | 1 × 17 KB MIPS C binary (`/IoT/minidsp`)                      |
| Scripts          | 1 × 9-line shell launcher (`/IoT/init.sh`), 3 uci-default scripts, 1 `rc.local` line |
| Web UI           | 1 React SPA in 3 language bundles (~640 KB each) at `/www/build/` |
| Alexa daemon     | 1 × 204-line Node.js daemon at `/IoT/alexa-client/`           |
| Config           | 1 ACL file (`/usr/share/rpcd/acl.d/linkit_rpc.json`)          |
| Everything else  | **Stock OpenWrt 15.05.1 LinkIt Smart 7688 base image**        |

The rest of the 22 MB firmware image is off-the-shelf OpenWrt packages —
uhttpd, dropbear, rpcd, ubusd, dnsmasq, avahi, hostapd, wpad, iwinfo, Node
v0.12.7, Python 2.7.13, LuCI themes — none of which MiniDSP touched. The
reimplementation can therefore skip everything not listed in §1 below without
changing any external-facing behavior.

---

## 1. The complete MiniDSP footprint

### 1.1 `/IoT/` directory

| Path                            | Kind      | What it is                                                  |
|---------------------------------|-----------|-------------------------------------------------------------|
| `/IoT/init.sh`                  | shell     | Launcher. 9 lines. Launched from `/etc/rc.local` at boot.   |
| `/IoT/minidsp`                  | MIPS ELF  | The 17 KB HID↔TCP bridge. Full decompile in `binary-audit.md`. |
| `/IoT/alexa-client/app.js`      | Node.js   | 204-line Alexa voice integration. Uses `earsdb.com` cloud relay (proprietary MiniDSP-operated Lambda, NOT user-reproducible). |
| `/IoT/alexa-client/public/`     | HTML/JS   | Pairing UI served as `/www/alexa` via symlink.              |
| `/IoT/alexa-client/node_modules/ws/` | Node module | Only npm dependency. Pure-JS WebSocket.                |
| `/IoT/en.app.js`                | stale     | **Dead code.** Old SPA copy, not served. Ignore.            |
| `/IoT/examples/`                | demo      | LinkIt-era GPIO blink demos. Dead code. Ignore.             |

### 1.2 `/etc/` customization (exactly 4 files + 1 line in `rc.local`)

| Path                                | What it does                                                         |
|-------------------------------------|----------------------------------------------------------------------|
| `/etc/uci-defaults/51_linkit_config`| Sets `system.@system[0].hostname=miniDSP-Wi-DG`, `network.lan.ipaddr=192.168.100.1`, `wireless.sta.ssid=miniDSP-Wi-DG_<MAC3>` (last 3 MAC bytes from `/dev/mtd2` offset 7). |
| `/etc/uci-defaults/52_linkit_firewall` | Flips `firewall.@zone[-1].input` from REJECT → **ACCEPT** for the WAN zone. All ports open on the uplink. |
| `/etc/uci-defaults/54_linkit_version` | Stamps `system.@system[0].firmware_version=v0.9.6_miniDSP` into UCI. Readable via the SPA's `uci.get {"config":"system"}` call. |
| `/etc/rc.local`                     | Contains the single line `/IoT/init.sh &` before the stock `exit 0`. |

**Note:** Some prior docs reference `53_linkit_wireless`. It does not exist
in v0.9.6 — the wireless customization is in `51_linkit_config`.

### 1.3 `/www/` customization (React SPA only)

| Path                         | What it is                                         |
|------------------------------|----------------------------------------------------|
| `/www/index.html`            | Bootloader stub for the React SPA. Overwritten at boot from `/www/index_7688.html` by the stock `linkit` init script — the latter is the real source. Head still says `Linkit Smart`; body loads `build/en.app.js`. |
| `/www/zh-cn.html`            | Identical stub but loads `build/zh-cn.app.js`.     |
| `/www/zh-tw.html`            | Identical stub but loads `build/zh-tw.app.js`.     |
| `/www/build/en.app.js`       | 653 KB webpacked React SPA (English strings).      |
| `/www/build/zh-cn.app.js`    | Same SPA, Simplified Chinese strings.              |
| `/www/build/zh-tw.app.js`    | Same SPA, Traditional Chinese strings.             |
| `/www/build/main.css`        | SPA CSS (Riona Sans fonts referenced).             |
| `/www/build/riona-sans-*.otf` | MediaTek LinkIt SDK fonts. |
| `/www/build/7688*.png`       | Board photos with MediaTek branding. |

Every other file under `/www/` (`index_7688.html`, `webcam/`, `luci-static/`,
`cgi-bin/luci`) is stock LinkIt cruft the SPA never references. Skip.

### 1.4 `/usr/` customization (exactly 1 file)

| Path                                         | What it does                          |
|----------------------------------------------|----------------------------------------|
| `/usr/share/rpcd/acl.d/linkit_rpc.json`      | Grants the authenticated `linkit` role ubus access to the exact method set the SPA calls (see §5). Everything else in `/usr/` is stock rpcd, iwinfo.so, rpcsys.so, cgi-io, Node 0.12.7, Python 2.7.13, LuCI. |

Confirmed at byte level by Ghidra decompile: `iwinfo.so` and `rpcsys.so` are
unpatched stock OpenWrt 15.05.1 rpcd plugins (`app/widg-re/rpcd-plugins.md`).

### 1.5 Nothing else is MiniDSP-authored

Everything in `/lib/`, `/bin/`, `/sbin/`, `/rom/`, `/etc/config/*` (except the
uci-defaults generating it at first boot), and the remaining `/etc/` and
`/usr/` trees is stock OpenWrt 15.05.1 + stock LinkIt Smart 7688 Duo base
image. 

---

## 2. Firmware image layout

Source: `app/widg-re/firmware-image.md`.

```
Wi-DG_v0.9.6.bin  (22.28 MB — sysupgrade image, firmware partition only)
  0x000000  64 bytes      uImage header (U-Boot legacy format)
  0x000040  1,157,301 B   LZMA-compressed kernel (Linux 3.18.91)
  0x11A9B5  20,975,214 B  SquashFS rootfs (xz-compressed)
  0x14FBAF  149,665 B     0xFF NOR padding
```

Flash MTD partitions (from embedded DTB, not in the .bin):

```
MX25L25635E NOR flash, 32 MB total:
  spi0.0:192k(u-boot)ro,64k(u-boot-env),64k(factory)ro,-(firmware)
  u-boot        192 KB   [ro] bootloader
  u-boot-env     64 KB        env
  factory        64 KB   [ro] MAC + WiFi EEPROM cal data
  firmware    ~31.7 MB        kernel + rootfs (67.7% used); JFFS2 overlay
                              carved from unused tail
```

Factory partition layout (read at first boot):

| Offset   | Size    | Content                                        |
|----------|---------|------------------------------------------------|
| 0x0004   | 6 B     | Ethernet MAC (and source of SSID suffix)       |
| 0x0007   | 3 B     | Last 3 MAC bytes — used as SSID suffix (upper-hex) |
| 0x0028   | —       | DTS reference copy                             |
| 0x0400   | variable| Board-type string                              |
| 0x8000   | variable| WiFi RF calibration EEPROM (MT7628 radio tap)  |

## 3. Externally visible contract (what every LAN client sees)

This is what a LAN client can observe.

### 3.1 WiFi / LAN

| Parameter              | Value                                              |
|------------------------|----------------------------------------------------|
| Default mode           | SoftAP (no STA until user provisions)              |
| SSID                   | `miniDSP-Wi-DG_XXYYZZ` (last 3 MAC bytes uppercase hex) |
| Encryption             | **None (open AP)** — at factory                     |
| Band / channel         | 2.4 GHz, HT40, auto-channel                         |
| LAN IP                 | `192.168.100.1/24`                                  |
| DHCP range             | `192.168.100.100`–`192.168.100.249`, 12 h lease     |
| Captive portal         | **None.** User navigates to `http://192.168.100.1/` manually. No DNS hijacking. |
| LAN DNS name           | `miniDSP-Wi-DG.local` (Avahi-advertised via stock `_http._tcp`) |
| STA mode               | Dual-mode `apcli0` AP-client on MediaTek proprietary wireless stack. After provisioning, the AP remains up and STA joins the user's network simultaneously. |
| STA credential store   | UCI (`wireless.sta.ssid` / `wireless.sta.key`) persisted in the JFFS2 overlay |

The factory firmware ships with open WiFi, an empty root SSH password and
WAN `input=ACCEPT`.

### 3.2 Open ports (steady state)

| Port       | Proto | Bind     | Purpose                             |
|------------|-------|----------|-------------------------------------|
| **22**     | TCP   | 0.0.0.0  | Dropbear SSH. Root, empty password. |
| **80**     | TCP   | 0.0.0.0  | uhttpd management. Redirects to 443. |
| **443**    | TCP   | 0.0.0.0  | uhttpd HTTPS (self-signed 1024-bit RSA cert). |
| **5333**   | TCP   | 0.0.0.0  | `/IoT/minidsp` Device Console bridge. |
| **5334**   | TCP   | 0.0.0.0  | `/IoT/minidsp` Alexa client bridge.  |
| **8080**   | TCP   | 0.0.0.0  | `alexa-client` re-link trigger HTTP. **NO AUTH** — any LAN host can unlink the device. Security hole. |
| **53**     | UDP   | 0.0.0.0  | dnsmasq DNS.                         |
| **67**     | UDP   | 0.0.0.0  | dnsmasq DHCP.                        |
| **3999**   | UDP   | —        | `/IoT/minidsp` **broadcast only** — not bound for input. |
| **5353**   | UDP   | 0.0.0.0  | Avahi mDNS.                          |

Device Console needs only 5333 and 3999; the web UI uses 80, 443, 53 and 67.

### 3.3 UDP discovery beacon (port 3999, broadcast, every 5 s) — 72 BYTES

The single most important byte-level contract. See `app/widg-re/beacon.md`
for the full derivation.

```
offset  width  field           value / source
------  -----  --------------  -----------------------------------------
0x00    1      magic0          0x80  (fixed)
0x01    1      version         0x12  (fixed — semantics unknown, mirror it)
0x02    1      magic2          0x05  (fixed)
0x03    1      magic3          0xA0  (fixed)
0x04    2      pad             0xFF 0xFF  (memset only)
0x06    6      mac             MAC of the WiFi STA interface (apcli0 on Wi-DG)
0x0C    2      port_tag        0x14 0xD5  — value confirmed hardcoded via two separate SB
                               instructions; interpreted as htons(5333) (DC TCP port), but
                               semantics are MEDIUM confidence pending TEST-04 live capture.
                               Emit as-is regardless of interpretation.
0x0E    4      ip              IPv4 of the interface being broadcast FROM
                               (network byte order / big-endian).
                               Wi-DG rewrites this per interface per sendto.
0x12    1      hw_id           HID `02 31 33` response byte [4]
0x13    1      hw_id_sub_a     HID hw_id response byte [2]
0x14    1      hw_id_sub_b     HID hw_id response byte [3]
0x15    1      dsp_no          HID `05 05 FF A1 01 AB` response byte [4]
0x16    1      sn_high         HID `05 05 FF FE 02 09` response byte [4]
0x17    1      sn_low          HID SN response byte [5]
0x18    11     pad             0xFF × 11
0x23    1      name_len        strlen(device_name)
0x24    ≤30    device_name     USB product string (primary),
                               or table fallback by (hw_id, dsp_no) — see §4.
0x24+n  —      pad             0xFF to offset 0x47
                               (last byte at 0x47, total 72 bytes)
```

**Send loop.** Socket: AF_INET/SOCK_DGRAM with `SO_BROADCAST=1`. For each
AF_INET interface returned by `getifaddrs`, rewrite bytes 0x0E–0x11 with that
interface's IP, then `sendto(sock, beacon, 0x48, 0, ifa_broadaddr, 0x10)`.
`sleep(5)` between iterations. **One cycle per 5 s, not one beacon.**

**Appliance-mode (no DSP attached).** Leave bytes 0x12–0x17 and 0x23–0x47 as
`0xFF` (the memset baseline). Device Console's discovery check is only on the
magic header `d[0]==0x80 && d[2]==0x05 && d[3]==0xA0`, so a bridge with no DSP
still shows up in the client's device list.

### 3.4 TCP bridge (port 5333) — raw 64-byte pipe

From `app/widg-re/tcp-framing.md`. The Wi-DG applies **zero** framing
transforms. Both directions are a single `libusb_interrupt_transfer(0x40)`
paired with `recv(0x40)` or `write(0x40)`. No report-ID byte added or
stripped. No length prefix. No CRC.

```
Listen: bind(0.0.0.0, 5333), SO_REUSEADDR, TCP_NODELAY, listen(backlog=5)
Concurrency: 1 client at a time. accept() blocks until inner recv loop exits.

TCP → USB:
  recv(client_fd, buf, 64, 0)
  libusb_interrupt_transfer(dev, OUT_ep, buf, 64, &n, 5000)

USB → TCP:
  libusb_interrupt_transfer(dev, IN_ep, buf, 64, &n, 5000)
  write(client_fd, buf, 64)   ← fan out to every connected client
```

Limits of this design: there is no `SO_KEEPALIVE`, so a silently dead client
blocks the accept slot; there is no lock between the Device Console and Alexa
threads, so their USB OUT transfers can interleave (`tcp-framing.md` §11; in
practice the two send non-overlapping commands); a libusb timeout busy-loops; and
the only retry is device re-enumeration in `main()`.

### 3.4.1 State model — the bridge is stateless; the DSP is canonical

The Wi-DG does **zero** DSP state tracking. It holds no config cache, does
no version negotiation, issues no handshake, and has no "does the client's
saved config match the device" check. Every PEQ coefficient, every XO
crossover, every preset, every compressor parameter lives in the DSP's
flash and RAM. The bridge transports bytes; the DSP is the single source
of truth.

The transport is the same on every connect: Device Console's identity queries,
reads and token checks pass straight through to the DSP, with no bridge-side
sync, session or version step. What Device Console can and can't read back from
the DSP is in [TODO2-token-sync.md](TODO2-token-sync.md).

**Identity stability.** The three identity values (hw_id, dsp_no, serial)
all come from the attached DSP's flash, not from the bridge. The same
MiniDSP therefore shows the same identity behind any transparent bridge.

### 3.5 TCP Alexa bridge (port 5334) — identical protocol, optional

Same code path as 5333. Its client depends on MiniDSP's private `earsdb.com`
relay (`app/widg-re/alexa-client.md`).

### 3.6 mDNS (Avahi)

The Wi-DG advertises **three stock services** — `_http._tcp:80`,
`_ssh._tcp:22`, `_smb._tcp:445` — all pointing at hostname
`miniDSP-Wi-DG.local`. **There is no `_minidsp._tcp` service.** Device Console
discovery is UDP 3999 broadcast only; mDNS plays no role in it.

**mDNS service-name fingerprint.** The Wi-DG's Avahi service files name the
instances as literal strings containing `"LinkIt Smart7688"`:

```
"LinkIt Smart7688 WebUI on miniDSP-Wi-DG"
"LinkIt Smart7688 SSH on miniDSP-Wi-DG"
```

Device Console does not parse mDNS, so only a scanner looking for the
`LinkIt Smart7688` prefix would see the difference.

### 3.7 Server fingerprint details (uhttpd / dropbear / TLS)

Source: `app/widg-re/server-fingerprint.md`. Byte-level details for every
LAN-observable server on the Wi-DG. None of these affect Device Console
compatibility; they only affect deep fingerprint matching by LAN scanners.

**uhttpd (TCP 80 + 443):**
- Binary: `/usr/sbin/uhttpd` (stock OpenWrt CC 15.05.1 — no version string
  embedded in the binary, reports itself only as `uhttpd`).
- **Sends no `Server:` HTTP response header.** Responses have no
  identifying header.
- TCP 80 always `302 Location: https://...` redirects to TCP 443.
- `/www/index.html` is a `<meta refresh>` to `/cgi-bin/luci` (stock LuCI
  stub), but the SPA is loaded directly by the bootloader stub on first
  load — users never see the LuCI page.
- `max_connections=100`, `max_requests=3`, `network_timeout=30`,
  `http_keepalive=20`, `tcp_keepalive=1`.
- ubus endpoint at `/ubus`, socket `/var/run/ubus.sock`.
- cgi-bin at `/www/cgi-bin/` (contains `cgi-upload`, `cgi-download`
  symlinks to `/usr/libexec/cgi-io` + the LuCI Lua shim).

**TLS cert (generated at first boot, preserved across sysupgrade):**
- Generator: stock OpenWrt `px5g` helper.
- **RSA-1024** (not 2048 — 1024-bit is a modern weakness but matches Wi-DG).
- Self-signed, validity 730 days.
- **Subject:** `C=ZZ, ST=Somewhere, L=Uknown, O=OpenWrt, CN=OpenWrt`
  (note the `L=Uknown` typo — this is a distinctive fingerprint).
- Issuer = subject (self-signed).
- SAN: none.
- Signature algorithm: `sha256WithRSAEncryption`.
- DER-encoded on disk.

**Dropbear SSH (TCP 22, default on in factory firmware):**
- Binary: `/usr/sbin/dropbear` — version string from `strings`:
  `SSH-2.0-dropbear_2017.75` (this is the protocol banner a client sees).
- Host key: **RSA-1024**, generated at first boot by the stock
  `/etc/init.d/dropbear` script, persisted in the JFFS2 overlay, preserved
  across sysupgrade.
- Root login + password authentication ON. **Empty root password** at
  factory. First-boot web UI forces the user to set a password.
- No `BannerFile` set — no text banner sent after the protocol banner.

**dnsmasq (TCP 53 + UDP 53 + UDP 67):**
- Lease time: `12h` (`/etc/config/dhcp` `option leasetime 12h`).
- DHCP options offered: standard set (1 netmask, 3 router, 6 DNS, 28
  broadcast, 51 lease time, 54 server ID). No PXE/TFTP.
- DNS domain: `lan` (default OpenWrt).
- Authoritative for `.lan`, forwards everything else.

**Kernel sysctl non-defaults** (`/etc/sysctl.conf`):
- `net.ipv4.tcp_fin_timeout=30`
- `net.ipv4.tcp_keepalive_time=120`
- `net.netfilter.nf_conntrack_max=16384`
- `net.netfilter.nf_conntrack_tcp_timeout_established=7440`
- ECN explicitly off.
- **No TTL override** — default IPv4 TTL remains 64.

**DHCP client hostname advertisement:** **None.** The netifd/udhcpc client
does NOT advertise DHCP option 12 (hostname) unless explicitly configured,
and the Wi-DG's UCI config does not configure it. Upstream routers that log
DHCP client hostnames will see no name for the Wi-DG.

### 3.8 USB HID boot-time queries (required to fill beacon)

Three HID queries sent on boot, each 64-byte OUT + 64-byte IN, 5 s timeout,
5 retries with 1 s sleep between attempts:

| Query   | TX bytes (rest zero-padded to 64)      | Extraction                                    |
|---------|----------------------------------------|-----------------------------------------------|
| hw_id   | `02 31 33`                              | `resp[4]→hw_id`, `resp[2]→sub_a`, `resp[3]→sub_b` |
| SN      | `05 05 FF FE 02 09`                     | `resp[4]→sn_high`, `resp[5]→sn_low`            |
| dsp_no  | `05 05 FF A1 01 AB`                     | `resp[4]→dsp_no`                               |

Opcode `0x05` is the flash-page read primitive; page `0xFF` holds settings
including SN at offset `0xFE` (2 bytes) and dsp_no at offset `0xA1` (1 byte).
Opcode `0x31` is the dedicated hw_id query.

`app/widg-re/beacon.md` §2 has the full pseudocode including the response
validation logic and retry conditions.

### 3.9 Alexa TCP bridge + cloud relay

Full detail in `app/widg-re/alexa-protocol.md`. This section is a summary.

The Wi-DG's Alexa integration is a 204-line ES5 Node.js daemon
(`/IoT/alexa-client/app.js`, Node v0.12.7) that:

1. **WebSocket-connects** to `wss://dev.earsdb.com/alexa` with two custom
   HTTP Upgrade headers: `alexa-id: <linkKey>` and `auth-key: <authKey>`.
   Both are stored in `/IoT/alexa-client/status.json`.
2. **TCP-connects** to `127.0.0.1:5334` (the Wi-DG's own Alexa bridge port)
   with a 2-second reconnect loop.
3. **UDP-binds** `127.0.0.1:3999` to passively snoop the UDP discovery
   beacon and extract the device type from the beacon's name field.
4. **HTTP-listens** on `0.0.0.0:8080` (no auth) for a re-link trigger URL
   that clears the auth token and restarts the WS handshake.

**WebSocket message schema (only 9 types total):**

Outbound: one type — `{"type":"RequestId"}` sent every 2 s as a keepalive /
request-for-work.

Inbound (from earsdb relay):

| Type             | Action                                                      |
|------------------|-------------------------------------------------------------|
| `linkKey`        | Store key in `status.json`, display on pairing UI          |
| `authKey`        | Store token in `status.json`, used as WS Upgrade header    |
| `clearLinkKey`   | Wipe `status.json` and reconnect                           |
| `mute`           | Send `03 17 01 1B` to 127.0.0.1:5334                        |
| `unmute`         | Send `03 17 00 1A` to 127.0.0.1:5334                        |
| `volumeUp`       | Query current volume via `05 05 FF DA 02 E5`, decrement raw byte by 10 (Wi-DG volume is inverted — lower = louder), clamp to 0, send `03 42 <vol> <crc>` |
| `volumeDown`     | Same but increment by 10, clamp to 255                      |
| `setPreset`      | Send `04 25 <preset 0..3> 01 <crc>`                         |

All 5 DSP commands use the standard MiniDSP HID framing
`[length][payload…][crc]` with 8-bit checksum = `sum(bytes[0..length-1]) & 0xFF`.

**Pairing flow:**

1. User opens `http://miniDSP-Wi-DG.local/alexa/` (symlink to
   `/IoT/alexa-client/public/`).
2. SPA fetches `status.json` and polls until `linkKey` appears.
3. `earsdb.com` pushes a `linkKey` via the WS.
4. SPA shows the key; user speaks it to Alexa ("Alexa, my code is ...").
5. Amazon → earsdb cloud → earsdb pushes `authKey` via WS.
6. SPA shows "paired" and stores `authKey` in `status.json` permanently.

**Server side:** `earsdb.com` is a private MiniDSP relay that authenticates the
device, translates Amazon Smart Home directives into the message types above and
holds the Alexa skill registration. A replacement needs its own skill and relay.

**Security flaws in the stock implementation:**

- `authKey` in `/IoT/alexa-client/status.json` is served unauthenticated at
  `http://<device>/alexa/status.json`, so any LAN client can steal the pairing
  token.
- The port 8080 re-link trigger has no auth, so any LAN client can unlink.
- WebSocket `JSON.parse` has no try/catch: a malformed cloud message crashes the
  daemon.
- No process supervision: a crash means dead until reboot.

---

## 4. Device identification

### 4.1 Resolution order

1. **USB product string** via `libusb_get_string_descriptor_ascii`. First 30
   bytes (`strncpy(…, 0x1e)`). If non-empty, this is the beacon's device-name
   verbatim. This path wins for every normal MiniDSP device.
2. **Table fallback.** If the product string is empty/absent, do a linear
   scan of a 24-entry table keyed on `(hw_id, dsp_ver)` and use the matching
   name.

### 4.2 Table at `0x004140e4` (24 entries × 32 bytes)

Per entry: `{ uint8_t hw_id; uint8_t dsp_ver; char name[30]; }`. **No
collisions** — every `(hw_id, dsp_ver)` pair is unique.

See `app/widg-re/device-table.md` §2 for the full table. Key pairs:

```
(1, 50)  MiniDSP-2x8              (10, 100) MiniDSP-2x4-HD
(1, 51)  MiniDSP-8x8              (10, 101) DDRC-24
(3, 52)  C-DSP-6x8                (11, 97)  C-DSP-8x12
(4, 60)  OpenDRC-2x2              (12, 102) HA-DSP
(4, 66)  MiniSharc-4x8            (12, 104) HA-DSP-CF
(4, 67)  MiniSharc-4x8-96k        (14, 105) SHD
(5, 61)  DDRC-22                  (27, 100) miniDSP Flex
(6, 94)  DDRC-88                  (27, 101) miniDSP Flex DL
(6, 95)  DDRC-88-BM               (30, 110) miniDSP Flex 8
(7, 94)  nanoAVR-DL               (30, 111) miniDSP Flex 8 DL
(8, 96)  nanoAVR-BM               (31, 113) miniDSP Flex HT
```

`docs/ref-devices.md` is the canonical device registry. This table is
supplementary evidence for `dsp_ver` values: OpenDRC-2x2 (60), MiniSharc-4x8
(66), MiniSharc-4x8-96k (67), HA-DSP (102), HA-DSP-CF (104), nanoAVR-DL (94),
nanoAVR-BM (96) and DDRC-22 (61), flagged for review in `device-table.md` §8.

### 4.3 USB VID/PID accept list (12 entries)

Table at `0x004143e4`. Fixed set of MiniDSP devices the Wi-DG recognizes:

```
0x04D8:0x003F  Microchip PIC HID bootloader (firmware update mode)
0x2752:0x0040  DDRC-22
0x2752:0x0041  (reserved, no name-table entry)
0x2752:0x0042  (reserved, no name-table entry)
0x2752:0x0043  DDRC-88 family
0x2752:0x0044  DDRC-24 / Flex DL
0x2752:0x0045  SHD family
0x2752:0x0011  2x4 HD / Flex
0x2752:0x0013  HA-DSP
0x2752:0x0012  Flex Eight
0x2752:0x004A  Flex Eight DL
0x2752:0x004B  Flex HT / Flex HTx
```

**Wi-DG v1.12 predates** the Flex HTx (hw_id 32), SHD Studio, SHD Power,
CDSP-8x12 v2, Harmony DSP. These devices will match by VID/PID but fall
through the name lookup — the beacon then relies on the USB product string,
which every real MiniDSP provides.

---

## 5. Web UI / RPC surface (15 ubus methods)

Source: `app/widg-re/rpc-surface.md` — which contains the definitive
method-by-method contract. Summary only here.

### 5.1 Listener

- `uhttpd` on TCP 80 and TCP 443.
- TCP 80 → `302 Location: https://...` redirect.
- TCP 443 → self-signed 1024-bit RSA cert (`/etc/uhttpd.crt`, `/etc/uhttpd.key`),
  generated at first boot, preserved across sysupgrade.
- docroot: `/www/`. index: `index.html`.
- cgi-bin: `/www/cgi-bin/`.
- ubus endpoint: `POST /ubus` handled by a built-in uhttpd module.

### 5.2 Complete ubus method list (what the SPA actually calls)

```
session.login       login with username+password, returns token
session.grant       grant ACL to the session (stock luci flow)

system.board        returns board_name, model, release, kernel, uptime, etc.

uci.get             read a config section
uci.set             write a config option
uci.apply           atomic apply pending changes
uci.commit          commit staged changes to disk
uci.reload_config   reload daemons using a config file

network.interface   status   per-interface ip, up, device, route
iwinfo.scan         scan for visible APs (STA mode provisioning)

rpc-sys.password_set  change root password via /usr/bin/passwd pipe
rpc-sys.reboot        sync + reboot(LINUX_REBOOT_CMD_RESTART)
rpc-sys.factory       execl("/sbin/jffs2reset", "-y", "-r")
rpc-sys.upgrade_test  execv("sysupgrade", ["--test", "/tmp/firmware.bin"])
rpc-sys.upgrade_start execv("/sbin/sysupgrade", ["/tmp/firmware.bin"])
```

Plus two HTTP CGI endpoints (not ubus):
- `POST /cgi-bin/cgi-upload` — multipart upload → writes to a temp file
  (typically `/tmp/firmware.bin`). Handled by stock `/usr/libexec/cgi-io`.
- `GET /cgi-bin/cgi-download` — same binary, download side. Not used by SPA.

### 5.3 First-boot detection

SPA tries `session.login("root", "")`. If it succeeds, an empty root password
is installed (factory state) and the SPA shows a password-setup screen. On
success it calls `rpc-sys.password_set` and then `session.login` with the new
password.

### 5.4 Firmware upgrade flow

```
1. SPA: POST /cgi-bin/cgi-upload
       multipart: sessionid=<token>, filename=/tmp/firmware.bin, filedata=<binary>
   Response: 200 OK (JSON)

2. SPA: POST /ubus
       rpc-sys.upgrade_test   — runs `sysupgrade --test /tmp/firmware.bin`
   Response: stdout + stderr + exit code

3. If exit code == 0:
   SPA: POST /ubus
       rpc-sys.upgrade_start  {"keep":1}  — runs `sysupgrade /tmp/firmware.bin`
   Response: 200 OK (process detaches; device reboots during upgrade)
```

### 5.5 Localization

Three separate webpack bundles at `/www/build/`. No server-side locale
detection — the SPA uses `window.location.href` to switch to
`/zh-cn.html` / `/zh-tw.html` / `/`. All three bundles are ~640 KB and
behaviorally identical.

### 5.6 Session / auth

- Token returned by `session.login` is passed in subsequent `POST /ubus`
  bodies.
- Logout is **purely client-side** (localStorage wipe). No `session.logout`
  call.
- No CSRF tokens, no CORS headers, no rate limiting.

### 5.7 ACL

`/usr/share/rpcd/acl.d/linkit_rpc.json` grants the authenticated session
access to exactly the methods above. No `file.exec`, no raw shell, no UCI
sections outside the ones the SPA writes.

---

## 6. Boot sequence (what happens from power-on to beacon)

1. **U-Boot** (NOR 0x000000–0x030000) loads the uImage from `firmware`
   partition at 0x50000, decompresses LZMA to `0x80000000`, jumps to kernel.
2. **Kernel (Linux 3.18.91)** brings up UART (`ttyS2,57600`), USB host
   (`ehci-hcd`, `ohci-hcd`, `usbcore`, `usbhid`), MediaTek wireless
   (`mt_wifi.ko` — monolithic, no external firmware).
3. **procd** starts, mounts squashfs rootfs, overlays JFFS2 overlay on top.
4. **`/etc/inittab`** → `/sbin/init` → `/etc/init.d/rcS S boot`. 22 stock
   scripts in S## order: `S00sysfixtime`, `S10boot`, `S10system`, `S10udev`,
   `S11sysctl`, `S12log`, `S19dnsmasq`, `S19firewall`, `S20network`,
   `S50cron`, `S50dropbear`, `S50uhttpd`, `S60avahi`, `S80mjpg-streamer`,
   `S80ntpd`, `S80ubus`, `S85mountd`, `S90led`, `S95done`, etc.
5. **`S95done`** runs `/etc/rc.local` which forks `/IoT/init.sh &`.
6. **`/IoT/init.sh`** (9 lines verbatim):
   ```sh
   #!/bin/sh
   killall minidsp
   sleep 30
   chmod +x /IoT/minidsp
   rm /www/log-minidsp.txt
   /IoT/minidsp > /www/log-minidsp.txt &
   rm /www/log-alexa.txt
   node /IoT/alexa-client/app.js > /www/log-alexa.txt &
   ln -s /IoT/alexa-client/public /www/alexa
   ```
   The **30-second sleep** is a crude wait-for-USB-enumeration hack. There is
   no procd dependency, no hotplug trigger, no supervisor. If `minidsp`
   crashes it stays dead until reboot. `/www/log-minidsp.txt` and
   `/www/log-alexa.txt` are **unauthenticated public HTTP endpoints** — a
   deliberate-or-accidental debugging convenience.
7. **`/IoT/minidsp`** starts: prints `"version 1.12"`, calls `libusb_init`,
   scans network interfaces via `getifaddrs` (`FUN_00401bf4`), enumerates
   USB devices, matches VID/PID against the 12-entry table, opens the first
   match, reads the product string, `libusb_claim_interface`, **sleeps 10
   more seconds** (hardcoded USB stabilization delay), runs the info-gather
   (`FUN_00401294`) — three HID queries + device-name lookup + builds the
   72-byte beacon on `main()`'s stack — and finally `pthread_create`s the
   four worker threads (USB read pump, TCP 5333 accept, TCP 5334 accept, UDP
   3999 broadcast).

Total boot-to-first-beacon time: ≈ 45–55 seconds. Most of that is the 30-second
init.sh sleep plus the 10-second libusb stabilization.

---

## 7. Residual unknowns (the "live verification" list)

From `app/widg-re/live-verification-plan.md`. Every finding in this spec is
HIGH-confidence static RE except these items, which require a physical Wi-DG
on the network to fully settle:

| # | Item                                                     | Confidence | Why it matters |
|---|----------------------------------------------------------|------------|----------------|
| 1 | Beacon byte `0x01 = 0x12` — fixed protocol version?      | MEDIUM     | Might be ignored by Device Console, or might be a required version check. Live capture resolves. |
| 2 | hw_id sub-bytes at beacon `0x13, 0x14` — what do they mean? | MEDIUM | Likely chip revision sub-IDs. Mirror whatever the attached DSP returns. |
| 3 | Serial number byte order at `0x16–0x17` — big or little endian? | MEDIUM | High byte first based on response order, not verified to Device Console display. |
| 4 | Does Device Console require the UDP beacon every 5 s, or is one beacon ever enough? | MEDIUM | Capture the first-time device-add flow in Device Console. |
| 5 | Does Device Console ever try mDNS SD or is 3999 the only discovery channel? | LOW | Our static finding: 3999 only. Confirm with pcap. |
| 6 | TCP disconnect handling: after a DC client closes, how soon does the Wi-DG accept the next connection? | LOW | Affects reconnect UX. |
| 7 | 30-second init.sh sleep + 10-second minidsp sleep — does the first beacon go out at T+45s? | LOW | Just a timing confirmation. |

The implementation emits the static-analysis byte values, so these affect only
what the fields mean and the timing.

---

## 8. Other findings

Documented in the companion files, with no effect on LAN behaviour:

- **I2C + WM8960 audio codec** is loaded at boot via `i2c_wm8960.ko` but
  I2S is disabled in the DTB. This is a dormant audio-output capability in
  the Wi-DG hardware that MiniDSP never wired up. `firmware-image.md` §6.
- **Hardware watchdog** exists in the DTB but no userspace daemon pets it.
  The Wi-DG has no watchdog-based reboot. `service-identity.md` §7.
- **`miniDSP Flex` device-name table entry** has a trailing space in the raw
  binary (entry 19, `hw_id=27, dsp_ver=100`). Strip it if we ever use the
  fallback path. `device-table.md` §2.
- **`/IoT/en.app.js`** is a stale 647 KB copy of the React SPA — 6,623 bytes
  smaller than the served `/www/build/en.app.js` and missing the `apsta`
  (dual-mode) keyword, meaning it pre-dates APSTA support. Dead code,
  referenced only by the `mtk-linkit.list` opkg manifest.
- **`/IoT/examples/`** contains three Arduino Yun-era GPIO blink demos
  (`blink-gpio44.js/.py`, `bus-test.js`). Dead code. Ignore.
- **17 stock uci-defaults files** run at first boot. Of those, exactly 3 are
  MiniDSP-authored (`51_linkit_config`, `52_linkit_firewall`, `54_linkit_version`).
  `53_linkit_samba` is stock LinkIt (sets up an SD-card Samba share that the
  Wi-DG hardware doesn't support — harmless vestige).

---

## 9. Provenance and completeness

- **Binary coverage.** All 21 user functions in `/IoT/minidsp` decompiled
  via Ghidra (driven directly over its Unix domain socket). All 29 global
  variables mapped to readers and writers. Zero hidden behaviors (no file
  I/O beyond stdio, no shell execution, no crypto, no signal handlers, no
  atexit callbacks, no additional HID opcodes beyond the three documented
  queries). The 0x14/0xD5 mystery is resolved: explicit SB immediates
  encoding `htons(5333)`. The second PLT at `0x00415000` is confirmed as
  empty GOT slot addresses, not executable code. See
  `app/widg-re/binary-audit.md`.
- **Rootfs coverage.** 5,641 files catalogued across all top-level dirs.
  Exactly 27 files contain the literal string "minidsp" / "Wi-DG" /
  "earsdb"; of those, `/IoT/init.sh` + `/IoT/minidsp` + `/IoT/alexa-client/`
  + `/IoT/en.app.js` (stale dead code) + 3 MiniDSP uci-defaults files
  (`51_linkit_config`, `52_linkit_firewall`, `54_linkit_version`) + 3 SPA
  language bundles + `linkit_rpc.json` ACL + `/etc/rc.local` launcher line
  are the complete set of MiniDSP-authored surface. Everything else matches
  stock OpenWrt 15.05.1 LinkIt Smart 7688 Duo base image signatures.
- **rpcd plugins.** `iwinfo.so` and `rpcsys.so` independently imported into
  Ghidra and decompiled function-by-function. Confirmed **byte-level stock**
  (unchanged vs upstream OpenWrt CC 15.05.1). No MiniDSP patches, no custom
  method handlers. See `app/widg-re/rpcd-plugins.md`.
- **Server fingerprint.** uhttpd (no `Server:` header), Dropbear 2017.75,
  TLS cert px5g-generated at first boot (`C=ZZ/ST=Somewhere/L=Uknown/CN=OpenWrt`,
  RSA-1024, 730 days), dnsmasq 12h lease, avahi service names containing
  the literal `LinkIt Smart7688` string, 4 non-default sysctl tweaks, no
  DHCP hostname option 12 — all captured verbatim in
  `app/widg-re/server-fingerprint.md`.
- **Alexa protocol.** 204-line app.js line-by-line walk. 9 WebSocket message
  types, 5 DSP commands with CRC-verified bytes, complete pairing flow
  against `wss://dev.earsdb.com/alexa`, security flaws catalogued. See
  `app/widg-re/alexa-protocol.md`.
- **Kernel.** Unmodified vanilla OpenWrt ramips/mt7688 kernel 3.18.91,
  GCC 4.8.3, built 2022-08-26. Embedded DTB confirms stock LinkIt Smart
  7688 board definition. No MiniDSP patches. See
  `app/widg-re/firmware-image.md`.
- **Gap audit.** A cross-document pass resolved 7 contradictions and 6
  statically answerable items, and put the 16 items that need hardware into
  `live-verification-plan.md`. See `app/widg-re/gap-audit.md`.
