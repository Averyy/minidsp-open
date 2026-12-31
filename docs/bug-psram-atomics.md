# Atomics in external RAM weren't atomic

Fixed on 2026-12-29 for the board (ESP32-S3). The desktop build isn't affected.

## What happened

After nine minutes of silent playback under network load, the board restarted by
itself:

```
assert failed: xTaskPriorityDisinherit tasks.c:5156 (pxTCB == pxCurrentTCBs[ xPortGetCoreID() ])
```

A lock was released by a task that didn't hold it. The task was the one that pushes
WebSocket messages, and the lock was on its stack, which is in PSRAM.

## Cause

Rust compiles every atomic operation on the ESP32-S3 to the CPU's compare-and-swap
instruction, `S32C1I`. That instruction isn't atomic in external RAM (PSRAM): when
both cores use the same address at once, both succeed. ESP-IDF knows this and
compiles its C code to use functions that check the address first
(`CONFIG_STDATOMIC_S32C1I_SPIRAM_WORKAROUND`). Rust code doesn't get that.

Much of this firmware's data is in PSRAM to leave internal RAM to USB and WiFi. The
same instruction counts the owners of every `Arc` and creates every `Mutex` on first
use, so the fault could also free memory that was still in use.

Two threads, one per core, on the same two values:

| | Internal RAM | PSRAM | PSRAM, fixed |
|---|---|---|---|
| Additions lost, of 600,000 | 0 | 229,144 to 261,725 | 0 |
| Swaps that both cores won, of 50,000 | 0 | 38,624 to 49,999 | 0 |

In the firmware the two cores have to meet within a few cycles, which is why it was
rare.

## Fix

`app-esp32/.cargo/config.toml` compiles Rust, including its standard library, with
`-C target-feature=-s32c1i`. Atomics then call ESP-IDF's functions, which take a lock
for addresses in PSRAM. They are in internal RAM, so interrupts may use them while
flash is busy. The firmware grew by 2.6 KB.

rustc warns about an "unstable feature" for each crate. That is expected.

`RUSTFLAGS` in the environment replaces the flags in that file, so `build.rs` stops
the build when the flag is missing.

To check a build, disassemble it: `s32c1i` with a `wsr.scompare1` before it may only
occur in `__atomic_s32c1i_*`, `esp_cpu_compare_and_set` and `_xt_coproc_*`.
