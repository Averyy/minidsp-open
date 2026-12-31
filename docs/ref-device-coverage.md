# Device coverage: what MiniDSP's files declare

Hardware IDs, DSP IDs, sources, value types and USB IDs as they stand in MiniDSP's own software, next to the profiles in `protocol/src/device/probe.rs`. Read it to check an entry in the device tables against its source, or to see what a newer Device Console changed. For what a model can do, read [ref-devices.md](ref-devices.md).

Generated, so a change by hand is lost at the next run. This writes it again from the app in `APP_DIR` (default `app/`), and with it `docs/generated/device-support-matrix.json` and `protocol/src/device/generated_official.rs`:

```bash
uv run python tools/extract_device_support_matrix.py APP_DIR
```

It says what the files declare, not what was tried on a device: only a 2x4 HD was. Where a 2x4 HD disagrees, the device is right.

Sources:

- Device Console 1.2.6-beta.5: `MiniDSP Device Console.app/Contents/Resources/device_support_package/`
- MiniDSP's Android app: `apk-extracted/assets/www/js/controllers.js`
- Older models: [`third_party/legacy-configs/`](../third_party/legacy-configs/README.md)

## Profiles in this project

Device Console lists 15 pairs of hardware ID and DSP ID, and `probe.rs` has 15 of them. minidsp-rs has 13 profiles, and `probe.rs` has 13 of them. DSP ID 0 stands for any number that has no row of its own.

| hw_id | DSP ID | Name in `probe.rs` | Tier | In Device Console | Name in minidsp-rs |
|-------|--------|--------------------|------|-------------------|--------------------|
| 1 | 0 | 4x10 HD | Full | no | 4x10 HD |
| 1 | 51 | 10x10 HD | Full | no | 10x10 HD |
| 2 | 22 | miniDSP 2x4 | Full | no | miniDSP 2x4 |
| 2 | 54 | NanoDigi 2x8 | Full | no | NanoDigi 2x8 |
| 4 | 0 | miniSHARC 4x8 | Full | no | miniSHARC 4x8 |
| 4 | 67 | miniSHARC 4x8 | Full | no | none |
| 6 | 95 | DDRC-88BM | Full | no | DDRC-88BM |
| 7 | 0 | nanoAVR | Universal | no | none |
| 8 | 0 | nanoAVR HDA | Universal | no | none |
| 10 | 99 | 2x4HD (48kHz) | Full | yes | none |
| 10 | 100 | 2x4HD | Full | yes | 2x4 HD |
| 10 | 101 | DDRC-24 | Full | yes | DDRC-24 |
| 11 | 97 | C-DSP 8x12 v2 | Full | no | C-DSP 8x12 v2 |
| 14 | 105 | SHD | Full | yes | SHD |
| 17 | 105 | SHD Studio | Full | yes | none |
| 18 | 105 | SHD Studio | Full | no | none |
| 21 | 105 | SHD Power | Full | yes | none |
| 27 | 99 | Flex (48kHz) | Full | yes | none |
| 27 | 100 | Flex | Full | yes | Flex |
| 27 | 101 | Flex (DL) | Full | yes | Flex (DL) |
| 30 | 110 | Flex Eight | Full | yes | none |
| 30 | 111 | Flex Eight (DL) | Full | yes | none |
| 31 | 113 | Flex HT | Full | yes | none |
| 31 | 115 | Flex HT | Full | yes | none |
| 32 | 113 | Flex HTx | Full | yes | Flex HTx |
| 32 | 115 | Flex HTx | Full | yes | none |

## Device Console

An asterisk in a name marks older firmware.

