//! Drops dragged out of an archive manager.
//!
//! 7-Zip hands a drop target real paths by extracting the dragged items into a
//! throwaway folder in the temp directory (`7zE1A2B3C4D\…`) when the mouse is
//! released, and removes that folder once the drop call has returned: a target
//! is expected to copy the files inside the call. Ours can't. Tauri posts the
//! drop to the event loop, and the transfer runs later still (a folder scan, a
//! conflict prompt, the queue), so by then the files are gone and every
//! transfer fails with "The system cannot find the path specified".
//!
//! So as soon as a drop reaches us (the window event, before the frontend
//! hears of it) anything lying in such a throwaway folder is moved into a
//! staging folder of our own. That is one rename per dropped item, on the same
//! volume, so it is quick and takes a whole folder at once. The frontend still
//! holds the paths it was given; [`DropStage::resolve`] maps those to where the
//! items live now, which also tells it the drop came out of an archive.
//!
//! Only folders an archive manager made for a drag are touched (see
//! [`is_archive_temp_name`]): an ordinary file dropped from the file manager
//! must never be moved, even one the user keeps in the temp directory.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Our folder inside the temp directory.
const STAGE_DIR: &str = "Packetboat-drops";

/// Whether a folder directly inside the temp directory is one an archive
/// manager extracts dragged items into:
/// - 7-Zip and its forks (NanaZip): `7zE` + a hex number.
/// - WinRAR: `Rar$DRa1234.5678`.
fn is_archive_temp_name(name: &str) -> bool {
    if let Some(rest) = name.strip_prefix("7zE") {
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit());
    }
    name.starts_with("Rar$DR")
}

/// Whether `path` lies inside an archive manager's drag folder in `temp`. Both
/// must be canonical, so a short (8.3) or differently-cased spelling of the
/// temp directory still matches. The drag folder itself doesn't count.
fn in_archive_temp(temp: &Path, path: &Path) -> bool {
    let Ok(rel) = path.strip_prefix(temp) else {
        return false;
    };
    let mut parts = rel.components();
    let Some(Component::Normal(first)) = parts.next() else {
        return false;
    };
    parts.next().is_some() && is_archive_temp_name(&first.to_string_lossy())
}

/// The items claimed from archive-manager drags during this run.
pub struct DropStage {
    /// Canonical temp directory, for recognising a drag folder.
    temp: PathBuf,
    /// Where claimed items are kept (as the OS spells the temp directory, so
    /// the paths shown in the queue read normally).
    root: PathBuf,
    seq: AtomicU64,
    /// Dropped path (as the frontend received it) -> where the item is now.
    claimed: Mutex<HashMap<String, String>>,
}

impl DropStage {
    pub fn new() -> Self {
        Self::under(&std::env::temp_dir())
    }

    fn under(temp: &Path) -> Self {
        Self {
            temp: std::fs::canonicalize(temp).unwrap_or_else(|_| temp.to_path_buf()),
            root: temp.join(STAGE_DIR),
            seq: AtomicU64::new(0),
            claimed: Mutex::new(HashMap::new()),
        }
    }

    /// This run's folders inside the staging folder start with this.
    fn run_prefix() -> String {
        format!("{}-", std::process::id())
    }

    /// Take over the dropped items that an archive manager is about to delete.
    /// Called from the drop event itself, so it has to stay quick. Anything
    /// that can't be claimed is left where it is, as before.
    pub fn claim(&self, paths: &[PathBuf]) {
        for path in paths {
            if let Some(staged) = self.claim_one(path) {
                self.claimed.lock().unwrap().insert(
                    path.to_string_lossy().into_owned(),
                    staged.to_string_lossy().into_owned(),
                );
            }
        }
    }

    fn claim_one(&self, path: &Path) -> Option<PathBuf> {
        let real = std::fs::canonicalize(path).ok()?;
        if !in_archive_temp(&self.temp, &real) {
            return None;
        }
        let name = path.file_name()?;
        // A folder per item, so two drops of the same name don't collide.
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        let dir = self.root.join(format!("{}{n}", Self::run_prefix()));
        std::fs::create_dir_all(&dir).ok()?;
        let staged = dir.join(name);
        std::fs::rename(path, &staged).ok()?;
        Some(staged)
    }

