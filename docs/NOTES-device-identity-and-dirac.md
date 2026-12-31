# Device identity, selectable sources and Dirac data in MiniDSP's files

What the files of Device Console 1.2.3 say about three things nobody has checked on a
unit yet: five products known only by their USB ID, the list of selectable sources at
`0xFFEA`, and Dirac's advanced values. Read it before you add support for one of them.
Researched on 2026-10-29 from the files alone, with no unit connected and nothing run.

## Sources

The app isn't in the repository. `app/` is gitignored and exists only on the maintainer's
computer. In the text below:

- **R** = `app/MiniDSP Device Console.app/Contents/Resources/`
- **P** = `R/device_support_package/`
- **J** = `app/app-extracted/build/src/`, the same files as in `R/app.asar`. The code is obfuscated. Numbers after a file are byte offsets in it, counted from 0, the end not included.
- **N** = `R/dirac/minidsp_dirac`, the Dirac helper for x86-64. Its addresses are unslid virtual addresses from `nm -n -C` and `otool -tvV`, without a decompiler.
- Numbers after an XML file are lines.

| Ref | File, function, byte offsets |
|---|---|
| J1 | `J/deviceSupportPackage.js`: `initPackageFullPath` 15180-15631, `deviceIdList` 16114-16472, `isIntermediateDspId` 16472-17108 |
| J2 | Same file: `loadhwDefnDetails` 29243-35796, `loadDspDefnDetails` 36307-38845, `loadDspDefaultParams` 39360-57167, `loadDspStructure` 57654-66960, `loadTopLevelCfg` 69031-74834 |
| J3 | `J/usbListener.js`: `isMiniDSP` 10049-10290, `UsbDeviceSuppInfoFinder.getMissingOrDisconnect` 12955-15110 |
| J4 | `J/deviceDefn.js`: `getDefn` 3605-9198, `isDspIdValid` 9198-9708, `getAssociatedDeviceIds` 9708-10304 |
| J5 | `J/dspMessage.js`: command enum near 3700-5500, `GetDspIdDspCmd` from 16221, `AudioSrcSelectMsg` and its commands 28910-29850, `GetLoadDspParamCmd` 31341-31784, `GetReloadE2promHdrDspCmd` from 36561, `DspMsg.fromBuffer` 50692-70187 (selector reply near 56096) |
| J6 | `J/streamDevice.js`: `getDspId` 14825-15120, `getSelectableAudioSrc` 20658-22039, `setSelectableAudioSrc` 22039-23197, `reloadE2promHeader` 30793-31095, `getPicVersionAndHardwareId` 33367-33689 |
| J7 | `J/index.js`: `createDiscoveredDevFromDspDevice` 66141-70372, source selection near 135419 and 136429, `checkCorrectInvalidDspId` 216381-219301, `createModelsByDspIds` 220207-220765 (called at 221528) |
| J8 | `J/diracData.js`: `diracDataValueToBuffer` 2614-4795. `J/userPreset.js`: `writeToDevice` 43748-45935 |
| J9 | `J/audioProcessingDefn.js`: `AudioProcessPipeline.isDiracSupported` 19505-19835, `uiDspStructFromAudioPipeline` 48054-51908 |

The `DSP_default_parameters.xml` files are also in the repository, with the same line
numbers: `protocol/assets/audio_firmware/{dsp_id}/`.

## Confirmed facts

### 1. Connected-device selection and the five unresolved products

Device Console picks a model in three steps:

1. **USB ID.** It opens a HID device if its vendor and product ID are in the list of `P/info.xml` (16-29). The product names there are comments and lead to no model. [J2, J3]
2. **Questions to the unit.** Hardware ID (`getPicVersionAndHardwareId`), DSP ID (`getDspId`, one byte at `0xFFA1`), serial number. The product ID is never turned into a hardware ID. [J3, J6]
3. **Definition.** `getDefn(hwId, dspId)` loads `P/HW/{hwId}/info.xml` and, from `P/DSP_Structures/{dspId}/`, `info.xml`, `DSP_structure_layout.xml` and `DSP_default_parameters.xml`. Neither the serial number nor a product name has a say. [J2, J4, J7]

The package defines 13 pairs of hardware ID and DSP ID (`P/info.xml` 30-191): `(10,100/101)`,
`(27,100/101)`, `(30,110/111)`, `(31,113/115)`, `(32,113/115)`, `(14,105)`, `(17,105)`,
`(21,105)`.