| hw_id | DSP ID | Product | Sources | Flags | User guide | Product image |
|-------|--------|---------|---------|-------|------------|---------------|
| 10 | 99 | 2x4 HD (48kHz) | 0:Analog, 1:TOSLINK, 2:USB | REW | `2x4-hd` | no |
| 10 | 100 | 2x4 HD | 0:Analog, 1:TOSLINK, 2:USB | REW | `2x4-hd` | yes |
| 10 | 101 | DDRC-24 | 0:Analog, 1:TOSLINK, 2:USB | REW | `ddrc-24` | yes |
| 14 | 105 | SHD | 0:TOSLINK, 1:SPDIF, 2:AES-EBU, 3:Analog Single-End, 4:Analog Balanced, 5:USB, 6:LAN | REW, display, volume offsets | `shd` | yes |
| 17 | 105 | SHD STUDIO | 0:TOSLINK, 1:SPDIF, 2:AES-EBU, 3:USB, 4:LAN | REW, display, volume offsets | `shd-studio` | yes |
| 21 | 105 | SHD POWER | 0:TOSLINK, 1:SPDIF, 2:AES-EBU, 3:USB, 4:LAN | REW, display, volume offsets | `shd-power` | yes |
| 27 | 99 | Flex (48kHz) | 0:Analog, 1:TOSLINK, 2:SPDIF, 3:USB, 4:Bluetooth | REW, display, Bluetooth, volume offsets | `flex` | no |
| 27 | 100 | Flex | 0:Analog, 1:TOSLINK, 2:SPDIF, 3:USB, 4:Bluetooth | REW, display, Bluetooth, volume offsets | `flex` | yes |
| 27 | 101 | Flex (DL) | 0:Analog, 1:TOSLINK, 2:SPDIF, 3:USB, 4:Bluetooth | REW, display, Bluetooth, volume offsets | `flex-dl` | yes |
| 30 | 110 | Flex Eight | 1:TOSLINK, 2:SPDIF, 3:USB, 4:Bluetooth | REW, display, Bluetooth, DRE, volume offsets | `flex-eight` | yes |
| 30 | 111 | Flex Eight (DL) | 1:TOSLINK, 2:SPDIF, 3:USB, 4:Bluetooth | REW, display, Bluetooth, DRE, volume offsets | `flex-eight-dl` | yes |
| 31 | 113 | Flex HT\* | 1:TOSLINK, 2:SPDIF, 3:USB, 4:HDMI | REW, display, DRE, volume offsets | `flex-ht` | yes |
| 31 | 115 | Flex HT | 1:TOSLINK, 2:SPDIF, 3:USB, 4:HDMI | REW, display, DRE, volume offsets | `flex-ht` | yes |
| 32 | 113 | Flex HTx\* | 0:Analog Input, 1:TOSLINK, 2:SPDIF, 3:USB, 4:HDMI | REW, display, volume offsets | `flex-htx` | yes |
| 32 | 115 | Flex HTx | 0:Analog Input, 1:TOSLINK, 2:SPDIF, 3:USB, 4:HDMI | REW, display, volume offsets | `flex-htx` | yes |

