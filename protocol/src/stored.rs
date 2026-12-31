//! Presets as a device stores them in its flash memory. There they can be read at
//! any time, also those it hasn't loaded, and without a sound.
//!
//! Measured on a 2x4 HD: a saved change can be read as soon as it is acknowledged,
//! an unsaved one never appears. A preset is stored in the two blocks it is written
//! in, headers included. That tells whether another model has its presets in the
//! same places: only then does each block begin with the header of that model.

use crate::biquad;
use crate::commands::{BLOCK_PRESET_BYPASS, BLOCK_PRESET_VALUES, FLASH_FULL_ADDR_CHUNK_MAX};
use crate::default_preset::{
    BYPASS_HEADER_LEN, DefaultPresetImage, VALUES_HEADER_LEN, default_preset_image_for_dsp,
};
use crate::device::DeviceProfile;
use crate::device::dsp::BIQUAD_WORDS;
use crate::harmful::FEWEST_TAPS;
use crate::snapshot::{PresetShadowState, bypass_switches, contents_of, snapshot_addresses};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Where the values and the bypass switches of each preset begin.
const PLACES: [(u32, u32); 4] = [
    (0x3_2000, 0x4_4C00),
    (0x4_E200, 0x6_0E00),
    (0x6_7500, 0x7_A100),
    (0x8_0800, 0x9_3400),
];
const WORD: u32 = 4;
const BYPASS_RECORD: u32 = 3;
/// More gain than anyone gives a single filter: 30 dB.
const TOO_LOUD: f64 = 31.6;
const FIR_IS_ON: u16 = 2;
const FIR_IS_BYPASSED: u32 = 3;

/// The device has something else where its preset should be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotStoredHere;

impl fmt::Display for NotStoredHere {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("this model keeps its presets somewhere else")
    }
}

/// A preset as far as it has been read.
pub struct StoredPreset<'a> {
    profile: &'a DeviceProfile,
    image: &'static DefaultPresetImage,
    values: u32,
    bypass: u32,
    parts: BTreeMap<u32, Vec<u8>>,
}

impl<'a> StoredPreset<'a> {
    /// `None` if nothing is known about how the model stores its presets.
    pub fn new(profile: &'a DeviceProfile, preset: u8) -> Option<Self> {
        let &(values, bypass) = PLACES.get(usize::from(preset))?;
        Some(Self {
            profile,
            image: default_preset_image_for_dsp(profile.dsp_version)?,
            values,
            bypass,
            parts: BTreeMap::new(),
        })
    }

    /// The reads that show whether the preset is stored here at all.
    pub fn header_reads(&self) -> Vec<(u32, u8)> {
        vec![
            (self.values, VALUES_HEADER_LEN as u8),
            (self.bypass, BYPASS_HEADER_LEN as u8),
        ]
    }

    /// The reads for everything but the coefficients of FIR filters, as flash
    /// addresses and byte counts.
    pub fn setting_reads(&self) -> Vec<(u32, u8)> {
        let addresses = snapshot_addresses(self.profile);
        let mut words: BTreeSet<u16> = addresses.selector;
        words.extend(addresses.scalar);
        for addr in addresses.peq {
            words.extend(addr..addr + BIQUAD_WORDS);
        }
        let header = (self.values, VALUES_HEADER_LEN as u32);
        let values = words.into_iter().map(|addr| (self.place_of(addr), WORD));
        let switches = (0..(self.image.bypass.len() as u32 / BYPASS_RECORD))
            .map(|index| (self.records() + index * BYPASS_RECORD, BYPASS_RECORD));
        let bypass_header = (self.bypass, BYPASS_HEADER_LEN as u32);
        let mut reads = in_reads([header].into_iter().chain(values));
        reads.extend(in_reads([bypass_header].into_iter().chain(switches)));
        reads
    }

    /// The reads for the coefficients of its FIR filters, once the settings are
    /// known.
    pub fn fir_reads(&self) -> Vec<(u32, u8)> {
        let firs = self.profile.dsp_table.into_iter();
        let firs = firs.flat_map(|table| table.firs());
        let coefficients = firs.flat_map(|fir| {
            let taps = self.word(fir.taps_count).unwrap_or(0);
            let taps = taps.min(u32::from(fir.max_taps)) as u16;
            (fir.data_start..fir.data_start + taps).map(|addr| (self.place_of(addr), WORD))
        });
        in_reads(coefficients)
    }

