# First hardware session

The review after v0.2.1 changed how the program writes to the MiniDSP, recovers
from USB trouble and serves its pages. All of it is tested against simulated
devices only. This is the order to try it on real ones: reads first, then writes
that are easy to undo, then recovery, then sound.

Stop at the first result that doesn't match and keep the log (`GET /debug/log` on
the board, `--log FILE` on desktop).

## Before anything else

- [ ] Save the MiniDSP's configuration with Device Console. A snapshot from this program isn't a substitute until the round trip below has passed.
- [ ] Don't use measurement mode on a tuned unit with v0.2.1 or older firmware. Leaving it could write filters the board had only guessed.
- [ ] Turn the amplifiers off, or the volume to -60 dB, until the sound checks.

## 1. Desktop, MiniDSP on the computer's USB

Reads:

- [ ] `minidsp probe` and `minidsp` show the right model, serial, source, volume and preset.
- [ ] `ioreg -p IOUSB -l -w0` on macOS: does the 2x4 HD list a USB serial number? We assume it doesn't and check the device's own serial after a reconnect.
- [ ] Mute one output and unmute it again with `minidsp output 0 mute on` and `off`. Both succeed. The program checks the written value (1 muted, 2 not) after each. If unmuting fails with "did not persist", the 2x4 HD reports both states as 1, as it does for routes, and that check has to go too.
- [ ] With two 2x4 HDs: unplug one during use, then the other. Each comes back as itself, by serial.
- [ ] Run `minidsp server` with `RUST_LOG=debug` and the ezBEQ levels open for ten minutes, without touching anything. `readback.snapshot_token` in `GET /config` stays the same and the log shows no "meter read failed". If it does, this device still sends level data we can't read, and each one costs a reconnect.
- [ ] Start `minidsp server`, then unplug and replug. The device comes back under the same number within a few seconds.

Writes:

- [ ] Switch a route on and off with `POST /config`. Both answer 200, `GET /config` shows the new state, and it is audible once the sound checks start. This failed on 0.2.0 and 0.2.1.
- [ ] Write gain, mute, delay, polarity, routes and a filter with `"persist": true`. Change preset and back, then cut the power for ten seconds. Each value the device can report reads back as written.
- [ ] Change the preset on the remote and back within five seconds. `GET /config` marks routes and mutes `default` afterwards. If it doesn't, the remote's change isn't announced over USB and we need another way to see it.
- [ ] Mute with the CLI during a preset change. It answers without waiting for the change to finish.
- [ ] Change the preset on the remote during a snapshot import. The import fails, names the preset, and leaves the device muted. A second import succeeds.
- [ ] `minidsp snapshot export`, change something, `snapshot import`, export again. The two exports match apart from the time. Then the same with one output inverted.
- [ ] 50 preset changes in a row, with the time each takes.
- [ ] Load an FIR filter, and interrupt one halfway. The device stays muted and says why.

## 2. ESP32 board

Flash over USB with `tools/flash-esp32.sh`, or push over WiFi if the board already
runs 0.2.x. The access point and page checks need a phone.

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
- [ ] Invert one output and play the same signal through two. They cancel.
- [ ] The checks in [TODO1-esp32-usb-audio.md](TODO1-esp32-usb-audio.md).

## 5. Device Console

- [ ] Every screen through the desktop bridge, then the ESP32 bridge. A command that can't be carried out now gets the error byte `00` instead of silence. See how Device Console shows that, for example during a snapshot.

The rest is under
[manual hardware checks](ref-live-validation.md#manual-hardware-checks).
