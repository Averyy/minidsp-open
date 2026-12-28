# Current status

History is in [CHANGELOG.md](CHANGELOG.md). The latest release is
[v0.2.1](https://github.com/Averyy/minidsp-open/releases/tag/v0.2.1).

The tree has a full review's worth of changes since then. They pass the host
tests and both builds, but **none of them has run on hardware yet**. Do
[the first hardware session](docs/TODO1-hardware-session.md) before a release. It
starts with the MiniDSP on a computer, then moves to the board.

## What works

"Live" means tested on a real 2x4 HD with v0.2.1 or earlier, unless another
device is named.

| Area | State |
|------|-------|
| Desktop CLI and daemon | Live over USB and through the daemon: status, all DSP controls, batch files, snapshots, presets, playback. Since then: devices are found while the daemon runs, writes are checked first and finish without the client, and every value can be saved with the preset. |
| Bridges and discovery | TCP 5333, UDP 3999, both WebSockets and mDNS. Live with Device Console for `Initialize to Default Settings` only; the rest of its screens still need a check. |
| ESP32 | Live: WiFi, USB control and audio, hotplug, a recorded playback soak, the validation suite's 76 destructive checks, OTA in both directions and both rollback paths. A MiniDSP that stops answering is recovered by a USB bus reset. |
| Devices | 13 current models and seven older SigmaStudio families have tables from MiniDSP's own files. Only the 2x4 HD has been tested. The older families' write format was wrong until this review, so nothing could have worked on them before. |
| Config readback | Every value says where it comes from. The 2x4 HD can't report mutes, routes and bypass switches, so those come from what this controller wrote and are unknown after a preset change or reconnect. |
| ezBEQ | Live on 2.12.4: loads, clears, uploads, Levels, two clients, offline reload. The hosted page is now 2.13.5, checked in a browser against the real ezBEQ server but not on a board. |
| Playback and rattle finder | Live: sweeps, markers, timing offsets, source switching, a 4,096-step rattle session with stable memory. New: playback level and stop. |
| Apple TV | A desktop spike pairs, reconnects and suggests catalogue matches from Infuse and Plex titles. It can't tell audio variants apart, and Netflix sends nothing. |

## Open work

### Playback

- [ ] The audio checks in [TODO1-esp32-usb-audio.md](docs/TODO1-esp32-usb-audio.md): output duration, start latency, other formats, unplugging during a signal.
- [ ] Recovery after a panic or watchdog reset during playback. The reset-button path works on the 2x4 HD; the state it recovers from is intermittent (2 of 8 controlled resets).
- [ ] Changing the volume during a rattle session, once control and audio at the same time is signed off on the ESP32.
- [ ] Desktop playback with other models and sources, and the rattle finder on desktop audio.

### Device control and compatibility

- [ ] Find out why the 2x4 HD sometimes stops answering during long write bursts from the ESP32 ([bug-usb-hid-write-stall.md](docs/bug-usb-hid-write-stall.md)). Next: about 170 restores over direct USB from a computer, to tell which side causes it.
- [ ] Try the restart of ezBEQ loads, resets, measurement mode and `/config` after such a stall on hardware. Preset copies, `/config` with a source change or FIR filter, and writes through the TCP bridge still fail, and the board recovers.
- [ ] The remaining [manual hardware checks](docs/ref-live-validation.md#manual-hardware-checks), above all Device Console through both bridges, two devices at once, and models other than the 2x4 HD.
- [ ] SHARC DSP firmware 2.0 (Device Console 1.2.5) for the 2x4 HD, DDRC-24, Flex and Flex DL: untested, also on units that stay at 96 kHz ([step 6](docs/TODO1-hardware-session.md#6-dsp-firmware-20-still-at-96-khz)).
- [ ] The new 48 kHz mode of the 2x4 HD and Flex. MiniDSP says it has a different hardware ID, which we don't know, so such a unit gets basic support only, without filters. What support needs is in [step 7](docs/TODO1-hardware-session.md#7-optional-the-48-khz-mode).
- [ ] Older SigmaStudio units: the miniSHARC's sample rate (48 or 96 kHz) and the 10x10 HD's (48 kHz here, 96 in minidsp-rs) need a real unit. The DDRC-88BM's ninth mixer row and output mixer aren't exposed.
- [ ] Identify HA-DSP, DDRC-22, DDRC-88 and C-DSP 8x12 DL on real units with `minidsp probe` ([identity notes](docs/NOTES-device-identity-and-dirac.md)).
- [ ] The HT/HTx selectable-source bitmap at `0xFFEA` and the advanced Dirac controls (`mux_bypass`, `dirac_delay`, `mixer_fir`, `fir-ctrl`) are known from files only.
- [ ] ezBEQ slot titles follow the active preset but not what other tools write into it. The board can't tell which catalogue entry a set of filters is.
- [ ] A bypass switch changed in Device Console during measurement mode reaches the board's storage only with the next saved change. If the board restarts before that, ending the mode puts the old switch back.
- [ ] The board keeps a mute, volume or source it still has to restore on an unplugged MiniDSP only in RAM, so a restart of the board before the MiniDSP is back loses it. A snapshot restore mutes first, so there the device stays muted anyway.
- [ ] Replace the fixed wait after a MiniDSP is plugged into the ESP32 with polling and a limit.
- [ ] Remove the Cargo workaround for external components once esp-idf-sys tracks component directories itself.

### Security

- [ ] With no password set, a page on a public site can read the board's GET routes through DNS rebinding (status, configuration, log, WiFi name). Changing anything that way is already refused. Refusing it needs a rule for host names that keeps native clients working.
- [ ] The rest of the optional password on a board: protected setup, the BOOT-button reset, Home Assistant URL credentials, WebSockets closing after logout.
- [ ] Password checks use a software hash and take about 750 ms on the ESP32. The chip's own SHA unit would shorten that.

### Wi-DG parity

Details in the [parity plan](docs/plan-widg-parity.md) and the
[wire reference](docs/ref-widg-reimplementation.md).

- [ ] Compare beacons and access point behaviour with a physical Wi-DG, and serve more than one bridge client on the ESP32.
- [ ] Align the mDNS name, HTTP fingerprint, HTTPS redirect and DHCP host name with the plan.
- [ ] Setup over WPA2 by default, and a password on the log.
- [ ] Decide whether the desktop daemon should advertise its USB device by default or offer a way to turn that off.

## Plans

The order for all of it is in [next steps](docs/TODO1-next-steps.md).

1. [First hardware session](docs/TODO1-hardware-session.md), then a release. DSP firmware 2.0 comes at its end, and 48 kHz support only if someone needs it.
2. [ESP32 token sync](docs/TODO2-token-sync.md): keep each preset's values trustworthy when other tools write to the device.
3. [Apple TV companion](docs/TODO2-ATV-Companion.md): prove reconnecting on the ESP32 before building a page for it.
4. [Shared code between both builds](docs/TODO3-shared-arch-codebase.md).
5. [Plex and Trakt](docs/TODO3-Plex-Trakt-Int.md), [12 V trigger](docs/TODO4-12v-trigger.md) and [PWR-ICE](docs/TODO4-pwr-ice-compatibility.md).

## Validation

- `cargo test --workspace` and `cargo clippy --workspace --all-targets`
- `tools/esp-cargo build --release`
- `uv run python tools/extract_device_support_matrix.py` when device tables change
- [Live validation](docs/ref-live-validation.md) for everything that needs a device
