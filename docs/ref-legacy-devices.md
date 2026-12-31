# Older MiniDSP models

The models that aren't in Device Console: their channels and filters, the number format of the fixed-point units, and what isn't known about them. Current models are in [ref-devices.md](ref-devices.md), and so are the sources and USB IDs of the ones here.

No older model has been tested on hardware. The tables come from SigmaStudio exports ([source files](#source-files)).

## Models

| Model | hw_id | DSP ID | Number format | kHz | In / out | PEQ per input | PEQ per output | Routes | FIR taps | Compressors | Level meters | Delay |
|-------|-------|--------|---------------|-----|----------|---------------|----------------|--------|----------|-------------|--------------|-------|
| 4x10 HD | 1 | any but 51 | fixed-point | 96 | 4 / 10 | 5 | 5 | on and off | none | none | none | outputs 1 to 8 |
| 10x10 HD | 1 | 51 | fixed-point | 48 | 10 / 10 | 6 | 6 | on and off | none | none | none | all outputs |
| miniDSP 2x4 | 2 | 22 | fixed-point | 48 | 2 / 4 | 6 | 6 | none | none | none | none | all outputs |
| NanoDigi 2x8 | 2 | 54 | fixed-point | 96 | 4 / 10 | 5 | 5 | on and off | none | none | none | outputs 1 to 8 |
| miniSHARC 4x8 | 4 | any | float32 | 48, or 96 for DSP ID 67 | 4 / 8 | 10 | 10 | with gain | 2048 per output | all outputs | yes | all outputs |
| DDRC-88BM | 6 | 95 | float32 | 48 | 8 / 8 | none | 10 | two matrices, [bass management](ref-compatibility.md#models-with-bass-management) | none | all outputs | yes | all outputs |
| C-DSP 8x12 v2 | 11 | 97 | float32 | 192 | 8 / 12 | 10 | 10 | with gain and polarity | none | all outputs | yes | all outputs |

- The fixed-point models have an ADAU1445 SigmaDSP, the others a SHARC.
- Every output has a low pass and a high pass of 4 filters each. The bass management filters of the DDRC-88BM have 2.
- Longest delays: [ref-address-tables.md](ref-address-tables.md#delay-range).
- The NanoDigi 2x8 has more channels than its name says: its file has 4 input and 10 output PEQ banks.
- The miniDSP 2x4 has no channel names in its file. Its banks are `EQ_ch1_1` and `EQ_ch2_1` (inputs), `EQ_ch1_2`, `EQ_ch1_3`, `EQ_ch2_2` and `EQ_ch2_3` (outputs), and `EQ_ch1_4`, `EQ_ch1_5`, `EQ_ch2_4` and `EQ_ch2_5` (low and high passes). Gain, mute, polarity and delay of the outputs are at 352 to 367.
- The file of the 10x10 HD has compressor values (`COMP_{n}RMS`, `hold`, `decay`). minidsp-open doesn't use them.
- minidsp-rs leaves out the sixth filter of the 10x10 HD's outputs. Here it is band 5.

### Sample rates

The rate decides how many samples a delay in milliseconds becomes, and which filters ezBEQ on the board writes. minidsp-open takes it from `probe.rs`, the kHz column above. The crossover coefficients in a file show the rate it was made for:

| Model | Rate of the file | `probe.rs` |
|-------|------------------|------------|
| 10x10 HD | 48 kHz | 48 kHz; minidsp-rs has 96 |
| miniDSP 2x4 | 48 kHz | 48 kHz |
| NanoDigi 2x8 | 96 kHz | 96 kHz |
| miniSHARC 4x8 | 48 kHz, for DSP ID 66 | 96 kHz for DSP ID 67, else 48 kHz; minidsp-rs has 96 |
| DDRC-88BM | 48 kHz | 48 kHz |
| C-DSP 8x12 v2 | 192 kHz | 192 kHz |
| 4x10 HD | not shown, its crossovers are flat | 96 kHz |

The rate of a file is `pi * freq / atan(sqrt((1 - a1 - a2) / (1 + a1 - a2)))` for each second-order section, with `a1` and `a2` as they stand there. The miniDSP 2x4 has the real values in `hex` only.

MiniDSP's Wi-DG [knows two miniSHARC 4x8](ref-widg-reimplementation.md#names-and-usb-ids): DSP ID 66 and, with `96k` in its name, 67.

### Not known

- Whether a miniSHARC 4x8 with DSP ID 67 has the same addresses as 66.
- Which units report `hw_id` 4 and 5. By the Wi-DG's table 4 is the OpenDRC 2x2 (DSP ID 60) or the miniSHARC 4x8 (66, 67), and 5 the DDRC-22 (61). MiniDSP's Android app offers the same sources for 1, 4 and 5. Here every `hw_id` 4 is a miniSHARC 4x8, and 5 gets basic support.
- Whether the fixed-point models answer reads: see [below](#reading-fixed-point-models).

## Dialect system

`protocol/src/dialect.rs` encodes addresses and values for both kinds of DSP.

| | Fixed-point models | All others |
|---|---|---|
| Address in a write | 2 bytes, top bit set | `80` (saved) or `A0` (not saved), then 2 bytes |
| Numbers | 5.23 fixed-point, 4 bytes big-endian | float32 little-endian |
| Gain | linear factor | dB |
| Channel mute, muted / not muted | `0x00000000` / `0x00800000` | 1 / 2 |
| Route, off / on | `0x00000000` / `0x00800000` | 1 / 2 |
| Polarity, inverted / normal | `0xFF800000` / `0x00800000` | 1 / 0 |
| Delay | samples, u32 big-endian | samples, u16 little-endian and two zero bytes |
| Writes that aren't saved | not possible | control byte `A0` |

Numbers are rounded down to 5.23 and sent as 28-bit words with the upper four bits 0, except for an inverted polarity. The range is -16 to just below 16. minidsp-rs sends the same words.

The rounding matters for low frequencies: at 96 kHz it moves a typical BEQ filter set by 1.4 dB somewhere between 10 and 200 Hz, with either program.

## Reading fixed-point models

minidsp-rs never reads settings or level meters from the fixed-point models, so whether they answer isn't known. `GET /config` asks them and gives up after 5 s without an answer. It then shows what was written. Writes keep working.

## nanoAVR and nanoAVR HDA

`hw_id` 7 and 8. The Wi-DG calls them `nanoAVR-DL` (DSP ID 94) and `nanoAVR-BM` (96). No file describes them, so they get basic support: volume, mute, source and preset.

Switching their HDMI inputs isn't supported. minidsp-rs sent `0x49` for it (its issue #569), but Device Console names that command `WriteDFlashId`: it writes 32 bytes to a page of the second flash memory. Don't use it as a source switch. The real command is probably one of the `0x53` (`CMD_EARC`) family. A capture from a real unit is needed to tell.

## PWR-ICE125 and PWR-ICE250

LAN only, no file with addresses. [What is known](TODO4-pwr-ice-compatibility.md).

## Source files

`third_party/legacy-configs/{model}/config.xml` has the addresses, filters and labels of one model each: `m4x10hd`, `m10x10hd`, `m2x4`, `nanodigi2x8`, `msharc4x8`, `ddrc88bm` and `c8x12v2`. They are SigmaStudio exports from the minidsp-rs repository (`devtools/src/codegen/`).

- `protocol/src/device/dsp.rs` holds the address tables, `probe.rs` next to it the models.
- `tools/extract_device_support_matrix.py` reads the files into `docs/generated/device-support-matrix.json` and `protocol/src/device/generated_official.rs`.
- `protocol/tests/legacy_dsp_tables.rs` and `legacy_profile_metadata.rs` compare the code with that.

Names in the files of the fixed-point models: `MuteNoSlewAlg{n}mute`, `Gain1940AlgNS{n}`, `PEQ_{channel}_{band}`, `BPF_{channel}_{group}`. The others use the names of the current models: `Mixer_{input}_{output}_status`, `DGain_{channel}_0`, `PEQ_{channel}_{band}`.
