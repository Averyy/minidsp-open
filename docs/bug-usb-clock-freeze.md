# A MiniDSP frozen by its USB clock

Why a 2x4 HD that a computer had used above 48 kHz could stop answering when it was
plugged into the board, and how the firmware prevents it. Read it before you change
`app-esp32/components/usb_clock_guard` or the version of espressif/usb. Found on
2026-12-31. The desktop build isn't affected.

## What happened

A 2x4 HD had played at 192 kHz at High Speed, the speed of a computer's USB port. The
next time it was connected at Full Speed, the only speed of the ESP32-S3, it answered
nothing, not even the first request of every USB host. The serial log says
`ENUM: CHECK_SHORT_DEV_DESC FAILED`.

Bus resets, switching the port off and on, and going back to High Speed didn't help.
Only cutting the MiniDSP's own power did.

## Cause

The MiniDSP keeps the sample rate of its USB clock until another host sets one or its
power is cut. After a power cut it is 48 kHz. Rates above that exist only at High Speed.
If it is reset at Full Speed while the clock is above 48 kHz, its USB firmware freezes.

Measured on a 2x4 HD (XMOS firmware 1.86) with an ESP32-P4, which can do both speeds:

| Clock before the reset at Full Speed | Set to 48 kHz after the reset | Frozen |
|---|---|---|
| 48 kHz | no | never |
| 192 kHz | no | 2 of 2 |
| 192 kHz | after 30 ms | 1 of 1 |
| 88.2, 96, 176.4 and 192 kHz | after 1 to 2 ms | 0 of 42 |

88.2, 96 and 176.4 kHz weren't tried without the protection, because every freeze costs a
power cut.

Not proven: XMOS's public USB audio code measures the clock over 128 USB frames after a
reset and derives the size of its audio packets from it. Packets that are too large for
Full Speed would explain the freeze, and why only a change right after the reset helps.

## Fix

The host library waits 30 ms between the reset and its first request, which is too long.
`app-esp32/components/usb_clock_guard` therefore wraps the library's `hcd_port_command()`
with the linker's `--wrap` option. Before the first reset of every new device it

1. resets the port itself,
2. waits 1 ms, at the highest task priority,
3. sends the request "clock 0x29 to 48 kHz" (`21 01 00 01 01 29 04 00`, data `80 BB 00 00`) to address 0, interface 1,
4. waits for the answer, at most 1 s.

Then the library resets the port and reads the device as always. The MiniDSP takes the
request within 20 µs and confirms it after 200 ms, so connecting takes a quarter of a
second longer. The log says `USB clock of the new device set to 48 kHz`.

Interface 0 would take the request as well, but in the firmware-update mode of XMOS devices
it is the update interface, where the same bytes start an update.

Every new Full Speed device gets the request, because nothing is known about it before the
first answer. A Low Speed device only gets the extra reset. Tested with faults made on
purpose, on the ESP32-P4 and the ESP32-S3:

| The device | Result | Tested on |
|---|---|---|
| refuses the request | It is read as usual | P4 |
| doesn't answer in time | The first try to read it fails. The board switches the port off and on after 3 s and tries again. After two requests without an answer it reads the device without asking | S3, P4 |
| is gone before the answer | It is read as usual when it is back | P4 |

A device that appears more than 2 s after the port got its power was plugged in anew. It
is asked again, whatever happened before.

On the ESP32-S3 with this firmware, a 2x4 HD that had just played at 192 kHz on the
ESP32-P4 was moved over by its USB cable, twice. Both times the board set it to 48 kHz and
had opened it after ten seconds.

The component uses private headers of espressif/usb and wraps `usb_dwc_hal_init()` to get
at the controller. Check it when `components_esp32s3.lock` gets another version of that
library. The build stops if `usb_dwc_hal_init()` is gone or ESP-IDF has
`usb_dwc_hal_init_with_config()`. If it gets the controller in yet another way, the log says
`the new device is not protected` for every device.

## Not covered

Other hosts that only have Full Speed can still freeze it, such as a computer behind a
USB isolator. Set the MiniDSP to 48 kHz on the last computer first (on a Mac in Audio MIDI
Setup), or cut its power for ten seconds afterwards.
