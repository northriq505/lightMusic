//! Song cache, SimpMusic style: a song that has been played is kept
//! (on storage or in RAM, user's choice) so playing it again starts
//! instantly with no yt-dlp and no "Loading stream...".
//!
//! - Key = videoId + quality (a Low copy is never served for High).
//! - Storage mode: files in %APPDATA%\lightMusic\cache\, kept across
//!   app restarts until evicted or cleared by the user.
//! - RAM mode: bytes in process memory only, gone when the app closes,
//!   never written to disk.
//! - Both modes share the same size limit with LRU eviction; the song
//!   currently playing is never evicted.

use crate::quality::Quality;
use crate::queue::RepeatMode;
use crate::theme::Theme;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Smallest file we trust as a complete song (guards against error
/// pages / truncated downloads being treated as cache hits).
pub const MIN_CACHE_BYTES: u64 = 16 * 1024;

const CACHE_EXTS: [&str; 6] = ["m4a", "mp4", "webm", "opus", "ogg", "mp3"];
const INDEX_NAME: &str = "index.txt";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CacheMode {
    /// Files under %APPDATA%\lightMusic\cache\ (label: "Storage").
    #[default]
    Storage,
    /// Process memory only (label: "RAM").
    Ram,
}

impl CacheMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            CacheMode::Storage => "storage",
            CacheMode::Ram => "ram",
        }
    }
    pub fn from_str(s: &str) -> Option<CacheMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "storage" => Some(CacheMode::Storage),
            "ram" => Some(CacheMode::Ram),
            _ => None,
        }
    }
    pub fn index(&self) -> usize {
        match self {
            CacheMode::Storage => 0,
            CacheMode::Ram => 1,
        }
    }
    pub fn from_index(i: usize) -> CacheMode {
        if i == 1 {
            CacheMode::Ram
        } else {
            CacheMode::Storage
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum CacheLimit {
    Mb500,
    #[default]
    Gb1,
    Gb2,
    Gb5,
}

impl CacheLimit {
    pub fn bytes(&self) -> u64 {
        match self {
            CacheLimit::Mb500 => 500 * 1024 * 1024,
            CacheLimit::Gb1 => 1024 * 1024 * 1024,
            CacheLimit::Gb2 => 2 * 1024 * 1024 * 1024,
            CacheLimit::Gb5 => 5 * 1024 * 1024 * 1024,
        }
    }
    pub fn mb(&self) -> u64 {
        self.bytes() / (1024 * 1024)
    }
    pub fn from_mb(mb: u64) -> Option<CacheLimit> {
        match mb {
            500 => Some(CacheLimit::Mb500),
            1024 => Some(CacheLimit::Gb1),
            2048 => Some(CacheLimit::Gb2),
            5120 => Some(CacheLimit::Gb5),
            _ => None,
        }
    }
    pub fn index(&self) -> usize {
        match self {
            CacheLimit::Mb500 => 0,
            CacheLimit::Gb1 => 1,
            CacheLimit::Gb2 => 2,
            CacheLimit::Gb5 => 3,
        }
    }
    pub fn from_index(i: usize) -> CacheLimit {
        match i {
            0 => CacheLimit::Mb500,
            2 => CacheLimit::Gb2,
            3 => CacheLimit::Gb5,
            _ => CacheLimit::Gb1,
        }
    }
}

/// All persisted settings, one plain-text config.txt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub quality: Quality,
    pub cache_mode: CacheMode,
    pub cache_limit: CacheLimit,
    pub theme: Theme,
    /// Discord Rich Presence ("Listening to lightMusic"); on by
    /// default, easy to switch off in Settings.
    pub discord_rpc: bool,
    /// Shuffle queue advance (transport toggle, not Settings).
    pub shuffle: bool,
    /// Repeat Off/All/One (transport toggle, not Settings).
    pub repeat: RepeatMode,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            quality: Quality::default(),
            cache_mode: CacheMode::default(),
            cache_limit: CacheLimit::default(),
            theme: Theme::default(),
            discord_rpc: true,
            shuffle: false,
            repeat: RepeatMode::Off,
        }
    }
}