    /// Add the answer to one read.
    pub fn add(&mut self, at: u32, bytes: Vec<u8>) {
        self.parts.insert(at, bytes);
    }

    /// Whether the preset is stored here, once the headers have been read.
    pub fn check(&self) -> Result<(), NotStoredHere> {
        let is_here = self.bytes(self.values) == Some(self.image.values_header())
            && self.bytes(self.bypass) == Some(self.image.bypass_header());
        if is_here { Ok(()) } else { Err(NotStoredHere) }
    }

    /// What the preset holds.
    pub fn contents(&self) -> PresetShadowState {
        let records = (0..(self.image.bypass.len() as u32 / BYPASS_RECORD))
            .filter_map(|index| self.bytes::<3>(self.records() + index * BYPASS_RECORD));
        let switches = bypass_switches(&records.flatten().collect::<Vec<u8>>());
        contents_of(
            self.profile,
            |addr| self.word(addr),
            |addr| switches.get(&addr).copied(),
        )
    }

    fn place_of(&self, addr: u16) -> u32 {
        self.values + VALUES_HEADER_LEN as u32 + u32::from(addr) * WORD
    }

    fn records(&self) -> u32 {
        self.bypass + BYPASS_HEADER_LEN as u32
    }

    fn word(&self, addr: u16) -> Option<u32> {
        self.bytes(self.place_of(addr)).map(u32::from_le_bytes)
    }

    fn bytes<const N: usize>(&self, at: u32) -> Option<[u8; N]> {
        let mut parts = self.parts.range(..=at).rev();
        parts.find_map(|(&start, part)| part.get((at - start) as usize..)?.first_chunk().copied())
    }
}

/// The two blocks of a preset: id, flash address and length. `None` if nothing is known
/// about how the model stores its presets.
pub fn blocks_of(profile: &DeviceProfile, preset: u8) -> Option<[(u8, u32, usize); 2]> {
    let StoredPreset {
        image,
        values,
        bypass,
        ..
    } = StoredPreset::new(profile, preset)?;
    Some([
        (
            BLOCK_PRESET_VALUES,
            values,
            VALUES_HEADER_LEN + image.params_len(),
        ),
        (
            BLOCK_PRESET_BYPASS,
            bypass,
            BYPASS_HEADER_LEN + image.bypass.len(),
        ),
    ])
}

/// The filters that must not play from a preset that was only written in part.
pub struct Torn {
    /// The one where the write stopped has the coefficients of two filters. It can be
    /// unstable, or louder than either by 40 dB and more.
    filters: Vec<u16>,
    /// The switches of FIR filters that are on with so few taps that the signal processor
    /// stops.
    firs: Vec<u16>,
}

impl Torn {
    pub fn find(profile: &DeviceProfile, contents: &PresetShadowState) -> Self {
        let is_torn = |filter: &[f32; 5]| {
            biquad::refusal(filter).is_some() || biquad::peak_gain(filter) > TOO_LOUD
        };
        let filters = contents.peq.iter();
        let torn = filters.filter(|(_, filter)| is_torn(&filter.coeffs));
        let value = |addr: u16| contents.selector.get(&addr).copied();
        let firs = profile.dsp_table.iter().flat_map(|table| table.firs());
        let stopping = firs.filter(|fir| {
            let taps = value(fir.taps_count).map(u32::from);
            value(fir.bypass) == Some(FIR_IS_ON) && taps.is_some_and(|taps| taps < FEWEST_TAPS)
        });
        Self {
            filters: torn.map(|(&addr, _)| addr).collect(),
            firs: stopping.map(|fir| fir.bypass).collect(),
        }
    }

    /// How many filters it is about.
    pub fn count(&self) -> usize {
        self.filters.len() + self.firs.len()
    }

    /// Whether the signal processor can't run with this preset.
    pub fn stops_processor(&self) -> bool {
        !self.firs.is_empty()
    }

    /// Make them flat in the block that holds the values of the preset.
    pub fn make_flat(&self, values: &mut [u8]) {
        let words = values[VALUES_HEADER_LEN..].as_chunks_mut().0;
        let flat = biquad::BYPASS.map(f32::to_le_bytes);
        for &addr in &self.filters {
            words[usize::from(addr)..][..flat.len()].copy_from_slice(&flat);
        }
        for &addr in &self.firs {
            words[usize::from(addr)] = FIR_IS_BYPASSED.to_le_bytes();
        }
    }
}