    /// Where a dropped path's item is now, if it was claimed. None for an
    /// ordinary drop, which is still where the file manager said.
    pub fn resolve(&self, path: &str) -> Option<String> {
        self.claimed.lock().unwrap().get(path).cloned()
    }

    /// Remove what earlier runs left behind (a crash, a kill). This run's own
    /// folders are skipped, so it is safe to run while drops arrive.
    pub fn sweep_stale(&self) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        let mine = Self::run_prefix();
        for entry in entries.flatten() {
            if !entry.file_name().to_string_lossy().starts_with(&mine) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    /// Remove everything staged, on the way out.
    pub fn clear(&self) {
        self.claimed.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in temp directory, so tests never touch real drag folders.
    fn fake_temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("packetboat-drops-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn recognises_archive_drag_folders() {
        for name in ["7zE0E9FE660", "7zE1", "Rar$DRa1234.5678", "Rar$DRb0.1"] {
            assert!(is_archive_temp_name(name), "should match: {name}");
        }
        // 7zO is 7-Zip's "open a file from the archive" folder, not a drag.
        for name in ["7zE", "7zEverything", "7zO01B04BF5", "Rar$EXa1.2", "Temp1_site.zip", "notes"] {
            assert!(!is_archive_temp_name(name), "should not match: {name}");
        }
    }

    #[test]
    fn only_items_inside_a_drag_folder_count() {
        let temp = Path::new("/tmp");
        assert!(in_archive_temp(temp, Path::new("/tmp/7zE0E9FE660/addon")));
        assert!(in_archive_temp(temp, Path::new("/tmp/7zE0E9FE660/addon/readme.md")));
        assert!(!in_archive_temp(temp, Path::new("/tmp/7zE0E9FE660")));
        assert!(!in_archive_temp(temp, Path::new("/tmp/notes/7zE0E9FE660/addon")));
        assert!(!in_archive_temp(temp, Path::new("/home/me/7zE0E9FE660/addon")));
    }

    #[test]
    fn claims_a_dragged_folder_before_the_archiver_removes_it() {
        let temp = fake_temp("claim");
        let drag = temp.join("7zE0E9FE660");
        let dropped = drag.join("addon");
        std::fs::create_dir_all(dropped.join("src")).unwrap();
        std::fs::write(dropped.join("src").join("a.php"), b"<?php").unwrap();

        let stage = DropStage::under(&temp);
        stage.claim(std::slice::from_ref(&dropped));
        // What 7-Zip does next.
        std::fs::remove_dir_all(&drag).unwrap();

        let key = dropped.to_string_lossy().into_owned();
        let staged = PathBuf::from(stage.resolve(&key).expect("claimed"));
        assert_ne!(staged, dropped);
        assert_eq!(staged.file_name().unwrap(), "addon");
        assert_eq!(std::fs::read(staged.join("src").join("a.php")).unwrap(), b"<?php");

        stage.clear();
        assert!(!staged.exists());
        assert_eq!(stage.resolve(&key), None);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn leaves_ordinary_files_where_they_are() {
        let temp = fake_temp("ordinary");
        let file = temp.join("notes").join("todo.txt");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"x").unwrap();
        let drag = temp.join("7zE0E9FE660");
        std::fs::create_dir_all(&drag).unwrap();

        let stage = DropStage::under(&temp);
        stage.claim(&[file.clone(), drag.clone(), temp.join("missing")]);

        assert!(file.exists());
        assert!(drag.exists());
        assert_eq!(stage.resolve(&file.to_string_lossy()), None);
        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn sweep_removes_other_runs_only() {
        let temp = fake_temp("sweep");
        let stage = DropStage::under(&temp);
        let old = stage.root.join("1-0").join("addon");
        let mine = stage.root.join(format!("{}0", DropStage::run_prefix())).join("addon");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&mine).unwrap();

        stage.sweep_stale();

        // Process id 1 is never ours.
        assert!(!old.exists());
        assert!(mine.exists());
        let _ = std::fs::remove_dir_all(&temp);
    }
}
