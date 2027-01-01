# Contributing

How to report a device, set up both builds, test a change and send it. The
architecture is in [PROJECT.md](PROJECT.md), what other programs rely on in the
[compatibility contract](docs/ref-compatibility.md), open work in
[PROGRESS.md](PROGRESS.md).

## Reporting a device

Support for most models comes from MiniDSP's own files and hasn't met real hardware. If you have a MiniDSP other than the 2x4 HD, open an issue with:

- the output of `minidsp probe` and `minidsp debug id` (hardware ID, DSP version, firmware and serial number)
- the output of `minidsp -o json`, if the device answers at all
- what you tried, what you expected and what happened

Serial numbers and LAN addresses aren't needed. Take them out if you like.

## Layout

| Path | What |
|------|------|
| `protocol/` | Wire protocol, commands, device tables. Shared by both builds, no platform code |
| `minidsp/` | Async device client: USB HID, TCP and WebSocket transports, command queue, config shadow, snapshots |
| `daemon/` | Desktop HTTP and WebSocket API, TCP bridge, UDP discovery, mDNS |
| `app-desktop/` | The `minidsp` program |
| `app-esp32/` | ESP32-S3 firmware (blocking std on ESP-IDF). Not part of the Cargo workspace |
| `atv-companion-spike/` | Apple TV Companion experiment. In the Cargo workspace, not in releases |
| `packaging/` | Files that ship with the release binaries, such as the Linux udev rules |
| `tools/` | Flashing, updates over WiFi, catalogue builder, live validation |
| `docs/` | `ref-*.md`: reference. `bug-*.md`: faults with their cause and fix. `TODO*.md` and `plan-*.md`: open work. `NOTES-*.md`: how to investigate devices and Device Console |

## Ground rules

- **Don't break existing clients.** The CLI, HTTP API, WebSocket, TCP bridge and UDP discovery stay compatible with minidsp-rs and ezBEQ as the [contract](docs/ref-compatibility.md) says. New behaviour is additive. Name every surface you touch in the pull request.
- **MiniDSP's XML decides about addresses.** SHARC models: Device Console's `DSP_default_parameters.xml`. Older models: the SigmaStudio `config.xml` exports. Don't change an address by hand.
- **Write original code.** Protocol knowledge from minidsp-rs is credited; its code isn't copied.
- **Fix the cause.** A retry or a sleep that hides a bug isn't a fix.
- **Test it.** `cargo test` stays green, and a bug fix gets a regression test where the logic runs on a computer.

## Desktop setup

Stable Rust. Linux also needs `libudev-dev`, `libusb-1.0-0-dev`, `libasound2-dev` and `pkg-config`.

```bash
cargo build
cargo test
cargo run --bin minidsp -- probe
```

## ESP32 setup

