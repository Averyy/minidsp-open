# 12 V trigger

A plan for switching a MiniDSP's power from the ESP32 board. Nothing is built: there are
no routes, commands or settings for it, and the circuit hasn't been tried. It comes after
the open work in [next steps](TODO1-next-steps.md).

Reason: a MiniDSP can't be switched on or off over USB or TCP. The Flex's standby works
with the remote only and takes the unit off USB, and the 2x4 HD has no standby. So the
only way is its 12 V supply (minidsp-rs issue #663).

## Circuit

- An N-channel MOSFET with a logic-level gate (IRLZ34N; a MiniDSP draws less than 1 A at 12 V) in the ground line of the MiniDSP's supply: drain to the MiniDSP's ground, source to the supply's ground, gate to a GPIO. High is on, low is off. The positive line goes straight through.
- A flyback diode (1N4007) across the load.
- The board has its own USB supply, so it stays on the network while the MiniDSP is off.
- Parts cost about $0.50.
- Optional input: an AV receiver's 12 V trigger output through a voltage divider to another GPIO, so that the MiniDSP follows the receiver.

**Solve first:** the USB cable connects the grounds of board and MiniDSP, and the gate only works if the board shares the supply's ground. Then the ground line is bridged past the MOSFET, and so it may be through audio cables. The switch probably belongs in the positive line. This follows from the circuit; it hasn't been measured.

## Interface

| Route | CLI | Function |
|---|---|---|
| `POST /trigger/on` | `minidsp trigger on` | Power on |
| `POST /trigger/off` | `minidsp trigger off` | Power off |
| `GET /trigger/status` | `minidsp trigger status` | `{"power": true, "input": false}`; `input` is the receiver's state |

Settings in NVS, set in the first WiFi setup or over the API:

```json
{"trigger_output_pin": 4, "trigger_input_pin": 5, "trigger_auto": false}
```

`trigger_auto` switches the MiniDSP with the input. The last state is saved, and the
board restores it when it starts.

## Later: a board of its own

ESP32-S3-WROOM, USB-A plug, voltage regulator and the switch on one board the size of a
USB stick, parts for about $5 to $8.
