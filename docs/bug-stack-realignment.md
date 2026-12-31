# Creating a channel could corrupt the caller's registers

Fixed on 2026-12-31 for the board (ESP32-S3). The desktop build isn't affected.
Versions up to 0.2.1 have the bug.

## What happened

The board restarted by itself at the start of the 346th of 400 silent playbacks:

```
Guru Meditation Error: Core  0 panic'ed (LoadProhibited). Exception was unhandled.
```

The handler of `POST /devices/0/play` had just returned from
`std::sync::mpsc::sync_channel` and went on with the registers of a function that had
ended before.

## Cause

A compiler bug: [espressif/llvm-project#140](https://github.com/espressif/llvm-project/issues/140),
[esp-rs/rust#284](https://github.com/esp-rs/rust/issues/284). For a function with a
local variable aligned to more than 32 bytes, the compiler moves the stack pointer with
`add` right after `entry`, where the CPU requires `movsp`. An interrupt between the two
instructions saves the caller's registers below the old stack pointer, and the function
later loads them from below the new one.

Rust's channels have such variables (`CachePadded`, 64 bytes). In this firmware only two
functions were affected: the channels that `/play` and the rattle finder used to report
their start.

Two threads that create channels for 20 s, about 160,000 in all, while the board answers
other requests:

| | Rounds | Crashes |
|---|---|---|
| `std::sync::mpsc::sync_channel` | 4 | 2 |
| `threads::reply` | 14 | 0 |

## Fix

`threads::reply` carries one answer from a thread to the one that waits for it, with a
mutex and a condition variable. The firmware uses no `std::sync::mpsc` any more.

`tools/esp-cargo build` runs `tools/check-stack-pointer.py`, which looks for the faulty
instructions in the finished firmware and names the functions. If it reports one, avoid
the variable with the large alignment. A newer compiler doesn't help yet: the reports
name every version up to 1.99.0.0.
