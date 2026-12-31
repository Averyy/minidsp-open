//! Canonical default preset images extracted from the official
//! `DSP_default_parameters.xml` corpus for every modern SHARC family shipped
//! under `protocol/assets/audio_firmware`.
//!
//! For Dirac-capable families, these images include the serialized `<dirac>`
//! channel-default block in the same preset-values layout used by the official
//! Device Console preset writer.

use crate::commands::{BLOCK_PRESET_BYPASS, BLOCK_PRESET_VALUES};
use alloc::vec::Vec;

include!(concat!(env!("OUT_DIR"), "/default_preset_generated.rs"));

pub const VALUES_HEADER_LEN: usize = 7;
pub const BYPASS_HEADER_LEN: usize = 3;

impl DefaultPresetImage {
    /// The value at an address, as the device stores it.
    pub fn word(&self, addr: u16) -> Option<u32> {
        let begun = self.runs.partition_point(|&(from, _)| from <= addr);
        let (_, word) = self.runs[..begun].last()?;
        (addr < self.words).then_some(*word)
    }

    pub fn params_len(&self) -> usize {
        usize::from(self.words) * 4
    }

    /// How the block with the values of any preset of this family begins.
    pub fn values_header(&self) -> [u8; VALUES_HEADER_LEN] {
        let len = self.params_len() + VALUES_HEADER_LEN;
        let [_, high, mid, low] = (len as u32).to_be_bytes();
        [(high & 0xF0) | 0x04, mid, low, 0x13, 0x0F, 0x00, 0x00]
    }

    /// The same for the block with the bypass switches.
    pub fn bypass_header(&self) -> [u8; BYPASS_HEADER_LEN] {
        let len = self.bypass.len() + BYPASS_HEADER_LEN;
        let [_, _, mid, low] = (len as u32).to_be_bytes();
        [0x05, mid, low]
    }

