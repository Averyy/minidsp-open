# Wi-DG parity plan

Goal: MiniDSP's Device Console finds and controls minidsp-open, on the board and on
desktop, as it would a Wi-DG, without any setup. Names still say minidsp-open. Read this
before you change discovery, the TCP bridge or the setup access point.

- How the Wi-DG behaves, byte by byte: [ref-widg-reimplementation.md](ref-widg-reimplementation.md).
- What both builds do today: [TCP bridge](ref-compatibility.md#tcp-bridge-contract), [UDP beacon](ref-compatibility.md#udp-discovery-contract), [mDNS](ref-compatibility.md#mdns), [setup access point](ref-esp32-boot.md#setup-ap-and-captive-portal).
- Files under `app/widg-re/` are notes on the Wi-DG's firmware. They aren't in the repository.

The plan covers the bridge and discovery only. It adds nothing to the HTTP API, the CLI
or ezBEQ.

## Open

P0, discovery and control:

- [ ] Compare beacon bytes and timing with a physical Wi-DG. It sends every 5 s, minidsp-open every second.
- [ ] Device Console finds the desktop server and the board without setup, and reads a whole configuration through each.
- [ ] Board: send the beacon on the setup access point too. It goes out only on the joined WiFi, and the TCP bridge runs only there, so Device Console can't use a board in setup mode.
- [ ] Board: give the access point the DHCP pool `192.168.100.100-249` with a lease of 12 h. Decide whether it stays up after joining a network: the Wi-DG runs both at once, the board one of them.
- [ ] Device Console and ezBEQ on one bridge for a long time, with PEQs edited from ezBEQ while Device Console shows the same output.

P1, what a network scan sees (Device Console doesn't need it):

- [ ] Board, mDNS: advertise `_http._tcp` on port 80 with TXT `path=/` at `minidsp.local`, like the Wi-DG and the desktop. Today it has only `_minidsp._tcp` on port 5380 at `minidsp-SERIAL.local`. Whether to add or replace depends on who uses `_minidsp._tcp`.
- [ ] Board: redirect port 80 to HTTPS on 443, with an ECDSA P-256 certificate (`CN=miniDSP-open`, 3650 days) made at first start and kept in NVS.
- [ ] Board, beacon without a MiniDSP: send `encode_appliance()` ([protocol/src/discovery.rs](../protocol/src/discovery.rs)), with `FF` in the identity bytes, as the desktop does. Today it makes up an identity (`hw_id` 0, name `minidsp-bridge-xxxx`).

P3, security, independent of the above:

- [ ] Setup over WPA2 by default with a password for each board, and an open access point only on request. It is open today.
- [ ] Decide whether to add a management login like the Wi-DG's to the optional [board password](ref-compatibility.md#optional-esp32-password).
- [ ] Serve logs only after a login, or not at all.

Also to decide: whether the desktop server advertises a USB device by default or offers a
way to turn that off.

## Decisions

- **Names.** Device Console uses only the UDP beacon to find devices, so access point, host names and certificate say minidsp-open. `minidsp.local` is what users type; the DHCP host name `miniDSP-Open` is what a router lists. If two hosts claim `minidsp.local`, mDNS renames one. The Wi-DG's mDNS names (`LinkIt Smart7688 ...`) and its `_ssh._tcp` and `_smb._tcp` services are not copied. HTTP answers of the board have the header `Server: miniDSP-Open`; the Wi-DG sends none.
- **Desktop port.** The desktop advertises its API port (5380) as `_http._tcp` and doesn't open port 80.
- **No state in the bridge.** TCP 5333 forwards bytes. What the desktop server remembers of a MiniDSP serves HTTP, ezBEQ and the CLI only and is never sent to Device Console.
- **Several clients.** Commands are taken one after the other, whole. A client sees another's change at its next read. No lock is held from one command to the next.
- **Better than the Wi-DG on purpose:** limited USB retries, recovery from errors without restarting the process, a watchdog. No SSH, no open log or token URLs, no open WAN firewall.

## Not planned

- **The Wi-DG's web pages** and their `/ubus` and `cgi-upload` routes. They manage the router (WiFi, password, firmware, restart, factory reset) and don't control the DSP, and the board has its own pages. Contract: `app/widg-re/rpc-surface.md`.
- **Alexa and TCP port 5334.** They need MiniDSP's cloud relay and its Alexa skill. Device side: `app/widg-re/alexa-protocol.md`.
- **SSH** and a Chinese translation.

## Checks with a real Wi-DG

They need a Wi-DG, a computer with Wireshark, and Device Console. The steps are in
`app/widg-re/live-verification-plan.md`:

| Test | Checks |
|---|---|
| TEST-01 | Beacon |
| TEST-02 | TCP framing |
| TEST-03 | Discovery uses UDP only |
| TEST-04 | Beacon bytes `0x0C-0x0D` |
| TEST-06 | USB commands the Wi-DG sends |
