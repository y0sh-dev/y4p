// Copyright (C) 2026 yosana
// SPDX-License-Identifier: GPL-3.0-or-later

// crates/storage/src/cache.rs

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::core::constants::CACHE_FILE_EXTENSION;

/// What `FileCache::store` did with a payload.
#[derive(Debug, PartialEq, Eq)]
pub enum Adoption {
    /// The file now lives at its cache path.
    Placed,
    /// The cache already held this hash, so nothing was written.
    Present,
}

/// Encapsulates the on-disk binary cache (`~/.cache/y4p/<hash>.cache`) used
/// for large payloads that aren't stored inline in SQLite.
pub struct FileCache {
    cache_dir: PathBuf,
}

impl FileCache {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self { cache_dir }
    }

    pub fn path(&self, hash: &str) -> PathBuf {
        let mut p = self.cache_dir.clone();
        p.push(format!("{}.{}", hash, CACHE_FILE_EXTENSION));
        p
    }

    /// Writes `data` to `<hash>.cache`, reporting whether it had to.
    ///
    /// Callers dedupe by hash before reaching here, so an existing file at
    /// this path is already the same content and is left alone
    /// ([`Adoption::Present`]); a fresh write reports [`Adoption::Placed`] so
    /// the caller can take it back out if the matching row then fails to
    /// commit. The payload is written to a unique temporary file in the same
    /// directory and published with a non-clobbering hard link, so concurrent
    /// writers never expose a partially written entry: the loser observes
    /// `AlreadyExists` and reports [`Adoption::Present`]. Only the temporary
    /// file is ever removed on failure; an existing final entry is untouched.
    pub fn store(&self, hash: &str, data: &[u8]) -> io::Result<Adoption> {
        let final_path = self.path(hash);
        let (temp_path, mut file) = self.create_temp(hash)?;

        let write_result = file.write_all(data).and_then(|()| file.flush());
        drop(file);
        if let Err(e) = write_result {
            let _ = fs::remove_file(&temp_path);
            return Err(e);
        }

        let outcome = match fs::hard_link(&temp_path, &final_path) {
            Ok(()) => Ok(Adoption::Placed),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(Adoption::Present),
            Err(e) => Err(e),
        };
        let _ = fs::remove_file(&temp_path);
        outcome
    }

    fn create_temp(&self, hash: &str) -> io::Result<(PathBuf, fs::File)> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        loop {
            let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
            let temp_path = self.cache_dir.join(format!(
                ".{}.{}.{}.tmp",
                hash,
                std::process::id(),
                nonce
            ));
            match OpenOptions::new().write(true).create_new(true).open(&temp_path) {
                Ok(file) => return Ok((temp_path, file)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
    }

    pub fn read(&self, hash: &str) -> Option<Vec<u8>> {
        fs::read(self.path(hash)).ok()
    }

    /// Removes `<hash>.cache`, treating an absent entry as success.
    pub fn remove(&self, hash: &str) -> io::Result<()> {
        remove_if_present(&self.path(hash))
    }

    /// Removes every listed cache file, continuing past failures and
    /// returning the first non-`NotFound` error, if any.
    pub fn remove_many(&self, hashes: &[String]) -> io::Result<()> {
        let mut first_error = None;
        for hash in hashes {
            if let Err(e) = self.remove(hash)
                && first_error.is_none()
            {
                first_error = Some(e);
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Total size of the cached payload files (`*.cache`) currently on disk.
    ///
    /// Only regular files directly inside the cache directory are counted.
    /// A missing or unreadable directory, and an entry whose metadata cannot
    /// be read, contribute zero rather than failing the caller: the quota is a
    /// best-effort disk bound, never a reason to refuse a clipboard write.
    pub fn total_bytes(&self) -> u64 {
        let Ok(entries) = fs::read_dir(&self.cache_dir) else { return 0 };
        entries
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == CACHE_FILE_EXTENSION))
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum()
    }

    /// Wipes and recreates the cache directory. Must never be pointed at the
    /// same path as the SQLite data directory (see `ClipboardDb::wipe`) —
    /// this removes the directory wholesale.
    pub fn clear(&self) -> std::io::Result<()> {
        match fs::remove_dir_all(&self.cache_dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        fs::create_dir_all(&self.cache_dir)
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("y4p-cache-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn cache_files_are_named_hash_dot_cache() {
        let cache = FileCache::new(PathBuf::from("/c"));
        assert_eq!(cache.path("abc"), PathBuf::from("/c/abc.cache"));
    }

    #[test]
    fn storing_a_payload_reports_placed_once_and_present_afterwards() {
        let root = dir("store");
        let cache = FileCache::new(root.clone());

        assert_eq!(cache.store("h1", b"payload").unwrap(), Adoption::Placed);
        assert_eq!(fs::read(cache.path("h1")).unwrap(), b"payload");
        assert_eq!(cache.store("h1", b"payload").unwrap(), Adoption::Present, "an existing entry is never rewritten");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_store_that_cannot_write_reports_the_error_and_leaves_no_entry() {
        let root = dir("store-fail");
        let cache = FileCache::new(root.join("absent"));

        assert!(cache.store("h1", b"payload").is_err());
        assert!(!cache.path("h1").exists(), "a failed write must not leave a truncated entry");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn store_returns_present_without_clobbering_and_leaves_no_temp_file() {
        let root = dir("store-present");
        let cache = FileCache::new(root.clone());
        let final_path = cache.path("h1");
        fs::write(&final_path, b"original").unwrap();

        assert_eq!(cache.store("h1", b"replacement").unwrap(), Adoption::Present);
        assert_eq!(fs::read(&final_path).unwrap(), b"original", "an existing entry must not be clobbered");

        let entries: Vec<_> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("h1.cache")], "no temp file is left behind");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remove_of_a_missing_entry_is_ok() {
        let root = dir("remove-missing");
        let cache = FileCache::new(root.clone());

        assert!(cache.remove("absent").is_ok());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clear_recreates_a_missing_cache_directory() {
        let root = dir("clear-missing");
        let cache = FileCache::new(root.join("absent"));

        cache.clear().unwrap();

        assert!(cache.cache_dir.is_dir(), "clear must recreate the cache directory");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn total_bytes_sums_only_cache_files() {
        let root = dir("total");
        let cache = FileCache::new(root.clone());
        assert_eq!(cache.total_bytes(), 0, "an empty cache holds nothing");

        cache.store("h1", b"payload").unwrap();
        cache.store("h2", b"twelve bytes").unwrap();
        // Neither a non-cache extension nor a directory may be counted.
        fs::write(root.join("notes.txt"), b"not a cache entry").unwrap();
        fs::create_dir_all(root.join("sub.cache")).unwrap();

        assert_eq!(cache.total_bytes(), 7 + 12);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn total_bytes_of_a_missing_directory_is_zero() {
        let root = dir("total-missing");
        let cache = FileCache::new(root.join("absent"));
        assert_eq!(cache.total_bytes(), 0, "a cache that was never created costs nothing");
        fs::remove_dir_all(root).unwrap();
    }
}
