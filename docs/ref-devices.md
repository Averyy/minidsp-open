# Device registry

Which MiniDSP models minidsp-open knows, how each identifies itself, and what it has: channels, filters, sources, USB IDs. Read it to look up one model or one ID.

| Topic | Where |
|-------|-------|
| DSP addresses, longest delays | [ref-address-tables.md](ref-address-tables.md) |
| Older models and their number format | [ref-legacy-devices.md](ref-legacy-devices.md) |
| What MiniDSP's own files declare, generated | [ref-device-coverage.md](ref-device-coverage.md) |
| How a model is recognised | [PROJECT.md](../PROJECT.md#device-identification), `identify()` in `protocol/src/device/probe.rs` |

**Tested on hardware: only the 2x4 HD.** The rest comes from MiniDSP's files: Device Console 1.2.3, compared with 1.2.6-beta.5 in December 2026, MiniDSP's Android app, and SigmaStudio exports for the older models. Tests in `protocol/tests/` compare the code with them. Where a 2x4 HD behaves differently from the files, the device is right.

## Models

Every model here has 4 presets and full support, unless the table says otherwise. "Basic" means volume, mute, source and preset only. An unknown pair of `hw_id` and DSP ID gets basic support as "Unknown MiniDSP".

### Current models

All have a SHARC DSP (ADSP21489 in the 2x4 HD), an XMOS USB controller (XU216 in the 2x4 HD), USB audio, and float32 values with 3-byte addresses. Every output has 10 PEQ bands, a low pass and a high pass of 4 filters each, a compressor, a delay and a polarity switch.

| hw_id | DSP ID | Model | kHz | In / out | PEQ per input | FIR taps | Dirac Live | Display | DRE | Bluetooth | In minidsp-rs |
|-------|--------|-------|-----|----------|---------------|----------|------------|---------|-----|-----------|---------------|
| 10 | 99 | 2x4 HD at 48 kHz | 48 | 2 / 4 | 10 | 2048 per output, 4096 in all | no | no | no | no | no |
| 10 | 100 | 2x4 HD | 96 | 2 / 4 | 10 | 2048 per output, 4096 in all | no | no | no | no | yes |
| 10 | 101 | DDRC-24 | 48 | 2 / 4 | none | none | yes | no | no | no | yes |
| 14 | 105 | SHD | 96 | 2 / 4 | none | none | yes | yes | no | no | yes |
| 17 | 105 | SHD Studio | 96 | 2 / 4 | none | none | yes | yes | no | no | no |
| 18 | 105 | SHD Studio, a variant only the Android app knows | 96 | 2 / 4 | none | none | yes | yes | no | no | no |
| 21 | 105 | SHD Power | 96 | 2 / 4 | none | none | yes | yes | no | no | no |
| 27 | 99 | Flex at 48 kHz | 48 | 2 / 4 | 10 | 2048 per output, 4096 in all | no | yes | no | yes | no |
| 27 | 100 | Flex | 96 | 2 / 4 | 10 | 2048 per output, 4096 in all | no | yes | no | yes | yes |
| 27 | 101 | Flex DL | 48 | 2 / 4 | none | none | yes | yes | no | yes | yes |
| 30 | 110 | Flex Eight | 96 | 2 / 8 | 10 | 2048 per input | no | yes | yes | yes | no |
| 30 | 111 | Flex Eight DL | 48 | 2 / 8 | none | none | yes | yes | yes | yes | no |
| 31 | 113 | Flex HT, older firmware | 48 | 8 / 8 | none | none | yes | yes | yes | no | no |
| 31 | 115 | Flex HT | 48 | 8 / 8 | 10 | none | yes | yes | yes | no | no |
| 32 | 113 | Flex HTx, older firmware | 48 | 8 / 8 | none | none | yes | yes | no | no | 0.1.12 only |
| 32 | 115 | Flex HTx | 48 | 8 / 8 | 10 | none | yes | yes | no | no | branch `dev` only |

- "Dirac Live: yes" means that the DSP structure has it. It doesn't work on every such unit, only where it is activated.
- The Flex HT and HTx have [bass management](ref-compatibility.md#models-with-bass-management).
- The displays of the SHD models take a brightness from 1 to 8 and an idle time from 3 to 120 s. The API doesn't check that.
- minidsp-rs 0.1.12 (October 2024) treats a Flex HTx with DSP 115 as an unknown model (its issue #701). Its branch `dev` has known 115 since 2026-04-15 (PR #767, unreleased), but without the output PEQ, and treats 113 as unknown.
- MiniDSP lists REW as supported for all of them.

Firmware versions in Device Console 1.2.6-beta.5, and the name of the USB audio device on macOS:

| Models | XMOS, newest | XMOS, oldest it accepts | DSP | USB audio name |
|--------|--------------|-------------------------|-----|----------------|
| 2x4 HD | 1.86 | 1.86, from Device Console 1.2.5 on | 2.0, the same file as in 1.2.3 | `miniDSP 2x4HD` |
| DDRC-24 | 1.86 | 1.86, from Device Console 1.2.5 on | 2.0 | `DDRC-24` |
| SHD, SHD Studio, SHD Power | 1.85 | 1.76 | 1.15 | `SHD` |
| Flex | 1.93 | 1.93 | 2.0 | `miniDSP Flex` |
| Flex DL | 1.93 | 1.93 | 2.0 | `miniDSP Flex DL` |
| Flex Eight | 1.85 | 1.85 | 2.1 | `miniDSP Flex 8` |
| Flex Eight DL | 1.85 | 1.85 | 1.15 | `miniDSP Flex 8 DL` |
| Flex HT | 2.0 | 2.0 | 2.0 | `miniDSP Flex HT` |
| Flex HTx | 2.0 | 2.0 | 2.0 | `miniDSP Flex HTx` |

### Older models

Channels, filters and what isn't known about them: [ref-legacy-devices.md](ref-legacy-devices.md#models).

| hw_id | DSP ID | Model | Support | In minidsp-rs |
|-------|--------|-------|---------|---------------|
| 1 | 51 | 10x10 HD | full | yes |
| 1 | any other | 4x10 HD | full | yes |
| 2 | 22 | miniDSP 2x4 | full | yes |
| 2 | 54 | NanoDigi 2x8 | full | yes |
| 3 | 51 | PWR-ICE125, PWR-ICE250 | not verified, LAN only ([what is known](TODO4-pwr-ice-compatibility.md)) | no |
| 3 | 52 | C-DSP 6x8 | basic | no |
| 4 | any | miniSHARC 4x8 | full | yes |
| 5 | 61 | DDRC-22 | basic | no |
| 6 | 94 | DDRC-88 | basic | no |
| 6 | 95 | DDRC-88BM | full | yes |
| 7 | any | nanoAVR | basic | no |
| 8 | any | nanoAVR HDA | basic | no |
| 11 | 97 | C-DSP 8x12 v2 | full | yes |
| 12 | 102, 104 | HA-DSP, HA-DSP-CF | basic | no |

- The numbers of C-DSP 6x8, DDRC-22, DDRC-88, HA-DSP and HA-DSP-CF come only from the [table of names in MiniDSP's Wi-DG](ref-widg-reimplementation.md#names-and-usb-ids). Nobody has checked them on a unit. minidsp-open shows these models as "Unknown MiniDSP".
- By the same table, `hw_id` 4 is also the OpenDRC 2x2 (DSP ID 60). minidsp-open takes it for a miniSHARC 4x8 and so uses the addresses of another DSP structure.

### Conversions, options and models left out

- Device Console 1.2.5 (November 2026) and newer can convert a 2x4 HD or Flex to 48 kHz and back, which erases all presets. The unit then reports DSP ID 99 instead of 100 and keeps its `hw_id` and USB ID. minidsp-open names it "2x4HD (48kHz)" or "Flex (48kHz)".
- Some products are options of a model above and report the same numbers: Flex HPA, Flex Eight (N), Flex HTn, Flex HT+ and Flex HTx+. Device Console reads a byte of option bits behind the hardware ID (1 WiSA, 2 eARC, 4 SPA300 amplifier, 8 Bluetooth, 16 headphone amplifier, 32 Dante) and adds a suffix to the name. minidsp-open shows the model's own name.
- C-DSP 8x12 v3 (`hw_id` 40, DSP ID 116, or 117 with Dirac Live) is in Device Console's files, but commented out of its device list. Here it gets basic support.
- Tide 16 has its own processor and network protocol. It isn't supported.

## Source mappings (idx → name, per hw_id)

The numbers are what a unit reports and what `SetSource` takes. The Flex Eight and Flex HT have no analog input and start at 1.

| hw_id | Models | 0 | 1 | 2 | 3 | 4 | 5 | 6 |
|-------|--------|---|---|---|---|---|---|---|
| 10 | 2x4 HD, DDRC-24 | Analog | Toslink | USB | | | | |
| 14 | SHD | Toslink | SPDIF | AES-EBU | RCA | XLR | USB | LAN |
| 17, 18, 21 | SHD Studio, SHD Power | Toslink | SPDIF | AES-EBU | USB | LAN | | |
| 27 | Flex, Flex DL | Analog | Toslink | SPDIF | USB | Bluetooth | | |
| 30 | Flex Eight, Flex Eight DL | | Toslink | SPDIF | USB | Bluetooth | | |
| 31 | Flex HT | | Toslink | SPDIF | USB | HDMI | | |
| 32 | Flex HTx | Analog | Toslink | SPDIF | USB | HDMI | | |
| 1, 4, 5 | 4x10 HD, 10x10 HD, miniSHARC 4x8, DDRC-22 | SPDIF | Toslink | AES-EBU | | | | |
| 2, 11 | miniDSP 2x4, NanoDigi 2x8, C-DSP 8x12 v2 | Toslink | SPDIF | | | | | |
| 3, 6, 7, 8 | PWR-ICE, DDRC-88BM, nanoAVR | | | | | | | |

- Unknown DSP IDs on `hw_id` 10 have I2S instead of Analog at 0. This comes from the Android app.
- A 4x10 HD or 10x10 HD with an AN-FP module reports 3 or more, which the Android app shows as "Not Installed".
- Device Console calls RCA "Analog Single-End" and XLR "Analog Balanced".
- [How clients spell the names](ref-compatibility.md#source-names).
- All current models but the 2x4 HD and DDRC-24 have a volume offset per source (`voloffsets="true"` in Device Console's files). minidsp-open [doesn't read or write it](../PROJECT.md#flash-map).

## USB VID/PID Registry

Only these pairs are accepted, on desktop and on the board. `hw_id` and DSP ID then decide what the unit is.

| VID | PID | Models |
|-----|-----|--------|
| 0x04D8 | 0x003F | Older PIC-based units without Dirac Live (miniDSP 2x4 and others) |
| 0x2752 | 0x0011 | 2x4 HD, Flex |
| 0x2752 | 0x0012 | Flex Eight |
| 0x2752 | 0x0013 | HA-DSP |
| 0x2752 | 0x0040 | DDRC-22 |
| 0x2752 | 0x0043 | DDRC-88 |
| 0x2752 | 0x0044 | DDRC-24, Flex DL |
| 0x2752 | 0x0045 | SHD, SHD Studio, SHD Power |
| 0x2752 | 0x0047 | C-DSP 8x12, C-DSP 8x12 DL ("CDSP-8x12/DL") |
| 0x2752 | 0x0048 | Harmony DSP |
| 0x2752 | 0x004A | Flex Eight DL |
| 0x2752 | 0x004B | Flex HT, Flex HTx |
| 0x2752 | 0x004C | C-DSP 8x12 v3, Tide 16 |
| 0x2752 | 0x004D | C-DSP 8x12 v3 with Dirac Live |

### Products known by their USB ID only

Device Console's files don't say which `hw_id` and DSP ID these report ([what they do show](NOTES-device-identity-and-dirac.md#1-connected-device-selection-and-the-five-unresolved-products)). The Wi-DG's table of names has three of them. minidsp-open opens all five and asks. A known pair gets that model's tables, any other gets basic support. `minidsp probe` on a real unit would settle it.

| Product | PID | hw_id, DSP ID in the Wi-DG | MiniDSP's software for it | Nearest known model, not proven |
|---------|-----|----------------------------|---------------------------|---------------------------------|
| HA-DSP | 0x0013 | 12, 102 (HA-DSP-CF: 12, 104) | HA-DSP-CF plugin | none |
| DDRC-22 | 0x0040 | 5, 61 | DDRC-22 Utility | none; 2-channel Dirac Live |
| DDRC-88A, DDRC-88D | 0x0043 | 6, 94 (`DDRC-88`) | DDRC-88BM plugin | DDRC-88BM; 8-channel Dirac Live |
| C-DSP 8x12 DL | 0x0047 | none | C-DSP 8x12 DL plugin | C-DSP 8x12 v2; 8-channel Dirac Live |
| Harmony DSP 8x12 | 0x0048 | none | C-DSP 8x12 DL plugin | none; shares its Dirac Live setup with the C-DSP 8x12 DL |

## Dirac Live by DSP ID

MiniDSP's Android app offers Dirac Live for the DSP IDs 61, 94, 95, 101, 105, 111 and 113.

| DSP ID | Models |
|--------|--------|
| 61 | DDRC-22, by the Wi-DG's table of names. The app has a commented-out special case for it. |
| 94 | DDRC-88 and nanoAVR DL, by the same table. The app once treated 90 to 99 as Dirac. |
| 95 | DDRC-88BM |
| 101 | DDRC-24, Flex DL |
| 105 | SHD, SHD Studio, SHD Power |
| 111 | Flex Eight DL |
| 113 | Flex HT, Flex HTx with older firmware |

That list is older than DSP 115. Device Console offers Dirac Live on every model whose first input has a Dirac block in its DSP structure, and 115 has one. minidsp-open therefore reads and sets the Dirac switch on 115 too.

A comment in the app calls DSP 97 a DDRC. That is wrong: 97 is the C-DSP 8x12 v2.
