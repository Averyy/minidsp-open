# Device state recovery

Two ways to get a MiniDSP back to a known state:

- **Snapshots:** export every preset and the master settings to a file, and
  restore it later.
- **Reset to defaults:** rebuild presets from MiniDSP's own default images.

## Snapshots

A snapshot is made by the controller. The hardware can't export a complete
preset itself, so minidsp-open combines what it can read with what it knows.

The format is `DeviceSnapshot` in
[protocol/src/snapshot.rs](../protocol/src/snapshot.rs), `formatVersion` 1. Both
builds use the same capture, validation and restore plan.

Each preset has a `slot`, `token`, `complete`, `provenance`, `completeness`,
`shadow` and `firBlocks`. The file also holds the device identity, the master
settings and notes.

### Where a preset's contents come from

In order of trust:

1. What this controller wrote, or read where reads are reliable.
2. Device Console's own `setting*.xml` file on the same computer, if its token
   matches the device's (desktop only). Crossovers, polarity and FIR filters are
   included.
3. The bundled default image, for a preset whose token is the recovery token.

Export refuses with 409 if any preset is incomplete. A stored preset stays
trusted through preset switches, reloads, resets, reboots and reconnects. A
failed or unacknowledged write, a preset copy, a raw flash write outside the
modification tokens, or a restore that fails part way ends that trust.
`snapshot learn` reads the device; a result it can't trust, such as mutes and
routing on the 2x4 HD and Flex, is kept as an untrusted copy and never replaces a
trusted preset.

### What a restore does

1. Check the file against the device: same serial number, model and DSP, a known
   format, every value in range. A bad file gets 400 and an incomplete one 409,
   with nothing written.
2. Mute the device. It stays muted until the end.
3. Write every preset in full, saved to flash, channel mutes last, then its token.
4. Select the preset that was active and restore source, volume and Dirac.
5. Read back and compare the active preset, source, volume, mute, Dirac and every
   token. On models that report parameters reliably, also compare the active
   preset's values. The 2x4 HD and Flex don't, so there the acknowledged writes
   are the only evidence.
6. Unmute, unless the snapshot was taken muted.

If a step fails, the device stays muted and the error says so. On the ESP32, a
restore that loses the MiniDSP to a stalled HID write resumes once from the
preset that failed (see [the stall bug](bug-usb-hid-write-stall.md)).

### Surfaces

Desktop CLI:

- `minidsp snapshot export <file>`
- `minidsp snapshot import <file>`

Desktop daemon HTTP:

- `GET /devices/{id}/snapshot`
- `POST /devices/{id}/snapshot`
- `POST /devices/{id}/snapshot/learn`

ESP32 HTTP:

- `GET /devices/0/snapshot`
- `POST /devices/0/snapshot`
- `POST /devices/0/snapshot/learn`

### Verified, and not

Export, restore and `snapshot learn` round trips passed on a 2x4 HD in 2026-04
over desktop USB, the desktop daemon and the ESP32. The restore described above
is newer and has only run against a simulated device. No other model has been
tried. The destructive test suite is described in
[ref-live-validation.md](ref-live-validation.md).

## Reset to defaults

Resets and recovers presets without Device Console.

### Where the defaults come from

`protocol/build.rs` turns
`protocol/assets/audio_firmware/{dsp}/DSP_default_parameters.xml`
([README](../protocol/assets/audio_firmware/README.md)) into compact default
images that both builds embed. Nothing is read from disk at run time. DSP 100,
101, 105, 110, 111, 113 and 115 are covered, including the Dirac block where
there is one. The older units under `third_party/legacy-configs/` aren't.

### Routes

- `POST /devices/{id}/preset/reset`: the active preset
- `POST /devices/{id}/preset/{preset}/reset`: one preset
- `POST /devices/{id}/preset/reset-all`: every preset
- `POST /devices/{id}/reboot`
- `GET /devices/{id}/tokens`: modification tokens at `0xFFC8`
- `GET /devices/{id}/verify-program`: check status at `0xFFA3`

### What the device is told

To reset one preset:

1. switch to the target preset without reset when needed
2. write preset-values flash block
3. write preset-bypass flash block
4. verify the post-write status byte at `0xFFA3`
5. write/update the preset modification token
6. reload the same preset slot

To reset all presets:

1. switches to preset `1`
2. rebuilds preset `1` from defaults
3. writes the recovery token for preset `1`
4. reloads preset `1`
5. copies preset `1` to the remaining slots
6. overwrites all preset tokens with `0xFEEF8FCF`
7. reboots the device

### Verified, and not

All four operations passed on a 2x4 HD in 2026-04, from the desktop daemon and
the ESP32, and Device Console's own reset passed through the ESP32's TCP bridge.
Only DSP 100 has been tested on hardware.
