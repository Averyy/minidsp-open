# Changelog

In the format of [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). A release's notes on the [Releases page](https://github.com/Averyy/minidsp-open/releases) are its section below. Open work is in [PROGRESS.md](PROGRESS.md).

## Unreleased

## [0.3.1] - 2027-01-01

### Fixed

- Board: a 2x4 HD that a computer had used at 192 kHz froze when it was plugged into the board, until its power was cut ([details](docs/bug-usb-clock-freeze.md)).
- Board: its USB port stayed off if an error switched it off while a MiniDSP was being connected. The board now waits for the connection first. If the port stays off for another reason, the board restarts by itself after about a minute.
- Board: after every 16th connection or restart of the MiniDSP, the first playback began about 5 s late ([cause](https://github.com/Averyy/esp-uac2-host/blob/main/docs/bug-usb-address-16.md)).

## [0.3.0] - 2026-12-31

"Board" is the ESP32 firmware, "desktop" the CLI and daemon; other entries apply to both. Only a 2x4 HD has been tried. Support for other models comes from MiniDSP's own files.

### Before you update

- PEQ bands count from the other end, as in minidsp-rs: band 0 of 0.2.x is band 9 on a 2x4 HD. Filters on the device don't move. Check scripts and ezBEQ setups that use only some of the bands.
- Gains, delays and routes are saved with the preset, as in minidsp-rs. `"persist": false` in `POST /devices/{id}/config` keeps them temporary.
- Flex HT and HTx: `routing` is the matrix before the bass management, and `input N gain` and `mute` are the input's share of the bass sum, as in minidsp-rs. The matrix behind it is `bm output-mixer`, also on the DDRC-88BM ([details](docs/ref-compatibility.md#models-with-bass-management)).
- Presets changed with 0.2.1 or older are unknown until they are reset or restored, except on a 2x4 HD. Until then their backup is incomplete.
- Values that silence an output or hang the MiniDSP get 400, such as unstable filters and compressor ratios below 1 ([list](docs/ref-compatibility.md#values-a-minidsp-cant-take)).

### Added

- 48 kHz mode of the 2x4 HD and Flex, with filters.
- Board: BEQ films for every model with filters except the C-DSP 8x12 v2. Models whose inputs have too few filters get them on outputs chosen on `/status` ([details](docs/ref-ezbeq.md#which-channels-get-the-filters)).
- `/play` accepts `levelDbfs`. `POST /devices/{id}/play/stop` fades a sweep out and restores the source.
- `GET /devices/{id}` reports `dsp.sample_rate` and `dsp.max_output_delay_ms`.
- CLI: `peq all import` and `crossover 0 all import` for REW files, and `fir import`, `set` and `clear`.
- `output N crossover 2` and `3`: low pass and high pass of the bass management on the Flex HT, Flex HTx and DDRC-88BM.
- Output delay on the 4x10 HD and 10x10 HD, routing on both and the NanoDigi, crossovers and level meters on the miniSHARC.
- Pages from a Tailscale address (`100.64.0.0/10`) may change settings on a server at another address.
- Desktop: finds a MiniDSP that is plugged in later. One that comes back keeps its number.
- Desktop: advertises `_minidsp._tcp` over mDNS.
- Desktop: a udev rule in the Linux archives, so root isn't needed.
- Board: restarts a MiniDSP that takes no commands, by itself after about 90 s, or at once with `tools/recover-minidsp.sh` or `POST /debug/usb/restart-minidsp` ([details](docs/ref-device-state-recovery.md#a-minidsp-that-takes-no-commands)).
- Board: `uptimeSec` and `lastInvalidSlot` in `GET /firmware`.
- Board: a link from ezBEQ's page to `/status`.
- `tools/flash-esp32.sh` and `tools/flash-esp32-with-site.sh` take the board's password.

### Changed

- `/config`, `POST /devices/{id}` and ezBEQ changes check the whole request before the first write. Mutes and lower volumes go first, unmutes and higher volumes last.
- `/config` errors name the field, such as `outputs.2.peq.4.coeff: device busy`. Impossible values get 400, features the model lacks 501, a second write at the same time 409.
- Changes over HTTP run to the end when the client disconnects.
- 2x4 HD: `GET /config` and backups are complete, whoever changed the presets, because they are read from the device's flash memory ([details](docs/ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset)).
- Other models: `GET /config` marks what the device can't report as `default` after a preset change, reload or reconnect.
- A preset gets a new modification token only when someone relies on the old one, so Device Console no longer asks for a reset after every film ([rules](docs/ref-compatibility.md#modification-tokens)).
- A preset that Device Console initialised counts as defaults.
- Restoring a backup keeps the device muted and compares the result with the device. After a failure it stays muted. On a 2x4 HD only settings that differ are written.
- Restoring a backup of another model or with invalid content gets 400 and an incomplete one 409, instead of 500.
- Measurement mode only switches bypasses. It gets 409 if they aren't known, the mode is already on, or another preset is active.
- A FIR load that fails leaves the device muted.
- An unplugged or silent device gives an error after 10 s. Requests used to hang.
- The bridges answer every request, with `00` for a command that can't be carried out.
- While a program on a bridge writes a preset, FIR filter or firmware, requests that would damage it get 409 ([list](docs/ref-compatibility.md#errors)).
- Models without sources report `NotInstalled`, models without meters no levels.
- A preset change on a 2x4 HD takes about 3 s instead of 5.
- `GET /openapi.json` is the same on both builds and has request bodies and error codes.
- Desktop: errors give the reason instead of `Internal Server Error`.
- Desktop: the daemon waits at most 3 s at its start for a network device that is off.
- Desktop: the daemon stops within 5 s of Ctrl-C or SIGTERM and saves its state. A damaged state file is kept as `shadow-cache.corrupt.json`.
- CLI: a daemon's error is shown instead of trying USB. A wrong `MINIDSP_INDEX` or URL scheme is an error, `probe -o json` prints `[]` when nothing is found, and `server --bind` beats the config file.
- Board: new status, firmware, login and WiFi setup pages. Setup lists the networks, and after a wrong password it is back within a minute and says so.
- Board: ezBEQ 2.13.5.
- Board: remembers the presets of models that can't report them, also after a restart, so their backups are complete too.
- Board: pages and stop answer while a long job or a firmware upload runs. Changes to the MiniDSP get 409 at once meanwhile.
- Board: the TCP bridge serves four clients and keeps quiet ones. It was one client, dropped after 30 quiet seconds.
- Board: an open ezBEQ page follows changes made elsewhere within about 2 s and shows "Device Unreachable" while the MiniDSP is gone. Film titles survive a restart.
- Board: film loads, resets, measurement mode and `/config` start over once when the MiniDSP stops answering.
- Board: 409 means nothing was written. Once something may have been, the answer is 500 or higher.
- Board: an ezBEQ load that fails marks the slot `ERROR`. Input gains set in ezBEQ are saved.
- Board: `/play` answers in about 0.3 s instead of 4 s, and sweeps can be as long as on desktop. The limit was about 21 s.
- Board: `startedAtUs` is when the first sample goes out over USB, exact to about 0.02 ms. It was about 12 ms early.
- Board: `/play` with a sample rate the MiniDSP doesn't have gets 400, during a firmware update 409.
- Board: a restart waits up to 3 minutes for running work.
- Board: WiFi details survive failed connections. After ten minutes offline it restarts, then opens its setup network and keeps trying.
- Board: restarts after 5 minutes if WiFi or the web server can't start.
- Board: a film list update replaces the old one only when it is complete. A failed check is repeated after 5 minutes instead of a day.
- Board: the MiniDSP is usable 10 s after it starts, and 1 s after the board alone restarts. It was 20 s or more.
- Board: answers about three times faster, because WiFi power saving is off, and keeps answering while it sends a large file.
- Board: browsers cache ezBEQ's page and get the film list only when it changed.
- Board: `GET /debug/log` holds about 150 lines instead of 35, with warnings from ESP-IDF and the USB driver.
- Board: `Transfer-Encoding: chunked` gets 411. Bodies that end early and wrong types in `/display` and `/dre` get 400.
- Board: the update page says when a new version was rolled back.
- Board: `/firmware` refuses the `-full.bin` image, which is for USB only.
- Board: takes the name `minidsp-SERIAL` on the network as soon as a MiniDSP appears. It kept `minidsp` until a restart.
- Board: ezBEQ answers 404 instead of 400 for a film that doesn't match the board's film list, and looks for a new list.
- `tools/build-catalogue.py` builds from one upstream commit, replaces its output only when all checks pass, and fails without the optimised profile unless `--allow-authored-fallback` is given.

### Fixed

- Loading a film over another one, or resetting filters, could be up to 35 dB too loud in the bass for 0.2 s (calculated).
- A command that the MiniDSP refused counted as done, and a refused read gave invented values. Both are errors now.
- About 1 in 50 changes in the original ezBEQ failed with error 500, because the status stream made it save its file twice a second. The stream now repeats the state only when it has changed, as in minidsp-rs.
- `/preset/copy` always copied preset 0, so with another preset active it overwrote that one.
- A FIR filter came out wrong when any other request, such as a level reading, reached the MiniDSP while it loaded.
- A preset reset or copy that broke off, or a bridge program that quit while writing a preset, left the MiniDSP silent after its next start, and a half-written preset could be deafening. Both builds now finish the reset or copy by themselves. What a program left half-written doesn't play until it is saved again, restored or reset ([details](docs/ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off)).
- Selecting or resetting a preset while the signal processor stood still, as after such a start, made a thump as loud as the speakers can go, even when muted. The MiniDSP is restarted instead.
- 2x4 HD: a preset with a FIR filter of fewer than 5 taps left the MiniDSP silent at every start. Both builds switch such a filter off ([details](docs/ref-device-state-recovery.md#the-whole-signal-processor-hangs)).
- When someone selected another preset during a write, the rest went into that preset and the request succeeded. It now stops with an error. A preset reset is finished where it began.
- After a restored backup, a 2x4 HD played the values of the preset written last until the next preset change.
- `snapshot learn` stored the active preset's gains and delays for every preset.
- Resetting a preset on a Flex Eight silenced output 2. Reset such a preset again.
- After a rattle session that couldn't end properly, the old source played at the session's volume.
- A mute set while a FIR filter was loading got lost.
- Gains read back up to 0.4 dB too low. Whole and half dB are now exact.
- Mute and volume changes waited up to 5 s during a preset change, or were refused as busy.
- Two volume steps at the same moment counted as one.
- A write at the moment of a preset change could go into the old preset.
- Device Console's writes to linked channels, or to several filters at once, were noted for the first one only.
- Switching a route on over USB failed on a 2x4 HD and dropped the rest of the request.
- `GET /config` showed no inputs and routes for models without input filters.
- Dirac on the Flex HT and HTx with DSP version 115.
- Input meters on the DDRC-24, SHD and Flex Eight Dirac models.
- Older SigmaStudio units: writes had the wrong format. Delays were half as long as asked on the NanoDigi and C-DSP 8x12, and twice as long on a miniSHARC with DSP ID 66, by the sample rates in MiniDSP's files.
- An unplugged MiniDSP gives 503 and a silent one 504, instead of 500.
- A preset the device doesn't have gets 400. It was 500 on desktop and 405 on the board.
- Backups recorded every polarity as normal. Backups and preset copies during measurement mode held every filter as bypassed; they get 409 now.
- Gains, volumes and coefficients that aren't numbers are refused.
- A FIR filter uploaded through a bridge didn't make the preset's backup count as outdated.
- A firmware update through a bridge was given up when the MiniDSP took more than 5 s (board) or 10 s (desktop) for an answer, and other commands got between its packets. A DSP firmware ended with an error although the MiniDSP had taken it (by Device Console's code). Tried on a 2x4 HD: USB firmware 1.86 through the board.
- Desktop: a command within 4 s of a 2x4 HD's start froze it until its power was cut. The server now waits 10 s.
- Desktop: a preset changed on the device and back went unnoticed, and `GET /config` showed settings the device had lost.
- Desktop: a MiniDSP that came back with another firmware, such as the 48 kHz one, was treated as before until the server was restarted.
- Windows: a packet that the MiniDSP took more than a second for could reach it twice, which damages a FIR filter, preset or firmware (by hidapi's code).
- Desktop: a level reading of more than 750 ms caused a reconnect, after which routes, mutes and gains were forgotten.
- Desktop: resets and restores over a network connection waited 12 s per preset.
- Desktop: one silent device held up the others.
- Desktop: with two 2x4 HDs, one that timed out couldn't be reopened, and a reconnect could pick the other one.
- Desktop: what was stored about a preset was used unchecked when the MiniDSP didn't answer at first.
- Desktop: an error reply could pass for a device's identity or a successful preset copy.
- Desktop: playback that lost its audio output never ended.
- Desktop: imports from Device Console's files lacked polarity, FIR filters and most of each crossover.
- Desktop: the bridge's acknowledgement for requests padded to 64 bytes wasn't one that MiniDSP's software accepts.
- CLI: `--url` and `--daemon-url` to a port that doesn't speak HTTP waited forever.
- Board: could lose its WiFi for good, because its signal was unusable at the highest transmit power. It uses 18 instead of 20 dBm, and less if the router doesn't hear it ([details](docs/ref-esp32-boot.md#transmit-power)).
- Board: status and level messages over the WebSocket said `device busy` whenever something else was reading the MiniDSP at that moment. They now wait for it, up to 1 s.
- Board: a MiniDSP that couldn't be read when it was plugged in or started stayed unusable until the board was restarted. The board now switches its USB port off and on, and keeps trying.
- Board: USB transfers got lost, about once in 25 to 60 restores, and the MiniDSP seemed to stop answering ([details](docs/bug-usb-hid-write-stall.md)).
- Board: very rare restarts, from locks and counters in external memory ([details](docs/bug-psram-atomics.md)).
- Board: rare restarts when `/play` or the rattle finder started, from a compiler bug ([details](docs/bug-stack-realignment.md)).
- Board: a command that the MiniDSP doesn't know cost a USB reset.
- Board: its bridge, discovery and search for a MiniDSP could stop until a restart.
- Board: could run out of memory for USB when page loads, update checks and playback came together.
- Board: stayed busy for good when closing USB audio hung.
- Board: after about 1 in 500 sweeps it switched the USB port off and on for nothing, and the MiniDSP was gone for 2 s.
- Board: requests in the first second after a start got 404 or 405, or crashed it.
- Board: while it downloaded films, other requests could wait for seconds, and one with a body, such as a backup, could fail with `failed to read request body`.
- Board: deeply nested JSON crashed it. More than 16 levels get 400.
- Board: a few bridge clients and browser tabs could keep everyone else out.
- Board: ignored `Connection: close`, so some clients waited forever.
- Board: one corrupt frame ended the bridge for that client.
- Board: `GET /config` gave a FIR filter's capacity as `active_taps` and sent the command that starts a FIR upload.
- Board: a reset sent through the bridge made it switch the USB port off and on.
- Board: a restart during measurement mode left every filter bypassed, and ending the mode could overwrite filters with flat ones.
- Board: `GET /devices/0/tokens` returned 16 bytes instead of four tokens.
- Board: `POST /debug/usb/reset-bus` without a MiniDSP blocked the web server for up to a minute.
- Board: backups were dated 1970.

## [0.2.1] - 2026-11-01

### Fixed

- Board: checking for and installing GitHub releases failed ("Out of buffer"). A board on 0.2.0 needs one upload through `/update` or `tools/ota-push.sh`.
- The x86_64 Linux build needed glibc 2.43. It needs 2.34 again.

## [0.2.0] - 2026-10-31

First public release.

### Added

- Rattle finder: labelled tones at several volumes, from the CLI, HTTP or the board's status page.
- Optional maximum volume: `GET` and `POST /settings`, `/status` or `max_volume_db`. The MiniDSP's knob and remote bypass it.
- `readback` in `GET /config`: where each value comes from.
- `POST /devices/{id}/config/restore-mutes`: restores output mutes only while `readback.snapshot_token` still matches.
- `GET /devices/{id}/play`: how a playback ended.
- `GET /llms.txt`: API reference for LLMs.
- Board: firmware updates over WiFi with two slots and rollback, `/firmware`, `/update` and a daily release check.
- Board: optional password for pages, API, uploads and WebSockets. It stops the TCP bridge and UDP discovery. Holding BOOT for ten seconds clears it and the WiFi details.
- Board: memory and task diagnostics.
- Live validation suite with destructive checks.
- Release archives for Linux, macOS and Windows.

### Changed

- Board: ESP-IDF 6.0.3 and a new partition table with two 3 MB firmware slots. Older boards need one USB flash.
- Board: the USB audio driver comes from the ESP component registry (`averyy/usb_host_uac2`).
- Board: a restore that loses the MiniDSP goes on with the preset that failed.
- Board: a USB write that never completes leads to a USB reset instead of a hanging board. `POST /debug/usb/reset-bus` does the same on demand.
- Board: ezBEQ 2.12.4 with custom uploads, filter authors, new titles and slot titles.
- Board: films come as ready-made 96 kHz filters, with a check of the sample rate.
- Board: request headers up to 1024 bytes instead of 512.
- Board: the heap line no longer pushes everything else out of `GET /debug/log`.
- Sweeps fade in over at least one cycle of the start frequency.

### Fixed

- Board: a 2x4 HD could stay silent after the board reset during playback. The board now restarts the MiniDSP at its next start.
- Board: a USB call that never returned hung it. A supervisor restarts it now.
- Board: a restore, measurement mode or playback could use up its internal memory.
- Board: an open ezBEQ page made it restart every few seconds.
- Board: opening it by its `.local` name took 5 s on macOS.
- Board: the bridge answered with errors during a preset change.
- Board: ezBEQ showed the slot it had activated last instead of the active preset.
- Board: playback cut off the end of a sweep.
- Board: `tools/ota-push.sh` misjudged uploads whose answer got lost.
- Board: catalogue updates left stale files behind. They can now resume.
- Desktop: rebooting or resetting a MiniDSP behind a board's bridge reported failure.
- Desktop: mDNS advertised a daemon bound to loopback.
- Desktop: refuses ambiguous audio outputs before it changes source and volume.
- Playback and rattle report failures and leave the device usable.
- Sweeps without a burst at the start, step errors or silent narrow bands.
- Bridge: frames split over several reads, padding, and oversized input.
- CLI, config file and HTTP details that differed from minidsp-rs.

### Security

- Browser requests that change something, and WebSockets, need a local or configured Origin. Unlike in minidsp-rs, an unset `cors_origin` allows no others. Clients without an Origin aren't affected.
- Board: WiFi details can only be changed in setup mode. Uploads and other catalogue sources are off there.

## Before 0.2.0

Development milestones, not released.

- 2026-04-16: backups and restores, preset resets, the live validation suite, an Apple TV experiment.
- 2026-04-14: sweeps and `/sync`, discovery beacons, bass management routes, the board's status light.
- 2026-04-07: protocol and device tables, CLI, HTTP and WebSocket API, TCP bridge, the board's firmware with WiFi setup and ezBEQ.

[0.3.1]: https://github.com/Averyy/minidsp-open/releases/tag/v0.3.1
[0.3.0]: https://github.com/Averyy/minidsp-open/releases/tag/v0.3.0
[0.2.1]: https://github.com/Averyy/minidsp-open/releases/tag/v0.2.1
[0.2.0]: https://github.com/Averyy/minidsp-open/releases/tag/v0.2.0