impl Settings {
    pub fn to_config(&self) -> String {
        format!(
            "quality={}\ncache_mode=storage\ncache_limit_mb={}\ntheme={}\ndiscord_rpc={}\nshuffle={}\nrepeat={}\n",
            self.quality.as_str(),
            self.cache_limit.mb(),
            self.theme.as_str(),
            if self.discord_rpc { "on" } else { "off" },
            if self.shuffle { "on" } else { "off" },
            self.repeat.as_str()
        )
    }

    pub fn from_config(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let line = line.trim();
            if let Some(v) = line.strip_prefix("quality=") {
                if let Some(q) = Quality::from_str(v) {
                    s.quality = q;
                }
            } else if line.starts_with("cache_mode=") {
                // The Storage/RAM choice was removed (2026-12-23):
                // the cache is always Storage now. An old
                // cache_mode=ram line migrates silently.
                s.cache_mode = CacheMode::Storage;
            } else if let Some(v) = line.strip_prefix("cache_limit_mb=") {
                if let Some(l) = v.trim().parse::<u64>().ok().and_then(CacheLimit::from_mb) {
                    s.cache_limit = l;
                }
            } else if let Some(v) = line.strip_prefix("theme=") {
                if let Some(t) = Theme::from_str(v) {
                    s.theme = t;
                }
            } else if let Some(v) = line.strip_prefix("shuffle=") {
                match v.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => s.shuffle = true,
                    "off" | "false" | "0" => s.shuffle = false,
                    _ => {}
                }
            } else if let Some(v) = line.strip_prefix("repeat=") {
                if let Some(r) = RepeatMode::from_str(v) {
                    s.repeat = r;
                }
            } else if let Some(v) = line.strip_prefix("discord_rpc=") {
                match v.trim().to_ascii_lowercase().as_str() {
                    "on" | "true" | "1" => s.discord_rpc = true,
                    "off" | "false" | "0" => s.discord_rpc = false,
                    _ => {}
                }
            }
        }
        s
    }
}

/// Cache key / file stem for one song at one quality. videoIds are
/// already filename-safe; anything unexpected becomes '_'.
pub fn key_stem(video_id: &str, quality: Quality) -> String {
    let safe: String = video_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}_{}", quality.as_str())
}

/// Extension for a googlevideo stream URL from its mime parameter.
pub fn ext_from_stream_url(url: &str) -> &'static str {
    let lower = url.to_ascii_lowercase();
    if lower.contains("mime=audio%2fwebm") || lower.contains("mime=audio/webm") {
        "webm"
    } else if lower.contains("mime=audio%2fogg") || lower.contains("mime=audio/ogg") {
        "ogg"
    } else {
        "m4a"
    }
}

/// file:// URL for a local cache file (Media Foundation source).
pub fn path_to_file_url(path: &Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    let mut out = String::from("file:///");
    for b in s.trim_start_matches('/').bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' | b':' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub fn fmt_mb(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else {
        format!("{} MB", bytes / (1024 * 1024))
    }
}

// ------------------------------------------------------------ disk cache

pub fn cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("cache")
}

/// Stem of a finished cache file name, or None for .part/.tmp/index/
/// anything else (partial downloads are never valid cache entries).
pub fn stem_of_file_name(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || stem.contains('.') {
        return None;
    }
    if CACHE_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
        Some(stem.to_string())
    } else {
        None
    }
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Find a finished cache file for `stem` (any known extension) with a
/// plausible size. `.part`/`.tmp` files never match.
pub fn find_cached(dir: &Path, stem: &str) -> Option<PathBuf> {
    for ext in CACHE_EXTS {
        let p = dir.join(format!("{stem}.{ext}"));
        if p.is_file() && file_size(&p) >= MIN_CACHE_BYTES {
            return Some(p);
        }
    }
    None
}

fn load_index(dir: &Path) -> HashMap<String, i64> {
    let mut map = HashMap::new();
    if let Ok(text) = std::fs::read_to_string(dir.join(INDEX_NAME)) {
        for line in text.lines() {
            if let Some((stem, ts)) = line.split_once('\t') {
                if let Ok(ts) = ts.trim().parse::<i64>() {
                    map.insert(stem.to_string(), ts);
                }
            }
        }
    }
    map
}

