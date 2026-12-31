# DSP address tables

Where each setting lies in DSP memory, for the eight DSP structures of MiniDSP's
current models (SHARC, float32). Read this before a raw DSP read or write.

The tables come from `DSP_default_parameters.xml` in MiniDSP Device Console:
`Contents/Resources/device_support_package/DSP_Structures/{dsp_id}/`, copied to
`protocol/assets/audio_firmware/{dsp_id}/`. 99 is from version 1.2.6-beta.5, the
others are from 1.2.3 and unchanged in 1.2.6-beta.5. `protocol/src/device/dsp.rs`
implements all eight. Only DSP 100 has been tested on hardware, a 2x4 HD. The addresses
of 100 and 101 are the same as in minidsp-rs.

Older models are in `protocol/src/device/dsp.rs` only, from the SigmaStudio exports
in `third_party/legacy-configs/` ([legacy devices](ref-legacy-devices.md)).

| DSP ID | Models | In / out | kHz | Parameter bytes | Dirac Live |
|--------|--------|----------|-----|-----------------|------------|
| 99 | 2x4 HD and Flex converted to 48 kHz by Device Console | 2 / 4 | 48 | 34960 | none |
| 100 | 2x4 HD, Flex | 2 / 4 | 96 | 34960 | none |
| 101 | DDRC-24, Flex DL | 2 / 4 | 48 | 1792 | 2 channels, 1088 taps |
| 105 | SHD, SHD Studio, SHD Power | 2 / 4 | 96 | 1792 | 2 channels, 2176 taps |
| 110 | Flex Eight | 2 / 8 | 96 | 20392 | none |
| 111 | Flex Eight DL | 2 / 8 | 48 | 3568 | 2 channels, 1088 taps |
| 113 | Flex HT and Flex HTx with older firmware | 8 / 8 | 48 | 6624 | 8 channels, 640 taps |
| 115 | Flex HT and Flex HTx with newer firmware | 8 / 8 | 48 | 8224 | 8 channels, 640 taps |

