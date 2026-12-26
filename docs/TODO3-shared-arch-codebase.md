# Shared Architecture

Reduce duplicated device and API behaviour between the ESP32 firmware and the
desktop/Linux build without forcing them into one runtime model. ESP32 is the
primary product; desktop/Linux is also the fast development and test harness, and
Raspberry Pi rides on it unchanged.

## Shared today

In `protocol/`: device profiles and DSP tables, command encoding, packet framing
and bridge response encoding, the discovery packet, playback planning, raw-write
shadow parsers and PEQ shadow ([shadow.rs](../protocol/src/shadow.rs)), default
PEQ frequencies, `device_info` assembly, snapshot format, validation and restore
plan ([snapshot.rs](../protocol/src/snapshot.rs)), and the `/config` JSON types
and write plan ([config_api.rs](../protocol/src/config_api.rs)).

## Open

Share planning and decision rules, and leave invocation, batching, locking, retry
and persistence in each platform. Current duplicated homes are
`minidsp/src/client.rs` and `app-esp32/src/device.rs`, plus the bridge and HTTP
files named below.

- [ ] Measurement-mode save, bypass and restore ordering.
- [ ] Preset-switch and reset verification decisions.
- [ ] Which mutations bump the modification token (needed by [TODO2-token-sync.md](TODO2-token-sync.md)).
- [ ] PEQ reset-to-default planning and bass-management patch-to-write planning.
- [ ] Raw bridge command policy (`SetConfig`, `Reset`, write side effects): `daemon/src/bridge.rs`, `daemon/src/tcp/mod.rs`, `app-esp32/src/device.rs`, `app-esp32/src/http/`. The daemon sends a raw `Reset` through the verified reset; the ESP32 forwards it unverified.
- [ ] Appliance-versus-device beacon decision: `daemon/src/discovery/mod.rs` and `app-esp32/src/main.rs`.
- [ ] Route parity between the targets. Both serve the repository's `openapi.json`, and a desktop test compares it with the desktop's routes; nothing compares it with the ESP32's.
- [ ] Then decide whether the shared service logic stays as modules or moves to a small crate with `minidsp/` as a thinner desktop adapter.

Workflow drift is the main risk: measurement mode, preset/reset verification, raw
bridge side effects and shadow behaviour are where the targets can silently
diverge.

## Keep separate

- USB transports: `hidapi` against raw ESP-IDF USB host, with different hotplug and failure behaviour.
- HTTP and WebSocket server shells: axum against `EspHttpServer`. The ESP32 reads bodies by hand and builds large config responses manually, sleeping while formatting so the watchdog and IDLE task aren't starved. Don't give that up for typed handlers.
- Socket listeners, accept loops and connection management.
- Persistence: the desktop has a token-aware shadow cache and the official-app XML import; the ESP32 has NVS. The asymmetry is real, not accidental duplication.
- Wi-Fi provisioning, OTA, diagnostics, desktop audio backends and service management.

## Rules

- `protocol/` stays the low-level wire and metadata layer; workflow logic goes in a separate shared layer once extractions justify one.
- The shared layer has no `tokio`, `axum`, `EspHttpServer`, `hidapi` or `esp-idf-sys`. If it needs I/O, use a small sync callback interface, or pure planners with thin per-platform wrappers.
- Never block ESP32 feature work on a refactor: land the behaviour, then extract.
- Replace proven ESP32 code only when the shared version is simpler and already validated.
- A refactor that makes the desktop harness slower or harder to debug is a net loss.
