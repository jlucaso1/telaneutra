//! On-disk cache layout and its byte cap.
//!
//! Layout: `<cache_dir>/<info-hash-hex>/...` — one directory per torrent,
//! owned by the engine. The cap is enforced at whole-torrent granularity:
//! eviction deletes the least-recently-touched torrent directories until
//! usage fits, never a protected (currently open) torrent. That matches
//! how the bytes are actually reclaimed; piece-level retention inside a
//! live torrent is the sparse reader's RAM LRU, not this.
//!
//! The cap bounds *retained* cache. A single protected torrent larger
//! than the cap is allowed to exceed it (streaming must not fail because
//! the movie is bigger than the cache); the excess is reported in
//! [`EvictionReport::over_cap_bytes`] instead of being hidden.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use telaneutra_source::InfoHash;

use crate::error::Result;

/// Default retained-cache cap: 2 GiB (desktop-class; see
/// docs/ttff-benchmark.md §2.4 — smaller on TV-class devices is a config
/// choice for the caller, not a different mechanism).
pub const DEFAULT_CACHE_CAP_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheConfig {
    pub dir: PathBuf,
    pub cap_bytes: u64,
}

impl CacheConfig {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            cap_bytes: DEFAULT_CACHE_CAP_BYTES,
        }
    }

    pub fn with_cap_bytes(mut self, cap_bytes: u64) -> Self {
        self.cap_bytes = cap_bytes;
        self
    }

    /// Directory the engine downloads this torrent into.
    pub fn torrent_dir(&self, info_hash: &InfoHash) -> PathBuf {
        self.dir.join(info_hash.to_hex())
    }

    pub fn ensure_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        Ok(())
    }

    /// Total bytes currently retained under the cache dir.
    pub fn usage_bytes(&self) -> Result<u64> {
        Ok(self.entries()?.iter().map(|e| e.bytes).sum())
    }

    /// Evicts oldest unprotected torrent directories until usage fits
    /// the cap (or only protected data remains).
    pub fn enforce_cap(&self, protected: &[InfoHash]) -> Result<EvictionReport> {
        self.ensure_dir()?;
        let protected: Vec<String> = protected.iter().map(|h| h.to_hex()).collect();
        let mut entries = self.entries()?;
        // Oldest first: directory mtime is touched when a torrent opens.
        entries.sort_by_key(|e| e.modified);
        let mut usage: u64 = entries.iter().map(|e| e.bytes).sum();
        let mut evicted = Vec::new();
        let mut evicted_bytes = 0u64;
        for entry in &entries {
            if usage <= self.cap_bytes {
                break;
            }
            if protected.iter().any(|p| p == &entry.name) {
                continue;
            }
            fs::remove_dir_all(&entry.path)?;
            usage = usage.saturating_sub(entry.bytes);
            evicted_bytes += entry.bytes;
            evicted.push(entry.name.clone());
        }
        Ok(EvictionReport {
            evicted,
            evicted_bytes,
            usage_bytes: usage,
            cap_bytes: self.cap_bytes,
            over_cap_bytes: usage.saturating_sub(self.cap_bytes),
        })
    }

    fn entries(&self) -> Result<Vec<CacheEntry>> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        for item in fs::read_dir(&self.dir)? {
            let item = item?;
            let path = item.path();
            if !path.is_dir() {
                continue;
            }
            let modified = item
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            entries.push(CacheEntry {
                name: item.file_name().to_string_lossy().into_owned(),
                bytes: dir_bytes(&path)?,
                modified,
                path,
            });
        }
        Ok(entries)
    }
}

struct CacheEntry {
    name: String,
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

fn dir_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for item in fs::read_dir(&current)? {
            let item = item?;
            let path = item.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(meta) = item.metadata() {
                // Sparse partial files report their logical length; that
                // is the right accounting for a cap (it is what a resume
                // would keep), even if blocks are not all allocated yet.
                total += meta.len();
            }
        }
    }
    Ok(total)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvictionReport {
    /// Info-hash directory names removed, oldest first.
    pub evicted: Vec<String>,
    pub evicted_bytes: u64,
    pub usage_bytes: u64,
    pub cap_bytes: u64,
    /// Bytes above the cap that could not be evicted (protected data).
    pub over_cap_bytes: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_cache(cap: u64) -> CacheConfig {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "telaneutra-torrent-cache-test-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        CacheConfig::new(dir).with_cap_bytes(cap)
    }

    fn hash(byte: u8) -> InfoHash {
        InfoHash([byte; 20])
    }

    fn write_torrent(cache: &CacheConfig, info_hash: &InfoHash, bytes: usize) {
        let dir = cache.torrent_dir(info_hash);
        fs::create_dir_all(&dir).unwrap();
        let mut file = fs::File::create(dir.join("data.bin")).unwrap();
        file.write_all(&vec![7u8; bytes]).unwrap();
    }

    #[test]
    fn usage_and_dir_layout() {
        let cache = temp_cache(1_000);
        write_torrent(&cache, &hash(0xaa), 300);
        write_torrent(&cache, &hash(0xbb), 200);
        assert_eq!(cache.usage_bytes().unwrap(), 500);
        assert!(
            cache
                .torrent_dir(&hash(0xaa))
                .ends_with(hash(0xaa).to_hex())
        );
        let _ = fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn enforce_cap_evicts_oldest_unprotected_only() {
        let cache = temp_cache(400);
        write_torrent(&cache, &hash(0x01), 300);
        // Make the first torrent unambiguously older than the second.
        std::thread::sleep(std::time::Duration::from_millis(20));
        write_torrent(&cache, &hash(0x02), 300);

        // Protecting the oldest forces eviction of the newer one instead.
        let report = cache.enforce_cap(&[hash(0x01)]).unwrap();
        assert_eq!(report.evicted, vec![hash(0x02).to_hex()]);
        assert_eq!(report.usage_bytes, 300);
        assert_eq!(report.over_cap_bytes, 0);
        assert!(cache.torrent_dir(&hash(0x01)).exists());
        assert!(!cache.torrent_dir(&hash(0x02)).exists());
        let _ = fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn protected_torrent_may_exceed_cap_and_reports_it() {
        let cache = temp_cache(100);
        write_torrent(&cache, &hash(0x03), 500);
        let report = cache.enforce_cap(&[hash(0x03)]).unwrap();
        assert!(report.evicted.is_empty());
        assert_eq!(report.usage_bytes, 500);
        assert_eq!(report.over_cap_bytes, 400);
        let _ = fs::remove_dir_all(&cache.dir);
    }

    #[test]
    fn missing_cache_dir_is_empty_not_an_error() {
        let cache = temp_cache(100);
        assert_eq!(cache.usage_bytes().unwrap(), 0);
        let report = cache.enforce_cap(&[]).unwrap();
        assert_eq!(report.usage_bytes, 0);
        let _ = fs::remove_dir_all(&cache.dir);
    }
}
