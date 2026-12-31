# Shared code between both builds

What the ESP32 firmware and the desktop program still implement twice, and the rules
for merging it. Several bugs came from the two drifting apart. The board is the
primary product; the desktop build is also its fast test harness and runs unchanged
on a Raspberry Pi.

## Shared today

In [`protocol/src/`](../protocol/src):

- Device profiles, DSP tables, default presets, command encoding, framing, bridge answers, the discovery packet, `device_info`.
- `/config`: JSON types and write plan ([config_api.rs](../protocol/src/config_api.rs)), refused values ([harmful.rs](../protocol/src/harmful.rs)), and what the device reports put together with what the controller remembers ([reading.rs](../protocol/src/reading.rs)).
- Snapshots: format, validation and restore plan ([snapshot.rs](../protocol/src/snapshot.rs)). What raw writes change ([shadow.rs](../protocol/src/shadow.rs)).
- What a command changes in which presets (`PresetChange`), and what a program on the bridge did with tokens and flash blocks (`BridgeProgram`), both in [commands.rs](../protocol/src/commands.rs).
- Playback and rattle plans, volume limit, browser origins, password checks, default PEQ frequencies.

## Open

Share the decisions and the order of the steps. Calls, batching, locks, retries and
storage stay in each build.

- [ ] Measurement mode: the order of saving, bypassing and restoring (`minidsp/src/client.rs`, `app-esp32/src/device.rs`).
- [ ] When a preset change or reset counts as done (`minidsp/src/client.rs`, `client/reset.rs`, `client/preset_watch.rs`; `app-esp32/src/device.rs`, `device/reset.rs`, `preset_watch.rs`).
- [ ] When a new [modification token](ref-compatibility.md#modification-tokens) is due (`needs_new_token` in `minidsp/src/client/shadow.rs` and `app-esp32/src/device.rs`).
- [ ] The writes for a PEQ reset and for a bass-management change (`reset_all_peq_to_defaults`, `set_bm_channel` and `set_bm_mixer_cell`, in `minidsp/src/client.rs` and `app-esp32/src/device.rs`).
- [ ] Raw commands from a bridge: `SetConfig`, `Reset`, `EnterBootloader` and the effects of writes (`daemon/src/bridge.rs`, `raw_command` in `app-esp32/src/device.rs`). After a raw `Reset` whose answer got lost, the desktop waits until the MiniDSP is back; the board answers at once.
- [ ] What the beacon says without a MiniDSP (`daemon/src/discovery/mod.rs`, `app-esp32/src/main.rs`).
- [ ] The routes. Both builds serve the repository's `openapi.json`, and a desktop test compares it with the desktop's routes. Nothing compares it with the board's.
- [ ] Then decide whether the shared service logic stays in modules or moves to a small crate, with `minidsp/` as a thinner desktop adapter.

## Keep separate

- USB transport: `hidapi` and ESP-IDF's USB host fail and reconnect differently.
- HTTP and WebSocket servers: axum and `EspHttpServer`. The board reads bodies by hand and builds large config answers in pieces, with pauses, so that the watchdog and the idle task aren't starved. Typed handlers would lose that.
- Sockets, accept loops and connection management.
- Storage: the desktop keeps its shadow in one state file and imports Device Console's XML; the board has one file per preset in LittleFS.
- WiFi setup, firmware updates, diagnostics, desktop audio, service management.

## Rules

- `protocol/` stays the wire and metadata layer. Workflow logic goes into a separate shared layer once there is enough of it.
- The shared layer uses no `tokio`, `axum`, `EspHttpServer`, `hidapi` or `esp-idf-sys`. If it needs I/O, give it a small blocking callback interface, or let it return a plan that each build carries out.
- Don't hold up board features for a refactoring: land the behaviour, then extract it.
- Replace proven board code only with a shared version that is simpler and already tested.
- A refactoring that makes the desktop harness slower or harder to debug is a loss.
