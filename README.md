# minidsp-open

Controls MiniDSP audio processors: a `minidsp` command line and server for Linux, macOS and Windows, and firmware for an ESP32-S3 board that puts the MiniDSP on your WiFi. Written in Rust.

**Only the 2x4 HD has been tested on hardware.** The [other models](#supported-models) are built from MiniDSP's own data and need testers.

- **ESP32-S3 board:** plugs into the MiniDSP's USB port and serves the [ezBEQ](https://github.com/3ll3d00d/ezbeq) web UI, so you can load bass EQ from your phone. MiniDSP Device Console can connect to it as to a Wi-DG (only its reset to defaults has been tested).
- **Computer:** replaces [minidsp-rs](https://github.com/mrene/minidsp-rs) with the same commands, HTTP and WebSocket API (port 5380) and TCP bridge (port 5333). Programs written for it, such as ezBEQ and Home Assistant integrations, need no changes (tested with ezBEQ).
- **Both:** back up and restore all presets, and play measurement sweeps and a rattle finder over USB audio.

Downloads are on the [releases page](https://github.com/Averyy/minidsp-open/releases/latest).

## Supported models

| Support | Models |
|---|---|
| All settings, tested | 2x4 HD |
| All settings, not tested | Flex, Flex DL, Flex Eight, Flex Eight DL, Flex HT, Flex HTx, SHD, SHD Studio, SHD Power, DDRC-24, DDRC-88BM, C-DSP 8x12 v2, 4x10 HD, 10x10 HD, NanoDigi 2x8, miniDSP 2x4, miniSHARC 4x8, and the 2x4 HD and Flex in 48 kHz mode |
| Volume, mute, source and preset only | nanoAVR, nanoAVR HDA and any model not listed |

What exactly was tested is in [PROGRESS.md](PROGRESS.md#checked-on-a-2x4-hd). If you have another model, [your report](CONTRIBUTING.md#reporting-a-device) helps.

## ESP32 board

You need an **ESP32-S3 N16R8** board: 16 MB flash and 8 MB PSRAM, smaller ones don't have room. Bridge the two OTG pads on its back, so that the OTG port supplies 5 V. [Hardware details](docs/ref-esp32-hardware.md).

### First install

1. Download `minidsp-open-esp32-X.Y.Z-full.bin` from the [latest release](https://github.com/Averyy/minidsp-open/releases/latest).
2. Connect the board's other USB port, not the OTG one, to a computer with [uv](https://docs.astral.sh/uv/getting-started/installation/) and write the file to the board:

   ```bash
   uvx --from esptool==5.6.0 esptool --chip esp32s3 write-flash 0x0 minidsp-open-esp32-X.Y.Z-full.bin
   ```

3. Join the WiFi network `miniDSP-Open-XXXXXX` that the board starts. On the page that opens, pick your own network and enter its password.
4. Plug the OTG port into the MiniDSP and power the board from its other USB port.

The board downloads the ezBEQ UI and film catalogue and serves them at `http://minidsp-<serial>.local:5380`, or at its IP address. `/status` shows the board and the MiniDSP and has the rattle finder.

Later updates go over WiFi from the board's `/update` page. A version that can't get back on the network returns to the previous one by itself. A board that still has the bootloader of ESP-IDF 5.4 needs USB once more ([firmware updates](docs/ref-firmware-updates.md#bootloader-compatibility)).

## Desktop CLI and server

Download the archive for your platform and check it with `shasum -a 256 -c SHA256SUMS --ignore-missing`.

- **Linux:** needs glibc 2.34 or newer (Ubuntu 22.04, Debian 12, Raspberry Pi OS Bookworm and later), libudev and ALSA. Install the udev rule from the archive once and replug the MiniDSP, or only root can open it:

  ```bash
  sudo cp 70-minidsp.rules /etc/udev/rules.d/
  sudo udevadm control --reload-rules && sudo udevadm trigger
  ```

  The rule gives access to whoever is logged in at the machine. For a server that runs as a service, add `GROUP="plugdev", MODE="0660"` to each line and put the service's user in `plugdev`.
- **macOS:** the binaries aren't signed. If macOS blocks `minidsp`, run `xattr -d com.apple.quarantine minidsp`.

```bash
minidsp                      # status
minidsp gain -20             # master volume in dB
minidsp source usb
minidsp config 1             # preset 2 (presets count from 0)
minidsp -o jsonline          # status as JSON, as ezBEQ reads it
minidsp snapshot export backup.json
minidsp server               # HTTP and WebSocket on port 5380, TCP bridge on port 5333
minidsp --tcp <board-ip>     # status through a board or a Wi-DG
curl http://localhost:5380/devices/0 -H 'Content-Type: application/json' -d '{"volume":-30}'
```

For ezBEQ, point `exe` in `ezbeq.yml` at this `minidsp`; the rest of its configuration stays as it was.

The board has the same HTTP API as the server. [llms.txt](llms.txt) has an example for each common job; a running server or board sends it at `/llms.txt`, and its routes at `/openapi.json`.

## Building

```bash
cargo build --release && cargo test   # desktop; Linux needs libudev-dev, libusb-1.0-0-dev, libasound2-dev, pkg-config
tools/esp-cargo build --release       # ESP32 firmware
```

The firmware needs the Xtensa Rust toolchain ([espup](https://github.com/esp-rs/espup)) and `ldproxy`; the build downloads ESP-IDF v6.0.3. [CONTRIBUTING.md](CONTRIBUTING.md) has the full setup.

## Documentation

| Document | Read it for |
|---|---|
| [llms.txt](llms.txt) | Scripts and integrations |
| [Compatibility contract](docs/ref-compatibility.md) | Every command, route and config key, and the differences from minidsp-rs |
| [State recovery](docs/ref-device-state-recovery.md) | Backups, resets, and a MiniDSP that hangs or makes no sound |
| [Playback](docs/ref-playback.md) | Sweeps and the rattle finder |
| [ezBEQ](docs/ref-ezbeq.md) | How films are loaded, on a computer and on the board |
| Board: [hardware](docs/ref-esp32-hardware.md), [WiFi setup](docs/ref-esp32-boot.md), [LED](docs/ref-rgb-led.md), [firmware](docs/ref-firmware-updates.md), [logs](docs/ref-esp32-logging.md) | Wiring, setup, a lost password, updates, diagnostics |
| [Devices](docs/ref-devices.md), [older ones](docs/ref-legacy-devices.md), [address tables](docs/ref-address-tables.md) | Models and DSP addresses |
| [PROJECT.md](PROJECT.md), [command pacing](docs/ref-command-pacing.md), [Wi-DG](docs/ref-widg-reimplementation.md) | Architecture, MiniDSP protocol, timeouts, and how MiniDSP's own WiFi bridge behaves |
| [PROGRESS.md](PROGRESS.md), [CHANGELOG.md](CHANGELOG.md) | What is tested and open, what changed |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Development setup, tests, releases |

## Security

There's no login by default: anyone on your LAN can control the MiniDSP and install firmware on the board. Use a trusted network. The board has an optional password, and both have an optional maximum volume ([SECURITY.md](SECURITY.md)).

## Credits

- [minidsp-rs](https://github.com/mrene/minidsp-rs) by mrene worked out most of the MiniDSP USB protocol. minidsp-open is a separate implementation that builds on that work.
- [ezBEQ](https://github.com/3ll3d00d/ezbeq) and the [BEQ catalogue](https://github.com/3ll3d00d/beqcatalogue) by 3ll3d00d and the BEQ community. The board downloads them at runtime; they aren't bundled here.
- Device definitions and factory defaults come from MiniDSP's Device Console; [NOTICE](NOTICE) covers what's included and on what terms.

minidsp-open isn't affiliated with or endorsed by MiniDSP.

## License

MIT, except the third-party files listed in [NOTICE](NOTICE).
