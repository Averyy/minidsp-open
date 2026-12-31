//! The USB OTG controller (Synopsys DWC2): a guard that keeps interrupt and
//! isochronous channels from starting at a frame boundary, where one can get
//! lost for good (docs/bug-usb-hid-write-stall.md), and late audio from
//! standing still (usb_schedule.rs), and a read-only snapshot of its registers.
//!
//! Logged when a HID transfer never completes and again while the host
//! library's channel halt is still waiting. That halt waits for a channel
//! interrupt with no timeout, so these registers are the only way to tell a
//! channel that is still being scheduled from one that stopped, or from one
//! that halted with an interrupt nobody serviced.

use crate::usb_schedule::{start_slot, Descriptor, LIST_LEN};
use esp_idf_svc::sys::{
    usb_dwc_hal_chan_t, usb_dwc_xfer_type_t_USB_DWC_XFER_TYPE_INTR as INTERRUPT,
    usb_dwc_xfer_type_t_USB_DWC_XFER_TYPE_ISOCHRONOUS as ISOCHRONOUS,
};
use log::warn;
use serde_json::{json, Value};
use std::ffi::{c_int, c_void};
use std::time::Duration;

/// `USB_DWC` in the ESP32-S3 peripheral map.
const DWC_BASE: usize = 0x6008_0000;
const NUM_CHANNELS: usize = 8;
/// The host library's periodic frame list length (`FRAME_LIST_LEN` in hcd_dwc.c).
const FRAME_LIST_LEN: usize = 32;

const GINTSTS: usize = 0x014;
const GINTMSK: usize = 0x018;
const GNPTXSTS: usize = 0x02C;
const HCFG: usize = 0x400;
const HFNUM: usize = 0x408;
const HPTXSTS: usize = 0x410;
const HAINT: usize = 0x414;
const HAINTMSK: usize = 0x418;
const HFLBADDR: usize = 0x41C;
const HPRT: usize = 0x440;
const HC_BASE: usize = 0x500;
const HC_STRIDE: usize = 0x20;
const HCCHAR: usize = 0x00;
const HCINT: usize = 0x08;
const HCINTMSK: usize = 0x0C;
const HCTSIZ: usize = 0x10;
const HCDMA: usize = 0x14;
const HCDMAB: usize = 0x1C;
const HCCHAR_CHENA: u32 = 1 << 31;
const HCCHAR_EPDIR_IN: u32 = 1 << 15;

#[inline(always)]
fn reg(offset: usize) -> u32 {
    // SAFETY: fixed MMIO addresses of the OTG controller, which the host
    // library has powered and clocked. None of these registers changes state
    // on read (the interrupt registers clear on write, not read).
    unsafe { core::ptr::read_volatile((DWC_BASE + offset) as *const u32) }
}

/// Also true for a device that couldn't be read when it was plugged in or started.
pub fn is_port_connected() -> bool {
    const CONNECTED: u32 = 1;
    reg(HPRT) & CONNECTED != 0
}

/// The controller only fetches descriptors and the frame list from internal
/// DRAM or PSRAM; anything else in these registers is not safe to follow.
fn readable_ram(addr: u32, len: usize) -> bool {
    let end = addr as usize + len;
    let internal = (0x3FC8_8000..=0x3FD0_0000).contains(&(addr as usize)) && end <= 0x3FD0_0000;
    let psram = (0x3C00_0000..=0x3E00_0000).contains(&(addr as usize)) && end <= 0x3E00_0000;
    addr.is_multiple_of(4) && (internal || psram)
}

fn read_word(addr: u32) -> u32 {
    // SAFETY: callers check the address with `readable_ram` first.
    unsafe { core::ptr::read_volatile(addr as usize as *const u32) }
}

const FRAME_TICKS_PER_US: u32 = 48;
const MIN_TICKS_LEFT_IN_FRAME: u32 = 100 * FRAME_TICKS_PER_US;
const MAX_TICKS_LEFT_IN_FRAME: u32 = 980 * FRAME_TICKS_PER_US;
const MAX_FRAME_READS: u32 = 8_192;

extern "C" {
    fn __real_usb_dwc_hal_chan_activate(
        channel: *mut usb_dwc_hal_chan_t,
        descriptors: *mut c_void,
        count: c_int,
        first: c_int,
    );
}

#[no_mangle]
#[link_section = ".iram1.usb_dwc_activate"]
unsafe extern "C" fn __wrap_usb_dwc_hal_chan_activate(
    channel: *mut usb_dwc_hal_chan_t,
    descriptors: *mut c_void,
    count: c_int,
    mut first: c_int,
) {
    let kind = (*channel).type_;
    if kind == INTERRUPT || kind == ISOCHRONOUS {
        wait_for_mid_frame();
    }
    if kind == ISOCHRONOUS && count == LIST_LEN as c_int && is_out(channel) {
        let list = &mut *descriptors.cast::<[Descriptor; LIST_LEN]>();
        let next_frame = (reg(HFNUM) & 0xFFFF) as usize + 1;
        first = start_slot(list, first as usize, next_frame) as c_int;
    }
    __real_usb_dwc_hal_chan_activate(channel, descriptors, count, first);
}

#[inline(always)]
unsafe fn is_out(channel: *const usb_dwc_hal_chan_t) -> bool {
    core::ptr::read_volatile((*channel).regs.cast::<u32>()) & HCCHAR_EPDIR_IN == 0
}

