//! Real folders for tests, each in its own temporary directory.

use std::fs::{File, FileTimes};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::units::Unit;

pub const CARGO_TAG: &str =
    "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";

pub struct Tree {
    _guard: tempfile::TempDir,
    root: PathBuf,
}

impl Tree {
    pub fn new() -> Self {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().canonicalize().unwrap();
        Self { _guard: guard, root }
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    pub fn write(&self, path: &str, text: &str) {
        let path = self.path(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub fn unit(&self, path: &str) -> Unit {
        Unit { area: "Temp".into(), name: path.into(), path: self.path(path), clean: true }
    }

    pub fn device(&self) -> u64 {
        self.root.metadata().unwrap().dev()
    }

    /// Makes every file under `path` look written `hours` ago.
    pub fn age(&self, path: &str, hours: u64) {
        let when = SystemTime::now() - Duration::from_secs(hours * 3600);
        age(&self.path(path), when);
    }
}

fn age(path: &Path, when: SystemTime) {
    let info = path.symlink_metadata().unwrap();
    if info.is_dir() {
        std::fs::read_dir(path).unwrap().flatten().for_each(|e| age(&e.path(), when));
    } else if info.is_symlink() {
        // On macOS a modified time before the creation time moves that back too.
        let seconds = when.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        let time = rustix::fs::Timespec { tv_sec: seconds, tv_nsec: 0 };
        let times = rustix::fs::Timestamps { last_access: time, last_modification: time };
        rustix::fs::utimensat(rustix::fs::CWD, path, &times, rustix::fs::AtFlags::SYMLINK_NOFOLLOW).unwrap();
    } else if info.is_file() {
        let times = FileTimes::new().set_modified(when);
        #[cfg(target_vendor = "apple")]
        let times = std::os::darwin::fs::FileTimesExt::set_created(times, when);
        File::open(path).unwrap().set_times(times).unwrap();
    }
}
