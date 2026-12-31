# ESP32 Board Hardware

Which ESP32-S3 board the firmware needs, how to prepare it and how to connect it.

## Board

ESP32-S3 **N16R8**. The project uses this one: https://www.aliexpress.com/item/1005008752956562.html. Select the N16R8 variant.

| Part | Needed for |
|---|---|
| 16 MB flash | two 3 MB firmware slots, and the ezBEQ page and catalogue ([partitions](ref-esp32-boot.md#partitions)) |
| 8 MB PSRAM | WiFi, HTTP server, USB control and USB audio at the same time. The N8R2 variant with 2 MB is too small |
| Native USB OTG port | the MiniDSP: the board is the USB host for control and audio |
| Second USB port with a serial chip | power, flashing, serial console |

## Connecting it

1. Bridge the two OTG solder pads on the back of the board. Without that the OTG port supplies no 5 V, and the MiniDSP doesn't connect. Most boards of this type have these pads.
2. Connect the OTG port, the left one, to the MiniDSP.
3. Power the board through its other USB port.

What the LED shows is in [status LED](ref-rgb-led.md). The BOOT button clears the password and WiFi ([recovery](ref-esp32-boot.md#password-and-wifi-recovery)).

## USB

- The port runs at Full Speed (12 Mbps). Stereo at 48 kHz and 24 bit takes 2.3 Mbps of that.
- Audio needs USB Audio Class 2 (UAC2) on the MiniDSP. The driver is `averyy/usb_host_uac2` from the ESP Component Registry, pinned in `app-esp32/Cargo.toml`. A 2x4 HD plays through it ([measurements](../PROGRESS.md#checked-on-a-2x4-hd)); no other model has been tried.
- Only work on the driver or its MiniDSP simulator needs a copy of esp-uac2-host ([how](../CONTRIBUTING.md#usb-audio-driver-development)).
