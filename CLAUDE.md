# minidsp-open

Controls MiniDSP processors: CLI, HTTP API and bridges for Linux, macOS and Windows, and the same as ESP32-S3 firmware ("the board").

## Rules

- Public repository. No serial numbers, LAN addresses, WiFi names or names of private projects in files, commits or pull requests.
- Drop-in for minidsp-rs: ezBEQ and other clients work without any change to their setup. What must stay is in `docs/ref-compatibility.md`. The code is our own: copy nothing from minidsp-rs.
- MiniDSP's XML files decide about DSP addresses. Never change one by hand.
- Every model counts, not only the 2x4 HD, the only one we can test.
- The desktop build has no UI. The board serves its pages and ezBEQ's from flash.
- `protocol/` is shared and has no platform code. The desktop uses tokio and axum, the board blocking std on ESP-IDF.
- `CHANGELOG.md`, Unreleased: what users notice, as short bullets. `PROGRESS.md`: current status and open items, never a log.

## Commands

- Desktop: `cargo build`, `cargo test --workspace`
- Board: `tools/esp-cargo build --release`, never plain `cargo`
- Install on a board: `tools/ota-push.sh --board http://BOARD:5380` over WiFi, `tools/flash-esp32.sh --port PORT` over USB for a new board, partition table or bootloader
- MiniDSP takes no commands: `tools/recover-minidsp.sh --board http://BOARD:5380`
- Before every push: all checks listed in `CONTRIBUTING.md` under "Pull requests". CI runs only some of them.

## Traps

- `espflash`, and so `cargo run` in `app-esp32/`, hangs on our boards. Use the scripts above or `tools/esptool`.
- `app-esp32/components/mdns` is patched. Don't replace it with the registry package.
- To build with a local USB driver, set `ESP_UAC2_HOST_PATH` (`CONTRIBUTING.md`).

## Where to look

- `PROJECT.md`: architecture and protocol. `llms.txt`: how to use the CLI and API
- `docs/`: `ref-*` reference, `bug-*` causes and fixes, `TODO*` open work, `NOTES-*` Device Console and device identity
- `CLAUDE.local.md` (not in git): the maintainer's boards, ports and backups