    /// The blocks a device takes a preset in, with their ids, in this order.
    pub fn blocks(&self) -> [(u8, Vec<u8>); 2] {
        let mut values = Vec::with_capacity(VALUES_HEADER_LEN + self.params_len());
        values.extend(self.values_header());
        for addr in 0..self.words {
            values.extend(self.word(addr).unwrap_or(0).to_le_bytes());
        }
        let bypass = [&self.bypass_header()[..], self.bypass].concat();
        [(BLOCK_PRESET_VALUES, values), (BLOCK_PRESET_BYPASS, bypass)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_default_images_are_available() {
        assert!(default_preset_image_for_dsp(99).is_some());
        assert!(default_preset_image_for_dsp(100).is_some());
        assert!(default_preset_image_for_dsp(101).is_some());
        assert!(default_preset_image_for_dsp(105).is_some());
        assert!(default_preset_image_for_dsp(110).is_some());
        assert!(default_preset_image_for_dsp(111).is_some());
        assert!(default_preset_image_for_dsp(113).is_some());
        assert!(default_preset_image_for_dsp(115).is_some());
    }

    #[test]
    fn unsupported_families_remain_absent() {
        assert!(default_preset_image_for_dsp(98).is_none());
        assert!(default_preset_image_for_dsp(112).is_none());
        assert!(default_preset_image_for_dsp(200).is_none());
    }

    #[test]
    fn generated_image_lengths_match_supported_xml_families() {
        let dsp100 = default_preset_image_for_dsp(100).unwrap();
        assert_eq!(dsp100.params_len(), 34960);
        assert_eq!(dsp100.bypass.len(), 68 * 3);

        let dsp99 = default_preset_image_for_dsp(99).unwrap();
        assert_eq!(dsp99.params_len(), dsp100.params_len());
        assert_eq!(dsp99.bypass, dsp100.bypass);

        let dsp101 = default_preset_image_for_dsp(101).unwrap();
        assert_eq!(dsp101.params_len(), 12040);
        assert_eq!(dsp101.bypass.len(), 48 * 3);

        let dsp105 = default_preset_image_for_dsp(105).unwrap();
        assert_eq!(dsp105.params_len(), 20744);
        assert_eq!(dsp105.bypass.len(), 48 * 3);

        let dsp110 = default_preset_image_for_dsp(110).unwrap();
        assert_eq!(dsp110.params_len(), 20392);
        assert_eq!(dsp110.bypass.len(), 116 * 3);

        let dsp111 = default_preset_image_for_dsp(111).unwrap();
        assert_eq!(dsp111.params_len(), 13816);
        assert_eq!(dsp111.bypass.len(), 96 * 3);

        let dsp113 = default_preset_image_for_dsp(113).unwrap();
        assert_eq!(dsp113.params_len(), 33280);
        assert_eq!(dsp113.bypass.len(), 114 * 3);

        let dsp115 = default_preset_image_for_dsp(115).unwrap();
        assert_eq!(dsp115.params_len(), 34880);
        assert_eq!(dsp115.bypass.len(), 194 * 3);
    }

    #[test]
    fn a_reset_leaves_no_filter_that_silences_its_channel() {
        for (hw_id, dsp) in [
            (10, 99),
            (10, 100),
            (10, 101),
            (14, 105),
            (30, 110),
            (30, 111),
            (31, 113),
            (31, 115),
        ] {
            let image = default_preset_image_for_dsp(dsp).unwrap();
            let table = crate::device::probe::identify(hw_id, dsp)
                .dsp_table
                .unwrap();
            for addr in table.biquads() {
                assert_ne!(image.word(addr).unwrap(), 0, "DSP {dsp}, filter at {addr}");
            }
        }
    }

    #[test]
    fn generated_images_preserve_known_xml_default_words() {
        let dsp100 = default_preset_image_for_dsp(100).unwrap();
        assert_eq!(dsp100.word(0).unwrap(), 0x0000_0002);
        assert_eq!(dsp100.word(8280).unwrap(), 1.0f32.to_bits());

        let dsp110 = default_preset_image_for_dsp(110).unwrap();
        assert_eq!(dsp110.word(66).unwrap(), 0x0000_0002);
        assert_eq!(dsp110.word(2120).unwrap(), 1.0f32.to_bits());

        let dsp101 = default_preset_image_for_dsp(101).unwrap();
        assert_eq!(dsp101.word(448).unwrap(), 0x0000_0002);
        assert_eq!(dsp101.word(457).unwrap(), 0x0000_0001);
        assert_eq!(dsp101.word(458).unwrap(), 1088);
        assert_eq!(dsp101.word(1578).unwrap(), 0x3D04_2108);
        assert_eq!(dsp101.word(1579).unwrap(), 0x3D04_2108);
        assert_eq!(dsp101.word(1729).unwrap(), 0x0000_0002);

        let dsp105 = default_preset_image_for_dsp(105).unwrap();
        assert_eq!(dsp105.word(448).unwrap(), 0x0000_0002);
        assert_eq!(dsp105.word(458).unwrap(), 2176);
        assert_eq!(dsp105.word(2666).unwrap(), 0x3D04_2108);
        assert_eq!(dsp105.word(2667).unwrap(), 0x3D04_2108);

        let dsp111 = default_preset_image_for_dsp(111).unwrap();
        assert_eq!(dsp111.word(892).unwrap(), 0x0000_0002);
        assert_eq!(dsp111.word(901).unwrap(), 0x0000_0001);
        assert_eq!(dsp111.word(2022).unwrap(), 0x3D04_2108);
        assert_eq!(dsp111.word(2023).unwrap(), 0x3D04_2108);

        let dsp113 = default_preset_image_for_dsp(113).unwrap();
        assert_eq!(dsp113.word(1656).unwrap(), 0x0000_0002);
        assert_eq!(dsp113.word(1666).unwrap(), 640);
        assert_eq!(dsp113.word(2338).unwrap(), 0x3D04_2108);
        assert_eq!(dsp113.word(2339).unwrap(), 0x3D04_2108);
        assert_eq!(dsp113.word(2489).unwrap(), 0x0000_0002);

        let dsp115 = default_preset_image_for_dsp(115).unwrap();
        assert_eq!(dsp115.word(1656).unwrap(), 1.0f32.to_bits());
        assert_eq!(dsp115.word(2056).unwrap(), 0x0000_0002);
        assert_eq!(dsp115.word(2066).unwrap(), 640);
        assert_eq!(dsp115.word(2738).unwrap(), 0x3D04_2108);
        assert_eq!(dsp115.word(2739).unwrap(), 0x3D04_2108);
    }
}
