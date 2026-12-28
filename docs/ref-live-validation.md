# Live Validation Harness

[`tools/run-live-validation.py`](../tools/run-live-validation.py) is the shared
entry point for desktop-daemon and ESP32 compatibility and destructive checks.
Run Python through `uv`.

## Offline

No daemon, LAN target, USB device or audio output is touched:

```bash
uv run --offline --no-project python tools/test-live-validation.py
uv run --offline --no-project python tools/run-live-validation.py --help
uv run --offline --no-project python tools/run-live-validation.py \
  --desktop-url http://example.invalid --esp32-url http://esp32.invalid \
  --destructive-profile full --manual-reconnect --manual-device-console --plan
```

`--plan` (alias `--dry-run`) prints the phases, confirmations and hard stops, then
exits before any target access, build, prompt or artifact write. The unit tests
run against a fake device and don't show that hardware works.

## Before a live run

- The suite expects the current API. Don't run it against v0.2.1 or older:
  its measurement-mode step could leave guessed filters on a tuned unit.
- Back up the MiniDSP's configuration, and turn the amplifiers off or the volume to
  -60 dB ([first session](TODO1-hardware-session.md#before-anything-else)).
- Leave out `--manual-device-console` until the unit may be updated: Device Console
  1.2.5 and newer can require new DSP firmware before it opens a unit.
- Keep the unit idle, stop other clients and close Device Console except at its
  checkpoint. Leave measurement mode first if it is on.
- Clear the ESP32 password. The suite sends no credentials, any `401` is a hard
  stop, and the TCP bridge is off while a password is set.
- Stop at the first result that doesn't match. `--continue-on-fail` runs the
  remaining checks anyway; hard stops override it.

## Runs

```bash
uv run --script tools/run-live-validation.py \
  --desktop-url http://127.0.0.1:5380 --restore-on-exit
```

For the board, use `--esp32-url http://BOARD:5380`. Both URLs can be given for
two separate bench units. Never point both at one MiniDSP, and don't let a
daemon and a direct-USB CLI own its HID interface at once.

Each run starts with static checks (cargo tests, CLI build, and for the board the
firmware and catalogue builds); `--skip-static` leaves them out. Then, per
target:

1. With `--restore-on-exit` (implied by the flags marked below): idle playback,
   strict snapshot and HTTP state captured, device identity matched, the baseline
   imported back and compared, then another model's snapshot must get 400 and an
   incomplete one 409.
2. Full profile only: snapshot concurrency, for export and for restore.
3. HTTP: settings, device list, status (with `dsp`), `/config` (with
   `write_options`), `/openapi.json`, volume, mute, preset, source, gains,
   refused writes, measurement mode, `/sync`, bass management, then with
   `--allow-destructive` a persisted gain over a preset change and preset copy;
   on the board also bad-request answers (400, 404, 413).
4. WebSockets, TCP bridge, then the CLI. A failed TCP error-frame check doesn't
   stop the run.
5. Playback, with `--allow-audio`.
6. Board only: embedded ezBEQ, firmware, updater and hosted bundle. Then
   upstream ezBEQ with `--run-upstream-ezbeq` (runs it through `uvx`).
7. Full profile or `--manual-reconnect`: recovery. Then the Device Console
   checkpoint.
8. Final restore from the baseline, when one was captured.

A run without audio or destructive flags is not read-only: it changes controls
and puts them back. Its gain check restores what `GET /config` reported, which is
a `default` value on a controller that hasn't written or imported that gain;
change preset and back to reload the saved one.

Measurement mode reports SKIP when the server refuses it because it doesn't know
the bypass switches. Refused writes must name the field and leave `GET /config`
unchanged: unknown output, band and preset, a delay over
`dsp.max_output_delay_ms` (400), and route polarity on a model without it (501).

The persisted-gain check writes output 0 0.5 dB quieter with `persist`, changes
preset and back, reads it and writes the old value. The read can come from the
controller's record, so only a power cycle proves the value was stored.

### Desktop daemon

The daemon can reach the MiniDSP through a board's TCP bridge
(`[[static_device]] url = "tcp://BOARD:5333"`, daemon bound to `127.0.0.1`).
Playback then skips after its confirmation, because it needs the MiniDSP's USB
audio on the computer. Don't run the ESP32 lane against that board meanwhile.
`--desktop-cli-transport` changes only the CLI checks, not where the HTTP
snapshot guard reads and writes.

### Direct USB (separate, required)

The daemon lane doesn't prove direct USB. Stop the daemon, close Device Console,
pick one unit with `--device-index` and round-trip with the built CLI:

```bash
target/debug/minidsp --device-index 0 snapshot export /tmp/usb-before.json
target/debug/minidsp --device-index 0 snapshot import /tmp/usb-before.json
target/debug/minidsp --device-index 0 snapshot export /tmp/usb-after.json
```

Use fresh paths. Compare identity, master state, preset payloads, tokens and FIR
blocks; ignore capture time, tool, notes and per-preset provenance. Keep both
files with the run evidence. Never substitute `--daemon-url` or a network
transport here.

## Full destructive profile

```bash
uv run --script tools/run-live-validation.py \
  --desktop-url http://127.0.0.1:5380 \
  --destructive-profile full \
  --manual-reconnect --manual-device-console
```

It implies `--allow-destructive`, `--allow-audio`, `--manual-audio`,
`--require-strict-snapshot` and `--restore-on-exit`.

The baseline must be strictly complete. If the export answers 409 the run stops
with nothing written; see
[device state recovery](ref-device-state-recovery.md). A family without a
truthful strict snapshot (FIR and Dirac state included) can't run this profile.

Snapshot concurrency, during `GET` and then `POST /snapshot`, with same-value
writes:

- Desktop: once a status read returns 409, a master and a `/config` write must
  get 409 too.
- ESP32: 0.5 s after the snapshot starts, a second snapshot request and both
  writes must get 409, and `GET /firmware` 200, all before the snapshot answers.
  A status read may be 200 or 409. An export answered from the board's cache
  before these are sent reports SKIP; the restore still has to pass.

A window that isn't observed fails as unproven.

Audio: every `/play` is preceded by setting and reading back **-35 dB**, and
announced. The passes are sweep, marker, combined, legacy-field rejection, a
`/play/stop` of a sweep at `levelDbfs` -20 (must report `stopped`; needs
`--manual-audio`) and, on the board, the busy guard. Each run must end in the
expected state with no `error`, `sourceRestoreError` or `volumeRestoreError`.
The previous volume returns only once playback is idle. A ceiling below -35 dB,
or a current volume above the ceiling, stops audio; the suite never changes the
ceiling. A stop sent before the sound starts is a
[manual check](TODO1-hardware-session.md#4-sound).

Recovery: baseline restore, then reset of the active preset, of another preset,
reset-all (reboots) and reboot of the MiniDSP. After each, two consecutive status
reads of the same unit within `--reconnect-timeout`, a strict snapshot, and the
baseline restored. After reboot the snapshot must also match before the restore.

Hard stops: baseline export or restore failure, identity mismatch (nothing more
is written to the replacement), unsafe volume, a settings value that can't be
restored, `401`, failed recovery, or failed snapshot concurrency. A restore that
fails partway leaves the MiniDSP muted; see `restore-result.json`.
Cleanup runs after failures and interrupts, not after a killed process or power
loss.

Audio, each reset or reboot, and a physical reconnect need a typed `YES`, or
`--yes-i-know` for an unattended run.

## Settings and volume checks

Volume steps go down 0.5 dB when the current volume is within 0.5 dB of
`maxVolumeDb`, and skip when it is above (knob or IR remote), since the API can't
restore it. With `--allow-destructive` the current settings are POSTed back
unchanged. An above-ceiling rattle request must get 400 without playing; it runs
only with `--allow-audio` and a ceiling at or below -35.5 dB, so a broken
rejection can't play louder than -35 dB.

## Flags and artifacts

| Flag | Effect |
|------|--------|
| `--allow-destructive` | Settings round trip, persisted gain, preset copy, ezBEQ overwrite; implies the snapshot guard |
| `--allow-audio` | Playback. No snapshot guard by itself |
| `--manual-audio` | Audio, three approvals and the `/play/stop` check |
| `--restore-on-exit`, `--require-strict-snapshot` | Snapshot guard without audio, reset or reboot |
| `--snapshot-path PATH` | Extra copy of the new baseline; one target, never overwrites, enables the guard |
| `--manual-reconnect`, `--manual-device-console` | Human checkpoints; enable the guard. Close Device Console before answering |
| `--run-upstream-ezbeq`, `--upstream-ezbeq-port` | Real ezBEQ against the target (port 18080) |
| `--ezbeq-title`, `--ezbeq-slot` | Catalogue entry and slot to load (slot 2) |
| `--skip-static`, `--skip-cli` | Leave those checks out |
| `--device-id`, `--tcp-port`, `--cli-bin`, `--desktop-cli-transport`, `--esp32-cli-transport` | Target selection |
| `--timeout`, `--reconnect-timeout` | Seconds per step (15) and for reconnect or idle (60) |
| `--non-interactive`, `--manual-answers FILE` | No prompts; answers from a file, unanswered ones skip |
| `--ci` (or `CI` set) | Skip every checkpoint, file answers included. Doesn't authorize audio or reboot |
| `--report PATH` | Also write the Markdown report there |
| `--artifacts-dir DIR` | Artifact root (default `.scratch/live-validation-runs`) |

A run with the guard, audio or a checkpoint writes a timestamped folder with
`report.md` and `report.json`; other runs only print, so pass `--report`. Per
target it holds `snapshot-before.json`, `snapshot-after.json`,
`device-before.json`, `device-after.json`, `config-before.json`,
`config-after.json`, `restore-result.json`, `snapshot-busy-get.json`,
`snapshot-busy-post.json`, `snapshot-after-*.json` from recovery and, for the
board, `ezbeq-before.json` and `ezbeq-after.json`. Checkpoint answers go to
`manual-checkpoints.json`.

Answer file (keys start with `desktop` or `esp32`; each needs `status` of
`pass`, `fail` or `skip` and a string `note`):

```json
{
  "desktop.audio-sweep": {"status": "pass", "note": "Clean sweep"},
  "desktop.audio-marker": {"status": "fail", "note": "Audible click"},
  "desktop.audio-combined": {"status": "skip", "note": "Speaker disconnected"},
  "desktop.reconnect": {"status": "pass", "note": "Unplug/replug: 4 seconds"},
  "desktop.device-console": {"status": "pass", "note": "Basic controls work; app closed"}
}
```

A `fail` or malformed answer fails the run. A skip is not approval.

## Hardware status

The ESP32 full profile and the daemon lane last passed on a 2x4 HD with an
earlier version of this suite ([PROGRESS.md](../PROGRESS.md)). The checks as
they are now haven't run on hardware, and fake-device tests don't verify it.

## Manual hardware checks

The first session follows [TODO1-hardware-session.md](TODO1-hardware-session.md);
these are the checks it leaves over. Audio and playback checks are listed in
[TODO1-esp32-usb-audio.md](TODO1-esp32-usb-audio.md).

Suite runs that need the bench:

- [ ] ESP32 lane with `--manual-audio`, `--manual-reconnect` (note the recovery time) and `--manual-device-console`.
- [ ] Desktop daemon lane with the MiniDSP on the computer's USB, so playback runs.
- [ ] The direct-USB round trip above.
- [ ] `--run-upstream-ezbeq`, for the desktop binary swap (`-o jsonline` and the levels WebSocket).

Device Console, through the desktop bridge and then the ESP32 bridge (set
`MINIDSP_DC_HID_LOG` to record, see
[the capture notes](NOTES-device-console-hid-logging.md)):

- [ ] Status, volume, mute, source, preset, routing matrix, PEQ view/edit and compressor view/edit, with no error or wrong state.
- [ ] The same session while HTTP status reads, HTTP writes and a levels WebSocket run against the same target; no crossed replies.

Network discovery:

- [ ] Receive the desktop daemon's beacons on the LAN, both broadcast and multicast `224.0.0.250`, and find it with `minidsp probe --net`.
- [ ] Boot the ESP32 with no MiniDSP attached, decode its beacon and find it with `probe --net`.

2x4 HD:

- [ ] Compressor on loud material with a threshold that triggers it.
- [ ] On the ESP32, `/config` with the minidsp-rs shapes: routing `index`/`mute`/`gain` and flat indexed crossover `coeff` arrays.

Other hardware:

- [ ] Two USB MiniDSPs on one computer: indexing matches between CLI and daemon and survives replugging, `--all-local-devices` writes reach both, and two `[[tcp_server]]` listeners on distinct addresses each serve their own device.
- [ ] Other device/DSP families: staged snapshot, limited destructive and full profile, including FIR/Dirac completeness and reset/reboot.
- [ ] A unit with bass management or routing polarity: those `/config` fields.

## Upstream sources

The desktop compatibility surfaces were compared with these files at the commits
named in [ref-compatibility.md](ref-compatibility.md). Paths are relative to the
[minidsp-rs](https://github.com/mrene/minidsp-rs/tree/8e987f9d16c580482eda1b52692b3238c18d7ab8)
and [ezBEQ](https://github.com/3ll3d00d/ezbeq/tree/bd981bf778f76e5ffc7b0ecbfff94c82c4320321)
trees.

| Surface | minidsp-rs | ezBEQ |
|---------|------------|-------|
| CLI status/probe | `minidsp/src/bin/minidsp/main.rs` L462-L559 | `ezbeq/minidsp.py` L678-L710 |
| CLI selectors | `protocol/src/device/probe.rs` L19-L49; `minidsp/src/transport/hid/discover.rs` L26-L37; `main.rs` L127-L133 | |
| CLI writes/files | `main.rs` L353-L384; `handlers.rs` L240-L243 | `ezbeq/minidsp.py` L1185-L1198; `ezbeq/config.py` L194-L224 |
| HTTP config | `minidsp/src/model.rs` L208-L250, L316-L350; `minidsp/src/biquad.rs` L6-L43 | |
| HTTP status/WS | `daemon/src/http/mod.rs` L131-L250 | `ezbeq/minidsp.py` L1068-L1090 |
| TCP | `minidsp/src/transport/net/codec.rs` L10-L12; `daemon/src/tcp/mod.rs` L143-L177 | |
| UDP | `minidsp/src/transport/net/discovery/mod.rs` L51-L74; `daemon/src/tcp/mod.rs` L98-L127 | |
| TOML | `daemon/src/config.rs` L5-L84 | |

Upstream closes the raw WebSocket on a non-binary message; minidsp-open ignores
text frames there.
