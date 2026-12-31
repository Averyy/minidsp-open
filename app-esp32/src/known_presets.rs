use minidsp_protocol::device::DeviceProfile;
use minidsp_protocol::snapshot::{self, PresetShadowState};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, ErrorKind, Result};
use std::path::{Path, PathBuf};

pub const FOLDER: &str = "presets";
const BUFFER_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownPreset {
    pub token: [u8; 4],
    /// A newer token that was sent but never confirmed. It is written before
    /// the change it announces, so the contents belong to either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed_token: Option<[u8; 4]>,
    pub complete: bool,
    pub contents: PresetShadowState,
}

/// What ezBEQ last loaded into a preset.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoadedFilm {
    pub title: String,
    pub author: Option<String>,
    pub coefficients: Option<String>,
    pub profile: Option<String>,
}

/// One per ezBEQ slot, which are presets 1 to 4.
pub type LoadedFilms = [Option<LoadedFilm>; 4];

pub fn load_films(root: &Path, serial: u32) -> LoadedFilms {
    read(&films_file(root, serial)).unwrap_or_default()
}

pub fn save_films(root: &Path, serial: u32, films: &LoadedFilms) -> Result<()> {
    write(&films_file(root, serial), films)
}

fn films_file(root: &Path, serial: u32) -> PathBuf {
    root.join(FOLDER).join(format!("{serial}-films.json"))
}

pub fn load(
    root: &Path,
    profile: &DeviceProfile,
    serial: u32,
    tokens: &HashMap<u8, [u8; 4]>,
) -> HashMap<u8, KnownPreset> {
    let mut known: HashMap<u8, KnownPreset> = snapshot::default_presets(profile, tokens)
        .into_iter()
        .map(|(slot, contents)| {
            let preset = KnownPreset {
                token: tokens[&slot],
                unconfirmed_token: None,
                complete: true,
                contents,
            };
            (slot, preset)
        })
        .collect();
    for (&slot, token) in tokens {
        let stored = read::<KnownPreset>(&file(root, serial, slot))
            .filter(|stored| stored.token == *token || stored.unconfirmed_token == Some(*token));
        known.extend(stored.map(|stored| (slot, stored)));
    }
    known
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let file = File::open(path).ok()?;
    serde_json::from_reader(BufReader::with_capacity(BUFFER_BYTES, file)).ok()
}

pub fn save(root: &Path, serial: u32, slot: u8, preset: &KnownPreset) -> Result<()> {
    write(&file(root, serial, slot), preset)
}

fn write(path: &Path, contents: &impl Serialize) -> Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let new = path.with_extension("new");
    let mut json = BufWriter::with_capacity(BUFFER_BYTES, File::create(&new)?);
    serde_json::to_writer(&mut json, contents)?;
    json.into_inner()?.sync_all()?;
    std::fs::rename(new, path)
}

pub fn mark_unknown(root: &Path, serial: u32, tokens: &HashMap<u8, [u8; 4]>) -> Result<()> {
    for (&slot, &token) in tokens {
        let preset = KnownPreset {
            token,
            unconfirmed_token: None,
            complete: false,
            contents: PresetShadowState::default(),
        };
        save(root, serial, slot, &preset)?;
    }
    Ok(())
}

/// Delete what is stored about the contents of a MiniDSP's presets.
pub fn forget(root: &Path, serial: u32, presets: u8) -> Result<()> {
    for slot in 0..presets {
        match std::fs::remove_file(file(root, serial, slot)) {
            Err(err) if err.kind() != ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(())
}

fn file(root: &Path, serial: u32, slot: u8) -> PathBuf {
    root.join(FOLDER).join(format!("{serial}-{slot}.json"))
}