fn save_index(dir: &Path, index: &HashMap<String, i64>) {
    let mut lines: Vec<String> = index.iter().map(|(s, ts)| format!("{s}\t{ts}")).collect();
    lines.sort();
    let _ = std::fs::write(dir.join(INDEX_NAME), lines.join("\n"));
}

/// Record a cache access (play hit or fresh store) for LRU order.
pub fn touch(dir: &Path, stem: &str, now: i64) {
    let _ = std::fs::create_dir_all(dir);
    let mut index = load_index(dir);
    index.insert(stem.to_string(), now);
    save_index(dir, &index);
}

struct DiskEntry {
    stem: String,
    path: PathBuf,
    size: u64,
    last: i64,
}

fn disk_entries(dir: &Path) -> Vec<DiskEntry> {
    let index = load_index(dir);
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if let Some(stem) = stem_of_file_name(&name) {
                let path = e.path();
                let size = file_size(&path);
                let last = index.get(&stem).copied().unwrap_or_else(|| {
                    std::fs::metadata(&path)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0)
                });
                out.push(DiskEntry {
                    stem,
                    path,
                    size,
                    last,
                });
            }
        }
    }
    out
}

pub fn disk_total(dir: &Path) -> u64 {
    disk_entries(dir).iter().map(|e| e.size).sum()
}

/// Evict least-recently-played files until the cache fits `limit`.
/// `protected` stems (currently playing / just stored) are never
/// evicted. Returns bytes freed.
pub fn enforce_disk_limit(dir: &Path, limit: u64, protected: &[&str]) -> u64 {
    let mut entries = disk_entries(dir);
    let mut total: u64 = entries.iter().map(|e| e.size).sum();
    if total <= limit {
        return 0;
    }
    entries.sort_by_key(|e| e.last);
    let mut freed = 0u64;
    let mut index = load_index(dir);
    for e in &entries {
        if total <= limit {
            break;
        }
        if protected.contains(&e.stem.as_str()) {
            continue;
        }
        if std::fs::remove_file(&e.path).is_ok() {
            total = total.saturating_sub(e.size);
            freed += e.size;
            index.remove(&e.stem);
        }
    }
    save_index(dir, &index);
    freed
}

/// Delete every cache file except `keep` (the file currently playing,
/// which may be locked/open). Per-file errors are skipped and counted.
/// Returns (bytes freed, files remaining).
pub fn clear_disk(dir: &Path, keep: Option<&Path>) -> (u64, usize) {
    let mut freed = 0u64;
    let mut remaining = 0usize;
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let path = e.path();
            if !path.is_file() {
                continue;
            }
            if Some(path.as_path()) == keep {
                remaining += 1;
                continue;
            }
            let size = file_size(&path);
            match std::fs::remove_file(&path) {
                Ok(()) => freed += size,
                Err(_) => remaining += 1,
            }
        }
    }
    (freed, remaining)
}

// ------------------------------------------------------------ RAM cache

struct RamEntry {
    bytes: Arc<Vec<u8>>,
    seq: u64,
}

/// In-memory song cache with the same limit + LRU rules as disk mode.
/// Lives only in this process; closing the app discards it.
pub struct RamCache {
    entries: HashMap<String, RamEntry>,
    total: u64,
    limit: u64,
    seq: u64,
}

impl RamCache {
    pub fn new(limit: u64) -> RamCache {
        RamCache {
            entries: HashMap::new(),
            total: 0,
            limit,
            seq: 0,
        }
    }

    pub fn get(&mut self, stem: &str) -> Option<Arc<Vec<u8>>> {
        self.seq += 1;
        let seq = self.seq;
        self.entries.get_mut(stem).map(|e| {
            e.seq = seq;
            e.bytes.clone()
        })
    }

    pub fn contains(&self, stem: &str) -> bool {
        self.entries.contains_key(stem)
    }

