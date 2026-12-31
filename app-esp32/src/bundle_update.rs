use std::io::Write;
use std::path::Path;

const INCOMPLETE: &str = ".update-incomplete";

const PROXIED: &str = "database.json.gz";

/// Sizes are rounded to LittleFS's allocation block before planning.
pub struct PendingFile<'a> {
    pub name: &'a str,
    pub old_size: u64,
    pub new_size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Delete(usize),
    Download(usize),
    Publish(usize),
}

pub fn replacement_plan(
    files: &[PendingFile<'_>],
    available: u64,
    margin: u64,
) -> Result<Vec<Step>, String> {
    use Step::{Delete, Download, Publish};
    fn blocks(size: u64) -> Result<i128, String> {
        size.checked_add(4095)
            .map(|size| i128::from(size / 4096) * 4096)
            .ok_or_else(|| "manifest sizes overflow".into())
    }
    let sizes: Vec<_> = files
        .iter()
        .map(|file| Ok((blocks(file.old_size)?, blocks(file.new_size)?)))
        .collect::<Result<_, String>>()?;
    let is_data = |i: usize| !files[i].name.starts_with("ui/");
    let mut order: Vec<_> = (0..files.len()).collect();
    // Shrinking files release space for growing/new files. The UI entry point
    // always publishes last, after all of its new assets have verified.
    order.sort_by_key(|&i| {
        (
            files[i].name == "ui/index.html",
            !is_data(i),
            sizes[i].1 - sizes[i].0,
            files[i].name,
        )
    });
    let one_at_a_time = |list: &[usize]| -> Vec<Step> {
        list.iter()
            .flat_map(|&i| [Download(i), Publish(i)])
            .collect()
    };
    let data_together = |proxied: Option<usize>| -> Vec<Step> {
        let (group, rest): (Vec<usize>, Vec<usize>) = order
            .iter()
            .partition(|&&i| is_data(i) && Some(i) != proxied);
        let mut steps: Vec<Step> = proxied.map(Delete).into_iter().collect();
        steps.extend(group.iter().map(|&i| Download(i)));
        steps.extend(group.iter().map(|&i| Publish(i)));
        steps.extend(one_at_a_time(&rest));
        steps
    };
    let fits = |steps: &[Step]| {
        let mut free = i128::from(available);
        let mut installed: Vec<_> = sizes.iter().map(|size| size.0).collect();
        steps.iter().all(|&step| match step {
            Delete(i) | Publish(i) => {
                free += std::mem::take(&mut installed[i]);
                true
            }
            Download(i) => {
                free -= sizes[i].1;
                free >= i128::from(margin)
            }
        })
    };
    let proxied = files.iter().position(|file| file.name == PROXIED);
    let mut candidates = vec![data_together(None)];
    if proxied.is_some() {
        candidates.push(data_together(proxied));
    }
    candidates.push(one_at_a_time(&order));
    candidates.push(
        order
            .iter()
            .flat_map(|&i| [Delete(i), Download(i), Publish(i)])
            .collect(),
    );
    candidates
        .into_iter()
        .find(|steps| fits(steps))
        .ok_or_else(|| "insufficient space for the new bundle".into())
}

/// Rename `<path>.part` over `path`. LittleFS refuses to replace a file that is
/// open, so wait for a request that is still reading it.
pub fn publish(path: &Path) -> std::io::Result<()> {
    const ATTEMPTS: u32 = 150;
    let mut temp = path.as_os_str().to_owned();
    temp.push(".part");
    let mut attempt = 1;
    loop {
        match std::fs::rename(&temp, path) {
            Err(e) if attempt < ATTEMPTS && e.kind() != std::io::ErrorKind::NotFound => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            result => return result,
        }
    }
}

pub fn installed_version(root: &Path) -> Option<String> {
    if root.join(INCOMPLETE).exists() || !root.join("catalogue.bin").is_file() {
        return None;
    }
    std::fs::read_to_string(root.join("version.txt"))
        .ok()
        .map(|version| version.trim().to_string())
        .filter(|version| !version.is_empty())
}

pub fn safe_filename(filename: &str) -> bool {
    !filename.is_empty()
        && !filename.contains(['\\', '\0', '?', '#', '%'])
        && filename
            .split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.'))
        && !filename.ends_with(".part")
}

pub fn begin(root: &Path) -> std::io::Result<()> {
    let file = std::fs::File::create(root.join(INCOMPLETE))?;
    file.sync_all()
}

pub fn discard_downloads(root: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if path.is_dir() {
            discard_downloads(&path)?;
        } else if path
            .extension()
            .is_some_and(|extension| extension == "part")
        {
            std::fs::remove_file(path)?;
        }
    }
    Ok(())
}

