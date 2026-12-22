//! Persistent per-monitor wallpaper history.
//!
//! Stores applied wallpaper paths and timestamps in a JSON file under the
//! wallr cache directory using atomic temp-file writes.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const HISTORY_VERSION: u32 = 1;

/// one applied wallpaper: the path plus unix seconds when it was applied.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HistoryEntry {
    pub path: PathBuf,
    pub timestamp: u64,
}

/// the whole history file: a version tag plus per-monitor lists, newest first.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryStore {
    // bump on shape changes - load() refuses anything that isn't the
    // current version rather than guessing at old fields.
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub monitors: BTreeMap<String, Vec<HistoryEntry>>,
}

fn default_version() -> u32 {
    HISTORY_VERSION
}

impl Default for HistoryStore {
    fn default() -> Self {
        Self {
            version: HISTORY_VERSION,
            monitors: BTreeMap::new(),
        }
    }
}

fn now_unix_secs() -> u64 {
    // 0 if the clock is before 1970 - can't happen on a sane machine, but a
    // timestamp of 0 beats a panic.
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl HistoryStore {
    /// Default on-disk location for wallpaper history.
    ///
    /// `dirs::cache_dir` is user-scoped; history must never fall back to a
    /// shared temporary path.
    pub fn default_path() -> PathBuf {
        dirs::cache_dir()
            .expect("a user cache directory is required for wallpaper history")
            .join("wallr")
            .join("history.json")
    }

    /// Load history from disk. Missing, malformed, or outdated files return an
    /// empty store rather than failing.
    pub fn load(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(store) if store.version == HISTORY_VERSION => store,
            Ok(store) => {
                tracing::warn!(
                    "Ignoring outdated wallpaper history version {} at {}",
                    store.version,
                    path.display()
                );
                Self::default()
            }
            Err(err) => {
                tracing::warn!(
                    "Ignoring malformed wallpaper history at {}: {}",
                    path.display(),
                    err
                );
                Self::default()
            }
        }
    }

    /// Atomically persist history to disk (temp file + fsync + rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        static TEMP_ID: AtomicU64 = AtomicU64::new(0);

        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("history path has no parent"))?;
        std::fs::create_dir_all(parent)?;
        let file_name = path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("history.json");

        let payload = serde_json::to_vec_pretty(self)
            .map_err(|e| std::io::Error::other(format!("serialize history: {e}")))?;

        loop {
            let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let tmp = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), id));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
            {
                Ok(mut f) => {
                    if let Err(err) = f
                        .write_all(&payload)
                        .and_then(|()| f.sync_all())
                        .and_then(|()| std::fs::rename(&tmp, path))
                    {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(err);
                    }
                    return Ok(());
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
    }

    /// Record a successfully applied wallpaper for `monitor`, avoiding
    /// consecutive duplicates and enforcing `limit`.
    pub fn record(&mut self, monitor: &str, wallpaper: &Path, limit: usize) {
        self.record_with_timestamp(monitor, wallpaper, now_unix_secs(), limit);
    }

    pub fn record_with_timestamp(
        &mut self,
        monitor: &str,
        wallpaper: &Path,
        timestamp: u64,
        limit: usize,
    ) {
        if limit == 0 {
            // a zero limit means history is off: drop what's there instead
            // of keeping an unbounded list around.
            self.monitors.remove(monitor);
            return;
        }
        let entries = self.monitors.entry(monitor.to_string()).or_default();
        // only consecutive duplicates are skipped - A, B, A is a real trip
        // back to A and stays in the history.
        if entries.first().is_some_and(|e| e.path == wallpaper) {
            return;
        }
        entries.insert(
            0,
            HistoryEntry {
                path: wallpaper.to_path_buf(),
                timestamp,
            },
        );
        entries.truncate(limit);
    }

    /// list history entries as `(monitor, 1_based_index, entry)`. the index is
    /// 1-based because that's what `history restore` takes.
    pub fn list(&self, monitor: Option<&str>, limit: usize) -> Vec<(String, usize, HistoryEntry)> {
        let mut out = Vec::new();
        if limit == 0 {
            return out;
        }
        if let Some(mon) = monitor {
            if let Some(entries) = self.monitors.get(mon) {
                for (i, entry) in entries.iter().take(limit).enumerate() {
                    out.push((mon.to_string(), i + 1, entry.clone()));
                }
            }
        } else {
            for (mon, entries) in &self.monitors {
                for (i, entry) in entries.iter().take(limit).enumerate() {
                    out.push((mon.clone(), i + 1, entry.clone()));
                }
            }
        }
        out
    }

    /// Resolve a 1-based history index for `monitor` (or the sole/most-recent
    /// monitor if `monitor` is `None`).
    pub fn get(
        &self,
        monitor: Option<&str>,
        index: usize,
    ) -> Result<(String, HistoryEntry), String> {
        if index == 0 {
            return Err("history index must be >= 1".to_string());
        }
        let target_monitor = match monitor {
            Some(mon) => mon.to_string(),
            None => {
                // no monitor given: the only monitor, or else whichever one
                // was touched most recently.
                if self.monitors.len() == 1 {
                    self.monitors.keys().next().cloned().unwrap_or_default()
                } else if self.monitors.is_empty() {
                    return Err("wallpaper history is empty".to_string());
                } else {
                    // Pick the monitor with the most recent entry.
                    self.monitors
                        .iter()
                        .filter_map(|(m, entries)| entries.first().map(|e| (m, e.timestamp)))
                        .max_by_key(|(_, ts)| *ts)
                        .map(|(m, _)| m.clone())
                        .ok_or_else(|| "wallpaper history is empty".to_string())?
                }
            }
        };

        let entries = self
            .monitors
            .get(&target_monitor)
            .ok_or_else(|| format!("no history for monitor '{target_monitor}'"))?;
        let entry = entries
            .get(index - 1)
            .ok_or_else(|| {
                format!(
                    "history index {index} out of range for monitor '{target_monitor}' (max {})",
                    entries.len()
                )
            })?
            .clone();

        if !entry.path.exists() {
            // restoring a deleted file would fail later with a worse message,
            // so fail here while we still know it was a history entry.
            return Err(format!(
                "history entry {} points to missing file: {}",
                index,
                entry.path.display()
            ));
        }

        Ok((target_monitor, entry))
    }

    /// Clear history for a specific monitor or all monitors.
    pub fn clear(&mut self, monitor: Option<&str>) {
        match monitor {
            Some(mon) => {
                self.monitors.remove(mon);
            }
            None => {
                self.monitors.clear();
            }
        }
    }
}