    /// Drop one entry (stale prefetched song after a queue/quality
    /// change, or a local file Media Foundation refused). Returns
    /// bytes freed.
    pub fn remove(&mut self, stem: &str) -> u64 {
        match self.entries.remove(stem) {
            Some(e) => {
                let size = e.bytes.len() as u64;
                self.total = self.total.saturating_sub(size);
                size
            }
            None => 0,
        }
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Insert, evicting least-recently-played entries (never
    /// `protected`, never the new entry) until within the limit.
    /// Returns false when the song alone exceeds the limit.
    pub fn insert(&mut self, stem: &str, bytes: Vec<u8>, protected: Option<&str>) -> bool {
        self.insert_arc(stem, Arc::new(bytes), protected)
    }

    pub fn insert_arc(
        &mut self,
        stem: &str,
        bytes: Arc<Vec<u8>>,
        protected: Option<&str>,
    ) -> bool {
        let size = bytes.len() as u64;
        if size > self.limit || size < MIN_CACHE_BYTES {
            return false;
        }
        if let Some(old) = self.entries.remove(stem) {
            self.total = self.total.saturating_sub(old.bytes.len() as u64);
        }
        self.seq += 1;
        let seq = self.seq;
        self.entries.insert(stem.to_string(), RamEntry { bytes, seq });
        self.total += size;
        self.evict(protected, Some(stem));
        true
    }

    pub fn set_limit(&mut self, limit: u64, protected: Option<&str>) {
        self.limit = limit;
        self.evict(protected, None);
    }

    fn evict(&mut self, protected: Option<&str>, keep: Option<&str>) {
        while self.total > self.limit {
            let victim = self
                .entries
                .iter()
                .filter(|(stem, _)| Some(stem.as_str()) != protected && Some(stem.as_str()) != keep)
                .min_by_key(|(_, e)| e.seq)
                .map(|(stem, _)| stem.clone());
            let Some(victim) = victim else { break };
            if let Some(e) = self.entries.remove(&victim) {
                self.total = self.total.saturating_sub(e.bytes.len() as u64);
            }
        }
    }

    /// Empty the cache; returns bytes freed.
    pub fn clear(&mut self) -> u64 {
        let freed = self.total;
        self.entries.clear();
        self.total = 0;
        freed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lightmusic-cache-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_song(dir: &Path, stem: &str, size: usize) -> PathBuf {
        let p = dir.join(format!("{stem}.m4a"));
        std::fs::write(&p, vec![7u8; size]).unwrap();
        p
    }

    #[test]
    fn key_includes_quality() {
        assert_eq!(key_stem("abc-DEF_123", Quality::Low), "abc-DEF_123_low");
        assert_eq!(key_stem("abc", Quality::High), "abc_high");
        assert_ne!(
            key_stem("abc", Quality::Low),
            key_stem("abc", Quality::High)
        );
        assert_eq!(key_stem("a/b c", Quality::Medium), "a_b_c_medium");
    }

    #[test]
    fn settings_config_roundtrip_and_defaults() {
        for mode in [CacheMode::Storage] {
            for limit in [
                CacheLimit::Mb500,
                CacheLimit::Gb1,
                CacheLimit::Gb2,
                CacheLimit::Gb5,
            ] {
                let s = Settings {
                    quality: Quality::Medium,
                    cache_mode: mode,
                    cache_limit: limit,
                    theme: Theme::Dark,
                    discord_rpc: false,
                    shuffle: true,
                    repeat: RepeatMode::All,
                };
                assert_eq!(Settings::from_config(&s.to_config()), s);
            }
        }
        // Old config (quality only) keeps defaults: Penyimpanan + 1 GB.
        let s = Settings::from_config("quality=low\n");
        assert_eq!(s.quality, Quality::Low);
        assert_eq!(s.cache_mode, CacheMode::Storage);
        assert_eq!(s.cache_limit, CacheLimit::Gb1);
        assert_eq!(s.theme, Theme::Device);
        assert_eq!(Settings::from_config(""), Settings::default());
        // Old cache_mode=ram migrates to Storage, limit kept.
        let migrated = Settings::from_config("cache_mode=ram\ncache_limit_mb=500\n");
        assert_eq!(migrated.cache_mode, CacheMode::Storage);
        assert_eq!(migrated.cache_limit, CacheLimit::Mb500);
        assert!(migrated.to_config().contains("cache_mode=storage"));
        assert_eq!(
            Settings::from_config("theme=dark\n").theme,
            Theme::Dark
        );
        assert_eq!(
            Settings::from_config("theme=aneh\n").theme,
            Theme::Device
        );
        // Discord Rich Presence: on by default, explicit off wins.
        assert!(Settings::default().discord_rpc);
        assert!(Settings::from_config("quality=low\n").discord_rpc);
        assert!(!Settings::from_config("discord_rpc=off\n").discord_rpc);
        assert!(Settings::from_config("discord_rpc=on\n").discord_rpc);
        // Shuffle/repeat: off by default, persisted when set.
        assert!(!Settings::default().shuffle);
        assert_eq!(Settings::default().repeat, RepeatMode::Off);
        let s = Settings::from_config("shuffle=on\nrepeat=one\n");
        assert!(s.shuffle);
        assert_eq!(s.repeat, RepeatMode::One);
        assert_eq!(Settings::from_config(&s.to_config()), s);
    }

    #[test]
    fn part_files_are_not_cache_hits() {
        let dir = temp_dir("part");
        std::fs::write(dir.join("song_high.m4a.part"), vec![1u8; 100_000]).unwrap();
        std::fs::write(dir.join("song_high.tmp.m4a"), vec![1u8; 100_000]).unwrap();
        assert!(find_cached(&dir, "song_high").is_none());
        assert_eq!(stem_of_file_name("song_high.m4a.part"), None);
        assert_eq!(stem_of_file_name("index.txt"), None);
        // Too-small finished file is not trusted either.
        write_song(&dir, "tiny_high", 100);
        assert!(find_cached(&dir, "tiny_high").is_none());
        let p = write_song(&dir, "song_high", 100_000);
        assert_eq!(find_cached(&dir, "song_high"), Some(p));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_lru_eviction_respects_limit_and_protected() {
        let dir = temp_dir("lru");
        write_song(&dir, "old_high", 300_000);
        write_song(&dir, "mid_high", 300_000);
        write_song(&dir, "new_high", 300_000);
        touch(&dir, "old_high", 100);
        touch(&dir, "mid_high", 200);
        touch(&dir, "new_high", 300);
        // Limit 650k: oldest evicted, rest fits.
        let freed = enforce_disk_limit(&dir, 650_000, &[]);
        assert_eq!(freed, 300_000);
        assert!(find_cached(&dir, "old_high").is_none());
        assert!(find_cached(&dir, "mid_high").is_some());
        // Protected (playing) song survives even when it is oldest.
        touch(&dir, "mid_high", 50);
        let freed = enforce_disk_limit(&dir, 350_000, &["mid_high"]);
        assert_eq!(freed, 300_000);
        assert!(find_cached(&dir, "mid_high").is_some());
        assert!(find_cached(&dir, "new_high").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_disk_keeps_playing_file() {
        let dir = temp_dir("clear");
        let playing = write_song(&dir, "play_high", 100_000);
        write_song(&dir, "other_high", 100_000);
        std::fs::write(dir.join("x_high.m4a.part"), vec![1u8; 50_000]).unwrap();
        let (freed, remaining) = clear_disk(&dir, Some(&playing));
        assert_eq!(freed, 150_000);
        assert_eq!(remaining, 1);
        assert!(playing.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ram_cache_lru_limit_and_clear() {
        let mut ram = RamCache::new(650_000);
        assert!(ram.insert("a_high", vec![1u8; 300_000], None));
        assert!(ram.insert("b_high", vec![1u8; 300_000], None));
        // Touch a so b becomes least-recently-played.
        assert!(ram.get("a_high").is_some());
        assert!(ram.insert("c_high", vec![1u8; 300_000], None));
        assert!(ram.contains("a_high"));
        assert!(!ram.contains("b_high"));
        assert!(ram.contains("c_high"));
        assert!(ram.total() <= 650_000);
        // Oversized single song is not stored.
        assert!(!ram.insert("big_high", vec![1u8; 700_000], None));
        // Protected entry survives a limit shrink.
        ram.set_limit(350_000, Some("a_high"));
        assert!(ram.contains("a_high"));
        assert!(!ram.contains("c_high"));
        assert_eq!(ram.clear(), 300_000);
        assert_eq!(ram.total(), 0);
    }
}