1. Install Python 3.10 or newer (with venv), CMake 3.22.1 or newer, Ninja and libclang, as [ESP-IDF 6.0 requires](https://docs.espressif.com/projects/esp-idf/en/latest/esp32s3/migration-guides/release-6.x/6.0/tools.html). On Ubuntu: `build-essential pkg-config libssl-dev libudev-dev cmake ninja-build python3 python3-venv libclang-dev`. Older distributions may have too old a Python or CMake.
2. Install the Xtensa toolchain with [espup](https://github.com/esp-rs/espup), and `ldproxy`:

   ```bash
   espup install --targets esp32s3 --std --toolchain-version 1.93.0.0
   cargo install ldproxy
   ```

   Use exactly this version, as CI does: Xtensa Rust 1.97.0.0 crashes LLVM on this firmware. `espup update` moves to the newest one; run the `install` command again to go back. `--std` leaves the matching Xtensa GCC to esp-idf-sys.
3. Install [uv](https://docs.astral.sh/uv/getting-started/installation/) for flashing and the Python tools. `tools/esptool` runs esptool 5.6.0 through it.
4. Build:

   ```bash
   tools/esp-cargo build            # debug build, small enough for a 3 MB app slot
   tools/esp-cargo build --release
   ```

The first build takes a while: esp-idf-sys downloads ESP-IDF v6.0.3 (set in `app-esp32/.cargo/config.toml`), its build tools, and the components with the versions in `app-esp32/components_esp32s3.lock`, among them the USB audio driver `averyy/usb_host_uac2` 0.4.0. You don't need your own copy of ESP-IDF or the driver.

`tools/esp-cargo` reads `~/export-esp.sh`, which espup writes (`ESP_EXPORT_SCRIPT` names another file). It clears the variables of an activated ESP-IDF environment (`. export.sh`), because they override the pinned version. So don't call `cargo` directly in such a shell.

### USB audio driver development

To build with a working copy of [esp-uac2-host](https://github.com/Averyy/esp-uac2-host), give the absolute path of its component:

```bash
ESP_UAC2_HOST_PATH="$HOME/code/esp-uac2-host/components/usb_host_uac2" tools/esp-cargo build --release
```

Without the variable the build uses the registry package again.

- The wrapper writes a component list for esp-idf-sys 0.38.1 (`ESP_IDF_SYS_EXTRA_COMPONENTS_FILE`) into `app-esp32/target/`, with your directory in place of the registry package. esp-idf-sys has no way to use the component manager's [`override_path`](https://docs.espressif.com/projects/idf-component-manager/en/latest/reference/manifest_file.html#override-path-registry-override).
- esp-idf-sys doesn't watch such a directory for changes. The `ESP_IDF_GLOB_UAC2_*` variables in `tools/esp-cargo` do that for the driver's C sources, headers, `CMakeLists.txt`, `Kconfig` and manifest. Keep them in step with the driver's build inputs.
- The wrapper puts `components_esp32s3.lock` back after a local build, also after a failed one. Don't run a registry build at the same time: both use that file.
- Keep Cargo target directories directly under `app-esp32/` (`target/` or `target-heaptrace/`). esp-idf-sys finds the project from their parent.
- For a new driver version, change the exact version in `app-esp32/Cargo.toml`, build, and commit the updated lockfile.

### Flashing and testing on hardware

- `tools/flash-esp32.sh --port PORT` builds the firmware and the ezBEQ bundle and writes both over USB. Use it for a new board, for the move from ESP-IDF 5.4 to 6.x, and when the partition table or bootloader changes.
- `tools/ota-push.sh --board http://BOARD:5380` builds and installs over WiFi. A build that can't reach the network is rolled back by itself.
- `node tools/mock-board.mjs [port] [address]` serves the board's pages with made-up data, for work on `app-esp32/static/` without a board.
- `tools/recover-minidsp.sh --board http://BOARD:5380` restarts a MiniDSP that takes no commands ([state recovery](docs/ref-device-state-recovery.md#a-minidsp-that-takes-no-commands)).
- `tools/run-live-validation.py` checks HTTP, WebSocket, TCP and CLI against a server or a board. It changes settings and puts them back. Read [live validation](docs/ref-live-validation.md) before the first run.

More about the board: [boot and WiFi](docs/ref-esp32-boot.md), [logs and debug routes](docs/ref-esp32-logging.md), [firmware updates](docs/ref-firmware-updates.md).

## Pull requests

One topic per pull request. Say what changed, how you tested it (tests, which hardware, which client) and what you couldn't check on hardware. Record user-visible changes under Unreleased in [CHANGELOG.md](CHANGELOG.md), and keep [PROGRESS.md](PROGRESS.md) to the current status and open items.

Run these before a pull request:

```bash
cargo fmt --all -- --check
cargo fmt --manifest-path app-esp32/Cargo.toml -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
uv run --no-project python tools/test-build-catalogue.py
uv run --offline --no-project python tools/test-live-validation.py
node --test tools/test-status-page.cjs tools/test-ezbeq-shim.cjs
tools/esp-cargo build --release --locked
tools/esp-cargo clippy --release --locked
tools/esp-cargo build --release --locked --features dev-updater-override
```

CI runs these for a pull request, except for the `tools/esp-cargo` commands: all of them on Linux, and `cargo test` on Windows too. A push to `main` or a change that touches only documents starts nothing. The firmware job runs only when the CI workflow is started by hand (`gh workflow run ci.yml --ref BRANCH`). A release runs the tests on Linux and Windows again and builds the firmware. CI never uses a Mac: before a merge or a release, the maintainer runs `cargo test --workspace --locked --no-fail-fast` on one.

## Releases

A maintainer sets the version in both `Cargo.toml` files, moves the changelog's Unreleased section under it and tags `vX.Y.Z`. CI builds the firmware and the Linux and Windows programs and publishes them on the [releases page](https://github.com/Averyy/minidsp-open/releases) with that section as the notes. `tools/release-macos.sh X.Y.Z` then adds the macOS programs from a Mac. Boards update from the latest release. The steps are in [firmware updates](docs/ref-firmware-updates.md#cutting-a-release).