Five products are in the USB list and have no pair and no firmware there. The
[table of names in the Wi-DG's firmware](ref-widg-reimplementation.md#names-and-usb-ids) has
pairs for three of them: DDRC-22 `(5,61)`, DDRC-88 `(6,94)`, and HA-DSP `(12,102)` or, as
HA-DSP-CF, `(12,104)`. Nobody has checked them on a unit.

| Product | PID (line in `P/info.xml`) | What the helper N does with it |
|---|---|---|
| HA-DSP | `0x0013` (19) | |
| DDRC-22 | `0x0040` (20) | Dirac setup with 2 channels: scan `0x10000bdc3-0x10000bdcd`, then `get_dirac_info`, or `create_default_dirac_info(1,2,1,...)` at `0x10000bdf6-0x10000be1c` |
| DDRC-88 | `0x0043` (21) | The same with 8 channels: scan `0x10000d952-0x10000d95c`, default `0x10000d985-0x10000d9ab` |
| CDSP-8x12/DL | `0x0047` (24) | One setup with 8 channels for this and `0x0048`: scans `0x100010a05-0x100010a30`, joined at `0x100010a3d`, default `create_default_dirac_info(1,8,1,...)` at `0x100010a59-0x100010a7f` |
| Harmony DSP | `0x0048` (25) | As above. The helper also renames it: the USB product name `Harmony DSP 8x12` (`0x10000bc82-0x10000bc97`) is read at `0x10001df49-0x10001df58`, compared at `0x10001df95-0x10001e07e` and replaced by `PADSP-8x12-DL` at `0x10001e080-0x10001e08e` |

- A shared Dirac setup or name doesn't prove the same DSP addresses, sources or hardware ID. DDRC-88BM `(6,95)` and C-DSP 8x12 v2 `(11,97)` are candidates, not aliases. Nothing ties the DDRC-22 to the DDRC-24 `(10,101)`. So `protocol/src/device/probe.rs` has no guessed pairs for these products.
- The message "Failed to get dsp id, assume it is 113" is about product ID `0x004B`, not about the Harmony: scan `0x10000f112-0x10000f11c`, read of `0xFFFFA1` with `0x3D` at `0x10000f19e-0x10000f1bb`, comparison with DSP ID 115 at `0x10000f1f2-0x10000f1f9`, message at `0x10001502f`.
- DSP IDs `200` and `201` (hardware 10 and 27) and `210` and `211` (hardware 30) stand for `100`, `101`, `110` and `111` in the middle of a firmware conversion (`intermediateId`). They aren't other products. [J1; `P/info.xml` 37, 45, 61, 69, 85, 93]
- When a DSP ID is invalid, the app offers the models of that hardware ID and may write new firmware. It doesn't guess from the product ID. [J4, J7]

A definition from MiniDSP, an older plugin or `minidsp probe` on a real unit would settle a
product.

### 2. `0xFFEA` selectable-source layout

A little-endian bitmap with one bit for each source ID, without a count or header. Source
`id` is bit `id % 8` of the byte at `0xFFEA + floor(id / 8)`: `1` can be selected, `0`
can't. The app allows IDs 0 to 31, so four bytes. It reads with `0x05` and writes with
`0x04`. [J5]

`SelectableSources` in [protocol/src/eeprom.rs](../protocol/src/eeprom.rs) decodes and
encodes it. Nothing reads or writes it on a unit yet.

These models have it. The flag `selectable="true"` belongs to the hardware ID, so the DSP
ID doesn't matter. [J2]

| Hardware ID | Models | Source IDs | Lines in `P/HW/{id}/info.xml` |
|---|---|---|---|
| 14 | SHD | 0-6 | 12-20 |
| 17 | SHD Studio | 0-4 | 12-18 |
| 21 | SHD Power | 0-4 | 12-18 |
| 27 | Flex, Flex DL | 0-4 | 13-19 |
| 30 | Flex Eight, Flex Eight DL | 1-4 | 13-18 |
| 31 | Flex HT | 1-4 | 13-18 |
| 32 | Flex HTx | 0-4 | 13-19 |

Hardware 10 (2x4 HD, DDRC-24) doesn't (11-15). The sources behind the numbers are in the
[source mappings](ref-devices.md#source-mappings-idx--name-per-hw_id). Every model needs
one byte. With all sources on, it is `0x1E` on the Flex HT and `0x1F` on the HTx, and with
TOSLINK and HDMI only `0x12` on the HT. These are calculated, not seen on a unit.

How the app uses it [J6, J7]:

- `getSelectableAudioSrc(count, start)` reads `ceil((start + count) / 8)` bytes and shifts the number right by `start`. It asks for the range from the lowest to the highest source ID: (4, 1) on the HT, (5, 0) on the HTx.
- `setSelectableAudioSrc(flags, start)` shifts left by `start` and writes from `0xFFEA`. It doesn't read the bitmap first, so other bits in these bytes are lost.
- After a successful write it sends `0x24` (reload EEPROM header).

Don't copy its edge cases. It doesn't check that a source is left. For IDs 16 to 23 it asks
for three bytes and reads four, and it uses signed 32-bit operations, so bit 31 may be
wrong.

### 3. Advanced Dirac descriptors and encoding

**The addresses are places in the stored preset, not in DSP memory.**
`<dirac addr="B" size="S" chns="C">` puts the Dirac data at byte B of the preset's values,
with S bytes for each of C channels. `idx` counts 32-bit words within a channel. A value
is at byte

```
B + channel * S + 4 * idx        (channel counted from 0)
```

For example, `mux_bypass` of channel 0 on DSP 101 is at 1792 + 36 = 1828. When the app
writes a preset, it fills the other parameters up to B, appends the Dirac data and writes
all of it as the block of preset values. [J2, J8] `protocol/build.rs` builds the default
presets the same way. Don't use `addr` or `B / 4 + idx` with `0x13` or `0x14`: where the
values lie in the running DSP isn't known.

| DSP | Models | C | B | S | FIR taps T | Lines in `DSP_default_parameters.xml` |
|---|---|---:|---:|---:|---:|---|
| 101 | DDRC-24, Flex DL | 2 | 1792 | 5124 | 1088 | 11-33 |
| 105 | SHD, SHD Studio, SHD Power | 2 | 1792 | 9476 | 2176 | 11-33 |
| 111 | Flex Eight DL | 2 | 3568 | 5124 | 1088 | 15-37 |
| 113 | Flex HT and HTx | 8 | 6624 | 3332 | 640 | 22-44 |
| 115 | Flex HT and HTx with input PEQ | 8 | 8224 | 3332 | 640 | 22-44 |

DSP 99, 100 and 110 have no Dirac data. S is `4 * (T + 193)`. For the five products above
no layout is known; don't choose one by the number of channels.

One channel:

| Word (`idx`) | Contents | Default |
|---|---|---|
| 0-1 | Status of two digital gains | 2 |
| 2-3 | Two gains in dB | 0 |
| 4-5 | Two level meters | 0 |
| 6 | Delay of the channel, not the same as `dirac_delay` | 0 |
| 7-8 | Two polarities | 0 |
| 9 | `mux_bypass` (`muxBypass` in the code) | 1 |
| 10 | `dirac_delay` (`diracDelay`) | T |
| 11 | `mixer_fir` (`mixerFIR`) | 0 |
| 12-41 | `mixer_iir`, 30 words | 0 |
| 42 | `<fir><ctrl>` (`firCtrl`) | T |
| 43 to 42 + T | FIR taps | 0, the last one `0x3D042108` |
| 43 + T to 192 + T | IIR coefficients, 30 groups of 5 words | the first of each group `0x3D042108`, the others 0 |

- All words are written as raw u32 little-endian (`writeUInt32LE`), not converted to floats. As a float, `0x3D042108` is about 0.03225806 (1/31). The file calls it `iirFraction`. Don't derive a scaling from it.
- The files give no meaning, unit or limits for `mux_bypass`, `dirac_delay`, `mixer_fir` and `fir ctrl`, and the app checks none. [J2 from 43942 to 49000, J8]
- There is no `iir-ctrl`. `<iir>` has only coefficients and the fraction.
- `firCtrl` isn't the tap count of the normal FIR filters (`FIR_*_Taps`).

**Addresses in the running DSP come from the unit.** The helper asks with `0x39` and the
channel (`RpcHandler::getFIIRmem`, N `0x10005bbd0-0x10005bc87`; again in `downloadFilter`,
`0x100058234-0x100058291`). It reads four u16 big-endian values from the reply:

| Bytes of the reply | Meaning |
|---|---|
| 2-3 | Room for FIR taps, in words |
| 4-5 | Start address of the FIR taps |
| 6-7 | Room for IIR filters, in groups of five words |
| 8-9 | Start address of the IIR coefficients |

The meanings follow from their use: first pair `0x100058311-0x1000583b8`, second pair
`0x1000585ff-0x100058619` and `0x10005884e-0x100058865`. `downloadFIR` multiplies the size
by 4 (`0x10005bccd-0x10005bcd4`), `downloadIIR` by 4 and by 5
(`0x10005bfee-0x10005bff6`). What a unit with Dirac answers isn't known.

The helper writes the coefficients with `0x13`, the control byte `0x40` and a big-endian
address (`downloadFIR` `0x10005bd52-0x10005bd61`, `downloadIIR`
`0x10005c0a5-0x10005c0af`). The app's other writes use `0x80` or `0xA0` [J5].

**DSP 115 has Dirac.** The package has the Dirac data for it and a module `DIRAC_FIIR`
marked `optional="true"` (`P/DSP_Structures/115/DSP_structure_layout.xml` 319-340). The app
decides by that module and not by the DSP ID [J9], also in version 1.2.6-beta.5.
minidsp-open offers Dirac on 115 too
([Dirac Live by DSP ID](ref-devices.md#dirac-live-by-dsp-id)). The files don't show whether
Dirac is activated on a unit.

## Likely, not proven

- `dirac_delay` may be the delay of the FIR filter in samples, and `fir ctrl` the number of taps in use, because both equal T. Don't scale `dirac_delay` like a normal channel delay in milliseconds.
- `PADSP-8x12-DL` may mean that the Harmony shares software with the C-DSP 8x12 DL. It doesn't make it a Flex HT or DSP 113 or 115.

## Open

- What each of the five products reports: hardware ID, DSP ID, versions of both firmwares.
- Meaning and limits of `mux_bypass`, `mixer_fir`, `dirac_delay` and `fir ctrl`, and the addresses of these and of the FIR and IIR data in the running DSP. A typed parser for the four values of the `0x39` reply would be justified by the code above.
- Whether an HT or HTx uses the masks above, and what a unit does with an empty mask or with bits for sources it doesn't have.
