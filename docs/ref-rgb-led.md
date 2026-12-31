# Status LED

What the RGB LED on the ESP32-S3 board shows, how the firmware drives it, and what to check when it stays dark or shows wrong colours.

## States

| `LedState` | LED | Meaning |
|---|---|---|
| `Booting` | solid amber | Starting, before WiFi. |
| `ProvisioningAp` | breathing blue | The [setup AP](ref-esp32-boot.md#setup-ap-and-captive-portal) is on: no WiFi is saved, or the saved one can't be reached. |
| `WifiConnecting` | flashing blue, about 3 times a second | Connecting or reconnecting to WiFi. |
| `MiniDspUnavailable` | breathing amber | On the network, but no MiniDSP is ready: none found yet, or it was lost and the board keeps trying. |
| `MiniDspReady` | dim solid green | The MiniDSP is connected and answers. |
| `BackgroundUpdate` | breathing green | An ezBEQ bundle or a firmware image is being downloaded or written. A check for one doesn't show. |
| `Recovery` | red and blue in turn, 200 ms each | The BOOT button is held for [recovery](ref-esp32-boot.md#password-and-wifi-recovery). |
| `Fatal` | solid red | WiFi or the USB host failed to initialise. Stays until the board restarts. |

If several apply, the first in this list shows:

1. `Recovery`
2. `Fatal`
3. `Booting`, `ProvisioningAp` or `WifiConnecting`, whichever the board is in
4. `MiniDspUnavailable`
5. `BackgroundUpdate`
6. `MiniDspReady`

So an update only ever replaces the solid green.

## Colours and timing

| Colour | R, G, B (0 to 255) |
|---|---|
| `RED` | 28, 0, 0 |
| `GREEN` | 0, 24, 0; `MiniDspReady` uses 60% of it |
| `BLUE` | 0, 0, 28 |
| `AMBER` | 30, 13, 0 |
| `AMBER_MIN` | 4, 2, 0 |
| `WHITE` | 20, 20, 20, in the demo only |

- Keep them this dim. At full scale the LED is far too bright for a rack or a dark room.
- One breath takes 4.5 s, with 180 ms at the darkest and the brightest point.
- Blue and green fade to black. Amber fades to `AMBER_MIN` instead, because the last steps before black look red.
- `Rgb::scale` keeps every channel that a colour uses at 1 or more, for the same reason. Don't replace it with plain scaling.
- A new frame is worked out every 100 ms and sent only if the colour changed. So the flash, 150 ms on and 150 ms off in the code, comes out as about 200 ms on and 100 ms off (calculated).

## Wiring

One WS2812 pixel (NeoPixel type) on `GPIO48`, colour order `GRB`. It needs a timed serial signal: setting the pin high or low doesn't light it.

Checked by eye on 2026-04-12 on the project's board, a dual-USB ESP32-S3 N16R8 similar to the YD-ESP32-S3 by VCC-GND: all colours and the states in the demo, and the blue and amber states in the firmware. No check is recorded for the green states, `Recovery` and `Fatal` in the running firmware.

Boards sold under the same name differ:

- The `RGB` solder jumper next to the LED can be open, which cuts the data line.
- Some revisions are reported to use `GPIO47` or `GPIO38`.
- The colour order can differ. If red shows green, change the order, not the pin.

If the LED stays dark, check the solder jumper first, then the revision printed on the board, then the other pins.

The board's other LEDs are not under the firmware's control: `PWR` shows power, `TX` (`GPIO43`) and `RX` (`GPIO44`) show traffic on the UART.

## Driver

`app-esp32/src/led.rs` drives the pixel with the RMT peripheral through `esp-idf-hal`, without Espressif's `led_strip` component.

| Setting | Value |
|---|---|
| RMT resolution | 10 MHz |
| Memory | 64 symbols, no DMA (one pixel doesn't need it) |
| Bit 0 | 350 ns high, 800 ns low |
| Bit 1 | 700 ns high, 600 ns low |

Only the thread `rgb_led` (8 KB stack in PSRAM) writes to the LED. Other code sets the state through these functions:

| Function | Called from |
|---|---|
| `set_mode` | `main.rs`, `wifi.rs` |
| `set_device_ready` | `main.rs`, `usb_hid.rs` |
| `begin_background_update` | `updater.rs`, `ota.rs`; the state ends when the returned guard is dropped |
| `set_recovery` | `auth.rs` |

- Never write to the LED from an interrupt: `rmt_transmit()` needs a task.
- Add a state only if it changes what the user should do. Don't show single commands or packets.

## Demo

`app-esp32/src/bin/led-demo.rs` is a separate program for checking a board or tuning colours:

```bash
tools/esp-cargo build --bin led-demo
```

It repeats the `MiniDspUnavailable` animation. For another test, call one of these functions from `app-esp32/src/led_demo.rs` in it instead. Each step takes 10 s.

| Function | Shows |
|---|---|
| `run_first_color_test_loop` | red only |
| `run_color_verification_loop` | red, green, blue, amber, white, off |
| `run_state_demo_loop` | every state except `Recovery` |
| `run_demo_loop` | the colours, then the states |

## Sources

- [YD-ESP32-S3 board](https://github.com/vcc-gnd/YD-ESP32-S3): pin table with the RGB LED on `GPIO48`; issues [1](https://github.com/vcc-gnd/YD-ESP32-S3/issues/1) (solder jumper) and [4](https://github.com/vcc-gnd/YD-ESP32-S3/issues/4) (example code)
- [Espressif RMT driver](https://docs.espressif.com/projects/esp-idf/en/stable/esp32s3/api-reference/peripherals/rmt.html)
