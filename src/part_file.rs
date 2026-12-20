//! ixr's own in-progress download files. A download is written to a hidden
//! sibling `.{name}.inxt-{16 hex}.part` and renamed over the destination only once
//! it is complete. [`PartFile`] removes that sibling on every way out short of the
//! rename — an error, a panic, or (via [`install_interrupt_cleanup`]) Ctrl-C — and
//! [`is_part_file_name`] lets the local walks (`sync up`, `compare`, `upload
//! folder`) skip any that a killed process still left behind, so they are never
//! mistaken for user files and uploaded.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// The one place the name pattern lives: `.` + destination name + [`PART_INFIX`] +
/// `PART_RAND_BYTES` random bytes as lowercase hex + [`PART_SUFFIX`].
const PART_INFIX: &str = ".inxt-";
const PART_SUFFIX: &str = ".part";
const PART_RAND_BYTES: usize = 8;

/// Paths of part files currently being written, for the Ctrl-C cleanup.
fn live() -> &'static Mutex<HashSet<PathBuf>> {
    static LIVE: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    LIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// The part-file name for downloading to `dest` (fresh random suffix each call).
fn part_path_for(dest: &Path) -> PathBuf {
    use rand::RngExt;
    let mut rnd = [0u8; PART_RAND_BYTES];
    rand::rng().fill(&mut rnd);
    dest.with_file_name(format!(
        ".{}{PART_INFIX}{}{PART_SUFFIX}",
        dest.file_name().and_then(|s| s.to_str()).unwrap_or("file"),
        hex::encode(rnd)
    ))
}

/// Whether `name` (a bare file name) is one of ixr's partial-download files.
pub(crate) fn is_part_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(PART_SUFFIX) else {
        return false;
    };
    let Some(idx) = stem.rfind(PART_INFIX) else {
        return false;
    };
    let rand = &stem[idx + PART_INFIX.len()..];
    // `.` + a non-empty destination name before the infix.
    name.starts_with('.')
        && idx > 1
        && rand.len() == PART_RAND_BYTES * 2
        && rand.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// An in-progress download target, removed on drop unless [`PartFile::persist`]
/// renamed it into place.
pub(crate) struct PartFile {
    path: PathBuf,
    done: bool,
}

impl PartFile {
    /// Create (truncate) the part file for `dest` and register it for the Ctrl-C
    /// cleanup. Creation happens under the registry lock, so the interrupt
    /// handler (which holds that lock until the process exits) can never miss a
    /// file created while it runs.
    pub(crate) fn create(dest: &Path) -> std::io::Result<(Self, tokio::fs::File)> {
        let path = part_path_for(dest);
        let mut live = live().lock().unwrap_or_else(|e| e.into_inner());
        let file = std::fs::File::create(&path)?;
        live.insert(path.clone());
        Ok((PartFile { path, done: false }, tokio::fs::File::from_std(file)))
    }

    /// Rename the finished part file over `dest`. On failure the part file is
    /// still removed (by the drop).
    pub(crate) async fn persist(mut self, dest: &Path) -> std::io::Result<()> {
        tokio::fs::rename(&self.path, dest).await?;
        self.done = true;
        Ok(())
    }
}

impl Drop for PartFile {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.path);
        }
        live().lock().unwrap_or_else(|e| e.into_inner()).remove(&self.path);
    }
}

/// On the first Ctrl-C, delete every part file still being written and exit with
/// status 130 (what the default SIGINT disposition reports through a shell).
/// Called by the download commands only, so other commands keep the default
/// signal behaviour; idempotent.
pub(crate) fn install_interrupt_cleanup() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        tokio::spawn(async {
            if tokio::signal::ctrl_c().await.is_ok() {
                // Held until exit: no new part file can appear after the sweep.
                let live = live().lock().unwrap_or_else(|e| e.into_inner());
                for p in live.iter() {
                    let _ = std::fs::remove_file(p);
                }
                crate::output::status_err("Interrupted; removed partial download(s).");
                std::process::exit(130);
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_exactly_the_names_the_writer_produces() {
        for dest in ["a.txt", "report", ".hidden", "x.inxt-y.part", "ünï cödé.bin"] {
            let p = part_path_for(&Path::new("/d").join(dest));
            let name = p.file_name().unwrap().to_str().unwrap();
            assert!(is_part_file_name(name), "{name}");
        }
        for name in [
            "a.part",
            ".a.part",
            "a.inxt-0123456789abcdef.part",   // no leading dot
            "..inxt-0123456789abcdef.part",   // no destination name
            ".a.inxt-0123456789abcde.part",   // 15 hex digits
            ".a.inxt-0123456789ABCDEF.part",  // uppercase is never written
            ".a.inxt-0123456789abcdeg.part",  // not hex
            ".a.inxt-0123456789abcdef.partx", // wrong suffix
            ".a.inxt-0123456789abcdef",
        ] {
            assert!(!is_part_file_name(name), "{name}");
        }
    }

    #[tokio::test]
    async fn part_file_is_removed_unless_persisted() {
        let dir = std::env::temp_dir().join(format!("ixr-part-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("out.bin");

        let (pf, _f) = PartFile::create(&dest).unwrap();
        let tmp = pf.path.clone();
        assert!(tmp.exists());
        drop(pf);
        assert!(!tmp.exists(), "dropped part file must be gone");
        assert!(!live().lock().unwrap().contains(&tmp));

        let (pf, _f) = PartFile::create(&dest).unwrap();
        let tmp = pf.path.clone();
        pf.persist(&dest).await.unwrap();
        assert!(dest.exists() && !tmp.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
