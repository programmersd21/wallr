//! Subject masks and their disk cache.
//!
//! The current transition path does not consume cached masks; it uses the
//! procedural shader transition instead.

use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

// six bytes of magic + two u32 dimensions + one byte per pixel. the trailing
// "1" is a format version: bump it if the layout ever changes.
const MASK_MAGIC: &[u8; 6] = b"WMASK1";
const DEFAULT_MAX_CACHE_ENTRIES: usize = 128;
// suffix for temp files during atomic writes: pid + this counter means two
// writers (or two threads) never pick the same name.
static TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// a foreground mask at the source image's resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectMask {
    pub width: u32,
    pub height: u32,
    /// Single-channel (R8) foreground mask: 0 = background, 255 = foreground.
    pub data: Vec<u8>,
}

impl SubjectMask {
    /// validate that the mask has non-zero dimensions, matching byte length,
    /// and contains both foreground and background regions (not uniform).
    pub fn validate(&self) -> Result<(), String> {
        if self.width == 0 || self.height == 0 {
            return Err("mask has zero dimensions".to_string());
        }
        let expected = (self.width as usize)
            .checked_mul(self.height as usize)
            .ok_or_else(|| "mask dimensions overflow".to_string())?;
        if self.data.len() != expected {
            return Err(format!(
                "mask data length {} does not match {}x{}",
                self.data.len(),
                self.width,
                self.height
            ));
        }
        let fg_count = self.data.iter().filter(|&&v| v > 127).count();
        // a uniform mask separates nothing - it's either all subject or all
        // background, and almost certainly a preprocessing bug.
        if fg_count == 0 || fg_count == expected {
            return Err("mask is uniform (no foreground/background separation)".to_string());
        }
        Ok(())
    }

    /// encode the fixed header followed by one byte per mask pixel.
    /// `decode` is the only reader - keep the two in sync.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(6 + 8 + self.data.len());
        out.extend_from_slice(MASK_MAGIC);
        out.extend_from_slice(&self.width.to_le_bytes());
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    /// decode and validate a cached mask before returning it to a caller.
    /// the cache dir is writable by the user, so its contents are treated as
    /// untrusted input.
    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() < 14 || &bytes[0..6] != MASK_MAGIC {
            return Err("invalid mask header".to_string());
        }
        let width = u32::from_le_bytes(bytes[6..10].try_into().unwrap_or([0; 4]));
        let height = u32::from_le_bytes(bytes[10..14].try_into().unwrap_or([0; 4]));
        let data = bytes[14..].to_vec();
        let mask = Self {
            width,
            height,
            data,
        };
        mask.validate()?;
        Ok(mask)
    }
}

/// compute a stable cache key by hashing the complete file contents. content,
/// not path or mtime: editing an image in place still invalidates its mask.
pub fn cache_key_for_file(path: &Path) -> std::io::Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }

    Ok(hex::encode(hasher.finalize()))
}

/// on-disk mask cache plus the set of keys currently being computed, so two
/// concurrent requests for the same wallpaper don't both run the expensive
/// preprocessing.
#[derive(Debug, Clone)]
pub struct MaskCache {
    dir: PathBuf,
    max_entries: usize,
    in_flight: Arc<Mutex<HashSet<String>>>,
}

impl Default for MaskCache {
    fn default() -> Self {
        // only None in a broken environment (no HOME). panicking is honest -
        // the daemon has nowhere to cache anything.
        let dir = dirs::cache_dir()
            .expect("a user cache directory is required for mask caching")
            .join("wallr")
            .join("masks");
        Self::new(dir, DEFAULT_MAX_CACHE_ENTRIES)
    }
}

impl MaskCache {
    /// create a cache with a maximum number of files; zero disables storage.
    pub fn new(dir: PathBuf, max_entries: usize) -> Self {
        Self {
            dir,
            max_entries,
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    fn entry_path(&self, key: &str) -> PathBuf {
        // safe because valid_cache_key already rejected anything with a slash
        // or dot-dot in it.
        self.dir.join(format!("{key}.wmask"))
    }

    /// load a cached mask if present and valid. corrupted entries are removed
    /// instead of being returned, so the next `put` can heal the entry.
    pub fn get(&self, key: &str) -> Option<SubjectMask> {
        if self.max_entries == 0 || !valid_cache_key(key) {
            return None;
        }
        let path = self.entry_path(key);
        let bytes = std::fs::read(&path).ok()?;
        match SubjectMask::decode(&bytes) {
            Ok(mask) => Some(mask),
            Err(err) => {
                tracing::warn!(
                    "Removing corrupted mask cache entry {}: {}",
                    path.display(),
                    err
                );
                let _ = std::fs::remove_file(&path);
                None
            }
        }
    }

    /// store a validated mask atomically and prune old entries if over limit.
    pub fn put(&self, key: &str, mask: &SubjectMask) -> Result<(), String> {
        if !valid_cache_key(key) {
            return Err("mask cache key contains invalid characters".to_string());
        }
        mask.validate()?;
        if self.max_entries == 0 {
            self.prune();
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        use std::os::unix::fs::PermissionsExt;
        // 0700 dir and 0600 files: the cache holds data derived from the
        // user's wallpapers, which other users have no business reading.
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        let path = self.entry_path(key);
        let payload = mask.encode();
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        // write to a temp file, fsync, then rename - a crash mid-write leaves
        // a .tmp behind, never a half-written .wmask that would fail decode.
        loop {
            let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let tmp = self
                .dir
                .join(format!(".{key}.{}.{}.tmp", std::process::id(), id));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
            {
                Ok(mut file) => {
                    let result = file
                        .write_all(&payload)
                        .and_then(|()| file.sync_all())
                        .and_then(|()| std::fs::rename(&tmp, &path));
                    if let Err(err) = result {
                        let _ = std::fs::remove_file(&tmp);
                        return Err(err.to_string());
                    }
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.to_string()),
            }
        }
        self.prune();
        Ok(())
    }

    /// Claim an in-flight slot for `key`. Returns `false` if already running.
    pub fn try_begin(&self, key: &str) -> bool {
        let Ok(mut guard) = self.in_flight.lock() else {
            return false;
        };
        guard.insert(key.to_string())
    }

    /// Release a key claimed with `try_begin` after preprocessing ends.
    pub fn finish(&self, key: &str) {
        if let Ok(mut guard) = self.in_flight.lock() {
            guard.remove(key);
        }
    }

    /// remove oldest cache entries when count exceeds `max_entries`.
    /// with `max_entries == 0` this wipes the directory - that's how
    /// disabling the cache actually clears what's already there.
    pub fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(PathBuf, std::time::SystemTime)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) != Some("wmask") {
                    return None;
                }
                let mtime = e.metadata().ok()?.modified().ok()?;
                Some((p, mtime))
            })
            .collect();
        if files.len() <= self.max_entries {
            return;
        }
        // oldest mtime first: masks are cheap to recompute, so losing the
        // least recently used ones hurts least.
        files.sort_by_key(|(_, t)| *t);
        let to_remove = files.len() - self.max_entries;
        for (p, _) in files.into_iter().take(to_remove) {
            let _ = std::fs::remove_file(p);
        }
    }
}

