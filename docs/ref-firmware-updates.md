# Firmware Updates on the ESP32

How to update the board's firmware over WiFi, what happens when an update fails, and how to make a release. The ezBEQ page and catalogue update separately ([how](ref-ezbeq.md#how-an-update-is-applied)).

## What an update changes

An update over WiFi (OTA) replaces the firmware and nothing else. It never changes the bootloader, the partition table, the settings or the `storage` partition ([partitions](ref-esp32-boot.md#partitions)).

The board has two 3 MB app slots, `ota_0` and `ota_1`. The new image goes to the slot that isn't running. The boot slot switches only after ESP-IDF's `esp_ota_end()` has validated the whole image (header, segments, appended SHA-256). A failed or interrupted update leaves the running firmware untouched.

A slot holds 3,145,728 bytes. A release image takes about 2,790,000 and a debug image about 2,900,000, because `[profile.dev]` in `app-esp32/Cargo.toml` sets `opt-level = "s"` and leaves the checks out of third-party crates. An unoptimised one is 4.7 MB and doesn't fit. The board refuses an image that is too big, and so does `tools/release-firmware-manifest.py`.

These need USB:

- the first installation
- a new bootloader or partition table
- a board last flashed before version 0.2.0, which has no second app slot

| Way | WiFi and settings (`nvs`) | `storage` |
|-----|---------------------------|-----------|
| `tools/flash-esp32.sh --port PORT`, from a checkout | kept | Rewritten with the current ezBEQ bundle. The board's [preset files](ref-esp32-boot.md#preset-files) are lost. `--skip-storage-flash` leaves it alone |
| A release's `-full.bin` at `0x0` ([first install](../README.md#first-install)) | erased, because the merged image covers them | not touched |

Both erase `otadata`, so the bootloader starts `ota_0`, the slot just written, even if the board had last updated itself into `ota_1`.

### Bootloader compatibility

A board keeps the bootloader of its last USB flash. If that was an ESP-IDF 5.4 build, it stays through every update over WiFi, even if the app uses a newer ESP-IDF.

Use `tools/flash-esp32.sh` for the first move to ESP-IDF 6.x, so that the bootloader and the app come from the same build. Later 6.x builds can go over WiFi, as long as the partition table and the bootloader don't have to change.

## Installing an image

```bash
tools/ota-push.sh --board http://BOARD:5380                  # build a release image, upload it, wait for the restart
tools/ota-push.sh --board http://BOARD:5380 --debug          # the same with a debug image
tools/ota-push.sh --board http://BOARD:5380 --bin app.bin    # an image you have, such as one from a release
curl --data-binary @app.bin "http://BOARD:5380/firmware?sha256=$(shasum -a 256 app.bin | cut -d' ' -f1)"
```

The board's page `/update` does the same in a browser. It shows the status, takes an image, and checks for and installs the latest release.

- Upload the app image: `minidsp-open-esp32-X.Y.Z.bin` from a release, or what `elf2image` makes from a build.
- The board refuses a file without the header of an ESP32-S3 app (chip id 9), such as an ELF or the `-full.bin` image for USB, a file bigger than a slot, and one whose SHA-256 differs from the one given. The SHA-256 is optional: query parameter `sha256` or header `X-Firmware-SHA256`.
- `ota-push.sh` waits up to 120 s for the board to come back on the other slot. If the answer to the upload is lost, it reports a failed upload only when the board is still up on the same slot and not restarting. Otherwise it waits as usual and reports what comes up, including a rollback.
- If the board has a password, give `ota-push.sh` `--password-file FILE` or `MINIDSP_PASSWORD`.

## Installing a release

The board reads `https://github.com/Averyy/minidsp-open/releases/latest/download/firmware.json` two minutes after boot and then once a day. It only records the result. Someone has to start the installation, with `POST /firmware/update` or on `/update`.

`tools/release-firmware-manifest.py` writes `firmware.json` in the release workflow:

```json
{
  "version": "0.2.1",
  "chip": "esp32s3",
  "app": {"name": "minidsp-open-esp32-0.2.1.bin", "size": <bytes>, "sha256": "<hex>"},
  "full": {"name": "minidsp-open-esp32-0.2.1-full.bin", "size": <bytes>, "sha256": "<hex>"},
  "releaseNotesUrl": "https://github.com/Averyy/minidsp-open/releases/tag/v0.2.1"
}
```

The board downloads `app` from the same release over HTTPS (ESP-IDF certificate bundle) and checks its size and SHA-256 against this file. It installs only a version newer than the running one. Versions compare as in semver, and a pre-release sorts before its release. GitHub never returns a pre-release as the latest release, so boards don't see them.

## Rollback

`CONFIG_BOOTLOADER_APP_ROLLBACK_ENABLE=y`. A new image starts as `pendingVerify`. `ota::start_health_check` confirms it after 30 s, once the board can be reached:

- the HTTP server with the `/firmware` routes is listening, and
- WiFi is connected, or no WiFi is saved and the board is on its setup AP.

If that doesn't happen within 3 minutes, the board marks the image as invalid and restarts into the previous slot. A crash or a watchdog reset before the confirmation also ends in the previous slot.

So a build that breaks WiFi, the HTTP server or the start undoes itself, and a fix can go over WiFi. A build that can be reached but is broken in another way stays. Install a fixed build or the image of an earlier release.

## HTTP API

| Route | Answer |
|-------|--------|
| `GET /firmware` | the status below |
| `POST /firmware` | Takes the raw app image as the body. 200 `{"status":"rebooting","from":"<version>"}`. The restart follows after about 2.5 s, or when running requests have finished. Not available on the setup AP |
| `POST /firmware/check` | 202, then the result is in `latest`. 409 while a check is pending and for 30 s after one, also a failed one |
| `POST /firmware/update` | 202, then the result is in `progress`, also a refusal such as a release that isn't newer |
| `GET /update` | the web page |

An upload gets 400 for an image that the board refuses, 411 without `Content-Length`, and 500 when writing fails. An upload or `/firmware/update` gets 409 while audio plays, another update runs or a program sends the MiniDSP a new firmware of its own, an upload also during a long job such as a snapshot restore. An upload takes about 22 s, the first 10 s for erasing the slot. While an update runs, pages and reads are answered, usually within a second, but nothing can be played.

Fields of `GET /firmware`:

| Field | Meaning |
|-------|---------|
| `version` | the version in `app-esp32/Cargo.toml` |
| `build` | `vX.Y.Z` in a release build (`MINIDSP_BUILD_REV`), else the output of `git describe --always --dirty` |
| `runningSlot`, `slotState` | `ota_0` or `ota_1`; `valid`, `pendingVerify` or `unknown` |
| `uptimeSec` | seconds since boot |
| `lastInvalidSlot` | the slot whose image was rolled back, until another image is written there. `/update` uses it to say so |
| `latest` | the last check: `version`, `updateAvailable`, `releaseNotesUrl`, `checkedAtUptimeSec`, `error` |
| `progress` | the last update: `source` (`upload`, `release`), `state` (`checking`, `writing`, `rebooting`, `failed`), `bytesWritten`, `totalBytes`, `error` |

Fields without a value are left out.

Images aren't signed, and HTTP isn't encrypted. Without the optional password anyone who can reach port 5380 can install firmware ([security](../SECURITY.md)).

## Cutting a release

1. Set `version` in the root `Cargo.toml` (`[workspace.package]`) and in `app-esp32/Cargo.toml`. It must stay above `0.1.12`, because ezBEQ reads `minidsp -V` ([CLI contract](ref-compatibility.md#cli-contract)).
2. Pin `averyy/usb_host_uac2` in `app-esp32/Cargo.toml` to the exact version in the ESP Component Registry that the firmware was tested with, now `0.4.0`. Build with `tools/esp-cargo build --release` against the registry and commit the updated `app-esp32/components_esp32s3.lock`. Both workflows cache against that file.
3. In `CHANGELOG.md`, rename `## Unreleased` to `## [X.Y.Z] - YYYY-MM-DD`, put a new empty `## Unreleased` above it and add the `[X.Y.Z]:` link at the bottom. `tools/release-notes.py X.Y.Z` prints what the release page will show: that section, with relative links pointed at the tag, and a list of the downloads.
4. Optional dry run: start the Release workflow by hand (`workflow_dispatch`). It uploads the artifacts without publishing, and takes the Unreleased section if the version has none.
5. Tag `vX.Y.Z` and push the tag. The workflow checks the tag against both Cargo versions and the changelog, tests, builds the firmware and the Linux and Windows programs, and publishes them on the [releases page](https://github.com/Averyy/minidsp-open/releases) with `firmware.json`, `SHA256SUMS` and the changelog section as notes.
6. On a Mac, run `tools/release-macos.sh X.Y.Z`. It builds the tag for Apple silicon and Intel, uploads both programs to the release and adds them to `SHA256SUMS`. With `--no-upload DIR` it only builds them into `DIR`.

A version without a `-` becomes the latest release, which boards look for. One such as `X.Y.Z-rc.1` is published as a pre-release.