/// serializes history reads and writes across the daemon and cli processes.
/// history is read-modify-write, so without the lock two processes would
/// silently lose each other's updates.
pub struct HistoryFile {
    path: PathBuf,
    lock: std::fs::File,
}

impl HistoryFile {
    /// Open the history path and its stable, process-shared lock file.
    pub fn open(path: PathBuf) -> std::io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let parent = path
            .parent()
            .ok_or_else(|| std::io::Error::other("history path has no parent"))?;
        std::fs::create_dir_all(parent)?;
        // lock a sibling file, not the history file itself: saving replaces
        // the history file by rename, and a lock on the old inode would no
        // longer mean anything.
        let lock_path = path.with_extension("json.lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(lock_path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self { path, lock })
    }

    /// lock history across load, change, and save operations. blocks until
    /// the other process is done - history updates are tiny, so waiting is
    /// cheaper than any retry scheme.
    pub fn lock(&self) -> std::io::Result<HistoryGuard<'_>> {
        use std::os::fd::AsRawFd;
        // SAFETY: `lock` stays alive for the guard's entire lifetime. flock
        // changes only the kernel lock state attached to this open file.
        let result = unsafe { libc::flock(self.lock.as_raw_fd(), libc::LOCK_EX) };
        if result != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(HistoryGuard { file: self })
    }
}

/// holds the history lock while callers read or replace the store. unlocks on
/// drop, so an early return (or a panic) can't leave it stuck.
pub struct HistoryGuard<'a> {
    file: &'a HistoryFile,
}

impl HistoryGuard<'_> {
    /// Read the latest complete history file while holding the lock.
    pub fn load(&self) -> HistoryStore {
        HistoryStore::load(&self.file.path)
    }

    /// Atomically replace the history file before releasing the lock.
    pub fn save(&self, store: &HistoryStore) -> std::io::Result<()> {
        store.save(&self.file.path)
    }
}

