# ezBEQ Integration

How ezBEQ and minidsp-open work together. Read this to configure ezBEQ for a
model, or to work on the board's ezBEQ page, its catalogue or its updater.

ezBEQ loads per-movie bass EQ: a user picks a title from a community catalogue,
ezBEQ writes its filters into the MiniDSP's input PEQ, and clears them
afterwards. There are two setups:

- **On a computer**, the `minidsp` binary replaces minidsp-rs under an unchanged
  ezBEQ.
- **On the ESP32 board**, the board serves the ezBEQ web page and does the
  backend work itself.

What was tested is in [PROGRESS.md](../PROGRESS.md), and what still needs
checking by hand is in the
[manual hardware checks](ref-live-validation.md#manual-hardware-checks).

- ezBEQ: https://github.com/3ll3d00d/ezbeq (docs: https://ezbeq.readthedocs.io/en/latest/), by 3ll3d00d
- Catalogue: https://github.com/3ll3d00d/beqcatalogue

## How ezBEQ talks to minidsp-rs

The upstream behaviour here was read from ezBEQ at
[`bd981bf`](https://github.com/3ll3d00d/ezbeq/tree/bd981bf778f76e5ffc7b0ecbfff94c82c4320321).
ezBEQ doesn't use minidsp-rs as a library. It runs the `minidsp` binary.

### Loading filters

ezBEQ writes a temp file with one command per line and runs
`minidsp -f <tempfile>`:

```
input 0 peq 0 set -- 1.0003468 -1.9990215 0.9986773 1.9990215 -0.9990241
input 0 peq 0 bypass off
input 1 peq 0 set -- 1.0003468 -1.9990215 0.9986773 1.9990215 -0.9990241
input 1 peq 0 bypass off
input 0 peq 1 set -- 1.0124892 -1.9710445 0.9594107 1.9710445 -0.9718999
input 0 peq 1 bypass off
...
input 0 peq 7 bypass on
input 1 peq 7 bypass on
...
input 0 peq 9 bypass on
input 1 peq 9 bypass on
```

- Used slots: write 5 biquad coefficients (b0, b1, b2, a1, a2) + `bypass off`
- Unused slots: just `bypass on` (old coefficients left in place, doesn't matter)
- The same filter is written to every channel in the route (input 0 and input 1)
- ezBEQ puts `config {n}` first when the target slot isn't the active one. With `slotChangeDelay` set it switches the slot in a separate run, then waits

### Clearing filters

Same mechanism with no filters: every PEQ slot gets `bypass on`, then the
inputs are unmuted and set to 0 dB:

```
input 0 peq 0 bypass on
input 1 peq 0 bypass on
input 0 peq 1 bypass on
...
input 0 peq 9 bypass on
input 1 peq 9 bypass on
input 0 mute off
input 0 gain -- 0.00
input 1 mute off
input 1 gain -- 0.00
```

No identity biquads are written and no earlier state is restored.

### Reading state

ezBEQ runs `minidsp -o jsonline` and reads the preset, volume and mute from the
first line. It then runs `minidsp probe` for serial numbers.

### Live monitoring

When `wsDeviceId` is set, ezBEQ opens
`ws://{wsIp}/devices/{wsDeviceId}?levels=true&poll=true`. `wsIp` includes the
port and defaults to `127.0.0.1:5380`. `wsDeviceId` is the zero-based device
index.

A message with a filled `master` makes ezBEQ save `<device>.json` and send its
state to every open page. It does so from another thread than its own changes, so
both can write the file at once and the change fails with status 500. The server
fills `master` only when it has changed.

## Device layout in ezbeq.yml

This is how ezBEQ knows where each device's PEQ is:

```yaml
devices:
  minidsp24:
    cmdTimeout: 10
    exe: minidsp
    ignoreRetcode: true
    options: ''
    type: minidsp
    wsDeviceId: 0
    descriptor:
      name: 2x4
      fs: 96000
      routes:
      - name: input
        biquads: 10
        channels: [0, 1]
        slots: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
      - name: crossover
        biquads: 4
        channels: [0, 1, 2, 3]
        slots: []
        groups: [0, 1]
      - name: output
        biquads: 10
        channels: [0, 1, 2, 3]
        slots: []
```

A device entry takes either a `descriptor` like this or a `device_type`: `24HD`,
`DDRC24`, `DDRC88`, `HTx`, `4x10`, `10x10`, `SHD` or `8x12CDSP`. With neither,
ezBEQ uses the `24HD` layout. `SHD` uses the `DDRC24` layout. `sw_channels`
picks the output channels that get the filters on `DDRC88`, and `channels` the
channels on `HTx`. Which input of a Flex HT or HTx carries the LFE depends on the
source: the usual order has it third over HDMI and fourth over USB. ezBEQ's default
is the fourth (`channels: [3]`).

### Models that need a `descriptor`

ezBEQ calculates the filters, so a wrong `fs` gives wrong ones. Its own layouts
don't fit these models, with minidsp-rs or minidsp-open:

| Model | What it needs |
|---|---|
| 2x4 HD or Flex converted to 48 kHz | the layout above with `fs: 48000` |
| SHD, SHD Studio, SHD Power | the layout below. Their DSP runs at 96 kHz, and ezBEQ's `SHD` type calculates for 48 kHz. |
| Flex HT or HTx with DSP version 113 | the layout below with `fs: 48000` and the subwoofers' outputs as `channels`. This firmware has no input filters, and ezBEQ's `HTx` type chooses them because our version number is above 0.1.12. |
| Flex Eight DL | the layout below with `fs: 48000` and outputs 0 to 7 |

```yaml
    descriptor:
      name: SHD
      fs: 96000
      precision: float32
      routes:
      - name: output
        biquads: 10
        channels: [0, 1, 2, 3]
        slots: [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]
```

`minidsp probe` shows the DSP version. `precision: float32` makes ezBEQ use the
catalogue's corrected filter values. A film takes up all filters of the channels
listed here, so keep your own filters on other outputs.

## Desktop: drop-in replacement

On Linux, macOS and Windows, users replace `minidsp-rs` with our `minidsp`
binary and keep the same ezBEQ configuration. ezBEQ keeps its own catalogue and
web page. The CLI, HTTP, WebSocket, TCP and UDP contract is in
[ref-compatibility.md](ref-compatibility.md).

## ESP32 hosted ezBEQ contract

The page is the upstream **2.13.5** React build, and the firmware implements the
backend it calls. We don't fork its components or change its generated
JavaScript and CSS. The only change to the upstream HTML is a script tag that
loads the board's adapter. Catalogue content and device profiles are upstream
data, refreshed automatically. A new UI version is a deliberate change.

### Bundle and storage

Build with `uv run tools/build-catalogue.py --output-dir DIR`. `DIR` must be new,
empty or an earlier bundle. The builder works in a temporary directory next to it
and swaps the result in after every check passes, so a failed build leaves the
earlier bundle as it was. All beqcatalogue files come from one commit, the head
of `master` when the build starts.

Boards download the published copy from GitHub Pages
(`https://averyy.github.io/minidsp-open`). `.github/workflows/catalogue-sync.yml`
runs every four hours and rebuilds when the upstream catalogue revision or the
repo commit differs from the deployed manifest's `catalogue_version` and
`repo_build_stamp`. Scheduled runs need the `CATALOGUE_PAGES_ENABLED` repository
variable set to `true`; a manual run always goes.

The builder fails if the manifest files plus the manifest exceed **8,000,000
bytes**, or the manifest itself exceeds 8192 bytes. The board keeps the bundle in
its `storage` partition, `0x9E0000` bytes
([partitions](ref-esp32-boot.md#partitions)). The updater downloads only the files
listed in `manifest.json`:

| File | Purpose |
|------|---------|
| `catalogue.bin` | BEQ v3, 96 kHz coefficients and digest-prefix binary index |
| `database.json.gz` | Compressed slim browser listing, served as `/database.json` with gzip encoding |
| `entry-metadata.jsonl` | `[id, title, author]` per entry; catalogue.bin records point at each row |
| `recent-changes.jsonl` | What's New rows from the last 180 days, newest first |
| `authors.json`, `filterauthors.json`, `years.json`, `audiotypes.json`, `contenttypes.json`, `languages.json` | Startup facets; years are descending integers |
| `version.txt` | Site version: build stamp, catalogue revision, UI version and content hash |
| `catalogue-built-at.txt` | Bundle build time, for the feed before the board has a clock |
| `ui/*` | Upstream UI, WOFF2 fonts and shared shim; unused gzip/Brotli/WOFF siblings are omitted |
| `licenses/*` | ezBEQ's LICENSE extracted from the pinned wheel, beqcatalogue's published LICENSE and attribution |

`database.json` (the full published database) and `overviews.json.gz` (digest to
overview) are **Pages-only**. They aren't in the manifest and the board never
stores them. `version.txt` is in the manifest, but the updater writes it itself
as the last step.

#### How an update is applied

1. Fetch `version.txt`, and `manifest.json` only if that version calls for an
   update. A bundle with an older build stamp never replaces a newer one.
2. Delete leftover `.part` files. Skip files that already have the manifest's
   size and SHA-256.
3. Plan by 4096-byte blocks, keeping 64 KiB free. When space permits, the data
   files are all downloaded before any is replaced. Otherwise the plan first
   drops `database.json.gz`, then goes file by file, and as a last resort deletes
   each old file before downloading its replacement. `ui/index.html` goes last.
4. Write the `.update-incomplete` marker. While it exists no version counts as
   installed, so the next check runs the update again.
5. Download each file to `<name>.part`, check size and SHA-256, then rename it
   over the old one. A file that a request is reading is retried for 30 s.
6. Write `version.txt`, remove the marker, then delete files the manifest no
   longer lists. Old UI assets stay until this point so the old page still loads.

The board checks 30 s after the updater starts, then every 24 hours. After a
failed check it retries after 5 minutes, doubling up to an hour. It writes nothing
while audio plays. A missing catalogue entry or UI file also starts a check, at
most once in 5 minutes. Until the page is installed, the board answers UI requests
with 503 and `"status":"initializing"`. `/debug/updater` shows the state
([updater routes](ref-esp32-logging.md#updater-routes)).

A release build always uses the GitHub Pages copy. To test another one, build with
`tools/esp-cargo build --features dev-updater-override` and send its address to
`POST /debug/updater`. The address is kept in NVS until it's cleared, and a build
without the feature ignores it. `tools/flash-esp32-with-site.sh` does this with a
temporary local site. If you skip its build or flash step, the firmware on the
board must already have the feature.

#### catalogue.bin

BEQ v3 has a 12-byte header: `BEQ\x03`, then the entry count and sample rate as
little-endian u32. A sorted index holds 8-byte digest prefixes and u32 absolute
record offsets. Each record holds a u8 filter count (high bit: optimised), an f32
MV adjustment, count x five f32 coefficients, then a u32 byte offset into
`entry-metadata.jsonl`. That row has the full digest, title and author, so the
firmware names a loaded slot itself. Repeated full digests keep the first
published entry. Distinct digests sharing a prefix fail the build. Old BEQ v2
indexes are still read; their entries show the digest as the title.

The builder takes the `float32-96k` profile named by
`beqcatalogue/docs/devices/index.json` and checks its SHA-256, schema, rate,
precision and loading model. Coefficients are in `b0,b1,b2,a1,a2` order with
additive feedback: **do not negate a1 and a2 again**. An entry uses the published
coefficients only when its full digest matches and the filter counts are equal,
and its authored coefficients otherwise. A missing or invalid profile fails the
build unless `--allow-authored-fallback` is given. Entries that can't be
represented are skipped with a warning, and more than 1% of them fails the build.

### Which channels get the filters

An entry has up to 10 filters. The board writes each of them to every channel of a
stage, the inputs first:

| Model | Where an entry goes |
|---|---|
| 2x4 HD, Flex, Flex Eight, miniSHARC, Flex HT and HTx with DSP version 115 | all inputs |
| miniDSP 2x4, 10x10 HD (6 filters per input), 4x10 HD, NanoDigi (5) | all inputs, and what doesn't fit there to the chosen outputs |
| DDRC-24, SHD models, Flex DL, Flex Eight DL, DDRC-88BM, Flex HT and HTx with DSP version 113 | the chosen outputs |
| C-DSP 8x12 v2 | can't be loaded (below) |

The outputs are chosen on `/status`, under "Outputs for BEQ filters". The section
appears only if the inputs hold fewer than 10 filters, and nothing is chosen at
first, so nobody's own output filters are overwritten without asking: a film takes
up every filter it can use there and switches the rest of them off. Until outputs are
chosen, an entry that doesn't fit is refused with that explanation.
`GET /settings/beq-outputs` returns
`{"inputBands":10,"outputCount":4,"outputs":[],"serial":912345}`, and POST takes
`{"outputs":[2,3]}`, counted from 0. The board remembers the choice for each MiniDSP
by its serial. A POST can name the `serial` it is meant for and gets 409 if another
MiniDSP is connected by now, and also while the board plays a signal or does a long job.
Taking an output off the list gets 409 as long as filters of a loaded film would stay there.

The catalogue holds filters for 96 kHz. For a DSP that runs at 48 kHz the board
converts each one when it loads it. Over the whole catalogue the result stays within
0.06 dB of the original between 10 and 200 Hz (calculated). The C-DSP 8x12 v2 runs at
192 kHz, where rounding to 32 bits would move filters this low by up to 20 dB, so
entries are refused there. The older fixed-point models round more than the current
ones ([how much](ref-legacy-devices.md#dialect-system)). An uploaded text isn't
converted: its values must be made for the DSP's own rate.

Only a 2x4 HD has been tried, with films on its inputs.

### Browser adapter

`app-esp32/static/ezbeq-shim.js` is the only source. The builder copies it into
`ui/ezbeq-shim.js`. The firmware serves that copy at `/ezbeq-shim.js`, or its
embedded copy when the bundle has none. With a board password set, the login
script is prepended.

- It answers the page's `load catalogue` message itself: it loads
  `/database.json` from the board and hands the page one `CatalogueEntries`
  message.
- It caches that listing in IndexedDB under the site version from the board's
  `Catalogue` message, so the listing isn't fetched again on each visit.
- It then fetches `overviews.json.gz` from the updater's base URL (from
  `/debug/updater`, default the GitHub Pages site), caches it by site version and
  sends the entries again. If that fails, the listing works without summaries.
- It adds a **Board status** link (`/status`) after "Pair Mobile App", in the
  toolbar or the phone menu.

`/database.json` is the stored `database.json.gz`, sent gzip encoded with an
`ETag`. While an update has it deleted, the board answers 503 and starts an
update check if none is running, and the shim takes `database.json.gz` from the
updater's base URL itself.

### HTTP and WebSocket behaviour

One USB device appears as `master`, with four one-based slots. REST changes
return the device object; `GET /api/2/devices` wraps it by name, and the
WebSocket wraps it in a `DeviceState` message.

- A slot's `active` flag comes from the MiniDSP's current preset, so a preset
  change from anywhere shows. Slot titles are what ezBEQ last loaded.
- A preset copy or reset through the board's HTTP API updates the slots to match.
- Input gains are saved with the preset. The slots show what the board knows of
  each preset's gains and mutes. Ones that were set elsewhere, for example with
  `/config` or the CLI, show up after about 2 s.
- The board remembers which films it loaded for each MiniDSP it has seen, so the
  titles are still there after a restart. A preset that was reset elsewhere
  meanwhile shows as empty. A backup doesn't hold titles, so a restore clears them.
- On models with bass management the input gains belong to the
  [bass sum](ref-compatibility.md#models-with-bass-management). The page doesn't get
  them, and a clear leaves them alone.
- `optimisation` is always null, which hides the optimisation toggle. A loaded
  slot still reports `coefficients` as `optimised` or `standard`. A PATCH that
  turns optimisation off gets 400.

Routes:

| Route | What it does |
|-------|--------------|
| `GET /api/2/devices` | Device and slot state |
| `GET /api/1/devices/master/levels` | One level reading |
| `PUT /api/1/devices/master/filter/{slot}` | Load an entry: `{"entryId": "<digest>"}` |
| `DELETE /api/1/devices/master/filter/{slot}` | Clear: bypass the filters of the inputs and of the chosen outputs, input gains to 0 dB, unmute |
| `PUT /api/1/devices/master/config/{slot}/active` | Activate a slot |
| `PATCH /api/3/devices/master` | Per slot: input gains and mutes, output gains and mutes, entry load or clear, activation. Mute or a lower volume comes before the slots, a louder volume and unmute after them |
| `PUT /api/1/devices/master/commands` | Upload biquad coefficient text |
| `GET /api/1/whats-new?since=&limit=` | Recent catalogue changes |
| `GET /api/1/version` | Firmware version |
| `GET /api/1/{authors,filterauthors,years,audiotypes,contenttypes,languages}` | Filter lists |
| `GET /api/1/search` | Empty list; the page searches the listing itself |
| `GET /api/1/catalogue/filters` | JSON 404: filter comparison isn't available |

- Routes that talk to the MiniDSP answer 409 during playback, when it stays busy for
  1 s, while a program on the bridge writes a preset or FIR filter, and for a slot whose
  preset is [only partly written](ref-device-state-recovery.md#when-the-write-of-a-preset-breaks-off).
  Nothing has changed then, and the slot isn't marked `ERROR`.
- A load, clear, upload or PATCH slot change that fails partway marks the slot
  `ERROR` and answers 500. If the MiniDSP stopped answering, the board first starts
  the change over once, except a PATCH with a volume or an unmute. A change also
  fails when someone selects another preset meanwhile.
- A load or clear switches all of the slot's filters off, writes them, and then
  switches the new ones on. So filters of two films never play together, which
  could be up to 35 dB too loud for a moment.
- When `PUT .../filter/{slot}` can't find the entry, the catalogue file is
  missing, or the metadata doesn't match the index, it answers 404 with `error`
  and `refreshStarted`, and starts an update check if one is due. PATCH starts the
  same check but answers 400.
- PATCH validates every field before changing anything. Master volume is -127 to
  0 dB and channel gains are -72 to 12 dB. Sending `active`, even `false`,
  activates the slot.
- An upload needs `commandType: "bq"`, `commands`, `slot`, one-based `inputs` and
  `outputs`, and `overwrite` (bypass the unused bands). It takes at most 10
  biquads. `filt` and `rs` get 400. An upload to inputs marks the slot `CUSTOM`.
- The What's New feed is newest first. It defaults to the last two weeks and 50
  entries; a limit of 0 or less means no limit. Freshness is computed when the
  bundle is built. The board takes the time from the `Date` header of its update
  check; before the first one, the two weeks count back from the bundle's build
  time.
- The page only shows the status code of a failure, so the board also sends the
  reason as an `Error` message on the WebSocket. The 404 above doesn't send one.

The `/ws` WebSocket takes up to four sessions and refuses a fifth (close code
1013). State sessions get `DeviceState` and `Catalogue` messages. A session that
sends `subscribe levels master` gets only `Levels`, four times a second. `ping`
gets `{"message":"Pong"}`. One worker thread prepares these pushes and the httpd
task sends them.

Like the original ezBEQ, the board pushes a new `DeviceState` when the preset,
volume or mute changed elsewhere: at once for a change through its own HTTP API,
otherwise with its next look at the MiniDSP, about 2 s later. Nothing is sent while
nothing changes, so a change made on the page itself doesn't come back twice. When
the MiniDSP has been away for 3 s, `connected` turns false and the page shows
"Device Unreachable"; volume and mute stay at their last values. `GET
/api/2/devices` reports the same, also when no MiniDSP was attached since the start.

`GET /api/2/devices` never waits for other work on the MiniDSP. While a film loads,
a backup is restored or a sweep plays, it answers with the last known state, so a
page opened then works. The other device routes wait or answer 409.

httpd runs one request at a time, so on weak WiFi a large file would hold up
every other request until it's sent. Stored files of 64 KB or more and
`/database.json` are therefore read into PSRAM and sent by the `http_send`
thread, one after another. It holds up to 4 MB at once; beyond that, files go
through their normal handlers again.

### Advancing the UI pin

`UI_VERSION` and `UI_WHEEL_SHA256` in `tools/build-catalogue.py` pin the PyPI
`ezbeq-2.13.5-py3-none-any.whl` to
`59a5dcae7a33c760b136816bf968bc9b19c52ca43cf0480fff1e2881e523dd08`. The
downloaded bytes must match; the builder never follows the latest release.

To move the pin, read the new tag's React services and backend contract, update
the version and digest, make any firmware changes, then rebuild. Before
publishing, check in a real browser: filter lists and What's New, browse, load
and clear, gains and mutes, uploads and errors, Levels and back, two clients,
reconnect and offline reload.

```bash
uv run tools/test-build-catalogue.py
cargo test
tools/esp-cargo build
uv run tools/build-catalogue.py --output-dir /tmp/ezbeq-site
```

To seed a board's storage, run
`tools/flash-esp32.sh --port PORT --board-url http://BOARD:5380`. It builds the
bundle and flashes the manifest's files into LittleFS.
`tools/flash-esp32-with-site.sh` tests the updater path instead.