/// As few reads as possible for these places in order, each read whole.
fn in_reads(places: impl Iterator<Item = (u32, u32)>) -> Vec<(u32, u8)> {
    let longest = u32::from(FLASH_FULL_ADDR_CHUNK_MAX);
    let mut reads: Vec<(u32, u8)> = Vec::new();
    for (at, len) in places {
        match reads.last_mut() {
            Some((first, count)) if at + len - *first <= longest => {
                *count = (at + len - *first) as u8;
            }
            _ => reads.push((at, len as u8)),
        }
    }
    reads
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::probe::identify;
    use crate::snapshot::default_preset_shadow;

    /// A device's flash with the default image as its preset 3.
    fn read_from(flash: &[u8], reads: Vec<(u32, u8)>, preset: &mut StoredPreset) {
        for (at, count) in reads {
            let bytes = &flash[at as usize..][..usize::from(count)];
            preset.add(at, bytes.to_vec());
        }
    }

    fn flash_of(image: &DefaultPresetImage) -> Vec<u8> {
        let mut flash = vec![0xFF; 0x10_0000];
        for ((_, block), at) in image.blocks().into_iter().zip([0x6_7500, 0x7_A100]) {
            flash[at..at + block.len()].copy_from_slice(&block);
        }
        flash
    }

    #[test]
    fn a_stored_preset_is_read_completely_with_few_reads() {
        for (hw_id, dsp, most_reads) in [
            (10, 100, 46),
            (10, 101, 60),
            (14, 105, 70),
            (30, 110, 120),
            (31, 115, 200),
        ] {
            let profile = identify(hw_id, dsp);
            let image = default_preset_image_for_dsp(dsp).unwrap();
            let flash = flash_of(image);
            let mut preset = StoredPreset::new(&profile, 2).unwrap();
            let reads = preset.setting_reads();
            assert!(reads.len() <= most_reads, "DSP {dsp}: {}", reads.len());
            assert!(reads.iter().all(|&(_, count)| count <= 58));
            read_from(&flash, reads, &mut preset);
            assert_eq!(preset.check(), Ok(()));
            let firs = preset.fir_reads();
            read_from(&flash, firs, &mut preset);
            assert_eq!(preset.contents(), default_preset_shadow(&profile, image));
        }
    }

    #[test]
    fn long_and_short_fir_filters_are_read_side_by_side() {
        let profile = identify(10, 100);
        let firs: Vec<_> = profile.dsp_table.unwrap().firs().collect();
        for lengths in [[2048, 7, 2048, 6], [6, 2048, 300, 2048]] {
            let mut flash = flash_of(default_preset_image_for_dsp(100).unwrap());
            let mut store = |addr: u16, word: u32| {
                let at = 0x6_7500 + 7 + 4 * usize::from(addr);
                flash[at..at + 4].copy_from_slice(&word.to_le_bytes());
            };
            for (fir, taps) in firs.iter().zip(lengths) {
                store(fir.taps_count, u32::from(taps));
                for addr in fir.data_start..fir.data_start + taps {
                    store(addr, f32::from(addr).to_bits());
                }
            }
            let mut preset = StoredPreset::new(&profile, 2).unwrap();
            let settings = preset.setting_reads();
            read_from(&flash, settings, &mut preset);
            let coefficients = preset.fir_reads();
            read_from(&flash, coefficients, &mut preset);
            let found = preset.contents().fir_blocks;
            for (fir, taps) in firs.iter().zip(lengths) {
                let stored = (fir.data_start..fir.data_start + taps).map(f32::from);
                let stored: Vec<f32> = stored.collect();
                assert_eq!(found.get(&fir.data_start), Some(&stored), "{taps} taps");
            }
        }
    }

    #[test]
    fn another_model_s_preset_is_not_taken_for_this_one() {
        let flash = flash_of(default_preset_image_for_dsp(101).unwrap());
        let profile = identify(10, 100);
        for slot in [1, 2] {
            let mut preset = StoredPreset::new(&profile, slot).unwrap();
            assert_eq!(preset.check(), Err(NotStoredHere));
            let headers = preset.header_reads();
            read_from(&flash, headers, &mut preset);
            assert_eq!(preset.check(), Err(NotStoredHere));
        }
        assert!(StoredPreset::new(&identify(4, 60), 0).is_none());
    }
}
