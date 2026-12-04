//! Throwaway test directories. Shared by unit tests (`#[cfg(test)] mod testutil`)
//! and integration tests (`#[path = "../src/testutil.rs"] mod testutil`).
#![allow(dead_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A directory removed, with its contents, when dropped.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn tempdir() -> io::Result<TempDir> {
    tempdir_in(std::env::temp_dir())
}

pub fn tempdir_in(base: impl AsRef<Path>) -> io::Result<TempDir> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    make_dir(base.as_ref(), COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// Tries `first`, then the next few numbers, so a stale directory from a
/// crashed run with a recycled pid never blocks a test.
pub fn make_dir(base: &Path, first: u64) -> io::Result<TempDir> {
    const ATTEMPTS: u64 = 16;
    let mut last = None;
    for n in first..first + ATTEMPTS {
        let path = base.join(format!(".tsuzuki-test-{}-{n}", std::process::id()));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(TempDir(path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.expect("at least one attempt was made"))
}