"Parameter bytes" is the size of all parameters in a stored preset, four bytes to an
address, from address 0. The Dirac Live data follows them there
([its layout](NOTES-device-identity-and-dirac.md#3-advanced-dirac-descriptors-and-encoding)).
Where it lies in the memory of the running DSP isn't known.

## How to read the tables

- An address is a u16 index of a 4-byte word.
- A filter takes five words: `b0 b1 b2 a1 a2`. PEQ band n is at B1 + 5 × (n - 1).
  Low pass and high pass are four filters each, 20 words.
- B1 to B10 are MiniDSP's numbers. The API and the CLI
  [count them backwards](ref-compatibility.md#required-command-families), as minidsp-rs
  does: index 0 is B10.
- A route is at block start + input × number of outputs + output, both counted from 0.
- `ch` is the channel number in MiniDSP's file.
- FIR data takes 2048 words from its start.

Not every word is a float32:

| Setting | Word (little-endian) |
|---------|----------------------|
| Gains, compressor values, filters, FIR data (`rep="float"`) | float32 |
| Mute | 1 muted, 2 not muted |
| Route status | 1 off, 2 on |
| Comp bypass, FIR bypass | 2 active, 3 bypassed |
| Polarity | 0 normal, 1 inverted |
| Delay (`rep="samplecnt"`) | whole samples |
| FIR taps count | whole number |

A 2x4 HD doesn't report all of them
([what the device reports](ref-command-pacing.md#what-the-device-reports)).

## Delay range

Longer delays are refused.

| DSP ID or model | Longest | Step |
|-----------------|---------|------|
| 99 | 160 ms | 0.01 ms |
| 100 | 80 ms | 0.01 ms |
| 101 | 30 ms | 0.02 ms |
| 105 | 30 ms | 0.01 ms |
| 110 | 60 ms | 0.01 ms |
| 111 | 30 ms | 0.02 ms |
| 113, 115 | 30 ms | 0.02 ms |
| C-DSP 8x12 v2 | 25 ms | 0.01 ms |
| 10x10 HD | 8 ms | 0.02 ms |
| 4x10 HD | 9 ms | 0.01 ms |
| nanoDIGI 2x8 | 9 ms | 0.02 ms |
| miniSHARC 4x8, DDRC-88BM, 2x4 | 30 ms, assumed | 0.02 ms |

## DSP 99 and 100: 2x4 HD, Flex

Both have the same addresses.

```
Routes (2×4)    status [6..13]    gain [32..39]    no polarity
Meters          input [68..69]    Meter10_C0 [70..73]    output [74..77]
```

| Setting | Out1 (ch3) | Out2 (ch4) | Out3 (ch5) | Out4 (ch6) |
|---------|------------|------------|------------|------------|
| Mute | 2 | 3 | 4 | 5 |
| Comp bypass | 22 | 23 | 24 | 25 |
| Gain | 28 | 29 | 30 | 31 |
| Comp threshold | 40 | 46 | 52 | 58 |
| Comp gain | 41 | 47 | 53 | 59 |
| Comp ratio | 42 | 48 | 54 | 60 |
| Comp knee | 43 | 49 | 55 | 61 |
| Comp attack | 44 | 50 | 56 | 62 |
| Comp release | 45 | 51 | 57 | 63 |
| Delay | 64 | 65 | 66 | 67 |
| Delay status | 18 | 19 | 20 | 21 |
| FIR bypass | 14 | 15 | 16 | 17 |
| FIR taps count | 84 | 2133 | 4182 | 6231 |
| FIR data start | 85 | 2134 | 4183 | 6232 |
| Polarity | 80 | 81 | 82 | 83 |
| PEQ B1 | 8380 | 8430 | 8480 | 8530 |
| PEQ B10 | 8425 | 8475 | 8525 | 8575 |
| Low pass | 8580 | 8620 | 8660 | 8700 |
| High pass | 8600 | 8640 | 8680 | 8720 |

`Delay status` isn't used by minidsp-open.

| Input | Mute | Gain |
|-------|------|------|
| 1 | 0 | 26 |
| 2 | 1 | 27 |

Input PEQ:

| Input | B1 | B2 | B3 | B4 | B5 | B6 | B7 | B8 | B9 | B10 |
|-------|----|----|----|----|----|----|----|----|----|-----|
| 1 | 8280 | 8285 | 8290 | 8295 | 8300 | 8305 | 8310 | 8315 | 8320 | 8325 |
| 2 | 8330 | 8335 | 8340 | 8345 | 8350 | 8355 | 8360 | 8365 | 8370 | 8375 |

## DSP 101 and 105: DDRC-24, Flex DL, SHD

Both have the same addresses. The inputs have only their routes.

```
Routes (2×4)    status [0..7]    gain [8..15]    no polarity
Meters          Dirac in [16..17]    Dirac out [18..19]    mixer [20..23]
                compressor [24..27]    output [28..31]
```

| Setting | Out1 (ch1) | Out2 (ch2) | Out3 (ch3) | Out4 (ch4) |
|---------|------------|------------|------------|------------|
| Mute | 32 | 136 | 240 | 344 |
| Comp bypass | 33 | 137 | 241 | 345 |
| Gain | 34 | 138 | 242 | 346 |
| Comp threshold | 35 | 139 | 243 | 347 |
| Comp gain | 36 | 140 | 244 | 348 |
| Comp ratio | 37 | 141 | 245 | 349 |
| Comp knee | 38 | 142 | 246 | 350 |
| Comp attack | 39 | 143 | 247 | 351 |
| Comp release | 40 | 144 | 248 | 352 |
| Delay | 41 | 145 | 249 | 353 |
| Polarity | 45 | 149 | 253 | 357 |
| PEQ B1 | 46 | 150 | 254 | 358 |
| PEQ B10 | 91 | 195 | 299 | 403 |
| Low pass | 96 | 200 | 304 | 408 |
| High pass | 116 | 220 | 324 | 428 |

## DSP 110: Flex Eight

FIR filters are on the inputs.

```
Routes (2×8)    status [0..15]    gain [16..31]    polarity [32..47]
Meters          input [48..49]    compressor [50..57]    output [58..65]
```

| Setting | Out1 (ch3) | Out2 (ch4) | Out3 (ch5) | Out4 (ch6) | Out5 (ch7) | Out6 (ch8) | Out7 (ch9) | Out8 (ch10) |
|---------|------------|------------|------------|------------|------------|------------|------------|-------------|
| Mute | 4274 | 4377 | 4480 | 4583 | 4686 | 4789 | 4892 | 4995 |
| Comp bypass | 4275 | 4378 | 4481 | 4584 | 4687 | 4790 | 4893 | 4996 |
| Gain | 4276 | 4379 | 4482 | 4585 | 4688 | 4791 | 4894 | 4997 |
| Comp threshold | 4277 | 4380 | 4483 | 4586 | 4689 | 4792 | 4895 | 4998 |
| Comp gain | 4278 | 4381 | 4484 | 4587 | 4690 | 4793 | 4896 | 4999 |
| Comp ratio | 4279 | 4382 | 4485 | 4588 | 4691 | 4794 | 4897 | 5000 |
| Comp knee | 4280 | 4383 | 4486 | 4589 | 4692 | 4795 | 4898 | 5001 |
| Comp attack | 4281 | 4384 | 4487 | 4590 | 4693 | 4796 | 4899 | 5002 |
| Comp release | 4282 | 4385 | 4488 | 4591 | 4694 | 4797 | 4900 | 5003 |
| Delay | 4283 | 4386 | 4489 | 4592 | 4695 | 4798 | 4901 | 5004 |
| Polarity | 4286 | 4389 | 4492 | 4595 | 4698 | 4801 | 4904 | 5007 |
| PEQ B1 | 4287 | 4390 | 4493 | 4596 | 4699 | 4802 | 4905 | 5008 |
| PEQ B10 | 4332 | 4435 | 4538 | 4641 | 4744 | 4847 | 4950 | 5053 |
| Low pass | 4337 | 4440 | 4543 | 4646 | 4749 | 4852 | 4955 | 5058 |
| High pass | 4357 | 4460 | 4563 | 4666 | 4769 | 4872 | 4975 | 5078 |

| Setting | Input 1 (ch1) | Input 2 (ch2) |
|---------|---------------|---------------|
| Mute | 66 | 2170 |
| FIR bypass | 67 | 2171 |
| Gain | 68 | 2172 |
| Meter | 69 | 2173 |
| Polarity | 70 | 2174 |
| FIR taps count | 71 | 2175 |
| FIR data start | 72 | 2176 |
| FIR max taps | 2048 | 2048 |

Input PEQ:

| Input | B1 | B2 | B3 | B4 | B5 | B6 | B7 | B8 | B9 | B10 |
|-------|----|----|----|----|----|----|----|----|----|-----|
| 1 | 2120 | 2125 | 2130 | 2135 | 2140 | 2145 | 2150 | 2155 | 2160 | 2165 |
| 2 | 4224 | 4229 | 4234 | 4239 | 4244 | 4249 | 4254 | 4259 | 4264 | 4269 |

## DSP 111: Flex Eight DL

The inputs have only their routes.

```
Routes (2×8)    status [0..15]    gain [16..31]    no polarity
Meters          Dirac in [32..33]    Dirac out [34..35]    mixer [36..43]
                compressor [44..51]    output [52..59]
```

| Setting | Out1 (ch1) | Out2 (ch2) | Out3 (ch3) | Out4 (ch4) | Out5 (ch5) | Out6 (ch6) | Out7 (ch7) | Out8 (ch8) |
|---------|------------|------------|------------|------------|------------|------------|------------|------------|
| Mute | 60 | 164 | 268 | 372 | 476 | 580 | 684 | 788 |
| Comp bypass | 61 | 165 | 269 | 373 | 477 | 581 | 685 | 789 |
| Gain | 62 | 166 | 270 | 374 | 478 | 582 | 686 | 790 |
| Comp threshold | 63 | 167 | 271 | 375 | 479 | 583 | 687 | 791 |
| Comp gain | 64 | 168 | 272 | 376 | 480 | 584 | 688 | 792 |
| Comp ratio | 65 | 169 | 273 | 377 | 481 | 585 | 689 | 793 |
| Comp knee | 66 | 170 | 274 | 378 | 482 | 586 | 690 | 794 |
| Comp attack | 67 | 171 | 275 | 379 | 483 | 587 | 691 | 795 |
| Comp release | 68 | 172 | 276 | 380 | 484 | 588 | 692 | 796 |
| Delay | 69 | 173 | 277 | 381 | 485 | 589 | 693 | 797 |
| Polarity | 73 | 177 | 281 | 385 | 489 | 593 | 697 | 801 |
| PEQ B1 | 74 | 178 | 282 | 386 | 490 | 594 | 698 | 802 |
| PEQ B10 | 119 | 223 | 327 | 431 | 535 | 639 | 743 | 847 |
| Low pass | 124 | 228 | 332 | 436 | 540 | 644 | 748 | 852 |
| High pass | 144 | 248 | 352 | 456 | 560 | 664 | 768 | 872 |

## DSP 115: Flex HT, Flex HTx with newer firmware

The signal runs through the first matrix, the bass management and the second matrix.
[How the API names these](ref-compatibility.md#models-with-bass-management).

```
All channels       low pass [0..19]    high pass [20..39]    never written by minidsp-open
Bass sum           status [40..47]    gain [48..55]    one per input, all muted by default
First matrix       BM_Mixer, 9×8, row 9 is the bass sum
                   status [56..127]    gain [128..199]    polarity [200..271]
Second matrix      Out_Mixer, 8×8
                   status [592..655]    gain [656..719]    polarity [720..783]
Meters             input [784..791]    Dirac in [792..799]    Dirac out [800..807]
                   compressor [808..815]    output [816..823]
```

Bass management filters per channel:

| Channel | Low pass | High pass |
|---------|----------|-----------|
| 1 | 272 | 292 |
| 2 | 312 | 332 |
| 3 | 352 | 372 |
| 4 | 392 | 412 |
| 5 | 432 | 452 |
| 6 | 472 | 492 |
| 7 | 512 | 532 |
| 8 | 552 | 572 |

| Setting | Out1 (ch9) | Out2 (ch10) | Out3 (ch11) | Out4 (ch12) | Out5 (ch13) | Out6 (ch14) | Out7 (ch15) | Out8 (ch16) |
|---------|------------|-------------|-------------|-------------|-------------|-------------|-------------|-------------|
| Mute | 824 | 928 | 1032 | 1136 | 1240 | 1344 | 1448 | 1552 |
| Comp bypass | 825 | 929 | 1033 | 1137 | 1241 | 1345 | 1449 | 1553 |
| Gain | 826 | 930 | 1034 | 1138 | 1242 | 1346 | 1450 | 1554 |
| Comp threshold | 827 | 931 | 1035 | 1139 | 1243 | 1347 | 1451 | 1555 |
| Comp gain | 828 | 932 | 1036 | 1140 | 1244 | 1348 | 1452 | 1556 |
| Comp ratio | 829 | 933 | 1037 | 1141 | 1245 | 1349 | 1453 | 1557 |
| Comp knee | 830 | 934 | 1038 | 1142 | 1246 | 1350 | 1454 | 1558 |
| Comp attack | 831 | 935 | 1039 | 1143 | 1247 | 1351 | 1455 | 1559 |
| Comp release | 832 | 936 | 1040 | 1144 | 1248 | 1352 | 1456 | 1560 |
| Delay | 833 | 937 | 1041 | 1145 | 1249 | 1353 | 1457 | 1561 |
| Polarity | 837 | 941 | 1045 | 1149 | 1253 | 1357 | 1461 | 1565 |
| PEQ B1 | 838 | 942 | 1046 | 1150 | 1254 | 1358 | 1462 | 1566 |
| PEQ B10 | 883 | 987 | 1091 | 1195 | 1299 | 1403 | 1507 | 1611 |
| Low pass | 888 | 992 | 1096 | 1200 | 1304 | 1408 | 1512 | 1616 |
| High pass | 908 | 1012 | 1116 | 1220 | 1324 | 1428 | 1532 | 1636 |

Input PEQ:

| Input | B1 | B2 | B3 | B4 | B5 | B6 | B7 | B8 | B9 | B10 |
|-------|----|----|----|----|----|----|----|----|----|-----|
| 1 | 1656 | 1661 | 1666 | 1671 | 1676 | 1681 | 1686 | 1691 | 1696 | 1701 |
| 2 | 1706 | 1711 | 1716 | 1721 | 1726 | 1731 | 1736 | 1741 | 1746 | 1751 |
| 3 | 1756 | 1761 | 1766 | 1771 | 1776 | 1781 | 1786 | 1791 | 1796 | 1801 |
| 4 | 1806 | 1811 | 1816 | 1821 | 1826 | 1831 | 1836 | 1841 | 1846 | 1851 |
| 5 | 1856 | 1861 | 1866 | 1871 | 1876 | 1881 | 1886 | 1891 | 1896 | 1901 |
| 6 | 1906 | 1911 | 1916 | 1921 | 1926 | 1931 | 1936 | 1941 | 1946 | 1951 |
| 7 | 1956 | 1961 | 1966 | 1971 | 1976 | 1981 | 1986 | 1991 | 1996 | 2001 |
| 8 | 2006 | 2011 | 2016 | 2021 | 2026 | 2031 | 2036 | 2041 | 2046 | 2051 |

## DSP 113: Flex HT, Flex HTx with older firmware

The same as DSP 115, except:

- There is no input PEQ. Addresses 1656 to 2055 don't exist.
- The outputs are channels 1 to 8 in MiniDSP's file, not 9 to 16.