- Files without a row above: `HW/` 40; `DSP_Structures/` 116, 117; product images 40-116, 40-117. See [models left out](ref-devices.md#conversions-options-and-models-left-out).
- Other images: `MiniDSP-2x4-HD.jpg`, `flex-hpa.png`, `tide16-front-panel.svg`.
- Structures with a Dirac Live stage: 101, 105, 111, 113, 115, 116, 117.
- Hardware IDs with migration packages (`dc_migrations/`): 10, 14, 17, 21, 27.
- The list the app offers for a unit without a valid DSP ID has the same models, grouped by DSP ID.

### Value types

Counts of the values and filters in each `DSP_default_parameters.xml`, and the first address of each type. [All addresses](ref-address-tables.md).

| DSP ID | Values | Filters | First of each type | Ranges given for |
|--------|--------|---------|--------------------|------------------|
| 99 | float 38, integer 44, samplecnt 4 | BPF 8, PEQ 60 | float `DGain_1_0` at 26, integer `DGain_1_0_status` at 0, samplecnt `Delay_3_0` at 64 | gain, delay, compressor, fir, bpf, peq |
| 100 | float 38, integer 44, samplecnt 4 | BPF 8, PEQ 60 | float `DGain_1_0` at 26, integer `DGain_1_0_status` at 0, samplecnt `Delay_3_0` at 64 | gain, delay, compressor, fir, bpf, peq |
| 101 | float 36, integer 48, samplecnt 4 | BPF 8, PEQ 40 | float `Mixer_0_0` at 8, integer `Mixer_0_0_status` at 0, samplecnt `Delay_1_0` at 41 | gain, delay, compressor, bpf, peq |
| 105 | float 36, integer 48, samplecnt 4 | BPF 8, PEQ 40 | float `Mixer_0_0` at 8, integer `Mixer_0_0_status` at 0, samplecnt `Delay_1_0` at 41 | gain, delay, compressor, bpf, peq |
| 110 | float 74, integer 100, samplecnt 8 | BPF 16, PEQ 100 | float `Mixer_0_0` at 16, integer `Mixer_0_0_status` at 0, samplecnt `Delay_3_0` at 4283 | gain, delay, compressor, fir, bpf, peq |
| 111 | float 72, integer 92, samplecnt 8 | BPF 16, PEQ 80 | float `Mixer_0_0` at 16, integer `Mixer_0_0_status` at 0, samplecnt `Delay_1_0` at 69 | gain, delay, compressor, bpf, peq |
| 113 | float 200, integer 368, samplecnt 8 | BM_BPF 16, BM_BPF_ALL 2, BPF 16, PEQ 80 | float `BM_DGain_1` at 48, integer `BM_DGain_1_status` at 40, samplecnt `Delay_1_0` at 833 | gain, delay, compressor, bpf, peq, bmbpf |
| 115 | float 200, integer 368, samplecnt 8 | BM_BPF 16, BM_BPF_ALL 2, BPF 16, PEQ 160 | float `BM_DGain_1` at 48, integer `BM_DGain_1_status` at 40, samplecnt `Delay_9_0` at 833 | gain, delay, compressor, bpf, peq, bmbpf |

## Older models

What the SigmaStudio exports hold. Channel counts guessed from filter names are wrong for some of the float32 models. [The channels in use](ref-legacy-devices.md#models).

| Model | hw_id | DSP ID | DSP ID in the file | Dialect | Items | Filters | Highest item address | Filter types | File |
|-------|-------|--------|--------------------|---------|-------|---------|----------------------|--------------|------|
| 4x10 HD | 1 | any | 50 | old | 158 | 90 | 914 | LRHPF_8 10, LRLPF_8 10, PK 70 | `m4x10hd/config.xml` |
| 10x10 HD | 1 | 51 | 51 | old | 274 | 140 | 1620 | LRHPF_8 10, LRLPF_8 10, PK 120 | `m10x10hd/config.xml` |
| miniDSP 2x4 | 2 | 22 | 22 | old | 382 | 68 | 381 | LRHPF_8 16, LRLPF_8 16, PK 36 | `m2x4/config.xml` |
| NanoDigi 2x8 | 2 | 54 | 54 | old | 158 | 90 | 914 | LRHPF_4 4, LRHPF_8 6, LRLPF_2 1, LRLPF_4 3, LRLPF_6 2, LRLPF_8 4, PK 68, SH 2 | `nanodigi2x8/config.xml` |
| miniSHARC 4x8 | 4 | any | 66 | new | 208 | 136 | 14543 | LRHPF_8 8, LRLPF_8 8, PK 120 | `msharc4x8/config.xml` |
| DDRC-88BM | 6 | 95 | 95 | new | 424 | 112 | 1213 | LRHPF_4 8, LRHPF_8 8, LRLPF_4 8, LRLPF_8 8, PK 80 | `ddrc88bm/config.xml` |
| C-DSP 8x12 v2 | 11 | 97 | 97 | new | 508 | 224 | 1897 | LRHPF_8 12, LRLPF_8 12, PK 200 | `c8x12v2/config.xml` |

| Model | Labels | Input labels (different) | Output labels (different) | Input / output / compressor meters | FIR | Compressors | Channels with PEQ | Most bands | Guessed in / out |
|-------|--------|--------------------------|---------------------------|------------------------------------|-----|-------------|-------------------|------------|------------------|
| 4x10 HD | 14 | 4 (4) | 10 (10) | 0 / 0 / 0 | 0 | 0 | 14 | 5 | 4 / 10 |
| 10x10 HD | 20 | 10 (10) | 10 (10) | 0 / 0 / 0 | 0 | 0 | 20 | 6 | 10 / 10 |
| miniDSP 2x4 | 0 | 0 (0) | 0 (0) | 0 / 0 / 0 | 0 | 0 | 0 | 0 | 2 / 4 |
| NanoDigi 2x8 | 14 | 4 (2) | 10 (10) | 0 / 0 / 0 | 0 | 0 | 14 | 5 | 4 / 10 |
| miniSHARC 4x8 | 37 | 4 (4) | 8 (8) | 0 / 0 / 0 | 8 | 8 | 12 | 10 | 2 / 10 |
| DDRC-88BM | 25 | 9 (9) | 8 (8) | 8 / 8 / 8 | 0 | 8 | 8 | 10 | 0 / 8 |
| C-DSP 8x12 v2 | 21 | 8 (8) | 12 (12) | 8 / 12 / 12 | 0 | 12 | 20 | 10 | 10 / 10 |

## Android app

Sources by hardware ID:

| hw_id | When | Sources |
|-------|------|---------|
| 2, 11 | always | 0:TOSLINK, 1:SPDIF |
| 14 | always | 0:TOSLINK, 1:SPDIF, 2:AES-EBU, 3:RCA, 4:XLR, 5:USB, 6:LAN |
| 17, 18 | always | 0:TOSLINK, 1:SPDIF, 2:AES-EBU, 3:USB, 4:LAN |
| 27 | always | 0:Analog, 1:TOSLINK, 2:SPDIF, 3:USB, 4:Bluetooth |
| 30 | always | 1:TOSLINK, 2:SPDIF, 3:USB, 4:Bluetooth |
| 31 | always | 1:TOSLINK, 2:SPDIF, 3:USB, 4:HDMI |
| 32 | always | 0:Analog, 1:TOSLINK, 2:SPDIF, 3:USB, 4:HDMI |
| 1, 4, 5 | source number above 2 | Not Installed |
| 1, 4, 5 | source number up to 2 | 0:SPDIF, 1:TOSLINK, 2:AES-EBU |
| 10 | DSP ID 100 or 101 | 0:Analog, 1:TOSLINK, 2:USB |
| 10 | any other DSP ID | 0:I2S, 1:TOSLINK, 2:USB |

- DSP IDs with Dirac Live: 61, 94, 95, 101, 105, 111, 113. [What they are](ref-devices.md#dirac-live-by-dsp-id).
- Hardware IDs whose list of sources starts at 1: 30, 31.
- Hardware IDs the app names: 1, 2, 4, 5, 10, 11, 14, 17, 18, 27, 30, 31, 32, and 7, 8 for an HDMI switch.

## USB IDs

The IDs in Device Console's `info.xml`. "Model known" means that a unit with this ID reports a pair from the table of profiles.

| VID | PID | Label | Product family | MiniDSP's software for it | Links | Model known |
|-----|-----|-------|----------------|---------------------------|-------|-------------|
| `0x04D8` | `0x003F` | all PIC base product without DIRAC | legacy PIC product family | - | none | no |
| `0x2752` | `0x0011` | 2x4 HD / Flex | 2x4 HD / Flex family | - | none | yes |
| `0x2752` | `0x0013` | HA-DSP | HA-DSP headphone processor family | HA-DSP-CF plugin family | [product](https://www.minidsp.com/images/documents/Product%20Brief%20-%20HA-DSP.pdf), [manual](https://www.minidsp.com/images/documents/HA-DSP%20User%20Manual.pdf) | no |
| `0x2752` | `0x0040` | DDRC-22 | DDRC-22 family | DDRC-22 Utility family | [product](https://www.minidsp.com/products/dirac-series), [manual](https://www.minidsp.com/images/documents/Dirac%20Series%20-%20DDRC-22%20User%20Manual.pdf) | no |
| `0x2752` | `0x0043` | DDRC-88 | DDRC-88A / DDRC-88D family | DDRC-88BM plugin family | [product](https://www.minidsp.com/products/accessories/ddrc-88bm), [manual](https://www.minidsp.com/images/documents/DDRC-88A%20User%20Manual.pdf) | no |
| `0x2752` | `0x0044` | DDRC-24 / Flex (DL) | DDRC-24 / Flex (DL) family | - | none | yes |
| `0x2752` | `0x0045` | SHD | SHD family | - | none | yes |
| `0x2752` | `0x004C` | miniDSP C-DSP 8x12 v3 | C-DSP 8x12 v3 | - | none | no |
| `0x2752` | `0x004D` | miniDSP C-DSP 8x12 (DL) v3 | C-DSP 8x12 (DL) v3 | - | none | no |
| `0x2752` | `0x0047` | CDSP-8x12/DL | C-DSP 8x12 DL | C-DSP 8x12 DL plugin family | [product](https://www.minidsp.com/products/car-audio-dsp/cdsp-8x12-dl), [manual](https://www.minidsp.com/images/documents/C-DSP%208x12%20DL%20User%20Manual.pdf) | no |
| `0x2752` | `0x0048` | Harmony DSP | Harmony DSP 8x12 | C-DSP 8x12 DL plugin family | [product](https://www.minidsp.com/products/car-audio-dsp/harmony-8x12), [manual](https://www.minidsp.com/images/documents/Harmony%20DSP%208x12%20User%20Manual.pdf) | no |
| `0x2752` | `0x0012` | miniDSP Flex Eight | Flex Eight family | - | none | yes |
| `0x2752` | `0x004A` | miniDSP Flex Eight (DL) | Flex Eight (DL) family | - | none | yes |
| `0x2752` | `0x004B` | miniDSP Flex HT / Flex HTx | Flex HT / Flex HTx family | - | none | yes |
| `0x2752` | `0x004C` | miniDSP Tide 16 | Tide16 | - | none | no |

PID `0x003F` covers many older models, and the hardware ID tells them apart. `0x004C` and `0x004D` belong to [models left out](ref-devices.md#conversions-options-and-models-left-out).

### Firmware upgrade tool

MiniDSP's tool for XMOS firmware names 26 USB IDs, without products: 26 in its license file and 0 in `Config.xml`. 20 aren't in the table above:

- VID `0x0000`: PID `0x0000`, `0x0001`, `0x0010`, `0x010C`
- VID `0x0002`: PID `0x001E`
- VID `0x2752`: PID `0x0008`, `0x0010`, `0x0014`, `0x0016`, `0x0017`, `0x0019`, `0x001A`, `0x001C`, `0x001D`, `0x0026`, `0x0029`, `0x002A`, `0x002B`, `0x0030`, `0x0049`

The others are:

- VID `0x2752`: PID `0x0011`, `0x0012`, `0x0013`, `0x0044`, `0x0045`, `0x0048`

## Signs looked for in the apps

Text and code that the tool finds or doesn't find. A change after a new version of the app means that the notes about it need another look: [identity notes](NOTES-device-identity-and-dirac.md).

| Where | Sign | Found |
|-------|------|-------|
| Android, `quick.html` | commented-out Dirac Live test for DSP IDs 90 to 99 | yes |
| Android, `quick.html` | commented-out special case for DSP ID 61 | yes |
| Android, `quick.html` | `dirac_filter.visible` in use | yes |
| Android, `low_level_services.js` | comment `0x61 = 97 is DDRC should show DG`; 97 is the C-DSP 8x12 v2 | yes |
| Device Console, main process | handler `get-dspid-fallback-models` | yes |
| Device Console, main process | `allSupportedDevices` is `deviceSupportPkg.deviceIdList` | yes |
| Device Console, window | `getDspIdFallbackModels()` | yes |
| Device Console, window | setting `fallback-dspId-value` | yes |
| Device Console, window | text `Select a miniDSP Model` | no |
| Dirac helper `minidsp_dirac` | `Harmony DSP 8x12` | yes |
| Dirac helper `minidsp_dirac` | `PADSP-8x12-DL` | yes |
| Dirac helper `minidsp_dirac` | `Harmony DSP 8x12` renamed to `PADSP-8x12-DL` | yes |
| Dirac helper `minidsp_dirac` | `Failed to get dsp id, assume it is 113` | yes |
| Dirac helper `minidsp_dirac` | `dsp id is 115` | yes |
| Dirac helper `minidsp_dirac` | looks for PID `0x0013` | no |
| Dirac helper `minidsp_dirac` | looks for PID `0x0040`, default of 2 channels | yes |
| Dirac helper `minidsp_dirac` | looks for PID `0x0043`, default of 8 channels | yes |
| Dirac helper `minidsp_dirac` | looks for PID `0x0046`, default of 8 channels | yes |
| Dirac helper `minidsp_dirac` | looks for PID `0x0047`, default of 8 channels | yes |
| Dirac helper `minidsp_dirac` | looks for PID `0x0048`, default of 8 channels | yes |
| Dirac helper `minidsp_dirac` | looks for PID `0x004B` | yes |
