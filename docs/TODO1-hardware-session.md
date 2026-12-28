# First hardware session

The review after v0.2.1 changed how the program writes to the MiniDSP, recovers
from USB trouble and serves its pages. All of it is tested against simulated
devices only. This is the plan for trying it on real ones, in order:

1. MiniDSP on the computer: reads, then writes, then long restores.
2. MiniDSP on the ESP32 board, with the released USB driver.
3. Recovery from USB trouble, on the board.
4. Sound.
5. The board again, with the updated USB driver.
6. DSP firmware 2.0, still at 96 kHz, and Device Console.
7. Optional: the 48 kHz mode.
8. Merge and release.

The computer comes first because nothing has to be flashed, and a fault there can
only be in this program or the MiniDSP.

Rules for the whole session:

- Ask the MiniDSP's owner before the first write, before every flash and before any sound.
- One program at a time uses the MiniDSP. Close Device Console and stop the server before another one takes over.
- Stop at the first result that doesn't match and keep the log (`GET /debug/log` on the board, `--log FILE` on desktop).

## Before anything else

- [ ] Leave the MiniDSP unplugged and copy two folders on the computer it was last tuned from: `Documents/miniDSP`, where Device Console keeps each preset as `setting*.xml`, and `~/.config/minidsp-open`, where this program keeps the presets it wrote. Then nothing later in the session can overwrite the only copy.
- [ ] Don't connect the unit to Device Console 1.2.5 (November 2026) or newer until step 6. It can require a firmware update before it opens the unit, and SHARC DSP firmware 2.0 has never been tested with this program. Its "Convert to 48kHz" button also erases all presets.
- [ ] Don't use measurement mode on a tuned unit with v0.2.1 or older firmware. Leaving it could write filters the board had only guessed.
- [ ] Turn the amplifiers off, or the volume to -60 dB, until the sound checks.

## 1. Desktop, MiniDSP on the computer's USB

Reads:

- [ ] Write down what `minidsp debug id` prints: hardware ID, firmware, DSP version and serial. A 2x4 HD should be `hw_id=10` and `dsp=100`.
- [ ] Take the backup: with `minidsp server` running, `minidsp snapshot export <file>`. It only reads. If it reports the snapshot as incomplete, it names what is missing: the 2x4 HD can't report mutes and routes, so those must come from the two folders above, and only count if nothing else has changed the presets since. Without a complete snapshot, write mutes and routes down from `setting*.xml`, export again with `--allow-partial`, and let the owner decide whether to go on: such a file can't be imported.
- [ ] `minidsp probe` and `minidsp` show the right model, serial, source, volume and preset.
- [ ] `ioreg -p IOUSB -l -w0` on macOS: does the 2x4 HD list a USB serial number? We assume it doesn't and check the device's own serial after a reconnect.
- [ ] With two 2x4 HDs: unplug one during use, then the other. Each comes back as itself, by serial.
- [ ] Run `minidsp server` with `RUST_LOG=debug` and the ezBEQ levels open for ten minutes, without touching anything. `readback.snapshot_token` in `GET /config` stays the same and the log shows no "meter read failed". If it does, this device still sends level data we can't read, and each one costs a reconnect.
- [ ] Start `minidsp server`, then unplug and replug. The device comes back under the same number within a few seconds.

Writes:

- [ ] Mute one output and unmute it again with `minidsp output 0 mute on` and `off`. Both succeed. The program checks the written value (1 muted, 2 not) after each. If unmuting fails with "did not persist", the 2x4 HD reports both states as 1, as it does for routes, and that check has to go too.
- [ ] Switch a route on and off with `POST /config`. Both answer 200, `GET /config` shows the new state, and it is audible once the sound checks start. This failed on 0.2.0 and 0.2.1.
- [ ] Write gain, mute, delay, polarity, routes and a filter with `"persist": true`. Change preset and back, then cut the power for ten seconds. Each value the device can report reads back as written.
- [ ] Change the preset on the remote and back within five seconds. `GET /config` marks routes and mutes `default` afterwards. If it doesn't, the remote's change isn't announced over USB and we need another way to see it.
- [ ] Mute with the CLI during a preset change. It answers without waiting for the change to finish.
- [ ] Change the preset on the remote during a snapshot import. The import fails, names the preset, and leaves the device muted. A second import succeeds.
- [ ] `minidsp snapshot export`, change something, `snapshot import`, export again. The two exports match apart from the time. Then the same with one output inverted.
- [ ] 50 preset changes in a row, with the time each takes.
- [ ] Load an FIR filter, and interrupt one halfway. The device stays muted and says why.
- [ ] Import the backup, and compare a new export with it.

Long restores, only with a complete backup:

- [ ] Import the same snapshot about 170 times over direct USB, amplifiers off, and log how many writes stall. The ESP32 stalled twice in about 115 restores; at that rate, 170 clean ones would happen by chance only about 5% of the time. Every restore writes all four presets to flash. The result decides where to look next ([bug notes](bug-usb-hid-write-stall.md#next-steps)).

Do the desktop half of step 4 before the MiniDSP moves to the board.

## 2. ESP32 board

The MiniDSP goes into the board's USB host port. The board's other USB port goes to
the computer, for flashing and the log.

Flash with `tools/flash-esp32.sh`, which uses the released driver (0.2.0), or push
over WiFi if the board already runs 0.2.x. The access point and page checks need a
phone.

- [ ] Cold start with and without the MiniDSP attached. `/status` loads in both cases.
- [ ] `/debug/info`: note free internal RAM and every task's unused stack after start, a full catalogue load, a snapshot export, learn and restore, a `/play`, and an update check. The web server's stack was halved to make room for a worker (`http_work`), so this is the number to watch.
- [ ] Setup: clear the WiFi settings, join `miniDSP-Open-…` from an iPhone and an Android phone. The page opens by itself, lists the networks, and a wrong password leads back to it with the list still there.
- [ ] Switch the router off for 15 minutes with the board running, then on. The board rejoins without help.
- [ ] Repeat the write checks from step 1 against the board.
- [ ] Measurement mode on and off, with filters made in Device Console. Nothing changes in the filters.
- [ ] Measurement mode on, then restart the board. Ending the mode puts the bypass switches back.
- [ ] Load, swap and clear BEQ filters on all four slots from two phones at once, with Levels open.
- [ ] `/status`, `/firmware` and the ezBEQ page keep loading while a snapshot restore runs. Volume and other changes get 409 at once, because the restore holds the MiniDSP muted.
- [ ] Close and reopen the ezBEQ page while a filter loads. It connects at once.
- [ ] Install an update and start a snapshot restore right after it. The board restarts only after the restore has finished.
- [ ] One browser tab that stays open across a preset change, a 409 and a snapshot keeps working. Those answers come from the worker now, not the web server's own task.
- [ ] Copy, reset and reset-all presets. The slots on the ezBEQ page follow.
- [ ] Update over WiFi, then install a build that is meant to fail. `/update` says that the new version was rolled back.

## 3. Recovery

- [ ] `POST /debug/usb/reset-bus` and `POST /debug/usb/stall` with audio open but silent, then during a quiet signal. The MiniDSP comes back by itself.
- [ ] Unplug the MiniDSP during a rattle session at low volume. After replugging, volume and source are the old ones.
- [ ] Retries after a stall, with every ezBEQ page closed, because the board's own status reads count too. Before each request send `POST /debug/usb/stall {"afterCommands": 15}` and start within a few seconds: load a BEQ filter, clear it, reset a preset, enter and end measurement mode, `/config` with filters, and reset all presets last. Each takes about a minute and answers 200, and the filters are right.
- [ ] The same with `/config` that has filters but no preset, switching the preset on the remote while the MiniDSP is away. It answers 500 and the other preset is untouched. Then with a volume and filters, turning the device down on the remote during the wait: it stays down.
- [ ] Import the snapshot again, because the resets replaced whole presets.
- [ ] Unplug it during a snapshot restore. The device stays muted, and a second restore finishes.

## 4. Sound

Set the volume first and start low.

- [ ] A sweep at `"levelDbfs": -20`, stopped halfway with `/play/stop`. It fades out without a click and the source returns. Then a stop sent while `/play` is still preparing: no sound at all.
- [ ] Ten full sweeps on the ESP32 with a page loading over WiFi. A gap in the stream now fails the run instead of being ignored, so watch for good runs that fail.
- [ ] Invert one output and play the same signal through two. They cancel. Do it from the desktop and from the ESP32, which used to send a different command.
- [ ] The checks in [TODO1-esp32-usb-audio.md](TODO1-esp32-usb-audio.md).

## 5. The updated USB driver

The driver's December changes are tested against a simulated USB bus only and
aren't released. If something fails here that passed in steps 2 to 4, the driver is
the cause.

- [ ] Flash the same firmware with the local driver: `ESP_UAC2_HOST_PATH="$HOME/code/esp-uac2-host/components/usb_host_uac2" tools/flash-esp32.sh`
- [ ] Repeat a sweep, the 50 short `/play` runs, the ten quick replugs and one unplug during playback.
- [ ] The driver's own hardware run, as listed in its `PROGRESS.md`.
- [ ] If all of it passes: release the driver, move the pin in `app-esp32`, and flash that build once more.

## 6. DSP firmware 2.0, still at 96 kHz

Device Console 1.2.5 brings SHARC DSP firmware 2.0 for the 2x4 HD, DDRC-24, Flex and
Flex DL. MiniDSP doesn't say whether it changes anything for a unit that stays at
96 kHz, and other owners will be running it. MiniDSP's manual describes no way back
to older DSP firmware, so finish steps 1 to 5 first.

- [ ] With a complete backup at hand, connect the unit to the current Device Console and accept the update. Don't convert it to 48 kHz.
- [ ] `minidsp debug id`: write down the new firmware numbers. `hw_id` and `dsp` should still be 10 and 100.
- [ ] Repeat the reads and the first two writes of step 1, one snapshot import, a BEQ load and a sweep.
- [ ] Every Device Console screen through the desktop bridge, then the ESP32 bridge. A command that can't be carried out now gets the error byte `00` instead of silence. See how Device Console shows that, for example during a snapshot.

## 7. Optional: the 48 kHz mode

Not needed for ezBEQ. Worst error between 10 and 200 Hz from rounding filter values
to 32 bits, calculated over 1,688 catalogue titles, not measured:

| Filter values | Typical title | Titles off by more than 1 dB |
|---|---|---|
| 96 kHz, standard | 0.96 dB | 47% |
| 96 kHz, corrected (what the board uses when the catalogue has them) | 0.23 dB | 3.9% |
| 48 kHz, standard | 0.22 dB | 1.5% |

It helps with narrow filters of your own below about 30 Hz, which don't get that
correction. Switching erases all presets, in both directions, and filters have to be
made again for the new rate.

This program can't load filters into a unit in that mode yet. Support needs:

- [ ] The unit's new hardware ID and DSP version, from `minidsp debug id` after converting.
- [ ] The address table for that DSP version, from the current Device Console bundle.
- [ ] A device profile at 48 kHz.
- [ ] 48 kHz filter values in the board's catalogue, which holds 96 kHz ones only. The BEQ catalogue publishes a corrected set for 48 kHz too, but the bundle already uses 7.1 of its 8 MB.

## 8. Afterwards

- [ ] Put the owner's settings back: import the backup from step 1 and check mutes, routes, source and volume by hand.
- [ ] Record the results in [PROGRESS.md](../PROGRESS.md), and turn each failure into an open item or a fix.
- [ ] Merge and release as described in [next steps](TODO1-next-steps.md).

The checks this session leaves over are under
[manual hardware checks](ref-live-validation.md#manual-hardware-checks).
