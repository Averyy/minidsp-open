# Gaps in the board's USB audio

Two faults in the board's (ESP32-S3) playback, both fixed: audio standing still for
64 ms (2026-12-28), and [gaps of 3 to 6 ms](#gaps-of-3-to-6-ms) (2026-12-29). Read this
before you change the priority of a task, write flash from a new place or touch
`usb_schedule.rs`. The numbers are from a 2x4 HD on the board, those of the first fault
with a test build that holds the USB interrupt up on purpose.

## What happened

About one `/play` in 100 had a gap of 64 ms. Everything after it came 64 ms late,
and `GET /play` still said `completed`. The gap usually fell in the silence before
the signal, so the signal was whole but started 64 ms later than `startedAtUs`
said.

## Cause

USB audio goes out in packets, one per 1 ms USB frame. The driver queues transfers
of three packets. For each one, ESP-IDF's USB Host Library fills a list with 64
slots, one per frame, and the controller sends what is in the slot of the current
frame.

When a transfer ends, the USB interrupt has about 0.7 ms to start the next one. A
little later, and the packets whose frames have passed are skipped. From about 3 ms
on, all three frames have passed, and the controller waits until the list comes
round again: 64 ms. Then it sends the packets, so nothing reports an error.

What held the interrupt up:

- Saving the "audio is running" marker at the start and end of every stream. About
  every 60th save erases a page of flash, which stops everything that isn't in RAM.
- `GET /debug/info`, which measured every task's stack with interrupts off.
- The background catalogue update, which writes to flash.

## Fix

1. `app-esp32/src/usb_schedule.rs` moves the last packet of a transfer that is too
   late to the next frame. The transfer ends at once, and the audio is back on
   schedule after a few frames. Its `Descriptor` is the library's
   `usb_dwc_ll_dma_qtd_t`, and `LAST_PACKET` the `eol` bit that ends a transfer.
   The library starts an idle endpoint up to 3 frames and one endpoint interval
   ahead, so only a slot more than `MAX_FRAMES_AHEAD` away counts as passed. The
   call sits in the interrupt, in `usb_dwc.rs`, so both files keep it in RAM.
2. The marker is saved before a stream starts and cleared after a minute without
   audio. `/debug/info` leaves the stacks out while audio plays.
3. The USB interrupt runs from RAM (`CONFIG_USB_HOST_ISR_HANDLER_IN_IRAM`, new in
   espressif/usb 1.7.0). It still waits while flash is written: confirming a new
   firmware during a play left a gap of 27 to 35 ms. So background jobs that write
   flash wait until nothing plays (`wait_until_silent()` in `main.rs`).
4. The USB audio driver counts the frames that went without their packet, and
   `/play` fails with that number instead of saying `completed`.

## Measured

Audio lost in one play, in ms:

| Interrupt held up | Without point 1 | With it |
|---|---|---|
| 12 times for 2 ms | 6 | |
| 12 times for 2.5 ms | 12 | |
| 12 times for 3 ms | 19 | |
| 12 times for 3.5 ms | 203 | |
| 12 times for 4 ms | 458 | 27 |
| 12 times for 9 ms | | 99 |
| 3 stack scans | 68 and 131 | 14 and 10 |
| 3 flash page erases | 60 and 64 | 8 and 3 |

If espressif/usb handles late transfers itself, remove `usb_schedule.rs` and its
call in `app-esp32/src/usb_dwc.rs`.

## Gaps of 3 to 6 ms

With web pages loading all the time, about one play in 60 had a gap of 3 to 6 ms and
failed. The driver keeps 9 ms of audio ready, so its task had been waiting for the
CPU for longer than that, although it had the highest priority on core 1 (20).

The network task (`tcpip`, 18) ran instead. When the WiFi task (23) waits for a lock,
FreeRTOS lends its priority to the task that holds it. That is over as soon as the
lock is released, but if the waiting task belongs to the other core, ESP-IDF's
FreeRTOS (6.0.3) doesn't look at what should run on this one. A recording of all task
switches on core 1:

| µs | |
|---|---|
| 0 | the USB interrupt signals the audio task and asks core 1 to switch |
| 14 | core 1 switches to `tcpip`, which has just been lent priority 23 |
| 23 | `tcpip` releases the lock and is back at 18; no switch |
| 949 | `tcpip` has nothing left to do |
| 958 | the audio task runs |

The tick doesn't help either, because it only switches between tasks of the same
priority. In 72 s of audio with pages loading, that happened about 30 times, for up to
4.3 ms. From about 6 ms on there is a gap.

So the audio driver's task now has priority 24, the highest there is, which no lent
priority exceeds. It needs 0.1 to 0.6 ms at a time. In the same test its signal then
never waited longer than 0.5 ms.

The thread that feeds the driver had the priority of the web server (5) and once let
the driver's buffer of 0.16 to 0.26 s run empty. While a stream runs it now has 19.
