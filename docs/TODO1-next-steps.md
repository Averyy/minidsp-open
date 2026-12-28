# Next steps

What is left after the full review on the `full-review` branch, in order. Details
stay in the linked files; [PROGRESS.md](../PROGRESS.md) lists every open item.

## Now

- [ ] Get every check on [pull request 1](https://github.com/Averyy/minidsp-open/pull/1) green, and run the desktop tests on a Mac (GitHub no longer does).
- [ ] Merge to `main`, best after the [hardware session](TODO1-hardware-session.md) and by 2027-01-01. If the session takes longer than that, the merge can go first, because it changes no firmware. The last commit there is from 2026-11-02, and GitHub turns off scheduled workflows in a public repository after 60 days without activity. Pushes to other branches may count, but that isn't confirmed. If the catalogue sync does stop, turn it back on in the Actions tab.

Merging changes no firmware or downloads; those need a release. It does change the
hosted page: the catalogue sync builds from `main`, so within about four hours it
publishes ezBEQ 2.13.5, and boards on 0.2.1 install it with their next catalogue
update. 2.13.5 calls the same routes and reads the same fields as 2.12.4, but it
hasn't been tried on a 0.2.1 board.

- [ ] After the merge, open the ezBEQ page on a 0.2.1 board, then load and clear a filter. If it fails, set `UI_VERSION` and its checksum in `tools/build-catalogue.py` back to 2.12.4.

## Without hardware

1. [ ] Keep stored presets on the board trustworthy when another program changes them: phase 1 of [token sync](TODO2-token-sync.md). The desktop already does this.
2. [ ] Close the two restart gaps on the board: a restore still owed to an unplugged MiniDSP, and a bypass switch changed in Device Console during measurement mode.
3. [ ] Share the rules for measurement mode, preset switches and raw bridge commands between desktop and board ([shared architecture](TODO3-shared-arch-codebase.md)). The review found several bugs where the two had drifted apart.
4. [ ] Compare the board's routes with `openapi.json` in a test, as the desktop's already are.
5. [ ] The rest of the optional board password, and faster password checks with the chip's SHA unit.

Everything here except item 4 changes firmware, so it needs the hardware session before a release.

## With hardware

One plan, in order: the [first hardware session](TODO1-hardware-session.md).

1. [ ] MiniDSP on the computer: reads, a backup, writes, then the long restores that tell which side causes the [write stall](bug-usb-hid-write-stall.md).
2. [ ] MiniDSP on the board: control, recovery and the [ESP32 sound checks](TODO1-esp32-usb-audio.md), first with the released USB driver, then with the updated one.
3. [ ] DSP firmware 2.0 at 96 kHz, then Device Console through both bridges.
4. [ ] The 48 kHz mode, only if someone needs it. It takes a new device profile first.

Before step 2, set up the ESP32 toolchain again on the development Mac:
`~/export-esp.sh` is missing. The `espup install` command is in
[CONTRIBUTING.md](../CONTRIBUTING.md).

## Before a release

- [ ] Steps 1 to 5 of the hardware session have passed. DSP firmware 2.0 (step 6) should pass too; if it doesn't, the release notes say so.
- [ ] The desktop tests pass on a Mac (command in [CONTRIBUTING.md](../CONTRIBUTING.md)).
- [ ] Choose the version number and move the changelog's Unreleased section under it. Builds of this branch still report 0.2.1; until then, `/devices/{id}/play/stop` in `GET /openapi.json` tells them apart from the released 0.2.1.

## Later

[Apple TV](TODO2-ATV-Companion.md), [Plex and Trakt](TODO3-Plex-Trakt-Int.md),
[12 V trigger](TODO4-12v-trigger.md), [PWR-ICE](TODO4-pwr-ice-compatibility.md),
MQTT for Home Assistant, and [Wi-DG parity](plan-widg-parity.md).
