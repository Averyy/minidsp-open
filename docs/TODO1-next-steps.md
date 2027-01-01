# Next steps

The order of the open work after v0.3.1. Details are in the linked files, and
[PROGRESS.md](../PROGRESS.md#open-work) lists every open item.

## Without hardware

1. [ ] Share the rules for measurement mode, preset switches and raw bridge commands between desktop and board ([shared architecture](TODO3-shared-arch-codebase.md)). Several bugs came from the two drifting apart.
2. [ ] The rest of the optional board password, and faster password checks with the chip's SHA unit.

Both change firmware, so they need a check on the board before a release.

## With hardware

The parts of the [hardware checks](TODO1-hardware-session.md), which hold the details:

1. [ ] Part 1: what is left with the MiniDSP on a computer's USB.
2. [ ] Part 2: phones, router, power cuts and the MiniDSP's remote.
3. [ ] Part 3: Device Console through both bridges, with the [preset tokens](TODO2-token-sync.md).
4. [ ] Part 4: the 48 kHz mode, only if someone needs it.

## Before a release

- [ ] The validation suite passes on the board and with the desktop server.
- [ ] The desktop tests pass on a Mac (command in [CONTRIBUTING.md](../CONTRIBUTING.md)), because GitHub runs only Linux and Windows.
- [ ] The steps in [cutting a release](ref-firmware-updates.md#cutting-a-release).

## Later

[Apple TV](TODO2-ATV-Companion.md), [Plex and Trakt](TODO3-Plex-Trakt-Int.md),
[12 V trigger](TODO4-12v-trigger.md), [PWR-ICE](TODO4-pwr-ice-compatibility.md),
MQTT for Home Assistant and [Wi-DG parity](plan-widg-parity.md).
