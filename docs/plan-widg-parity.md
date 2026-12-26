# Wi-DG Parity Plan

Goal: the stock MiniDSP Device Console discovers and controls minidsp-open
(ESP32 and desktop) as it would a MiniDSP Wi-DG, with no configuration, while
the identity strings say minidsp-open. The Wi-DG's own behaviour, byte by byte,
is in [ref-widg-reimplementation.md](ref-widg-reimplementation.md).

This is bridge and discovery compatibility only. It adds nothing to the HTTP, CLI
or ezBEQ control surface.

## In place

- 72-byte beacon with the Wi-DG layout, including an appliance form with `0xFF` identity bytes ([protocol/src/discovery.rs](../protocol/src/discovery.rs)). Sent every 1 s, not the Wi-DG's 5 s, to broadcast and multicast `224.0.0.250`.
- Desktop daemon: beacon and TCP 5333 on by default, per-interface sends, appliance beacon with no device, `SO_REUSEADDR`, `TCP_NODELAY`, keepalive, up to eight clients with serialized commands, `_http._tcp` at `minidsp.local` with TXT `path=/`.
- ESP32: TCP 5333 for one client, netif hostname `miniDSP-Open` (DHCP option 12), SoftAP SSID `miniDSP-Open-XXYYZZ`, AP address `192.168.100.1/24`, `Server: miniDSP-Open` header, optional password.

## Open gates

P0, discovery and control:

- [ ] Compare beacon bytes and cadence with a physical Wi-DG.
- [ ] Verify zero-config Device Console discovery and a full config read against both the desktop daemon and the ESP32.
- [ ] ESP32 beacon: it goes out on the STA interface only, so Device Console on the SoftAP can't find the board.
- [ ] ESP32 SoftAP: set the DHCP pool to `192.168.100.100-249` with a 12 h lease, and decide whether to keep the AP up after joining a network (the Wi-DG runs AP and STA together; the firmware runs one).
- [ ] ESP32 TCP bridge: `TCP_NODELAY`, keepalive, and more than one client with serialized writes. It drops an idle client after 30 s.
- [ ] Soak with Device Console and ezBEQ on the same bridge, editing PEQs from ezBEQ while Device Console shows the same output.

P1, LAN fingerprint (not needed for Device Console control):

- [ ] ESP32 mDNS: it advertises `_minidsp._tcp:5380` at `minidsp-{serial}.local` (`minidsp.local` with no device), while the plan is `_http._tcp:80` with TXT `path=/` at `minidsp.local`, matching the desktop. Existing `_minidsp._tcp` users decide whether to add or replace.
- [ ] ESP32 HTTP to HTTPS redirect on port 80, and HTTPS on 443 with an ECDSA-P256 certificate (`CN=miniDSP-open`, 3650 days) generated at first boot and kept in NVS.
- [ ] ESP32 appliance beacon: with no device it sends a made-up identity (`hw_id=0`, name `minidsp-bridge-xxxx`) instead of `encode_appliance()`.

P3, security, independent of the above:

- [ ] WPA2 provisioning by default with a per-unit password, and an opt-in open AP. The SoftAP is open today.
- [ ] Decide on Wi-DG-style management BasicAuth beyond the optional ESP32 password.
- [ ] Serve logs only when authenticated, or not at all.

Also open: whether desktop discovery should advertise a local USB bridge by
default or offer an opt-out.

## Design decisions

- **Identity.** Device Console discovery uses only the UDP beacon, so SSID, hostnames and certificate say minidsp-open. The mDNS name (`minidsp.local`, the URL users type) is separate from the DHCP hostname (`miniDSP-Open`, the router's client list). Two hosts claiming `minidsp.local` are renamed by mDNS conflict resolution. The `LinkIt Smart7688` mDNS instance names are not copied, and neither are `_ssh._tcp` or `_smb._tcp`.
- **Desktop port.** The desktop advertises its API port (5380) under `_http._tcp` rather than adding a port 80 listener.
- **Stateless bridge.** TCP 5333 forwards bytes and keeps no DSP state. The daemon's shadow cache serves only the HTTP, ezBEQ and CLI API and is never sent to Device Console.
- **Concurrent clients.** Writes serialize at frame boundaries; a client sees another's changes on its next read. No lock is held across reads.
- **Robustness.** Bounded USB retry with a yield, error recovery without a process restart, and a task watchdog, none of which the Wi-DG has.
- **Security differs on purpose.** No SSH, no open log or token URLs, no open WAN firewall.

## Not planned

- **The Wi-DG web UI (and its `/ubus` and `cgi-upload` surface).** It is a router admin panel (WiFi, password, firmware, reboot, factory reset) with no DSP controls, and the firmware has its own pages for those. The contract is in `app/widg-re/rpc-surface.md`.
- **Alexa and TCP 5334.** It needs MiniDSP's cloud relay and Alexa skill. The device side is in `app/widg-re/alexa-protocol.md`.
- **SSH, Chinese localization.**

## Live verification

Tests in `app/widg-re/live-verification-plan.md` need a physical Wi-DG, a laptop
with Wireshark and Device Console: TEST-01 (beacon capture), TEST-02 (TCP
framing), TEST-06 (USB HID opcodes on the Wi-DG), TEST-03 (discovery uses UDP
only), TEST-04 (beacon bytes `0x0C-0x0D`).
