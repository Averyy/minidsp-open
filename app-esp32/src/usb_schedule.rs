//! docs/bug-usb-audio-stall.md

pub const LIST_LEN: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct Descriptor {
    pub status: u32,
    pub buffer: u32,
}

pub const LAST_PACKET: u32 = 1 << 26;

const MAX_FRAMES_AHEAD: usize = 20;

#[cfg_attr(target_os = "espidf", link_section = ".iram1.usb_schedule")]
pub fn start_slot(list: &mut [Descriptor; LIST_LEN], first: usize, next_frame: usize) -> usize {
    let mut length = 0;
    while list[(first + length) % LIST_LEN].status & LAST_PACKET == 0 {
        length += 1;
        if length == LIST_LEN {
            return first;
        }
    }
    let last = (first + length) % LIST_LEN;
    if last.wrapping_sub(next_frame) % LIST_LEN <= length + MAX_FRAMES_AHEAD {
        return first;
    }
    let slot = next_frame % LIST_LEN;
    list[slot] = list[last];
    list[last].status = 0;
    slot
}
