# Playback and rattle finder

The routes that play measurement signals through a MiniDSP's USB audio: `/play`, `/sync` and `/rattle`, with their fields, limits, timing and errors. Read it to write a client that measures. Both servers have the same routes and generate the same signals. minidsp-rs has none of them.

What passed on hardware is in [PROGRESS.md](../PROGRESS.md#checked-on-a-2x4-hd), what is open on the board in [TODO1-esp32-usb-audio.md](TODO1-esp32-usb-audio.md).

## Playing a sweep

`POST /devices/{id}/play` plays, in this order: 2 s of noise at -60 dBFS, a marker, a gap, the sweep, a gap, a marker, silence. Both channels carry the same signal, at the current master volume. The noise is always there: a MiniDSP needs it to lock on to the stream.

The body is optional. Every field has a default, and any other field gets 400, also the older `sweep`, `toneBurst`, `tailToneBurst`, `preambleSec` and `gapSec`.

| Field | Default | Limits and meaning |
|---|---|---|
| `sweepDurationSec` | 5.46 | above 0, at most 600 |
| `sweepStartHz` | 5 | above 0 |
| `sweepEndHz` | 400 | above `sweepStartHz`; at most half the sample rate is played |
| `sweepFadeSec` | 0.02 | 0 to 600: length of the fade-out and shortest fade-in. 0 turns both off |
| `markerBefore`, `markerAfter` | `true` | |
| `markerFrequencyHz` | 80 | above 0 |
| `markerCycles` | 1 | 0 or more, and the marker at most 600 s long. 0 leaves out both markers and their gaps |
| `markerGapMs` | 50 | 0 to 2000 |
| `decaySec` | 2 | 0 to 600: silence at the end |
| `sampleRate` | 48000 | at most 384000. A 2x4 HD takes 44100 and 48000 over USB; the board answers 400 for others |
| `bitDepth` | `"16"` | `"16"` or `"24"`, as strings |
| `levelDbfs` | 0 | 0 or less: peak level of the sweep and the markers, not of the noise. `level_dbfs` works too. Versions up to 0.2.1 answer 400 |

For a sweep without markers, send `{"markerBefore":false,"markerAfter":false}`. `?test=marker` plays one marker and the silence after it, nothing else.

The signal:

- The sweep is logarithmic. If it starts below 10 Hz and ends above, it is linear up to 10 Hz, as in REW. That part takes `a / (a + log2(sweepEndHz / 10))` of the time, with `a = (10 - sweepStartHz) / 10`.
- It ends at its last zero crossing, up to half a cycle early.
- It fades in over at least one cycle of the start frequency, 200 ms at 5 Hz. A 20 ms fade-in there puts a burst at -22 dB (relative to a 50 Hz tone at full scale) into the range from 20 to 120 Hz, which a subwoofer plays as a thump. One cycle brings it to -58 dB.
- Fades lie inside the sweep and don't move any offset. They are raised cosines.
- A marker is a sine that fades out over its last 5 ms.

### Answer

200 means that the sound has started, not that it played to the end:

| Field | Meaning |
|---|---|
| `startedAtUs` | when the first sample goes out, on the clock of [`/sync`](#clock) |
| `toneBurstOffsetSamples`, `sweepOffsetSamples` | start of the first marker and of the sweep, in samples from `startedAtUs` |
| `tailToneBurstOffsetSamples` | start of the second marker; missing without one |
| `totalSamples`, `sampleRate` | |
| `sourceChanged` | whether the source was [switched to USB](#source) |
| `previousSource` | the source before, such as `"Toslink"`; missing if it wasn't changed |

On the board, `startedAtUs` is the moment on the USB cable, exact to about 0.02 ms. On desktop it is when the sound system asks for the first sample. The time the MiniDSP takes comes on top. On a 2x4 HD with the board that is the same in every run, because the board makes the MiniDSP empty its USB buffer first. Without that, 11 of 40 runs sounded 1 ms late; with it, 35 of 35 were exact (2026-12-28, with a microphone).

If there is no real start time, `/play` answers 500 instead of guessing one.

### How it ended

`GET /devices/{id}/play`:

```json
{
  "playing": false,
  "last": {
    "startedAtUs": 123456789,
    "totalSamples": 456000,
    "sampleRate": 48000,
    "state": "completed"
  }
}
```

- `playing` is `true` from the request until everything is finished, including the way back to the old source. It is `true` during a rattle session too.
- `last` is the last run that got 200. A run that never started leaves it as it was.
- `state` is `playing`, `completed`, `stopped` or `failed`.
- `error` comes with `failed`: the MiniDSP was unplugged, the audio driver or the sound system reported an error, or the signal had a gap. The board notices a gap when it ran out of audio or was too busy to send it in time. Repeat the measurement then.
- `sourceRestoreError` says that the old source couldn't be set again. The board does it when the MiniDSP comes back.

Poll until `playing` is `false` and `last.startedAtUs` is that of your run.

### Stopping

`POST /devices/{id}/play/stop` fades out within 30 ms, stops, and sets the old source again. It answers 200 with the body of `GET /play`, or 409 if nothing plays. `last.state` is `stopped` once `playing` is `false`. If the stop arrives before the sound has started, `/play` answers 409 on the board.

## Clock

`POST /sync` with `{"clientTimeUs": 1}` answers `{"clientTimeUs": 1, "serverTimeUs": 2}`. `serverTimeUs` and `startedAtUs` come from the same clock: microseconds since the board started, or on desktop since 1970. To translate between that and your own clock, call it a few times and use the answer with the shortest round trip.

## Rattle finder

`POST /devices/{id}/rattle` plays steady tones, one after another, at one or more volumes. It sets the master volume itself and puts it back afterwards.

| Field | Default | Limits and meaning |
|---|---|---|
| `frequenciesHz` | 20, 25, 31.5, 40, 50, 63, 80, 100, 125, 160, 200 | 1 to 64 tones, each 5 to 2000 Hz and below half the sample rate |
| `startHz`, `endHz`, `count` | none | instead of `frequenciesHz`, all three together: `count` tones (1 to 64) with equal ratios, rounded to 0.1 Hz. Tones that round to the same number get 400. One tone is `startHz` |
| `toneSec` | 4 | 0.5 to 600 |
| `gapSec` | 1 | 0 to 600 |
| `cycles` | 1 | 1 or more |
| `volumesDb` | `[-35]` | -127 to 0 in steps of 0.5, at most the [volume ceiling](ref-compatibility.md#maximum-master-volume) |
| `sampleRate`, `bitDepth` | as in `/play` | |

Unknown fields get 400. A session has at most 4096 steps (tones × volumes × cycles) and one hour, including 250 ms of silence at the start and the last gap.

200 means that the sound has started. The answer has `startedAtUs`, `schedule`, `previousVolumeDb`, `sourceChanged` and, if the source was changed, `previousSource`.

`schedule` has `sampleRate`, `leadInSamples`, `toneSamples`, `gapSamples`, `totalSamples`, `frequenciesHz`, `volumesDb` (sorted, quietest first), `cycles` and `masterVolumeDb`. It doesn't list the steps:

- All tones play at the first volume, then at the next one, then the next cycle begins.
- Step `k`, counted from 0, starts at `leadInSamples + k × (toneSamples + gapSamples)`.
- Offsets count stereo frames, not bytes.
- In Rust, `RattleSchedule::step(k)` and `current_at(sample)` in [`protocol/src/rattle.rs`](../protocol/src/rattle.rs) do this.

The master volume stays at `masterVolumeDb`, the loudest one asked for. Quieter steps are made in the signal, by `10^((volumeDb - masterVolumeDb) / 20)`, so the MiniDSP gets no commands while a session plays. Both channels carry the same sine, at `masterVolumeDb` as loud as a sweep at `levelDbfs` 0. Tones start at phase 0 and fade in and out over two cycles or 100 ms, whichever is longer, but at most half the tone. Gaps are silent.

### Status and stop

`GET /devices/{id}/rattle` answers with `playing` and, if there is something to say, `current` and `last`:

| Part | Fields |
|---|---|
| `current`, only while the session plays | `step` and `cycle` counted from 0, `steps`, `cycles`, `label` (`31.5 Hz @ -40 dB`), `frequencyHz`, `volumeDb`, `phase` (`leadIn`, `tone` or `gap`), `remainingSec` in this phase, `elapsedSec`, `totalSec` |
| `last`, the last session that got 200 | `startedAtUs`, `schedule`, `state` (`playing`, `completed`, `stopped`, `failed`), and if they apply `error`, `volumeRestoreError`, `sourceRestoreError` |

- `leadIn` has the label of the first tone, a gap that of the tone before it.
- `playing` stays `true` until volume and source are back. On the board it is `false` until the sound starts; `GET /play` says `true` from the request on.
- A failed restore doesn't change `state`.

`POST /devices/{id}/rattle/stop` fades the tone out, or ends a gap at once. It answers 200 with the status, or 409 if no session plays.

### Volume and source afterwards

Volume and source come back after the end, a stop or a failure, in an order that never plays the old source at the louder of the two volumes:

- If the old volume is the quieter one, it is set first. If the MiniDSP doesn't take it, the source stays on `Usb`, which is silent then, and `sourceRestoreError` is `skipped: the volume is still the session's`.
- If the old volume is the louder one, the board sets it only when the sound has certainly ended: the stream is stopped, its interface closed, or the MiniDSP gone. Otherwise it stays, and `volumeRestoreError` is `skipped: stream may still be running`.
- If the MiniDSP is gone, the board sets both when it comes back.

### From the command line

```bash
minidsp --daemon-url http://HOST:5380 rattle --tones 31.5,40,50 --hold 4 --gap 1 --cycles 2 --volume -40,-35
```

It plays through a server or a board (`--daemon-url`, `MINIDSPD_URL` or `--daemon-sock`), not over USB or TCP. `--start-hz`, `--end-hz` and `--count` replace `--tones`, `--device-index` picks the device. It prints each step, with `-o json` or `-o jsonline` the whole status every 200 ms. Ctrl-C stops the session and waits up to 120 s until volume and source are back.

## Errors

| Status | When |
|---|---|
| 400 | A field is wrong. The model has no USB audio (`/play`). A volume is above the ceiling (`/rattle`). On the board: the MiniDSP doesn't offer this sample rate or bit depth |
| 404 | No such device; `POST /rattle` on desktop answers 503 instead |
| 409 | A run or session is going on, or something else that needs the MiniDSP alone, such as a snapshot or a program on a bridge that writes a preset. On the board also a firmware update |
| 500 | The sound didn't start. On the board `/rattle` adds `volumeRestoreError` and `sourceRestoreError` if they apply; on desktop it answers 503 instead |
| 503 | On the board: no MiniDSP, or its USB audio isn't there. On desktop: [no output that fits](#on-desktop). A model without USB audio (`/rattle`) |

While a sweep or session plays, the board answers 409 to every request that needs the MiniDSP. The desktop server does that during a rattle session. During `/play` it refuses only config writes, snapshots and resets; status and master controls work.

## Source

If the MiniDSP isn't on its `Usb` source, it is switched there first and back afterwards, also when the sound didn't start. `previousSource` names the old one as `GET /devices/{id}` does.

## On the board

- The signal is made while it plays, so its length has no other limit than the ones above. That takes about 5% of one core at 48 kHz.
- Judge timing and sound quality with a release build only, never a debug build.
- Jobs in the background that write flash wait while audio plays, because they would leave a [gap](bug-usb-audio-stall.md).
- The source and volume that a run changes are saved first. After a power cut, crash or reset during the run, the next start puts them back, unless they were changed again meanwhile.

### No sound after a reset of the board

If the board resets while it plays and the MiniDSP keeps its USB power (crash, watchdog, restart, reset button, flashing), a 2x4 HD can go on taking USB audio but play nothing until it restarts.

- It doesn't happen every time. With the recovery below turned off, 2 of 8 resets with the EN pin did it (2026-10-30, with a microphone), 15 and 25 s into a stream. Resets after 2 to 5 s, resets without a stream, and resets after which another USB host started first did no harm. Neither does unplugging the cable, because the MiniDSP loses its USB power.
- The board can't see it: detection, start and feedback of the stream are normal, the USB volume control reads 0 dB and not muted, and the MiniDSP's memory from `0xF000` to `0xFFFF` is the same as in a healthy one.
- Another format, source, mute state or preset doesn't cure it. Restarting the MiniDSP does: `POST /devices/0/reboot`.

So the board remembers that it was playing, and after such a reset it restarts the MiniDSP before it opens the audio, which takes about 18 s longer. The mark is in RTC memory, which crashes, watchdogs and restarts leave alone, and for resets with the EN pin also in flash (NVS). It is saved there before a stream starts and removed a minute after the last sound, never while playing.

## On desktop

- The sound goes to the computer's audio output for the MiniDSP. Outputs are only known by name, so exactly one MiniDSP with USB audio may be connected by USB, and exactly one output may have `minidsp` and the model in its name. Anything else gets 503 before a source or volume is changed, also a MiniDSP on the network. `MINIDSP_PLAY_DEVICE` narrows the choice to names that contain its text.
- The output must offer the sample rate in stereo. Otherwise the sound doesn't start.
- A run fails if the sound doesn't start within 2 s or the system asks for no samples for 3 s.