impl Drop for HistoryGuard<'_> {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // the next cli or daemon operation can proceed after this release.
        // SAFETY: the descriptor remains valid while `file` is borrowed.
        let _ = unsafe { libc::flock(self.file.lock.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_prevents_consecutive_duplicates() {
        let mut store = HistoryStore::default();
        store.record_with_timestamp("DP-1", Path::new("/a.png"), 100, 10);
        store.record_with_timestamp("DP-1", Path::new("/a.png"), 101, 10);
        store.record_with_timestamp("DP-1", Path::new("/b.png"), 102, 10);
        store.record_with_timestamp("DP-1", Path::new("/a.png"), 103, 10);

        let list = store.list(Some("DP-1"), 10);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].2.path, Path::new("/a.png"));
        assert_eq!(list[1].2.path, Path::new("/b.png"));
        assert_eq!(list[2].2.path, Path::new("/a.png"));
    }

    #[test]
    fn enforces_limit_and_per_monitor_separation() {
        let mut store = HistoryStore::default();
        for i in 0..5 {
            store.record_with_timestamp("DP-1", &PathBuf::from(format!("/{i}.png")), i, 3);
        }
        store.record_with_timestamp("HDMI-A-1", Path::new("/other.png"), 10, 3);

        assert_eq!(store.list(Some("DP-1"), 10).len(), 3);
        assert_eq!(store.list(Some("DP-1"), 10)[0].2.path, Path::new("/4.png"));
        assert_eq!(store.list(Some("HDMI-A-1"), 10).len(), 1);
    }

    #[test]
    fn persists_and_handles_malformed_or_outdated_files() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.json");

        let mut store = HistoryStore::default();
        store.record_with_timestamp("DP-1", Path::new("/wall.png"), 42, 10);
        store.save(&path).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let loaded = HistoryStore::load(&path);
        assert_eq!(loaded.list(Some("DP-1"), 10).len(), 1);

        // malformed json and an unknown version both fall back to empty,
        // rather than failing the daemon at startup.
        std::fs::write(&path, b"{not valid json").unwrap();
        assert!(HistoryStore::load(&path).monitors.is_empty());

        std::fs::write(&path, br#"{"version": 999, "monitors": {}}"#).unwrap();
        assert!(HistoryStore::load(&path).monitors.is_empty());
    }

    #[test]
    fn get_rejects_missing_files_and_clear_removes_entries() {
        let temp = tempfile::tempdir().unwrap();
        let existing = temp.path().join("exists.png");
        std::fs::write(&existing, b"png").unwrap();

        let mut store = HistoryStore::default();
        store.record_with_timestamp("DP-1", &temp.path().join("missing.png"), 1, 10);
        store.record_with_timestamp("DP-1", &existing, 2, 10);

        let (mon, entry) = store.get(Some("DP-1"), 1).unwrap();
        assert_eq!(mon, "DP-1");
        assert_eq!(entry.path, existing);

        let err = store.get(Some("DP-1"), 2).unwrap_err();
        assert!(err.contains("missing file"));

        store.clear(Some("DP-1"));
        assert!(store.monitors.is_empty());
    }

    #[test]
    fn file_lock_preserves_concurrent_monitor_updates() {
        // two threads do load-modify-save at the same time. without the flock
        // one of the two monitors would vanish.
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("history.json");
        let start = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = ["DP-1", "DP-2"]
            .into_iter()
            .map(|monitor| {
                let path = path.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    let file = HistoryFile::open(path).unwrap();
                    start.wait();
                    let guard = file.lock().unwrap();
                    let mut store = guard.load();
                    store.record_with_timestamp(monitor, Path::new("/wallpaper.png"), 1, 10);
                    guard.save(&store).unwrap();
                })
            })
            .collect();
        start.wait();
        for worker in workers {
            worker.join().unwrap();
        }

        let store = HistoryStore::load(&path);
        assert!(store.monitors.contains_key("DP-1"));
        assert!(store.monitors.contains_key("DP-2"));
    }
}
