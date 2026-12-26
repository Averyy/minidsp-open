# Next steps

What is left after the full review on the `full-review` branch, in order. Details
stay in the linked files; [PROGRESS.md](../PROGRESS.md) lists every open item.

## Now

- [ ] Commit and push the clearer desktop error messages (`daemon/src/http/`), which are finished and tested.
- [ ] Open a pull request from `full-review` to `main`. CI runs only on pull requests and `main`, so the branch has never been built on Linux.
- [ ] Merge to `main`, best by 2027-01-01. The last commit there is from 2026-11-02, and GitHub turns off scheduled workflows in a public repository after 60 days without activity. Pushes to other branches may count, but that isn't confirmed. If the catalogue sync does stop, turn it back on in the Actions tab.

Merging changes no firmware or downloads; those need a release. It does change the
hosted page: the catalogue sync builds from `main`, so within about four hours it
publishes ezBEQ 2.13.5, and boards on 0.2.1 install it with their next catalogue
update. 2.13.5 calls the same routes and reads the same fields as 2.12.4, but it
hasn't been tried on a 0.2.1 board.

- [ ] After the merge, open the ezBEQ page on a 0.2.1 board, then load and clear a filter. If it fails, set `UI_VERSION` and its checksum in `tools/build-catalogue.py` back to 2.12.4.

## Without hardware

1. [ ] Resume long writes on the board after the MiniDSP stops answering, as a snapshot restore already does: ezBEQ loads, `preset/reset-all`, measurement mode and `/config`. Today the request fails and has to be sent again.
2. [ ] Keep stored presets on the board trustworthy when another program changes them: phase 1 of [token sync](TODO2-token-sync.md). The desktop already does this.
3. [ ] Close the two restart gaps on the board: a restore still owed to an unplugged MiniDSP, and a bypass switch changed in Device Console during measurement mode.
4. [ ] Share the rules for measurement mode, preset switches and raw bridge commands between desktop and board ([shared architecture](TODO3-shared-arch-codebase.md)). The review found several bugs where the two had drifted apart.
5. [ ] Compare the board's routes with `openapi.json` in a test, as the desktop's already are.
6. [ ] The rest of the optional board password, and faster password checks with the chip's SHA unit.

Everything here except item 5 changes firmware, so it needs the hardware session before a release.

## With hardware

1. [ ] The [first hardware session](TODO1-hardware-session.md): reads first, then writes, recovery and sound.
2. [ ] Find out why the 2x4 HD stops answering during long writes from the ESP32 ([bug notes](bug-usb-hid-write-stall.md)). First run long restores over direct USB from a computer, to tell which side causes it.
3. [ ] The [ESP32 sound checks](TODO1-esp32-usb-audio.md).

## Before a release

- [ ] The hardware session has passed.
- [ ] Set up the ESP32 toolchain again on the development Mac: `~/export-esp.sh` is missing. The `espup install` command is in [CONTRIBUTING.md](../CONTRIBUTING.md).
- [ ] Choose the version number and move the changelog's Unreleased section under it.

## Later

[Apple TV](TODO2-ATV-Companion.md), [Plex and Trakt](TODO3-Plex-Trakt-Int.md),
[12 V trigger](TODO4-12v-trigger.md), [PWR-ICE](TODO4-pwr-ice-compatibility.md),
MQTT for Home Assistant, and [Wi-DG parity](plan-widg-parity.md).
