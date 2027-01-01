# Current status

What is tested, what isn't, and every open item. The latest release is
[v0.3.1](https://github.com/Averyy/minidsp-open/releases/tag/v0.3.1). Changes are in
[CHANGELOG.md](CHANGELOG.md), the order of the open work is in
[next steps](docs/TODO1-next-steps.md).

## What works

| Area | Tested on a 2x4 HD | Not tested |
|---|---|---|
| ESP32 board | WiFi, USB control and audio, hotplug, the [validation suite](docs/ref-live-validation.md) (its steps with sound on an earlier build), updates, both rollback paths, recovery of a MiniDSP that stops answering | WiFi setup from phones, a router outage, cutting the MiniDSP's power |
| Desktop CLI and server | On a Mac with the MiniDSP on its USB port: the validation suite, the CLI with and without a server, snapshots, and the deep bass table below. Through a board: the validation suite | Linux and Windows with a MiniDSP |
| Bridges and discovery | TCP 5333, UDP 3999, both WebSockets, mDNS, Device Console's `Initialize to Default Settings` | The rest of Device Console |
| Models | 2x4 HD at 96 kHz | The 48 kHz mode and the 17 other models with full tables. Their tables come from MiniDSP's files and match the current Device Console. The write format for the seven older SigmaStudio models was wrong up to v0.2.1 |
| ezBEQ | On the board: loads, clears, uploads, Levels, two clients, offline reload. The original ezBEQ server with `minidsp` in place of minidsp-rs | Films for models at 48 kHz or without input filters: simulated devices only |
| Playback and rattle finder | On the board: sweeps, markers, timing, levels, stop, source switching, four formats, a 4,096-step rattle session with stable memory | Other models; the rattle finder on desktop audio |
| Apple TV | A desktop experiment pairs, reconnects and suggests catalogue matches from Infuse and Plex titles. It can't tell audio variants apart, and Netflix sends nothing | Anything on the board |

What a MiniDSP can report, and how `GET /config` marks what isn't known, is in the
[compatibility contract](docs/ref-compatibility.md#config-readback-provenance).

## Checked on a 2x4 HD

From 28 to 31 December 2026, with the MiniDSP (DSP firmware 2.0; XMOS firmware 1.85, and
at the end 1.86) on the board's USB port and a measurement microphone in front of two
speakers. The tables were measured with 1.85. With 1.86, output and route gain, input
PEQ, FIR filter, inverted and muted output, and a restored backup were measured again:
all within 0.03 dB.

Settings, measured with the microphone:

| Setting | Result |
|---|---|
| Mutes of outputs, routes and master | 30 to 50 dB quieter |
| Gains of inputs, outputs and routes, volume | Within 0.15 dB |
| Input and output PEQ, crossover, FIR filter with 49 taps | 0.23 to 0.43 dB rms from the calculated curve |
| Everything bypassed again | Within 0.1 dB of the start |
| Compressor 4:1, 12 dB more input | 8.5 dB held back, 9 would be right |
| Inverted output | The opposite of the normal signal (correlation -0.999) |
| Delay from 5 to 40 ms | The sound moved by 35.00 ms |
| Saved and temporary gain | The saved one survives a preset change and a restart of the MiniDSP, the temporary one is gone |
| Measurement mode | Filters off, and back within 0.1 dB |

Deep bass during changes, with the MiniDSP on a Mac's USB port on 31 December. A 30 Hz
tone went in, and the four outputs were recorded over USB as they leave the signal
processor, after filters, volume and mute:

| Change while the tone plays | Highest bass above the louder of before and after |
|---|---|
| Film on, or a stronger film over another, over HTTP or the CLI | 5 dB for 50 ms, which is the calculated overshoot of the new filters |
| Film off, or a weaker film over another | 0.1 dB |
| Preset change with and without a film, restored backup | 0.4 dB |
| Input and output gain, output PEQ, low pass, polarity, mute, FIR filter on and off | 0.8 dB |
| Delay | 1.1 dB |
| Source away and back | 0.3 dB, silent for 3 s |

Without a tone, film changes, preset changes and mutes left the outputs digitally silent.

Playback, most of it with USB driver 0.3.0 and the microphone:

| Check | Result |
|---|---|
| 44.1 and 48 kHz, 16 and 24 bit | All complete, levels within 0.12 dB of each other |
| Time from `startedAtUs` to the sound | The same in 35 of 35 runs, to the resolution of the measurement |
| Distance between the two markers | Within 94 ppm of the plan, including the microphone's clock |
| Gaps | None in 50 short runs and 8 long ones (152 s) with the microphone, none in 110 runs of 2 to 8 s with the USB packets counted while pages loaded and films changed |
| Answer time of `/play` | 0.3 to 0.5 s, up to 0.7 s with the network busy |
| `levelDbfs` | Within 0.1 dB |
| Rattle levels | Within 0.7 dB |
| Stop | Fades out without a click; sent while `/play` prepares, nothing sounds |
| Toslink, also from a cold start | The source comes back after the run |
| Cable pulled while playing | The run fails, control and audio come back by themselves |
| Closing the audio interface never returns (forced with a test build) | The board restarts after 31 s and works again |
| `POST /sync` over WiFi | 14 ms in the median, 12 ms at best |

Everything else on the board:

| Area | Result |
|---|---|
| A MiniDSP that stops answering | Freed without help in every state we found or could force, also in the middle of a restore, a film or a `/config` write ([details](docs/ref-device-state-recovery.md)) |
| A MiniDSP that can't be read when it appears on USB | Usable 14 s later, 21 s if it fails twice (forced with a test build) |
| A MiniDSP that just played at 192 kHz on another USB host, moved over by its cable, twice | Set to 48 kHz and usable after ten seconds, where it [froze](docs/bug-usb-clock-freeze.md) with 0.3.0. If it doesn't confirm in time (forced with a test build), the third try reads it normally after about 20 s |
| Many connections and restarts of the MiniDSP | 253 of 253 plays started at once in 30 minutes with 61 resets of the USB port, 10 restarts of the MiniDSP and 44,000 page requests. In 0.3.0, the first play after every 16th connection began about 5 s late ([cause](https://github.com/Averyy/esp-uac2-host/blob/main/docs/bug-usb-address-16.md)) |
| WiFi lost | Restart after 10 minutes, then the setup AP and a new try every 5 minutes. The cause was the board's own signal at full power, which it [no longer uses](docs/ref-esp32-boot.md#transmit-power). A signal garbled on purpose: back after 9 s when connected, web server up after 23 to 30 s at a start |
| Resets of the board in the middle of a play, a save or an update | MiniDSP, volume and source are back after the start |
| A preset reset or preset write that breaks off | Put in order without help when the board was reset in the middle, the connection was lost, the program that was writing quit, or the MiniDSP restarted with half a preset written ([details](docs/ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off)) |
| Another preset selected during a reset | The reset is finished and the selected preset plays, at eleven moments of the reset |
| Updates | Over WiFi, over the cable and from GitHub. A firmware that can't reach the network is replaced by the old one after about 3.5 minutes |
| Several clients | Two people loading and clearing films, two TCP bridge clients with a preset copy beside them, pages and Levels during a restore |
| minidsp-rs 0.1.12 | Its command line and server run through the board's bridge. What both send to a MiniDSP was compared for twelve models ([differences](docs/ref-compatibility.md#deliberate-differences-from-minidsp-rs)) |
| Original ezBEQ | Loads and clears through `minidsp`, with the board and with the desktop server. 90 of 90 changes in a row worked |
| MiniDSP's USB firmware | Updated from 1.85 to 1.86 through the board's bridge with the packets Device Console sends. Presets, tokens and settings stayed as they were, and a backup made with 1.85 restores exactly. It needed [its power cut](docs/ref-device-state-recovery.md#after-an-update-of-its-usb-firmware) afterwards |
| A MiniDSP whose signal processor stands still | Runs again without a thump, recorded with the microphone, with XMOS firmware 1.85 and 1.86 ([details](docs/ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off)) |
| Values that hang a MiniDSP | Refused by every route ([list](docs/ref-compatibility.md#values-a-minidsp-cant-take)) |

## Open work

### Playback

- [ ] The open checks in [TODO1-esp32-usb-audio.md](docs/TODO1-esp32-usb-audio.md), among them changing the volume during a rattle session.
- [ ] Desktop playback with other models and sources, and the rattle finder on desktop audio.

### Device control and compatibility

- [ ] The remaining [manual hardware checks](docs/ref-live-validation.md#manual-hardware-checks), above all Device Console through both bridges, two devices at once, and models other than the 2x4 HD.
- [ ] The 48 kHz mode on a real 2x4 HD or Flex ([part 4](docs/TODO1-hardware-session.md#4-optional-the-48-khz-mode)).
- [ ] C-DSP 8x12 v3 (`hw_id` 40) gets basic support only. MiniDSP's files describe it, and its own software doesn't list it yet.
- [ ] Older SigmaStudio units: the sample rates of the miniSHARC and the 10x10 HD come from MiniDSP's files and differ from minidsp-rs. They need a real unit, and so does whether these models answer reads ([what isn't known](docs/ref-legacy-devices.md#not-known)).
- [ ] Confirm the hardware IDs of HA-DSP, DDRC-22 and DDRC-88, and find those of C-DSP 8x12 DL and Harmony DSP, on real units with `minidsp probe` ([identity notes](docs/NOTES-device-identity-and-dirac.md)).
- [ ] The HT/HTx selectable-source bitmap at `0xFFEA` and the advanced Dirac controls (`mux_bypass`, `dirac_delay`, `mixer_fir`, `fir-ctrl`) are known from files only.
- [ ] ezBEQ slot titles follow the active preset but not what other tools write into it. The board can't tell which catalogue entry a set of filters is.
- [ ] Remove the Cargo workaround for external components once esp-idf-sys tracks component directories itself.

### Security

- [ ] With no password set, a page on a public site can read the board's GET routes through DNS rebinding ([what it can and can't do](SECURITY.md)). Refusing it needs a rule for host names that keeps native clients working.
- [ ] Checks of the optional board password that are left: protected setup, the BOOT button reset, Home Assistant URL credentials, WebSockets closing after logout.
- [ ] Password checks use a software hash and take about 0.5 s on the board. The chip's own SHA unit would shorten that.

### Wi-DG parity

Details in the [parity plan](docs/plan-widg-parity.md) and the
[wire reference](docs/ref-widg-reimplementation.md).

- [ ] Compare beacons and access point behaviour with a physical Wi-DG.
- [ ] Board: the beacon in setup mode, a beacon without a made-up identity while no MiniDSP is connected, `_http._tcp` over mDNS, an HTTPS redirect, and the access point's DHCP pool.
- [ ] Setup over WPA2 by default, and a password on the log.
- [ ] Decide whether the desktop server should advertise its USB device by default or offer a way to turn that off.

### Plans

- [ ] [Preset tokens](docs/TODO2-token-sync.md): a check with the real Device Console.
- [ ] [Shared code between both builds](docs/TODO3-shared-arch-codebase.md).
- [ ] [Apple TV companion](docs/TODO2-ATV-Companion.md): prove reconnecting on the board before building a page for it.
- [ ] [Plex and Trakt](docs/TODO3-Plex-Trakt-Int.md), [12 V trigger](docs/TODO4-12v-trigger.md), [PWR-ICE](docs/TODO4-pwr-ice-compatibility.md), MQTT for Home Assistant.