// cache keys become file names, so allow only characters that can't escape
// the cache directory (no '/', no '.', no empty key).
fn valid_cache_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 128
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_mask(w: u32, h: u32) -> SubjectMask {
        let mut data = vec![0u8; (w * h) as usize];
        // Center square foreground
        for y in (h / 4)..(3 * h / 4) {
            for x in (w / 4)..(3 * w / 4) {
                data[(y * w + x) as usize] = 255;
            }
        }
        SubjectMask {
            width: w,
            height: h,
            data,
        }
    }

    #[test]
    fn validates_and_rejects_uniform_or_malformed_masks() {
        let valid = sample_mask(16, 16);
        assert!(valid.validate().is_ok());

        let uniform = SubjectMask {
            width: 8,
            height: 8,
            data: vec![0u8; 64],
        };
        assert!(uniform.validate().is_err());

        assert!(SubjectMask::decode(b"BAD").is_err());
    }

    #[test]
    fn cache_persists_recovers_from_corruption_and_prunes() {
        let temp = tempfile::tempdir().unwrap();
        let cache = MaskCache::new(temp.path().to_path_buf(), 2);

        let m1 = sample_mask(8, 8);
        assert!(cache.put("../outside", &m1).is_err());
        assert!(cache.get("../outside").is_none());
        cache.put("k1", &m1).unwrap();
        assert_eq!(cache.get("k1"), Some(m1.clone()));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(temp.path()).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(cache.entry_path("k1"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Corrupt entry: reading it must delete it, not return garbage.
        std::fs::write(cache.entry_path("k1"), b"corrupt").unwrap();
        assert_eq!(cache.get("k1"), None);
        assert!(!cache.entry_path("k1").exists());

        // Prune to max_entries = 2. the sleeps make the mtimes distinct, since
        // prune evicts by modification time.
        cache.put("a", &m1).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        cache.put("b", &m1).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        cache.put("c", &m1).unwrap();
        let count = std::fs::read_dir(temp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("wmask"))
            .count();
        assert_eq!(count, 2);
    }

    #[test]
    fn zero_capacity_disables_disk_cache() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("disabled");
        let cache = MaskCache::new(path.clone(), 0);
        assert!(cache.put("k1", &sample_mask(8, 8)).is_ok());
        assert!(cache.get("k1").is_none());
        assert!(!path.exists());
    }

    #[test]
    fn prevents_duplicate_concurrent_preprocessing() {
        // try_begin is a set-insert: second claim for the same key loses,
        // and finish frees it again.
        let cache = MaskCache::default();
        assert!(cache.try_begin("same_key"));
        assert!(!cache.try_begin("same_key"));
        cache.finish("same_key");
        assert!(cache.try_begin("same_key"));
    }

    #[test]
    fn cache_key_detects_changed_content() {
        let temp = tempfile::tempdir().unwrap();
        let p = temp.path().join("wall.png");
        std::fs::write(&p, b"version1").unwrap();
        let k1 = cache_key_for_file(&p).unwrap();
        std::fs::write(&p, b"version2").unwrap();
        let k2 = cache_key_for_file(&p).unwrap();
        assert_ne!(k1, k2);
    }

    #[test]
    fn cache_key_detects_changes_between_head_and_tail() {
        // the change is at the 80 KiB mark - a key that only hashed the first
        // chunk would miss it.
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("large.png");
        let original = vec![7u8; 160 * 1024];
        std::fs::write(&path, &original).unwrap();
        let first = cache_key_for_file(&path).unwrap();

        let mut changed = original;
        changed[80 * 1024] = 8;
        std::fs::write(&path, changed).unwrap();
        let second = cache_key_for_file(&path).unwrap();

        assert_ne!(first, second);
    }
}