#[inline(always)]
#[allow(clippy::manual_range_contains)]
fn wait_for_mid_frame() {
    for _ in 0..MAX_FRAME_READS {
        let left = reg(HFNUM) >> 16;
        if left >= MIN_TICKS_LEFT_IN_FRAME && left <= MAX_TICKS_LEFT_IN_FRAME {
            return;
        }
    }
}

pub fn log_controller_state(context: &str) {
    let hfnum_before = reg(HFNUM);
    std::thread::sleep(Duration::from_millis(3));
    let hfnum_after = reg(HFNUM);
    warn!(
        "USB DWC {context}: gintsts={:08x} gintmsk={:08x} hprt={:08x} hcfg={:08x} hfnum={hfnum_before:08x}->{hfnum_after:08x}",
        reg(GINTSTS),
        reg(GINTMSK),
        reg(HPRT),
        reg(HCFG),
    );
    warn!(
        "USB DWC {context}: hptxsts={:08x} gnptxsts={:08x} haint={:08x} haintmsk={:08x}",
        reg(HPTXSTS),
        reg(GNPTXSTS),
        reg(HAINT),
        reg(HAINTMSK),
    );

    let frame_list = reg(HFLBADDR);
    let frame_list_ok = readable_ram(frame_list, FRAME_LIST_LEN * 4);
    for ch in 0..NUM_CHANNELS {
        let base = HC_BASE + ch * HC_STRIDE;
        let hcchar = reg(base + HCCHAR);
        if hcchar == 0 {
            continue;
        }
        let hcdma = reg(base + HCDMA);
        // Frame-list slots that schedule this channel (periodic endpoints only).
        let mut slots = 0u32;
        if frame_list_ok {
            for i in 0..FRAME_LIST_LEN {
                if read_word(frame_list + 4 * i as u32) & (1 << ch) != 0 {
                    slots |= 1 << i;
                }
            }
        }
        // The descriptor the channel is on: list base in [31:9], index in [8:3].
        let qtd_addr = (hcdma & 0xFFFF_FE00) + ((hcdma >> 3) & 0x3F) * 8;
        let (qtd_status, qtd_buffer) = if hcchar & HCCHAR_CHENA != 0 && readable_ram(qtd_addr, 8) {
            (read_word(qtd_addr), read_word(qtd_addr + 4))
        } else {
            (0, 0)
        };
        warn!(
            "USB DWC {context} ch{ch}: hcchar={hcchar:08x} hcint={:08x} hcintmsk={:08x} hctsiz={:08x} hcdma={hcdma:08x} hcdmab={:08x} slots={slots:08x} qtd={qtd_status:08x}/{qtd_buffer:08x}",
            reg(base + HCINT),
            reg(base + HCINTMSK),
            reg(base + HCTSIZ),
            reg(base + HCDMAB),
        );
    }
}

pub fn log_retry_activity() {
    let busy: Vec<usize> = (0..NUM_CHANNELS)
        .filter(|&ch| reg(HC_BASE + ch * HC_STRIDE + HCCHAR) & HCCHAR_CHENA != 0)
        .collect();
    let idle_free = reg(HPTXSTS) & 0xFFFF;
    let (mut samples, mut dips, mut min_free) = (0u32, 0u32, idle_free);
    let mut last: Vec<u32> = busy
        .iter()
        .map(|&ch| reg(HC_BASE + ch * HC_STRIDE + HCDMAB))
        .collect();
    let mut moves = vec![0u32; busy.len()];
    let first_frame = reg(HFNUM) & 0xFFFF;
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_millis(10) {
        let free = reg(HPTXSTS) & 0xFFFF;
        if free < idle_free {
            dips += 1;
        }
        min_free = min_free.min(free);
        for (i, &ch) in busy.iter().enumerate() {
            let now = reg(HC_BASE + ch * HC_STRIDE + HCDMAB);
            if now != last[i] {
                moves[i] += 1;
                last[i] = now;
            }
        }
        samples += 1;
    }
    warn!(
        "USB DWC activity: {} frames, {samples} samples, periodic FIFO dips {dips} (free {idle_free}, low {min_free}), busy channels {busy:?} DMA pointer moves {moves:?}",
        (reg(HFNUM) & 0xFFFF).wrapping_sub(first_frame)
    );
}

/// The same registers as JSON, for `GET /debug/usb`.
pub fn controller_state_json() -> Value {
    let hptxsts = reg(HPTXSTS);
    let channels: Vec<Value> = (0..NUM_CHANNELS)
        .map(|ch| HC_BASE + ch * HC_STRIDE)
        .filter(|&base| reg(base + HCCHAR) != 0)
        .map(|base| {
            json!({
                "hcchar": format!("{:08x}", reg(base + HCCHAR)),
                "hcint": format!("{:08x}", reg(base + HCINT)),
                "hctsiz": format!("{:08x}", reg(base + HCTSIZ)),
                "hcdma": format!("{:08x}", reg(base + HCDMA)),
            })
        })
        .collect();
    json!({
        "gintsts": format!("{:08x}", reg(GINTSTS)),
        "hprt": format!("{:08x}", reg(HPRT)),
        "hfnum": format!("{:08x}", reg(HFNUM)),
        "hptxsts": format!("{hptxsts:08x}"),
        "periodicTxFifoFreeWords": hptxsts & 0xFFFF,
        "periodicTxQueueFree": (hptxsts >> 16) & 0xFF,
        "gnptxsts": format!("{:08x}", reg(GNPTXSTS)),
        "channels": channels,
    })
}