pub fn commit(root: &Path, version: &str) -> std::io::Result<()> {
    let mut file = std::fs::File::create(root.join("version.txt.part"))?;
    writeln!(file, "{version}")?;
    file.sync_all()?;
    drop(file);
    publish(&root.join("version.txt"))?;
    std::fs::remove_file(root.join(INCOMPLETE))
}

/// Delete files under `root` that the committed bundle no longer lists
/// (`keep` holds manifest paths relative to `root`), then empty directories.
/// The commit marker, the journal and the folder `foreign` are never removed.
/// Returns the file count.
pub fn reclaim_unreferenced(
    root: &Path,
    keep: &std::collections::HashSet<&str>,
    foreign: &str,
) -> std::io::Result<usize> {
    fn walk(
        dir: &Path,
        prefix: &str,
        keep: &std::collections::HashSet<&str>,
        foreign: &str,
    ) -> std::io::Result<usize> {
        let mut removed = 0;
        for entry in std::fs::read_dir(dir)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let relative = format!("{prefix}{name}");
            if relative == foreign {
                continue;
            }
            if path.is_dir() {
                removed += walk(&path, &format!("{relative}/"), keep, foreign)?;
                if std::fs::read_dir(&path)?.next().is_none() {
                    std::fs::remove_dir(&path)?;
                }
            } else if !keep.contains(relative.as_str())
                && relative != "version.txt"
                && relative != INCOMPLETE
            {
                std::fs::remove_file(&path)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
    walk(root, "", keep, foreign)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_bundle_never_advertises_a_committed_version() {
        let root = std::env::temp_dir().join(format!("esp-bundle-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("catalogue.bin"), "old catalogue").unwrap();
        std::fs::write(root.join("version.txt"), "old").unwrap();
        assert_eq!(installed_version(&root).as_deref(), Some("old"));
        begin(&root).unwrap();
        assert_eq!(installed_version(&root), None);
        std::fs::write(root.join("obsolete.js.part"), "interrupted download").unwrap();
        discard_downloads(&root).unwrap();
        assert!(!root.join("obsolete.js.part").exists());
        assert_eq!(installed_version(&root), None);
        assert_eq!(
            std::fs::read_to_string(root.join("catalogue.bin")).unwrap(),
            "old catalogue"
        );
        // A reset after updating version.txt but before clearing the journal must retry.
        std::fs::write(root.join("version.txt"), "new").unwrap();
        assert_eq!(installed_version(&root), None);
        commit(&root, "new").unwrap();
        assert_eq!(installed_version(&root).as_deref(), Some("new"));
        std::fs::remove_file(root.join("catalogue.bin")).unwrap();
        assert_eq!(installed_version(&root), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reclaim_removes_only_files_the_bundle_no_longer_lists() {
        let root = std::env::temp_dir().join(format!("esp-reclaim-test-{}", std::process::id()));
        std::fs::create_dir_all(root.join("ui/static/old")).unwrap();
        std::fs::create_dir_all(root.join("ui/static/js")).unwrap();
        std::fs::create_dir_all(root.join("presets")).unwrap();
        for file in [
            "presets/1-0.json",
            "catalogue.bin",
            "version.txt",
            "ui/index.html",
            "ui/static/js/main.new.js",
            "ui/static/js/main.old.js",
            "ui/static/old/gone.css",
        ] {
            std::fs::write(root.join(file), "x").unwrap();
        }
        let keep = ["catalogue.bin", "ui/index.html", "ui/static/js/main.new.js"]
            .into_iter()
            .collect();
        assert_eq!(reclaim_unreferenced(&root, &keep, "presets").unwrap(), 2);
        assert!(root.join("presets/1-0.json").exists());
        assert!(root.join("version.txt").exists());
        assert!(root.join("ui/static/js/main.new.js").exists());
        assert!(!root.join("ui/static/js/main.old.js").exists());
        assert!(!root.join("ui/static/old").exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manifest_names_cannot_overwrite_journal_or_escape_storage() {
        for name in [
            "",
            "../a",
            "/a",
            "a/../b",
            "a//b",
            ".update-incomplete",
            "a.part",
            "a?b",
            "a%2fb",
        ] {
            assert!(!safe_filename(name), "{name}");
        }
        assert!(safe_filename("static/js/main.123.js.gz"));
        assert!(safe_filename("version.txt"));
    }
}
