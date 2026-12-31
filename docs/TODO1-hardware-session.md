# Hardware checks that are left

The first hardware session ran from 28 to 30 December 2026 with a 2x4 HD (DSP firmware
2.0, XMOS firmware 1.85 and at the end 1.86) on the ESP32 board, two speakers and a
measurement microphone. [PROGRESS.md](../PROGRESS.md#checked-on-a-2x4-hd) lists what
passed. What is left needs a cable moved, a phone, the remote, a second MiniDSP or
Device Console.

Rules:

- Ask the MiniDSP's owner before the first write, before every flash and before any sound.
- One program at a time uses the MiniDSP. Close Device Console and stop the server before another one takes over.
- Stop at the first result that doesn't match and keep the log (`GET /debug/log` on the board, `--log FILE` on desktop).

## Before anything else

- [ ] Take a backup: `minidsp snapshot export <file>` or `GET /devices/0/snapshot` on the board. A 2x4 HD's is always complete. If another model's is refused as incomplete, export it on the computer the unit was tuned on: `minidsp` also uses [Device Console's own files](ref-device-state-recovery.md#where-a-presets-contents-come-from) there.
- [ ] Device Console 1.2.5 (November 2026) and newer open a 2x4 HD only with XMOS firmware 1.86, and install it otherwise ([afterwards the MiniDSP may need its power cut](ref-device-state-recovery.md#after-an-update-of-its-usb-firmware)). Their "Convert to 48kHz" button erases all presets.
- [ ] Turn the amplifiers off before Device Console 1.2.4 or older opens the unit. It could set the volume to 0 dB when it starts a session, which 1.2.5 fixed.
- [ ] Turn the amplifiers off, or the volume to -60 dB, for everything that isn't a sound check.

## 1. MiniDSP on a computer's USB

The desktop program was tested against the MiniDSP through the board's TCP bridge, so
its commands are proven. Its own USB connection isn't.

- [ ] `minidsp probe`, `minidsp debug id` and `minidsp` show the right model, serial, firmware, source, volume and preset. A 2x4 HD is `hw_id=10` and `dsp=100`.
- [ ] The [direct USB round trip](ref-live-validation.md#direct-usb-separate-required), ten times.
- [ ] The validation suite against the daemon with `--destructive-profile full`, so that playback runs too.
- [ ] Unplug and replug with `minidsp server` running. The device comes back under the same number within a few seconds.
- [ ] Ten minutes with `RUST_LOG=debug` and the ezBEQ levels open, without touching anything. `readback.snapshot_token` in `GET /config` stays the same and the log shows no "meter read failed".
- [ ] `ioreg -p IOUSB -l -w0` on macOS: does the 2x4 HD list a USB serial number? We assume it doesn't and check the device's own serial after a reconnect.
- [ ] With two 2x4 HDs: unplug one during use, then the other. Each comes back as itself, by serial.

## 2. The board, with someone next to it

- [ ] Clear the WiFi settings and join `miniDSP-Open-…` from an iPhone and an Android phone. The page opens by itself, lists the networks, and a wrong password leads back to it with the list still there.
- [ ] Switch the router off for 15 minutes with the board running, then on. The board rejoins without help.
- [ ] Start the board without a MiniDSP, open `/status`, then plug the MiniDSP in. It is found within a few seconds.
- [ ] Write gain, mute, delay, polarity, routes and a filter, then cut the MiniDSP's power for ten seconds. Everything it can report reads back as written.
- [ ] Cut the MiniDSP's power during a snapshot restore. It stays muted, and a second restore finishes.
- [ ] Cut the MiniDSP's power about 2 s into `POST /devices/0/preset/2/reset`, and then in the middle of `/preset/copy`. After the start it plays again [without help](ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off), and only the presets that were being written are unknown. The reset passed with the board's power cut instead; the copy can't be interrupted by software.
- [ ] Cut the power of both during a quiet `/play`. After the start the MiniDSP plays again without help.
- [ ] Unplug the MiniDSP during a rattle session at low volume. After replugging, volume and source are the old ones.

With the MiniDSP's remote:

- [ ] Change the preset and back within five seconds. `readback.snapshot_token` in `GET /config` is a different one afterwards. If it isn't, the remote's change isn't announced over USB and we need another way to see it.
- [ ] Change the preset during a snapshot restore. The restore fails, names the preset, and leaves the device muted. A second one succeeds.
- [ ] Send `POST /debug/usb/stall {"afterCommands": 15}`, then a `/config` with a volume and filters, and turn the volume down on the remote while the MiniDSP is away. It stays down.

## 3. Device Console

With a complete backup at hand, and with the current version of the app:

- [ ] Every screen through the desktop bridge, then the ESP32 bridge. A command that can't be carried out now gets the error byte `00` instead of silence. See how Device Console shows that, for example during a snapshot.
- [ ] The [preset tokens](TODO2-token-sync.md).
- [ ] Measurement mode on and off with filters made in Device Console. Nothing changes in the filters.

## 4. Optional: the 48 kHz mode

Device Console 1.2.5 can convert a 2x4 HD or Flex to 48 kHz. That and the way back
erase all presets, and the filters have to be made again for the new rate. minidsp-open
knows such a unit (DSP version 99) from MiniDSP's files; it hasn't seen one.

It isn't needed for ezBEQ. Worst error between 10 and 200 Hz from rounding filter values
to 32 bits, calculated over 1,688 catalogue titles, not measured:

| Filter values | Typical title | Titles off by more than 1 dB |
|---|---|---|
| 96 kHz, standard | 0.96 dB | 47% |
| 96 kHz, corrected (what the board uses when the catalogue has them) | 0.23 dB | 3.9% |
| 48 kHz, standard | 0.22 dB | 1.5% |

It helps with narrow filters of your own below about 30 Hz, which don't get that
correction.

- [ ] After converting, `minidsp probe` says `2x4HD (48kHz)` and `dsp_version: 99`.
- [ ] Load a film on the board and compare it with a measurement. The board converts the filters to 48 kHz itself.
- [ ] Delays up to 160 ms, a snapshot and its restore, and a preset reset.
- [ ] Convert it back and restore the 96 kHz backup.

## Afterwards

- [ ] Put the owner's settings back: import the backup and check mutes, routes, source and volume.
- [ ] Record the results in [PROGRESS.md](../PROGRESS.md), and turn each failure into an open item or a fix.

More checks, for other models and for Device Console, are under
[manual hardware checks](ref-live-validation.md#manual-hardware-checks).
