# Compatibility contract with minidsp-rs

What clients of minidsp-rs can rely on in minidsp-open, and what minidsp-open adds: CLI, HTTP API, WebSockets, TCP bridge, UDP discovery, Unix socket and config file. Read it before you use or change one of these interfaces. If another document disagrees, this one is right.

These clients have to work without changes: ezBEQ, Home Assistant integrations written for minidsp-rs, MiniDSP Device Console (over the TCP bridge and UDP discovery), and scripts that call `minidsp`.

- "Desktop" means the `minidsp` CLI and `minidsp server`, "the board" means the ESP32 firmware. What names neither is the same in both.
- "Upstream" is minidsp-rs, branch `dev` at [`8e987f9`](https://github.com/mrene/minidsp-rs/tree/8e987f9d16c580482eda1b52692b3238c18d7ab8). ezBEQ was read at [`bd981bf`](https://github.com/3ll3d00d/ezbeq/tree/bd981bf778f76e5ffc7b0ecbfff94c82c4320321).
- The supported models are in [ref-devices.md](ref-devices.md). What still needs a check on hardware is in the [manual hardware checks](ref-live-validation.md#manual-hardware-checks).

## Rules

- A compatible route, command, flag or field keeps its meaning. A new feature gets its own.
- Input that minidsp-rs accepts is accepted, except for the [differences](#deliberate-differences-from-minidsp-rs) below.
- A command that a bridge doesn't know passes through unchanged if its frame is valid.
- Where minidsp-rs and MiniDSP's own app files disagree about the protocol, the app files win.
- Queues, locks and other internals aren't part of the contract.

### Source names

JSON and the CLI spell sources differently, as in minidsp-rs. Don't make one match the other.

| JSON | CLI and URL path |
|---|---|
| `Analog` | `analog` |
| `Toslink` | `toslink` |
| `Spdif` | `spdif` |
| `Usb` | `usb` |
| `Bluetooth` | `bluetooth` |
| `Hdmi` | `hdmi` |
| `Aesebu` | `aesebu` |
| `Rca` | `rca` or `analog_se` |
| `Xlr` | `xlr` or `analog_bal` |
| `Lan` | `lan` |
| `I2S` | `i2s` |

`NotInstalled` is the source of a model without a choice (DDRC-88BM, nanoAVR, unknown models), and of a source number the model doesn't have. Sent back in a request it changes nothing, so a status can be posted as it was read.

Which model has which sources: [source mappings](ref-devices.md#source-mappings-idx--name-per-hw_id).

## Deliberate differences from minidsp-rs

In December 2026, commands and `/config` requests of every kind went to minidsp-rs 0.1.12 and to minidsp-open, for twelve models, against a simulated device. These differences in what arrived there are intended:

| | minidsp-rs 0.1.12 | minidsp-open |
|---|---|---|
| `config` or `source` with what is already active | sent again, so the preset is loaded once more | nothing is sent |
| Preset change on the 2x4 HD, DDRC-24, SHD and Flex models | answers before the preset is loaded | answers when it is loaded, with the command Device Console uses |
| A request with preset, volume and mute | in that order | mute first, unmute last |
| `crossover G all import` | leaves every filter cleared | writes the filters |
| `fir set`, `fir clear` | also unmute the MiniDSP; `clear` leaves silence | leave the mute alone; `clear` passes the signal unchanged |
| `fir import` | WAV files | also text |
| Delays on the DDRC-24 and 10x10 HD | twice as long as asked | as asked |
| Delays on the C-DSP 8x12 v2 | always 0 | as asked |
| A delay longer than the model can hold | sent | refused |
| A source the model doesn't have | selects source 0 | refused |
| The sixth filter of a 10x10 HD's outputs | missing | band 5 |
| `input N gain` and `mute` on the DDRC-88BM | an error | [the input's share in the bass sum](#models-with-bass-management) |
| `dirac` on the Flex HT and HTx | always `null` | reported, and can be changed |
| [Values that silence or hang a MiniDSP](#values-a-minidsp-cant-take) | sent | refused |
| Level meters that read exactly 0 | `0.0` | `-140.0` |
| Names in `GET /devices` | such as `FlexHtx` | such as `Flex HTx` |

What clients see also differs in these points:

| | minidsp-rs `dev` | minidsp-open |
|---|---|---|
| HTTP errors | 500 with `{"message":…,"error":{"type":…}}` | [a fitting status](#errors) with `{"error":"message"}` |
| Status WebSocket | full states and partial changes | [full states only](#status-stream) |
| A text frame on the raw WebSocket | closes it | is ignored |
| TCP bridge and UDP beacons without a `[[tcp_server]]` entry | off | on |
| Browser pages from other origins | not checked | [refused](#browser-origins) unless allowed |
| `/api` (Redoc) and `*.schema` routes | present | missing; `GET /openapi.json` describes the API |

## CLI Contract

| Command | Effect |
|---|---|
| `minidsp`, `minidsp status` | Prints the status as text |
| `minidsp -o jsonline` | Prints the status as one line of JSON, the form ezBEQ reads. `-o json` indents it, `-o text` is the default |
| `minidsp -f FILE` | Runs the commands in a file ([rules](#command-files)) |
| `minidsp probe` | Lists the devices. `--net` also listens 8 s for UDP beacons |
| `minidsp server` | Runs the daemon: `--config FILE`, `--bind ADDR` (wins over the file's `bind_address`), `--advertise NAME` and `--ip IP` for the UDP beacons (win over the file's `advertise`). Upstream marks it deprecated in favor of `minidspd` |
| `minidsp --force-kind KIND` | Uses the profile of that model instead of the detected one |
| `minidsp -V` | Prints `minidsp X.Y.Z` |

The version must stay above `0.1.12`, the last official minidsp-rs release. ezBEQ 2.7.0 and newer parses the last word of `minidsp -V` as semver and writes to a Flex HTx's **inputs** only if it is higher; otherwise the BEQ filters silently go to the outputs. A test in `app-desktop` checks this.

### Required command families

Scripts and ezBEQ depend on these forms. Indexes count from 0, and negative numbers need `--` before them.

```text
gain [--relative] -- DB
mute on|off|toggle
source NAME
config PRESET
dirac on|off|toggle

input|output C gain -- DB
input|output C mute on|off
input|output C peq B|all set -- b0 b1 b2 a1 a2
input|output C peq B|all bypass on|off
input|output C peq B|all clear
input|output C peq B|all import FILE [FORMAT]
input|output C fir set -- COEFFICIENTS
input|output C fir clear
input|output C fir import FILE
input|output C fir bypass on|off

input C routing O gain -- DB
input C routing O enable on|off

output C delay MS
output C invert on|off
output C crossover G|all F|all set -- b0 b1 b2 a1 a2
output C crossover G|all F|all bypass on|off
output C crossover G|all F|all clear
output C crossover G|all F|all import FILE
output C compressor [-b|--bypass on|off] [-t|--threshold DB] [-k|--ratio R] [-a|--attack MS] [-r|--release MS]
```

minidsp-open has these besides:

```text
input|output C fir load FILE            the same as import
input C routing O DB [--off] [--invert on|off]
output C crossover set G COEFFICIENTS   all filters of a group, 5 numbers each
output C crossover bypass on|off
output C compressor set THRESHOLD RATIO ATTACK RELEASE
output C compressor bypass on|off
```

`bm`, `rattle` and `snapshot` are listed under [additive features](#additive-features). `debug` sends raw commands.

- **PEQ band numbers** count backwards, as in minidsp-rs. `peq 0`, and `"index": 0` over HTTP, is the last band in MiniDSP's own files and in Device Console: band 10 on a 2x4 HD. This holds on every model. The number makes no difference to the sound, but it decides which bands a client overwrites that uses only some of them. minidsp-rs leaves out the sixth band of a 10x10 HD's outputs, so that one is number 5. Versions 0.2.0 and 0.2.1 counted forwards.
- **`gain --relative`** stays within -127.5 to 0 dB.
- **`peq clear`** writes the identity filter and removes the bypass, as upstream does. ezBEQ clears with `bypass on` instead.
- **`import`** reads REW's miniDSP export and switches the filters on. More filters than fit give a warning. Bands and crossover filters that are left over are cleared; upstream clears the crossover's whole group, also for `import` into one filter.
- **`fir import`** reads text with one coefficient on each line, or a mono WAV file with the DSP's sample rate. `fir clear` loads a filter that passes the signal unchanged; upstream loads zeros, which is silence.
- A file that is malformed, empty or holds a [filter the device can't take](#values-a-minidsp-cant-take) is an error before anything is written.

### Choosing a device

The CLI takes the first of these that is given, as upstream does. A flag wins over its own environment variable, but a variable wins over a flag further down: with `MINIDSP_SOCK` set, `--tcp` has no effect.

| Order | Flag | Variable | Value |
|---|---|---|---|
| 1 | `--daemon-sock` | `MINIDSP_SOCK` | Path of a daemon's Unix socket |
| 2 | `--tcp` | `MINIDSP_TCP` | `HOST[:PORT]`, port 5333 by default |
| 3 | `--url` | `MINIDSP_URL` | `tcp://`, `ws://`, `http://`, `usb://PATH` or `usb:PATH?vid=…&pid=…`. The percent-encoded URLs that `probe` prints work. An unknown scheme is an error |
| 4 | `--daemon-url` | `MINIDSPD_URL` | `http://HOST[:PORT]` of a daemon or board, port 5380 by default |
| 5 | `--usb` | `MINIDSP_USB` | A HID path, `path=…`, or `vid[:pid]` in hex, which `--device-index` narrows down |
| 6 | none | | `/tmp/minidsp.sock` if a daemon listens there, otherwise USB |

With a running daemon, `minidsp` without flags therefore goes through it. If that daemon answers with an error, the CLI reports the error and doesn't try USB, because the daemon has the device open.

- `-d N`, `--device-index N` or `MINIDSP_INDEX` picks one of several devices. A `MINIDSP_INDEX` that isn't a number is an error, not the first device.
- Local devices are numbered in the order of their serial numbers, by the CLI and by the daemon when it starts. A device that comes back keeps its number while the daemon runs, and a new one gets the lowest free number. Numbers can change when the daemon restarts, so use `device_serial` for a TCP listener that must reach one unit.
- `--all-local-devices` writes to every local USB device and is refused together with a remote transport. It hasn't been tried with two units.
- `--force-kind` accepts every `DeviceKind` spelling of upstream, including `m2x4` and `generic`, and minidsp-open's own aliases (`resolve_force_kind` in `app-desktop/src/main.rs`).
- `--force-device` and `--force-dsp` are accepted and ignored. Upstream's `dev` CLI doesn't have them.
- `--log FILE` or `MINIDSP_LOG` logs commands and answers to a file.
- `--password-file FILE` or `MINIDSP_PASSWORD` is for a [board with a password](#optional-esp32-password). An empty variable counts as unset.

### Command files

ezBEQ writes its filters with `minidsp -f`, so these rules don't change:

- Commands run in the order of the file and are never reordered. The first error stops the file.
- They go through the same parser and code as on the command line. `probe`, `server` and `rattle` are refused.
- `-f -` reads stdin. Quotes work as in a shell. Empty lines and lines starting with `#` are skipped.

```text
input 0 peq 0 set -- 1.0003468 -1.9990215 0.9986773 1.9990215 -0.9990241
input 0 peq 0 bypass off
input 1 peq 0 set -- 1.0003468 -1.9990215 0.9986773 1.9990215 -0.9990241
input 1 peq 0 bypass off
```

### Output formats

`minidsp -o jsonline` prints upstream's `StatusSummary`. ezBEQ reads the first line and uses `master.preset`, `master.mute`, `master.volume`, `input_levels` and `output_levels`. Names and nesting have to match upstream:

```json
{"master":{"preset":0,"source":"Toslink","volume":-8.0,"mute":false},"input_levels":[-131.36298,-131.36298],"output_levels":[-140.21962,-139.85617,-120.0,-120.0]}
```

`minidsp probe` prints one line for each device, which tools parse. The URL depends on how the device was found:

```text
0: Found 2x4HD with serial 912345 at usb:%2Fdev%2Fhidraw3?vid=2752&pid=0011 [hw_id: 10, dsp_version: 100]
0: Found 2x4HD with serial 912345 at ws://localhost:5380/devices/0/ws [hw_id: 10, dsp_version: 100]
```

`probe -o jsonline` prints the objects of [`GET /devices`](#http-api-contract), one on each line. `probe -o json` prints them as an array, `[]` when nothing is found.

## HTTP API Contract

Port 5380. The board uses port 80 while its setup access point is open, and has one device, number 0.

| Route | Answer |
|---|---|
| `GET /devices` | The connected devices |
| `GET /devices/{id}` | The [status](#status). `null` fields are left out |
| `POST /devices/{id}` | Changes [master settings](#changing-master-settings) and returns them. `null` fields are included |
| `POST /devices/{id}/volume/{direction}` | `up` or `down` by 0.5 dB, or `toggle_mute`. Returns the master settings |
| `POST /devices/{id}/source/{source}` | Selects a source by either of its [names](#source-names). Returns the master settings |
| `POST /devices/{id}/preset/{preset}` | Selects a preset, 0 to 3. Returns the master settings. A preset the device doesn't have gets 400 |
| `POST /devices/{id}/config` | [Writes any parameters](#writing-the-configuration). 200 with an empty body |
| WebSocket `/devices/{id}` | [Status stream](#status-stream) |
| WebSocket `/devices/{id}/ws` | [Raw frames](#raw-frames) |

Every route that minidsp-open adds is under [additive features](#additive-features). `GET /openapi.json` has the schemas of both kinds.

`GET /devices`:

```json
[
  {
    "url": "usb:0001%3A0005%3A04?vid=2752&pid=0011",
    "version": {
      "hw_id": 10,
      "fw_major": 1,
      "fw_minor": 13,
      "dsp_version": 100,
      "serial": 912345
    },
    "product_name": "2x4HD"
  }
]
```

### Status

`GET /devices/0`:

```json
{
  "master": {
    "preset": 1,
    "source": "Toslink",
    "volume": -8.0,
    "mute": false,
    "dirac": false
  },
  "input_levels": [-131.38994, -131.38994],
  "output_levels": [-105.435165, -139.5934, -105.435165, -139.59183],
  "dsp": {"sample_rate": 96000, "max_output_delay_ms": 80.0}
}
```

- `dirac` is there only on models with Dirac Live.
- `dsp` is an addition of minidsp-open: the sample rate that filters have to be computed for, and the longest output delay. The 2x4 HD exists with a 96 kHz and a 48 kHz DSP. A model whose tables aren't known has no `dsp`. The 2x4 HD itself stops at 7,664 samples, so a delay above 79.83 ms becomes 79.83 ms.
- A level that can't be read is `-140.0`.

### Changing master settings

`POST /devices/{id}` takes any of these fields as a bare object. A wrapper such as `{"master":{…}}` isn't accepted.

```json
{"preset": 0, "source": "Toslink", "volume": -12.0, "mute": false}
```

- The whole body is checked first. An unknown source, a preset the device doesn't have or a volume that isn't finite gets 400, and nothing has changed.
- A request never plays louder on the way than before or after it. Mute is switched on first and off last. A quieter volume is set before the preset and source, a louder one after them. `master_status` in `/config` follows the same order.
- A volume above 0 is taken as its negative, as in minidsp-rs: 20 means -20 dB.
- Like every POST it runs to the end, even if the client disconnects.

### Writing the configuration

`POST /devices/{id}/config` writes what the body names and leaves the rest alone:

```json
{
  "master_status": {"preset": 1},
  "inputs": [
    {
      "index": 0,
      "peq": [
        {"index": 0, "coeff": {"b0": 1, "b1": 0, "b2": 0, "a1": 0, "a2": 0}, "bypass": false},
        {"index": 1, "bypass": true}
      ]
    }
  ]
}
```

- Routing entries take upstream's `{"index":2,"mute":true}` and `{"index":2,"gain":-3.5}`, or `output`, `enabled` and `gain_db`. A field that is left out isn't changed.
- `polarity_inverted` of a routing entry is an addition for models whose routes have a polarity switch: Flex Eight, Flex HT, Flex HTx and C-DSP 8x12 v2.
- Crossover groups take upstream's `{"index":1,"coeff":[{"index":2,"b0":1,"b1":0,"b2":0,"a1":0,"a2":0}]}`, or nested `filters` with `coeff` objects.
- Coefficients that are left out get upstream's defaults, those of the identity filter. One that isn't a number is an error.

Both builds share the parser and the write plan (`protocol/src/config_api.rs`). All of these forms passed on a 2x4 HD on the board on 2026-12-29.

#### Additions to `/config` writes

- **Check first.** The whole request is checked before anything is written: channel, filter and group indexes, numbers that aren't finite, gains beyond 120 dB, delays beyond the model's limit, FIR length, [values that would hang the device](#values-a-minidsp-cant-take) and features the model lacks. A request that fails gets 400, or 501 for a missing feature.
- **One at a time.** The writes run to the end even if the client disconnects. A second `/config` write for the device gets 409 until the first is done.
- **Bass boosts that are switched on while bass plays** overshoot for about 50 ms, by up to 6 dB above the filtered signal, because a filter starts empty. The MiniDSP does this with any program.
- **Fixed order**, whatever the order in the request, against loud moments on the way: mute, a lower volume, preset, source, Dirac Live; channel mutes; FIR filters; routes that are switched off; all other values; routes that are switched on; channel unmutes; volume and unmute. Gains and filters change one after the other, a few milliseconds each, so new ones play together with old ones for a moment. A client that has to rule that out mutes the device first and unmutes it with a second request.
- **One preset.** All of it goes to the preset the request names, or to the active one. If another preset is selected meanwhile, by remote or another program, the request stops with an error that says so. The last change before that may have reached the other preset, so backups treat both as unknown. Loading a FIR filter, resetting filters and measurement mode stop in the same way. A preset reset is finished, and the selected preset plays afterwards.
- **Errors name the field** by its path, as in `readback`: `{"error":"outputs.2.peq.4.coeff: device busy"}`. What comes before it in the order above has been written, the rest hasn't.
- **Saving.** Everything is saved with the active preset, as in minidsp-rs. `"persist": false` at the top level keeps channel gains, delays, route switches and route gains out of the preset: they work at once and are gone after the next preset change, FIR filter load or restart of the MiniDSP, because it reads its preset again each time. Within one request the FIR filters are written first. Filters, bypass switches, mutes, polarity, crossovers, FIR and compressor settings are saved either way.
- **Is `persist` supported?** `GET /config` then has `"write_options": ["persist"]`. Versions up to 0.2.1 don't have `write_options`, ignore `persist` without an error and never save gains, delays and routes.
- **A MiniDSP that stops answering partway** makes the board reset its USB port and write the request once more from its start. It doesn't do that for a request with a source change or a FIR filter, or one that still has to turn the volume up or end a mute, because someone may have turned it down meanwhile. Those end with an error.
- The device needs a moment to store what it was sent. Don't cut its power right after a write.

#### Values a MiniDSP can't take

Coefficients are `b0, b1, b2, a1, a2` for `y = b0·x + b1·x1 + b2·x2 + a1·y1 + a2·y2`. `a1` and `a2` have the opposite sign of the textbook formula, as in REW's miniDSP export, ezBEQ and minidsp-rs.

A 2x4 HD acknowledges some values that then silence an output, or hang its signal processor, until it is restarted ([how to tell, and what helps](ref-device-state-recovery.md#a-minidsp-that-answers-but-makes-no-sound)). minidsp-rs sends them. minidsp-open doesn't, whichever way they come:

| Value | HTTP, CLI, ezBEQ upload, snapshot | Command over a bridge |
|---|---|---|
| A filter that runs away, such as one with the textbook's signs | refused | refused |
| A compressor ratio below 1, or a negative attack or release time | refused | refused |
| A FIR filter with fewer than 6 coefficients | filled up with zeros; an empty one passes the signal unchanged | a length below 5 is refused |

HTTP answers 400, a bridge the error byte `00`. A filter exactly on the edge is accepted, because correct filters below about 8 Hz can end up there when they are rounded to 32 bits.

### Errors

Every error is `{"error":"message"}`, also for a body that can't be parsed.

| Status | Meaning |
|---|---|
| 400 | The request is wrong. Nothing was written |
| 403 | A browser page from an [origin that isn't allowed](#browser-origins) |
| 404 | No such route or device. On desktop also when no MiniDSP is connected: `device not found` |
| 409 | `device busy`: the device is in the middle of something that can't be mixed with the request. Or a program on a bridge is writing a preset, FIR filter or firmware. Or the preset is [only partly written](ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off), such a preset is being put in order (up to a minute), or the signal processor [stands still](ref-device-state-recovery.md#the-whole-signal-processor-hangs) |
| 411 | Only on the board: a body without `Content-Length` |
| 413 | The body is too large. The board takes at most 128 KiB for `/config`, 512 KiB for a snapshot and 4 KiB or less on most other routes |
| 415, 422 | Only on desktop: a JSON body without `Content-Type: application/json`, and one with a value of the wrong type. The board answers 200 and 400 |
| 500 | A write failed |
| 501 | The model doesn't have this feature |
| 503 | The connection to the MiniDSP broke (`transport error`) or its queue is full. On the board also when no MiniDSP is connected: `no device` |
| 504 | The MiniDSP doesn't answer: `timeout` |

- Clients look for the words `transport error`, `timeout` and `measurement mode is active` in the message, so these stay.
- After `POST /config` and `POST /devices/{id}`, a status below 500 means nothing was written. Once something may have been written the status is 500 or higher, even when the text says `device busy` or names another preset. Read the config again before relying on it.
- 409 comes during a snapshot, a preset copy or reset, the start and end of measurement mode, and a rattle session, for status reads too. On desktop, status reads and the master settings keep working during a `/config` write or a `/play` signal, and only other writes of that kind are refused.
- While a program on a bridge writes a preset, FIR filter or firmware, and for 3 s after its last packet, everything that would damage it gets 409, or `00` on another bridge connection: selecting, copying, resetting or restoring a preset, loading a FIR filter, playing a signal, restarting the MiniDSP. On desktop a backup too. A firmware counts as unfinished until the MiniDSP has started again and answers, for 10 minutes at most, or 60 s for another bridge connection.
- The board handles requests for the MiniDSP one after another, in the order they arrive. A read during a short change, such as a preset change, waits for it. With 5 changes waiting or running, the next one gets 409 `device busy`. During playback and long jobs (a snapshot, a preset copy or reset, a filter reset, a reboot) every request gets its 409 at once, and a command over the raw WebSocket the error byte `00`.

### Config readback provenance

`GET /devices/{id}/config` returns the whole configuration and adds a `readback` object that says where each value came from. The value fields keep the fallback values that older versions returned when a read failed. So a `false` mute, a disabled route, an identity filter or a zero gain is not by itself proof that the device reported it.

```json
{"readback":{"version":1,"complete":false,"snapshot_token":"…","fields":[
  {"path":"outputs.0.mute","source":"device"},
  {"path":"inputs.0.peq.0.coeff","source":"shadow"},
  {"path":"inputs.0.routing.3.enabled","source":"default"},
  {"path":"outputs.1.gain","source":"unavailable","error":"read failed"}
]}}
```

| `source` | Meaning |
|---|---|
| `device` | Read from the device, from its stored preset or its working memory |
| `shadow` | Written by this controller and acknowledged in this connection. It isn't a fresh read, and it can't see a change made elsewhere (front panel, Device Console on another computer) |
| `default` | A fallback: a compatibility default, a value this controller wrote before the last preset change, reload or reconnect, a value stored before provenance existed, or a setting the model can't report. |
| `unavailable` | The value couldn't be established, for example after a read error or a reconnect during the request. A legacy value may still be present. |

`path` names a field by its physical channel, output, filter or group index, not by its position in the JSON arrays:

- `master_status.*`
- `inputs.I`: `.gain`, `.mute`, `.peq.B.coeff`, `.peq.B.bypass`, `.routing.O.enabled`, `.routing.O.gain_db`, `.routing.O.polarity_inverted`
- `outputs.O`: `.gain`, `.mute`, `.delay`, `.invert`, `.peq.B.*`, `.crossover.G.filters.B.coeff`, `.crossover.G.bypass`, `.fir.bypass`, `.fir.active_taps` and the compressor fields

A `.coeff` record covers all five coefficients. Features a device doesn't have are left out; the `delay` of an output without one is always 0.

`complete` is true when every listed field is `device` or `shadow` without an error. It doesn't mean that the read was atomic or acoustically checked. `error` appears only when there is one, and stays even when a fallback filled in the value. A client that depends on particular fields checks their paths, and treats a missing path, an unknown `version`, a duplicate path, an error, `default` and `unavailable` as unknown.

What models report:

- **2x4 HD:** its [stored presets](ref-device-state-recovery.md#how-the-2x4-hd-stores-a-preset) are read, so every saved setting is exact, whoever wrote it. The working memory can differ, if something was set only for now (`persist: false`). It reports gains, delays, mutes, polarity, compressor thresholds, and whether a FIR filter or compressor is bypassed; a value that differs is shown. For route switches, FIR lengths, filters and the other compressor values it gives the same answer whatever is set, so an unsaved change by another program can't be seen. Measured on DSP firmware 2.0.
- **Flex:** treated as a 2x4 HD, but nobody has checked whether its presets are stored at the same place. If not, what the working memory doesn't report is shown as written here, and `active_taps` is what this controller loaded, or `default`.
- **Other float32 models** are asked for everything. An answer that can't be right, such as 0 for a route switch, counts as none.
- **Older fixed-point models** may not answer at all, and minidsp-rs never asks them. The server gives up after 5 s and shows what was written, with the error.
- The working memory of a 2x4 HD reports gains rounded down. The server undoes that: exactly for whole and half dB, within 0.4 dB otherwise. A saved gain, or one this controller wrote, is shown as written while the report fits it.
- A channel gain below -100 dB silences the channel, but a 2x4 HD then reports +6.29 dB. The server recognises this for a gain it knows.

When the knowledge about a value ends:

- `shadow` is dropped before each write is sent and comes back only when that write is acknowledged. A raw write to one word of a biquad drops the whole biquad.
- A preset switch or reload, reset, reboot, copy or reconnect drops all of it, for saved values too. Values that were only in working memory are forgotten then, since the device has loaded its saved ones. A change made on the device or its remote is noticed without a client asking: the server reads the active preset every second and listens for the message the device sends when it has loaded a preset.
- Where presets can't be read: if the device reports something else than this controller remembers, another program has changed the preset. The reported value is shown, and the preset no longer counts as completely known. Its backup is incomplete until it is reset or restored, also after a restart of the server or the board.
- What is known about stored presets for [snapshots](ref-device-state-recovery.md#snapshots) is separate and follows its own rules.

#### Conditional output-mute restore

`POST /devices/{id}/config/restore-mutes` restores output mutes only if the preset is still the one the client read:

```json
{"if_snapshot_token": "…", "outputs": [{"index": 0, "mute": true}]}
```

- `readback.snapshot_token` is an opaque string (printable ASCII, no spaces) that identifies the controller session, the device connection and the preset context. `GET /config` leaves it out if the context changed while the config was being read.
- The token changes on a preset switch or reload (also of the same slot), reset, reboot, copy, flash writes that replace preset contents, a snapshot restore (also into the active slot, and even if it fails), a reconnect, and a preset change seen on the device. Ordinary DSP and mute writes and modification tokens don't change it.
- The server checks the token right before each mute and sends the mutes as one batch, which is never repeated after an uncertain exchange. A token that no longer matches gets 409, also when the change was seen after the last mute was sent, because the caller can't know then which context its mutes went into.
- A transport error or an unacknowledged write is an error without a rollback, and some mutes may be written. Don't retry old mute values in a new context.
- Other fields, duplicate or unknown indexes and a malformed token get 400 before anything is written.
- Plain `POST /config` refuses `if_snapshot_token` with 400. An older server would ignore the field there and write anyway, but it doesn't have this route, so the request fails without writing.
- The token gives no exclusive control. It can miss a change that is made and undone within a second if the device doesn't announce it. A measurement tool still needs its own physical checks.

## WebSocket Contract

### Status stream

`ws://HOST:5380/devices/{id}?levels=true&poll=true` streams the status, as ezBEQ uses it. [Raw frames](#raw-frames) have their own address.

The first message is the whole status, in the form of `GET /devices/{id}` without `dsp`. With `levels`, later messages have the levels and an empty `master`, which is filled again, with every field, when something in it has changed. Without `levels`, every message is the whole status.

minidsp-rs also leaves `master` empty in level messages, and can send single changed fields, as in the second message. ezBEQ depends on the empty `master`: it saves its state file and updates its pages for every message with a filled one, and a change it makes at that moment can fail with status 500.

```json
{"master":{"preset":0,"source":"Toslink","volume":-19.5,"mute":false},"input_levels":[-44.400307,-42.08899],"output_levels":[-54.93488,-56.41222,-120.0,-120.0]}
{"master":{"volume":-19.0,"mute":false}}
{"master":{},"input_levels":[-131.44533,-131.44533],"output_levels":[-140.41307,-140.02238,-120.0,-120.0]}
```

| | Desktop | Board | minidsp-rs |
|---|---|---|---|
| With `levels` | every 500 ms | every 250 ms | every 250 ms |
| With `poll` only | every 1 s | every 1 s | on a change, looked for every 2 s, and when the device reports one |
| With neither | every 5 s | only as an answer to a frame from the client | |
| An option is on | when it is present, also as `poll=false` | only as `=true` | when it is present |
| Clients | no limit | 4; a fifth is closed with code 1013 | |

The first status is sent at once, except on the board with neither option. When the device can't be read, the board sends `{"error":"…"}` instead, for example `device busy during playback`, and desktop closes the connection.

### Raw frames

`/devices/{id}/ws` carries single commands in binary messages, each framed as on USB: `[length][payload][checksum]`. The answer has the same framing, with the checksum. Text messages are ignored.

Every command gets one answer, in the order of the commands, also when a client sends several without waiting. A command that can't be carried out gets `02 00 02`, the error byte `00` in a frame. The board keeps up to 128 waiting commands for all clients together and answers further ones with that error.

## TCP Bridge Contract

Port 5333 speaks the protocol of a Wi-DG, as minidsp-rs does, for Device Console and other network clients. It forwards single commands to the MiniDSP and lets commands pass that it doesn't know.

A request is `[length][payload][checksum]`. The length counts itself and the payload, and the checksum is the sum of all bytes before it, modulo 256. `02 31 33` asks for the hardware ID. Every complete request gets one reply, **without a checksum**:

| Request | Reply |
|---|---|
| Any read | `[length][payload]`, such as `05 31 01 0D 0A` for a hardware ID |
| A write | `01`, never the echoed command |
| `0x07`, the end of a flash block | `02` and the number of the block |
| A reset or restart | `02 AA` when it is finished |
| A preset change | `02 AB` when the preset is loaded; `01` for mode `00`, which loads nothing |
| One that can't be carried out: no device, a timeout, a snapshot, preset copy or similar running, or a [value the device can't take](#values-a-minidsp-cant-take) | `00`; the connection stays open |

- Device Console depends on this. It crashes with `Error: Unexpected DSP command code 1` when bytes follow a reply, and a MiniDSP pads its own answers to 64 bytes, so the padding must never be passed on. It takes `02 00` for "flash block 0 finished", so the error is the single byte `00`.
- minidsp-rs skips zero bytes, so on an error it runs into its own timeout. Versions up to 0.2.1 answered nothing or closed the connection, which left the client out of step with its next reply.
- On desktop a request that is padded with zeros to 64 bytes gets a reply padded to 64 bytes.
- Requests may arrive in pieces, or several at once.
- A program that pauses for over 3 s between two packets of a FIR filter (`3A`) gets `00` for the next one if another command was sent meanwhile, and has to begin the filter again with `39` ([why](ref-command-pacing.md#loading-a-fir-filter)).

| | Desktop | Board |
|---|---|---|
| Clients at once | 8 for each listener | 4 |
| Further clients | refused until one leaves | refused until one leaves |
| A client that no longer answers TCP keepalives is closed | after about 3 minutes | after about 25 s |
| A command while the device is busy | `00` | waits up to 8 s, then `00` |

A connection may stay quiet for as long as it likes, because minidsp-rs opens the one to a `[[static_device]]` once: when it ends, the device is gone until that daemon restarts. The board up to version 0.2.1 served one client and closed it after 30 quiet seconds.

Desktop can open several listeners, each for one device by `device_serial` or `device_index`; the serial wins. Without either, a listener serves the first USB device, or any other if there is none. Its UDP beacon describes the same device. This is tested with two simulated devices, not with two real ones.

Tested with the real Device Console on a 2x4 HD: only its "Initialize to Default Settings", over the board's bridge (2026-04-13). Its update of the USB firmware from 1.85 to 1.86 was done with a script that sends the same packets (2026-12-30).

## UDP Discovery Contract

Every second, both builds send a beacon to UDP port 3999, at `255.255.255.255` and at the multicast address `224.0.0.250`, which Device Console listens to. Desktop sends it on every interface except loopback, and to each interface's broadcast address too.

| Offset | Bytes | Field | minidsp-open | minidsp-rs |
|---|---|---|---|---|
| 0 | 4 | Magic | `80 12 05 A0`, as a Wi-DG and PWR-ICE send it | `80 00 05 A0` |
| 4 | 2 | Unused | `FF` | `00` |
| 6 | 6 | MAC address | | |
| 12 | 2 | Tag | `14 D5` | `00` |
| 14 | 4 | IPv4 address, network byte order | | |
| 18 | 1 | `hw_id` | | |
| 19 | 1 | Firmware, major | | |
| 20 | 1 | Firmware, minor | | |
| 21 | 1 | DSP ID | | |
| 22 | 2 | Serial number minus 900000, lower 16 bits, big-endian. `minidsp probe --net` adds the 900000 back, minidsp-rs shows the bare number | | |
| 24 | 11 | Unused. Byte 30 is set in some captures of real devices; its meaning isn't known | `FF` | `00` |
| 35 | 1 | Length of the name | at most 36 | at most 255 |
| 36 | | Name, UTF-8, without a terminator | filled up with `FF` to 72 bytes in all | the packet ends after it |

- The Wi-DG's own client code and minidsp-open check bytes 0, 2 and 3 of a packet and skip byte 1, so both magics are accepted. A packet has at least 36 bytes. Bytes after the name are ignored.
- The MAC address is the host's. With `advertise.ip` in the desktop's config file it is `FF FF` and the four bytes of that address, as in minidsp-rs: Device Console tells the entries of its list apart by it.
- The name is `advertise.name`, or else the product name; the board's is `minidsp-` and the serial number as 8 hex digits.
- Without a MiniDSP both builds send a beacon all the same; minidsp-rs sends none. Desktop leaves the fields from offset 18 on at `FF`. The board sends `hw_id` 0, firmware 0.1, DSP ID 0, the last two bytes of its MAC address as serial number, and the name `minidsp-bridge-` with these two bytes in hex.
- The older branches `master` and `next` of minidsp-rs send zeros as magic and dummy device data, so minidsp-open doesn't recognise their beacons.
- The Wi-DG's beacon in detail: [ref-widg-reimplementation.md](ref-widg-reimplementation.md#discovery-beacon). That real clients receive our beacons on a LAN is one of the [open checks](ref-live-validation.md#manual-hardware-checks).

Two packets of real devices, from the tests of minidsp-rs:

```text
80 12 05 A0 00 00 AA BB CC DD EE FF 00 00 C0 A8
79 8D DE 03 00 33 AB 64 00 00 00 00 00 00 AC 00
00 00 00 08 50 52 4F 44 55 43 54 00
```

MAC `AA:BB:CC:DD:EE:FF`, IP `192.168.121.141`, hw_id `0xDE` (222), firmware 3.0, DSP ID `0x33` (51), serial field `0xAB64` (43876), name `PRODUCT\0` (8 bytes with the null).

```text
80 12 05 A0 00 00 00 50 C2 D4 37 26 00 00 C0 A8
B2 78 00 03 00 33 00 B6 00 00 00 00 00 00 5B 00
00 00 00 10 50 57 52 2D 49 43 45 32 20 20 20 20
20 20 20 00
```

A PWR-ICE: MAC `00:50:C2:D4:37:26`, IP `192.168.178.120`, hw_id 0, firmware 3.0, DSP ID `0x33` (51), serial field 182, name `PWR-ICE2       \0` (16 bytes, filled with spaces, with the null).

### mDNS

An addition of minidsp-open, over IPv4:

| | Host name | Services on the HTTP port | TXT records |
|---|---|---|---|
| Desktop | `minidsp.local` | `_http._tcp`, `_minidsp._tcp` | `path=/` |
| Board | `minidsp-SERIAL.local`; `minidsp.local` before a MiniDSP is found | `_minidsp._tcp` | `hw_id`, `dsp_version`, `serial`, `product` once a MiniDSP is found |

A daemon bound to loopback announces nothing.

## Unix Socket Contract

On Unix, the daemon also serves its whole HTTP API on `/tmp/minidsp.sock`, with the same routes. The CLI uses it [by itself](#choosing-a-device).

- The file has the mode `0o766`, so other users of the computer can connect.
- A file left behind by a daemon that has ended is replaced. If another daemon still answers on it, it is left alone and the new daemon runs without a socket.
- The file is removed when the daemon ends.

## Config File Contract

`minidsp server --config FILE` reads the TOML format of `minidspd`. Existing files load without errors, and unknown keys are ignored.

```toml
ignore_advertisements = false
# max_volume_db = -20.5  # minidsp-open only: a ceiling for the master volume

[http_server]
bind_address = "0.0.0.0:5380"
cors_origin = "https://ui.example.com"

[[tcp_server]]
bind_address = "0.0.0.0:5333"
device_index = 0         # or device_serial = 912345
advertise = { ip = "192.168.1.100", name = "Example TV" }

[[static_device]]
url = "tcp://192.168.1.2:5333"
```

| Key | Meaning |
|---|---|
| `ignore_advertisements` | Don't add devices found by UDP discovery. Our own beacons are sent anyway |
| `max_volume_db` | [Maximum master volume](#maximum-master-volume) |
| `[http_server] bind_address` | `0.0.0.0:5380` by default |
| `[http_server] cors_origin` or `allowed_origins` | One more browser [origin](#browser-origins) that is allowed; `"*"` allows all |
| `[[tcp_server]] bind_address` | `0.0.0.0:5333` by default. Without any `[[tcp_server]]`, one is started there; upstream starts none. A single `[tcp_server]` works too |
| `[[tcp_server]] device_serial`, `device_index` | The device this listener serves |
| `[[tcp_server]] advertise` | `ip` and `name` for its beacon, and `bind_address` for the UDP sender. A top-level `[advertise]` works too |
| `[[static_device]] url` | Another device: a USB, TCP or WebSocket URL |

The daemon looks for USB devices every 3 s, so one that is plugged in later appears without a restart. Static devices are tried for up to 3 s before the first `GET /devices` is answered, then every 5 s.

### Maximum master volume

An addition of minidsp-open. `GET /settings` returns `{"maxVolumeDb":null}`, or a number when a ceiling is set. `POST /settings` takes the same field, saves it and returns it. The value is -127.0 to 0.0 in steps of exactly 0.5 dB; another one gets 400. A fresh installation has no ceiling.

- **Absolute** volumes above the ceiling are lowered to it, relative changes stop at it, and the answer shows the volume that was set. This holds for master settings, `/config`, snapshots, volume commands over the raw WebSocket and TCP bridge, and ezBEQ on the board. A rattle request with a volume above the ceiling gets 400 before anything plays. `/play` uses the current volume and never raises it.
- **Lowering the ceiling** turns down every connected device that is louder. The board answers 409 and saves nothing while it plays a signal or does a long job. If saving or turning down fails, the answer is 500 and the new ceiling applies all the same, as `GET` shows. For the daemon, a MiniDSP that is gone or doesn't answer within 2 s is no failure.
- The daemon also turns a louder device down when it appears or comes back. If that fails it tries again every second and keeps the device.
- **Where it is kept:** on desktop in `settings.json` in `minidsp-open` below `~/.config` (or `%APPDATA%`; the temporary folder if there is no home folder), on the board in its NVS (namespace `settings`). `max_volume_db` in the config file wins at startup; without it the saved value applies, also a saved "none". An invalid value in either file stops the daemon from starting.
- **The CLI** is bound by it through `--daemon-url`, the daemon's socket or a TCP bridge of minidsp-open. Over a bridge it can't see the ceiling, so a volume that reads back quieter than requested counts as set, with a warning. Direct USB doesn't read the daemon's settings and still requires the exact value.
- The MiniDSP's knob and IR remote bypass it, and every client on the LAN can change it. It is not authentication.

### Browser origins

Different from minidsp-rs on purpose. Only requests with an `Origin` header are checked, so ezBEQ's server, Home Assistant, the CLI and scripts are never affected, whatever name they use for the host.

A browser page may send POST, PUT, PATCH and DELETE and open WebSockets if its origin is one of these. Any other, `null` included, gets 403:

- `localhost`, or a name without a dot such as `http://nas:5380`
- a name ending in `.local`, `.lan`, `.home`, `.home.arpa`, `.internal` or `.localdomain`
- a loopback, private, link-local or Tailscale address (RFC 1918, `100.64.0.0/10`, `fc00::/7`, `fe80::/10`)
- any IP address, if the request goes to that same address
- the `cors_origin` of the config file (desktop); `"*"` allows every origin

A page under a public DNS name is refused even if the request goes to that name, because DNS rebinding looks exactly like that. To use your own public name in a browser, set it as `cors_origin` on desktop, or open the IP address or `.local` name instead. A GET isn't refused, but its answer names allowed origins only, and so does the answer to a preflight.

## Additive Features

These routes and commands are not part of the contract with minidsp-rs. `GET /openapi.json` has their schemas.

Both builds:

| Route | Function |
|---|---|
| `GET /devices/{id}/config` | The whole configuration with its [provenance](#config-readback-provenance) |
| `POST /devices/{id}/config/restore-mutes` | [Conditional mute restore](#conditional-output-mute-restore) |
| `GET /devices/{id}/snapshot` | [Backup](ref-device-state-recovery.md#snapshots) of every preset. 409 with the incomplete backup if some of it isn't known |
| `POST /devices/{id}/snapshot` | Restores a backup, checks it with a new one and returns that. 400 for a backup of another unit or an invalid one, 409 for an incomplete one |
| `POST /devices/{id}/snapshot/learn` | Loads and reads every preset, keeps the result, and answers like `GET`. The same as `GET` where presets can be read |
| `POST /devices/{id}/preset/copy` | [Copies](ref-device-state-recovery.md#copying-a-preset) what is stored in the active preset to the others |
| `POST /devices/{id}/preset/reset`, `/preset/{n}/reset`, `/preset/reset-all` | [Reset to defaults](ref-device-state-recovery.md#reset-to-defaults) |
| `POST /devices/{id}/reboot` | Restarts the MiniDSP |
| `POST /devices/{id}/peq/reset`, `GET /devices/{id}/peq/default-frequencies` | Resets all PEQ bands of the active preset; the bands' usual frequencies |
| `GET /devices/{id}/tokens`, `GET /devices/{id}/verify-program` | [Modification tokens](#modification-tokens); the check byte at `0xFFA3` |
| `POST /devices/{id}/measurement-mode`, `/measurement-mode/restore` | [Measurement mode](#measurement-mode) |
| `POST`, `GET /devices/{id}/play`, `POST /devices/{id}/play/stop`, `POST /sync` | [Measurement signals](ref-playback.md) over USB audio |
| `POST`, `GET /devices/{id}/rattle`, `POST /devices/{id}/rattle/stop` | [Rattle finder](ref-playback.md#rattle-finder) |
| `GET`, `POST /devices/{id}/display` | `brightness` and `idle_time`, 0 to 255 each, on models with a display |
| `GET`, `POST /devices/{id}/dre` | `{"enabled":true}`, on models with DRE |
| `GET /devices/{id}/bm` and the routes below it | [Bass management](#models-with-bass-management) |
| `GET`, `POST /settings` | [Maximum master volume](#maximum-master-volume) |
| `GET /openapi.json`, `GET /llms.txt` | Descriptions of the API |

Board only:

| Route | Function |
|---|---|
| `GET /` and `/api/1`, `/api/2`, `/api/3`, `/ws` | [ezBEQ](ref-ezbeq.md) web UI and its API |
| `GET /status` | Page with status, settings and rattle finder |
| `GET`, `POST /settings/beq-outputs` | The outputs that get BEQ filters on models whose inputs can't hold them ([details](ref-ezbeq.md#which-channels-get-the-filters)) |
| `/firmware`, `/update` | [Firmware updates](ref-firmware-updates.md) |
| `/debug/*` | [Log and diagnostics](ref-esp32-logging.md) |
| `/login`, `/logout`, `/settings/password` | [Password](#optional-esp32-password) |
| `/api/wifi/connect` | [WiFi setup](ref-esp32-boot.md), in the setup access point only |

CLI:

| Command | Function |
|---|---|
| `minidsp snapshot export FILE`, `snapshot import FILE` | Backup and restore. `export --allow-partial` writes an incomplete backup instead of refusing it |
| `minidsp bm status`, `bm channel`, `bm mixer`, `bm output-mixer` | [Bass management](#models-with-bass-management) |
| `minidsp --daemon-url URL rattle` | [Rattle finder](ref-playback.md#rattle-finder), through a daemon or board |

### Measurement mode

`POST /devices/{id}/measurement-mode` bypasses every PEQ band of the active preset and remembers the bypass switches; `/measurement-mode/restore` puts them back.

- 409 when the mode is already on, the current bypass switches aren't known, or another preset is active. A restore with nothing saved gets 404.
- A bypass switch that is written meanwhile (a filter loaded, a reset, a snapshot) keeps its new value when the mode ends.
- While the mode is on, exporting or learning a snapshot and copying the measured preset get 409, or `00` over the bridges, because the copy would lose which filters were on. The error contains `measurement mode is active`.
- The mode survives a restart of the daemon or the board.

### Models with bass management

The Flex HT, Flex HTx and DDRC-88BM have two matrices, with the bass management between them. None of this has been tried on such a unit. minidsp-rs and minidsp-open use the same names for the parts:

| CLI, `/config` | What it is |
|---|---|
| `input N gain`, `input N mute` | How much of input N's bass goes into the bass sum, **not** its level. All inputs are muted there on a new unit, which is normal: nothing is added to the bass sum yet. |
| `input N routing M` | The first matrix: 8 inputs and, as row 9, the bass sum, to 8 channels |
| `output N crossover 0` and `1` | The output's own crossover |
| `output N crossover 2` and `3` | The bass management's low pass and high pass, with 4 filters each on the Flex HT and HTx and 2 on the DDRC-88BM. `crossover all` leaves them alone; name them by number. minidsp-rs has them for the Flex HT and HTx only. |
| `bm output-mixer`, `/bm/output-mixer` | The second matrix: 8 channels to 8 outputs. minidsp-rs can't reach it. |

Device Console's own notes say what belongs together: when the bass management's low pass is bypassed, the first matrix connects each input to the output of the same number, and when it is on, the bass sum replaces the LFE there. minidsp-open changes only what it is asked to change.

The routes of minidsp-open, which answer 501 on every other model. Fields that are left out don't change:

| Route | Body |
|---|---|
| `GET /devices/{id}/bm` | What each input adds to the bass sum, and both matrices |
| `POST /devices/{id}/bm/channel/{ch}` | `gain_db`, `muted` |
| `POST /devices/{id}/bm/mixer/{row}/{col}` | `enabled`, `gain_db`, `polarity_inverted` of a cell of the first matrix |
| `POST /devices/{id}/bm/output-mixer/{row}/{col}` | The same for the second matrix |

### Modification tokens

The MiniDSP keeps a 4-byte modification token for each preset at `0xFFC8` and never changes one by itself. Device Console compares them with the files on its computer and, for a token it doesn't know, offers only "Initialize to default Settings" or "Disconnect". minidsp-rs never touches them. On devices with float32 values, both builds follow these rules:

1. **Changing single values keeps the preset's token**, unless something vouches for the preset's contents under that token: a reset token (the preset holds the defaults: `FE EF 8F CF`, or `FE ED BE AF` from Device Console), a matching Device Console file on this computer or, where presets can't be read, contents this controller knows completely or has stored. Then the preset gets one new random token before the first change. The next one is written only after its contents were stored, exported or looked up under the new token, or after a reconnect.
2. **Replacing a whole preset gives it a new token first**: flash blocks, a copy to the other presets, a reset, a restore. Only the replaced presets are affected. A finished reset of all presets ends with `FE EF 8F CF`, a reset of one preset keeps its new random token, and a finished restore ends with the token from the backup. While a whole preset is being written, its token is `FE EF 8F C0`, `C1` or `C2`: a controller that finds one of them later [puts the preset in order](ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off). `FE EF 8F C3` stays on a preset of which a part is missing, until it is written anew.
3. **A program on the TCP bridge or WebSocket that reads or writes the tokens itself**, as Device Console does, is left alone from then on, for as long as it is connected. The tokens it writes are kept, and its changes add none. The exceptions are whole presets: one it writes has `FE EF 8F C2` until both blocks are complete, and presets 1 to 3 have `C1` while the MiniDSP copies to them (`27`). Then they get new random tokens, which the program's own ones replace.
4. If the tokens can't be read, the change is made anyway, and single values add none.
5. A firmware update and the MiniDSP's own settings (`04 FF …`) change no token, because they aren't part of a preset.

So a film loaded from ezBEQ leaves the token of a preset alone that nobody keeps a copy of, as with minidsp-rs. The desktop server up to version 0.2.1 wrote a new token after every change, which brought up Device Console's dialog after every film.

What this can't tell where presets can't be read: a program that changes a preset without a new token is noticed by the values the MiniDSP [reports](#config-readback-provenance), such as gains, delays and mutes, which are compared at every config read and backup, but not by filters and routes. A preset reset by an older version and changed by minidsp-rs since then still carries the reset token, so its filters are taken for the defaults until something writes to it here.

## Optional ESP32 password

Off by default; without one nothing changes for clients. It is set on `/status` under "Device password", or in the first WiFi setup. While it is set, every HTTP request and WebSocket needs a login, the TCP bridge and the UDP beacons stop, and mDNS stays public. In the setup access point the password still applies. What it protects against and how to recover from a lost one: [SECURITY.md](../SECURITY.md).

A client sends one of these:

- Basic authentication with the user `admin` and the password.
- `Authorization: Bearer TOKEN` with the token from `POST /login {"password":"…"}`.
- The session cookie that the login sets: `minidsp_session=…; Path=/; HttpOnly; SameSite=Strict`.

| Route | Function |
|---|---|
| `POST /login` | Returns the token and sets the cookie |
| `POST /logout` | Ends that session |
| `GET /settings/password` | Returns `passwordSet` |
| `POST /settings/password` | `{"current":"…","new":"…"}` or `{"current":"…","clear":true}`. `current` is required when a password is set. Ends every session and WebSocket |

- A session ends after 30 minutes without use, after 12 hours, and at a restart. A WebSocket with Basic authentication stays open until the password changes.
- Missing or wrong credentials get 401. Native clients also get `WWW-Authenticate: Basic`; requests from a browser (with `Origin`, `Referer` or `Sec-Fetch-Mode`) don't, so that it shows no dialog, and opening a page leads to `/login`.
- A wrong `current` gets 403. After several failures, 429 with `Retry-After`.
- Passwords have 1 to 128 bytes of UTF-8. Plain HTTP doesn't encrypt them.

| Client | With a password on the board |
|---|---|
| The board's pages (ezBEQ, `/status`, `/update`) | Work after a login in the browser |
| ezBEQ on a computer | Works through minidsp-open's CLI, see below |
| Home Assistant `xuio/minidsp-rs-hass` | Basic through `http://admin:ENCODED_PASSWORD@BOARD:5380`. From its source, not tried. The URL may appear in debug logs |
| Home Assistant `jprouty/hass-minidsp-rs` | Can't log in without a change |
| Home Assistant `BadLiveware/minidsp-rs-homeassistant` | Can't log in; it refuses URLs with credentials |
| Home Assistant RESTful Command | Works with a username and password, or a Bearer header |
| CLI of minidsp-rs | Can't log in; it doesn't send credentials from a URL |
| Device Console, MiniDSP's mobile app | Can't log in; the TCP bridge is off |

For ezBEQ on a computer, point `exe` to minidsp-open's binary:

```yaml
exe: /usr/local/bin/minidsp
options: '--daemon-url http://BOARD:5380 --password-file /config/minidsp-password'
```

Leave out `wsDeviceId` and `wsIp`, because ezBEQ's direct WebSocket has no setting for credentials. It splits `options` at spaces, so the path can't contain any.

`--password-file` wins over `MINIDSP_PASSWORD`. One line break at the end of the file is removed; the variable is used exactly as it is. There is no option for the password itself, because ezBEQ logs its command lines. `tools/ota-push.sh` takes the password in the same two ways. Protect the file and the environment of the service.
