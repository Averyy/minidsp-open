# Next steps

The order of the open work after the review on the `full-review` branch. Details are in
the linked files, and [PROGRESS.md](../PROGRESS.md#open-work) lists every open item.

## Now

- [ ] Get every check on [pull request 1](https://github.com/Averyy/minidsp-open/pull/1) green, and run the desktop tests on a Mac (GitHub no longer does).
- [ ] Merge to `main`, best by 2027-01-01. The last commit there is from 2026-11-02, and GitHub turns off scheduled workflows in a public repository after 60 days without activity. Pushes to other branches may count, but that isn't confirmed. If the catalogue sync does stop, turn it back on in the Actions tab.

Merging changes no firmware or downloads; those need a release. It does change the
hosted page: the catalogue sync builds from `main`, so within about four hours it
publishes ezBEQ 2.13.5, and boards on 0.2.1 install it with their next catalogue
update. The page works there: on 2026-12-29 a 0.2.1 board served it, and search,
film details, loading with input gain, clearing, slot changes and Levels passed.

## Without hardware

1. [ ] Share the rules for measurement mode, preset switches and raw bridge commands between desktop and board ([shared architecture](TODO3-shared-arch-codebase.md)). Several bugs came from the two drifting apart.
2. [ ] The rest of the optional board password, and faster password checks with the chip's SHA unit.

Both change firmware, so they need a check on the board before a release.

## With hardware

The parts of the [hardware checks](TODO1-hardware-session.md), which hold the details:

1. [ ] Part 1: the MiniDSP on a computer's USB.
2. [ ] Part 2: phones, router, power cuts and the MiniDSP's remote.
3. [ ] Part 3: Device Console through both bridges, with the [preset tokens](TODO2-token-sync.md).
4. [ ] Part 4: the 48 kHz mode, only if someone needs it.

`~/export-esp.sh` is missing on the development Mac. Run the `espup install` command
from [CONTRIBUTING.md](../CONTRIBUTING.md) before the next firmware build.

## Before a release

- [ ] [Part 1](TODO1-hardware-session.md#1-minidsp-on-a-computers-usb) of the hardware checks has passed, because the release includes the desktop program.
- [ ] The desktop tests pass on a Mac (command in [CONTRIBUTING.md](../CONTRIBUTING.md)).
- [ ] Choose the version number and move the changelog's Unreleased section under it. Builds of this branch still report 0.2.1; until then, `/devices/{id}/play/stop` in `GET /openapi.json` tells them apart from the released 0.2.1.

## Later

[Apple TV](TODO2-ATV-Companion.md), [Plex and Trakt](TODO3-Plex-Trakt-Int.md),
[12 V trigger](TODO4-12v-trigger.md), [PWR-ICE](TODO4-pwr-ice-compatibility.md),
MQTT for Home Assistant and [Wi-DG parity](plan-widg-parity.md).
