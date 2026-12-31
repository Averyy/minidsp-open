# PWR-ICE125 and PWR-ICE250 support

What is known about MiniDSP's PWR-ICE plate amplifiers, and what is missing before
minidsp-open can control them. Nothing here has been tried on a unit. Filters, gains,
delays, compressors and level meters need the DSP addresses, and only the owner of a
PWR-ICE can get those.

## How an owner can help

Any one of these gives the addresses. Open an issue on GitHub or write in MiniDSP's
[PWR-ICE forum](https://www.minidsp.com/community/forums/pwr-ice.24/).

1. **A configuration saved by the plugin** (`config.xml`). Open `PWR_ICE2_2x2`, connected or offline, and export the configuration, if it can: MiniDSP's older plugins could. Saved files are probably in `%APPDATA%\miniDSP\PWR_ICE2_2x2\` or `%LOCALAPPDATA%\miniDSP\` on Windows and in `~/Library/Application Support/miniDSP/PWR_ICE2_2x2/` on macOS.
2. **The plugin's installer** (`.exe` or `.app`). `PWR_ICE2_2x2_FIR` is better than `PWR_ICE2_2x2`, because it also has the FIR filters.
3. **A network capture** (`.pcapng`) from Wireshark with the filter `tcp.port == 5333`: connect with the plugin, change every PEQ band, crossover, gain, delay and compressor value one after the other, and note what was changed when.

## Hardware

| | PWR-ICE125 | PWR-ICE250 |
|---|---|---|
| ICEpower module | 125ASX2 | 250ASX2 |
| Two channels, 4 ohm | 2x125 W | 2x250 W |
| Bridged | 1x450 W at 4 ohm | 1x500 W at 8 ohm |

- DSP: ADAU1445 (SigmaDSP), 172 MHz, 28/56-bit fixed point, 96 kHz, 4,096 words of parameter memory (`0x0000` to `0x0FFF`). The miniDSP 2x4 and NanoDigi 2x8 have the same chip with other addresses.
- Dialect: old, with 2-byte addresses and fixed-point values.
- 2 inputs: balanced XLR, RCA, or digital AES-EBU with a sample-rate converter. 2 outputs: stereo, mono ((L+R)/2 on both), or bridged.
- Ethernet only, no USB and no WiFi. Its MAC address starts with `00:50:C2` (DSP4YOU).
- Signal path, from the manual (ManualsLib, pages 27 to 39): input PEQ, routing matrix, output PEQ, crossover, compressor, delay, invert, gain, mute.
- Each output has a low pass and a high pass (Linkwitz-Riley, Butterworth or Bessel, up to 48 dB/oct), a compressor (threshold, ratio, attack, release), a delay (up to 10 or 21.87 ms, depending on the model), invert, gain and mute. Inputs have PEQ, gain and mute. The number of PEQ bands isn't known, probably 6 to 10 per input and 6 per output.

Software: Device Console doesn't know these models. The plugins are Adobe AIR
programs for Windows and macOS. MiniDSP offers them only to registered buyers, and
several owners found the [download page](https://www.minidsp.com/userdownloads) empty
in 2024 and 2025. The phone app miniDSP Controller (`com.dsp4you.minidsp`) sets volume,
mute and preset with firmware 3.2 or newer; the plugin has a Remote Mode for it since
version 1.4, whose protocol isn't known.

## Protocol

From captures that the GitHub user m-diers made while connecting and reading the status
([three files](https://gist.github.com/m-diers/0b06f05ab6d71a3706be2158c39d63c6),
[minidsp-rs #245](https://github.com/mrene/minidsp-rs/issues/245)).

- **Beacon** on UDP 3999: the [usual layout](ref-compatibility.md#udp-discovery-contract), with `hw_id` 0, firmware 3.0, DSP version 51 and the name `PWR-ICE2`.
- **Frames** on TCP 5333 always have 70 bytes: the length byte (it counts itself), the payload, `FF` up to byte 63, and 6 bytes whose meaning isn't known.
- **Hardware ID** (`0x31`): the answer is `04 31 03 00`. Other models answer `31`, firmware major, firmware minor, `hw_id`. So this is firmware 3.0, as in the beacon, without a `hw_id`. The `hw_id` 3 in the [device registry](ref-devices.md) isn't verified and probably comes from this `03`.
- **Source:** reported as "NotInstalled".

| Command | Bytes |
|---|---|
| Mute on, off | `03 17 01 1B`, `03 17 00 1A` |
| Preset 1 to 4 (number from 0, then `01`: load it) | `04 25 00 01 2A`, `04 25 01 01 2B`, `04 25 02 01 2C`, `04 25 03 01 2D` |
| Volume | `03 42 XX`, checksum; `XX` is the attenuation in dB times 2 |
| Read 48 bytes at `0xFFA3` (serial number, firmware) | `05 05 FF A3 30 DC` |
| Read 1 byte at `0xFFE0` (active preset) | `05 05 FF E0 01 EA` |

Two more flash addresses were seen: `0xFFA1` (1 byte, preset or configuration state) and
`0xFFD0` (48 bytes, device state).

## What minidsp-open does today

- It can't open a PWR-ICE: `parse_response` in [commands.rs](../protocol/src/commands.rs) wants a hardware ID answer with 4 bytes, and this one has 3.
- Its [TCP client](../minidsp/src/transport/tcp.rs) reads frames by their length byte and knows nothing of the fixed 70 bytes. minidsp-rs needed [a fix](https://github.com/mrene/minidsp-rs/pull/313) for them.
- It has no profile and no address table for DSP version 51 with `hw_id` 0. minidsp-rs has none either and treats the unit as unknown.

## Ways to the addresses

| Way | Chances | How |
|---|---|---|
| `config.xml` | High | Each `<item name="..." addr="...">` names a parameter and its address. The tables of our other older models come from such files (`third_party/legacy-configs/`) |
| Plugin | High, once somebody has it | Decompile the ActionScript with JPEXS Free Flash Decompiler. Look for address constants, configuration templates and SigmaStudio exports (`.params`, `.hex`) |
| Capture of a plugin session | Medium | Each write shows the address of the setting that was changed |
| Reading the parameter memory of a unit | Low | Read all 4,096 words, change one setting, compare. `minidsp debug dump-word ADDR COUNT` reads at most 14 at a time. It isn't known whether the unit answers |
| SigmaStudio project | Low | MiniDSP would have to share it |

Already searched without result: Device Console, the Android app (it has no filters),
the public documentation and the web.

## Steps

- [ ] Ask for a `config.xml` or the plugin in the forum, and ask m-diers.
- [ ] Accept the short hardware ID answer and the 70-byte frames, tested with the captures.
- [ ] Import the addresses like those of the other older models. Never guess one.
- [ ] With an owner, test discovery, volume, mute and preset, then gains, filters, delay, compressor and level meters.
