# ESP32 Token-Gated Preset Cache

## Goal

Keep the physical MiniDSP and the ESP32's `/devices/0/config` shadow state
aligned, as far as the ESP32 can truthfully observe:

- never restore or trust stale preset state after another controller changed the device
- keep working when one preset is stale, and keep forwarding commands
- report unknown or stale shadow-backed values as such instead of guessing

This assumes the official app reaches the MiniDSP through the ESP32 bridge. If it
talks direct USB from another machine, the ESP32 can't stay in step without a
host-side agent. Keeping Device Console's `setting*.xml` cache in step is useful
later work, not part of the firmware fix.

## Current state

Implemented in [device.rs](../app-esp32/src/device.rs),
[snapshot.rs](../app-esp32/src/snapshot.rs) and
[http/device.rs](../app-esp32/src/http/device.rs):

- in-memory per-preset capture on preset switch, with a per-preset trusted set
- successful raw bridge writes mirrored into PEQ, selector and scalar shadow
- snapshot export/import with shadow and tokens; restore writes the exact token
- preset reset writes a fresh token (reset-all writes the recovery token)
- token read helper and `GET /devices/0/tokens`

Missing:

- NVS holds only the PEQ shadow of the active preset, keyed by serial, and it isn't checked against tokens on load
- `/devices/0/config` mutations don't bump the active token
- observed bridge token writes aren't a commit point
- no host-side XML helper

## Facts

- The MiniDSP keeps one 4-byte modification token per preset at `0xFFC8` (4 x 4 bytes, [protocol/src/eeprom.rs](../protocol/src/eeprom.rs)). It is the existing freshness marker; no new one is needed.
- Raw DSP writes don't advance the token on the 2x4 HD. Device Console writes a new active-preset token explicitly after preset-content updates ([capture notes](NOTES-device-console-hid-logging.md), [command pacing](ref-command-pacing.md)). Forwarding DSP writes alone doesn't keep caches coherent; our own mutations must update the token too.
- There is no hidden authoritative readback. Without a matching local cache, Device Console offers only "Initialize to default Settings" or "Disconnect" (first-attach experiment, `app/minidsp-snapshots/20260410-firstattach-experiment/`). Its manual says "It is not possible to load a preset from the 2x4 HD back to the Device Console" (<https://docs.minidsp.com/product-manuals/2x4-hd/device-console.html>), and editing from another computer raises its changed-settings dialog (<https://docs.minidsp.com/getting-started/device-console.html>).
- So tokens say whether a cached preset is still valid; they can't reconstruct contents never seen.
- The desktop daemon already imports the app's `setting*.xml` when its `<timestamp>` matches the preset's live token ([daemon/src/state.rs](../daemon/src/state.rs)). The file holds PEQ/filter and selector/scalar state. Token and payload must move together.
- The desktop daemon is the model to copy: it refreshes tokens, writes a fresh one after preset-content mutations, persists shadow with tokens and filters cached presets by live token on reconnect ([minidsp/src/client/shadow.rs](../minidsp/src/client/shadow.rs), [daemon/src/bridge.rs](../daemon/src/bridge.rs)).

## Two problems

**A. The ESP32 must not use stale state.** If Device Console changes the MiniDSP,
a later reconnect or reboot must not trust or replay the old shadow. The ESP32
can solve this alone. This is the scope.

**B. Device Console must not demand initialize/revert after ESP32 changes.** Its
cache lives on the host filesystem, so this needs a host-side helper. Optional.

Staleness is per preset: a changed token on preset 2 leaves presets 0, 1 and 3
trusted. For a stale preset the ESP32 refuses to restore or trust its shadow,
reports shadow-backed fields as unknown or stale, keeps using live readback where
the hardware provides it, and keeps forwarding commands. Unlike Device Console it
needs no full model to be a useful bridge, so it never forces a reset.

## Phase 1: token-gated per-preset shadow

Persist per preset, keyed by serial: PEQ, selector and scalar shadow, and the
4-byte token.

1. Read live master status for the active preset.
2. Capture raw bridge writes into that preset's shadow.
3. On preset switch, snapshot the previous preset first.
4. After a successful preset-content mutation from the structured API, write a new active token as desktop does, then persist shadow and token.
5. Treat a raw Device Console token write seen through the bridge as a commit point and persist with the new token.
6. On boot or reconnect read live tokens first, and load only presets whose stored token matches. Never replay a mismatched shadow.

Code areas: `device.rs` (NVS format, migration from the PEQ-only blob, token
refresh/save, commit boundaries), `http/device.rs` (bump after `/config`
mutations), `main.rs` (load the gated cache before publishing the device), and
the TCP/WS raw bridge path.

Risks: regressing the current PEQ restore, telling tentative edits from committed
token writes, and flash wear.

## Phase 2: bridge commit journaling

For raw bridge traffic record the active preset, the parameter writes, the token
write and its time. Parameter writes are tentative; the active preset's token
write commits them. This avoids persisting half-applied state when the app
disconnects mid-edit, the preset switches before the token save, or the bridge
resets during a burst. For the structured API the commit is a successful mutation
plus our own token bump. An internal struct is enough; a mutation/event stream
for a host helper could follow, though it does nothing for stock Device Console
by itself.

## Phase 3: host-side cache helper (optional)

Needed only if Device Console and the ESP32 must swap without either asking for
reset/initialize. The ESP32 can't write
`~/Documents/miniDSP/MiniDSP Device Console/` on the host, so this is a helper on
that machine, or the desktop daemon as the bridge (which already has the token
model and filesystem access, but changes the topology).

Inputs: serial, product, DSP version and per-preset shadow with tokens from
`GET /devices/0/snapshot` (also `/devices/0/tokens` and `/devices/0/config`).
It finds the cache directory by serial/product/dspversion (logic in
`daemon/src/state.rs`), merges only the fields it knows into `setting*.xml`, and
writes atomically by temp file and rename. Trigger after ESP32-side mutations,
after a bridged token commit, or on request.

It must update the XML payload and `<timestamp>` together. Matching only the
timestamp, or only the device token, hides drift and leaves stale preset contents
trusted, which is worse than today's dialog. Product-specific XML differences and
incomplete coverage are the main risks.

Also rejected: emulating readback the hardware doesn't expose, which would invent
state and break the bridge contract.

## Work

Phases 1 and 2 are a moderate extension of existing code; phase 3 is larger and
riskier. Build 1, the parts of 2 it needs, then 3 only if wanted.

- [ ] Commit tokens and refresh the cache on ESP32 preset-content mutations
- [ ] Replace PEQ-only NVS with per-preset `PresetShadowState` plus token
- [ ] Load shadow only after a live-token match
- [ ] Persist on observed bridge token writes
- [ ] Host helper that updates `setting*.xml` atomically
- [ ] Verify Device Console reconnects cleanly after: its own edits through the ESP32, edits through `/devices/0/config`, an ESP32 reboot with unchanged tokens, and a reboot after Device Console changed the device

## Open questions

- Which cache directory rule is safest when several directories partly match serial/product?
- Should the helper rewrite whole `setting*.xml` files or patch only recognized items and filters?
- Persist tentative bridge writes before the token write, or only committed states?
- Does the official app ever save the token to file at a different moment than to the device?
