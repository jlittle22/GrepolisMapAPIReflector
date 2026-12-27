use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use bytes::Bytes;
use flate2::{read::GzDecoder, write::GzEncoder, Compression};
use sha2::{Digest, Sha256};
use tokio::{fs, sync::RwLock};

pub const ISLANDS_FILE: &str = "islands.txt";
/// islands.txt is archived at most daily, so it doesn't define timeline points; each point
/// uses whichever islands copy is closest instead.
pub const TIMELINE_FILES: [&str; 3] = ["players.txt", "alliances.txt", "towns.txt"];
pub const ALL_DATAFILES: [&str; 4] = [
    "players.txt",
    "alliances.txt",
    "towns.txt",
    "islands.txt",
];
/// Only the islands' town-count column changes between regenerations.
const ISLANDS_MIN_INTERVAL_SECS: u64 = 24 * 60 * 60;
/// Players, alliances and towns are archived at most once per UTC slot of this length
/// (00:00, 06:00, 12:00, 18:00), and the timeline has at most one point per slot.
pub const SNAPSHOT_SLOT_SECS: u64 = 6 * 60 * 60;
const LISTING_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// upstream `Last-Modified`, in unix seconds
    pub lm: u64,
    pub hash: String,
    pub bytes: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    Stored,
    Duplicate,
    Throttled,
}

/// Every distinct version of every data file, stored as
/// `{dir}/{server}/{file}/{lm}-{hash}.txt.gz`.
pub struct Archive {
    dir: PathBuf,
    listing_ttl: Duration,
    listings: RwLock<HashMap<(String, String), (Instant, Vec<Version>)>>,
    worlds_cache: RwLock<Option<(Instant, Vec<String>)>>,
}

impl Archive {
    #[allow(dead_code)]
    pub fn new(dir: PathBuf) -> Self {
        Self::with_listing_ttl(dir, LISTING_TTL)
    }

    pub fn with_listing_ttl(dir: PathBuf, listing_ttl: Duration) -> Self {
        Self {
            dir,
            listing_ttl,
            listings: RwLock::new(HashMap::new()),
            worlds_cache: RwLock::new(None),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.dir
    }

    fn file_dir(&self, server: &str, file: &str) -> PathBuf {
        self.dir.join(server).join(file)
    }

    /// Lists archived world directories (lowercase `^[a-z]{2}\d{1,3}$`), cached for `listing_ttl`.
    pub async fn list_worlds(&self) -> Vec<String> {
        if let Some((listed_at, worlds)) = self.worlds_cache.read().await.as_ref() {
            if listed_at.elapsed() < self.listing_ttl {
                return worlds.clone();
            }
        }
        let mut worlds = Vec::new();
        if let Ok(mut entries) = fs::read_dir(&self.dir).await {
            while let Ok(Some(entry)) = entries.next_entry().await {
                let Ok(file_type) = entry.file_type().await else {
                    continue;
                };
                if !file_type.is_dir() {
                    continue;
                }
                if let Some(name) = entry.file_name().to_str() {
                    if is_world_dir_name(name) {
                        worlds.push(name.to_owned());
                    }
                }
            }
        }
        worlds.sort_unstable();
        *self.worlds_cache.write().await = Some((Instant::now(), worlds.clone()));
        worlds
    }

    /// Drops cached directory listings for one server (and the world directory index).
    pub async fn invalidate_server(&self, server: &str) {
        self.listings.write().await.retain(|(srv, _), _| srv != server);
        *self.worlds_cache.write().await = None;
    }

    /// All versions of a file, oldest first. Listings are cached briefly because the
    /// directory is a Cloud Storage FUSE mount, where listing is slow.
    pub async fn versions(&self, server: &str, file: &str) -> Vec<Version> {
        let key = (server.to_owned(), file.to_owned());
        if let Some((listed_at, versions)) = self.listings.read().await.get(&key) {
            if listed_at.elapsed() < self.listing_ttl {
                return versions.clone();
            }
        }
        let versions = list_versions(&self.file_dir(server, file)).await;
        self.listings
            .write()
            .await
            .insert(key, (Instant::now(), versions.clone()));
        versions
    }

    pub async fn record(
        &self,
        server: &str,
        file: &str,
        lm: u64,
        data: &[u8],
    ) -> std::io::Result<RecordOutcome> {
        let hash = canonical_hash(data);
        let existing = self.versions(server, file).await;
        if existing.iter().any(|v| v.hash == hash) {
            return Ok(RecordOutcome::Duplicate);
        }
        let throttled = existing.last().is_some_and(|newest| {
            if file == ISLANDS_FILE {
                lm.saturating_sub(newest.lm) < ISLANDS_MIN_INTERVAL_SECS
            } else {
                // also rejects a copy older than the newest, e.g. from a lagging node
                slot(lm) <= slot(newest.lm)
            }
        });
        if throttled {
            return Ok(RecordOutcome::Throttled);
        }

        let dir = self.file_dir(server, file);
        fs::create_dir_all(&dir).await?;
        let name = format!("{lm}-{hash}.txt.gz");
        let path = dir.join(&name);
        // Write under a name `list_versions` ignores, so a half-written object is never read.
        let tmp = dir.join(format!(".{name}.tmp"));
        let gz = gzip(data)?;
        let bytes = gz.len() as u64;
        fs::write(&tmp, &gz).await?;
        fs::rename(&tmp, &path).await?;

        let mut updated = existing;
        updated.push(Version {
            lm,
            hash,
            bytes,
            path,
        });
        self.listings.write().await.insert(
            (server.to_owned(), file.to_owned()),
            (Instant::now(), normalize(updated)),
        );
        *self.worlds_cache.write().await = None;
        Ok(RecordOutcome::Stored)
    }

    pub async fn newest(&self, server: &str, file: &str) -> Option<Version> {
        self.versions(server, file).await.pop()
    }

    pub async fn at(&self, server: &str, file: &str, t: u64) -> Option<Version> {
        resolve_at(&self.versions(server, file).await, file, t).cloned()
    }

    pub async fn read_gz(&self, version: &Version) -> std::io::Result<Vec<u8>> {
        fs::read(&version.path).await
    }

    pub async fn read_plain(&self, version: &Version) -> std::io::Result<Bytes> {
        let gz = self.read_gz(version).await?;
        let mut plain = Vec::new();
        GzDecoder::new(gz.as_slice()).read_to_end(&mut plain)?;
        Ok(Bytes::from(plain))
    }

    pub async fn timeline(&self, server: &str) -> Vec<u64> {
        let mut per_file = Vec::with_capacity(TIMELINE_FILES.len());
        for file in TIMELINE_FILES {
            per_file.push(self.versions(server, file).await);
        }
        let has_islands = !self.versions(server, ISLANDS_FILE).await.is_empty();
        timeline_points(&per_file, has_islands)
    }
}

/// SHA-256 over the rows in sorted order: the upstream nodes serve the same rows in
/// different orders, which must not count as a new version.
pub fn canonical_hash(data: &[u8]) -> String {
    let mut rows: Vec<&[u8]> = data
        .split(|&b| b == b'\n')
        .map(|row| row.strip_suffix(b"\r").unwrap_or(row))
        .filter(|row| !row.is_empty())
        .collect();
    rows.sort_unstable();
    let mut hasher = Sha256::new();
    for row in rows {
        hasher.update(row);
        hasher.update(b"\n");
    }
    hasher.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn gzip(data: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data)?;
    encoder.finish()
}

fn parse_name(name: &str) -> Option<(u64, String)> {
    let (lm, hash) = name.strip_suffix(".txt.gz")?.split_once('-')?;
    if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((lm.parse().ok()?, hash.to_owned()))
}

async fn list_versions(dir: &Path) -> Vec<Version> {
    let mut versions = Vec::new();
    let Ok(mut entries) = fs::read_dir(dir).await else {
        return versions;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Some((lm, hash)) = entry.file_name().to_str().and_then(parse_name) {
            let bytes = entry.metadata().await.map_or(0, |meta| meta.len());
            versions.push(Version {
                lm,
                hash,
                bytes,
                path: entry.path(),
            });
        }
    }
    normalize(versions)
}

fn is_world_dir_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 3 || bytes.len() > 5 {
        return false;
    }
    bytes[0].is_ascii_lowercase()
        && bytes[1].is_ascii_lowercase()
        && bytes[2..].iter().all(u8::is_ascii_digit)
}

/// Sort oldest first and collapse same-content versions (e.g. from two instances racing, or
/// the same data served by two nodes) into the earliest one.
fn normalize(mut versions: Vec<Version>) -> Vec<Version> {
    versions.sort_by(|a, b| a.lm.cmp(&b.lm).then_with(|| a.hash.cmp(&b.hash)));
    let mut seen = HashSet::new();
    versions.retain(|v| seen.insert(v.hash.clone()));
    versions
}

pub fn resolve_at<'a>(versions: &'a [Version], file: &str, t: u64) -> Option<&'a Version> {
    let at_or_before = versions.iter().rev().find(|v| v.lm <= t);
    if file == ISLANDS_FILE {
        at_or_before.or_else(|| versions.first())
    } else {
        at_or_before
    }
}

pub fn slot(lm: u64) -> u64 {
    lm / SNAPSHOT_SLOT_SECS
}

/// One point per slot, stamped with the newest version in it. The files in a slot can come
/// from different upstream nodes, up to an hour apart, and older archives hold hourly
/// versions; stamping with the newest makes the point use each file's latest copy.
pub fn timeline_points(per_file: &[Vec<Version>], has_islands: bool) -> Vec<u64> {
    if !has_islands {
        return Vec::new();
    }
    let mut lms: Vec<u64> = per_file.iter().flatten().map(|v| v.lm).collect();
    lms.sort_unstable();

    let mut points: Vec<u64> = Vec::new();
    for lm in lms {
        match points.last_mut() {
            Some(last) if slot(*last) == slot(lm) => *last = lm,
            _ => points.push(lm),
        }
    }
    points.retain(|&p| per_file.iter().all(|versions| versions.iter().any(|v| v.lm <= p)));
    points
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(lm: u64, hash: &str) -> Version {
        Version {
            lm,
            hash: hash.to_owned(),
            bytes: 0,
            path: PathBuf::new(),
        }
    }

    // 2026-09-11 05:13:01 / 05:13:02 / 05:22:01 UTC, as served by the two us145 nodes
    const T0513_01: u64 = 1_789_103_581;
    const T0513_02: u64 = 1_789_103_582;
    const T0522_01: u64 = 1_789_104_121;

    #[test]
    fn hash_ignores_row_order() {
        assert_eq!(
            canonical_hash(b"1873947,TomOmbre,202,330,304,1\n848978981,Ramon,,441,302,1\n"),
            canonical_hash(b"848978981,Ramon,,441,302,1\n1873947,TomOmbre,202,330,304,1")
        );
    }

    #[test]
    fn hash_detects_changed_row() {
        assert_ne!(
            canonical_hash(b"1330,848965218,55.The+Run,596,506,0,8631\n"),
            canonical_hash(b"1330,848965218,55.The+Run,596,506,0,8665\n")
        );
    }

    #[test]
    fn parses_only_well_formed_names() {
        assert_eq!(
            parse_name("1789103581-0123456789abcdef.txt.gz"),
            Some((T0513_01, "0123456789abcdef".to_owned()))
        );
        assert_eq!(parse_name(".1789103581-0123456789abcdef.txt.gz.tmp"), None);
        assert_eq!(parse_name("1789103581-short.txt.gz"), None);
        assert_eq!(parse_name("notanumber-0123456789abcdef.txt.gz"), None);
    }

    #[test]
    fn normalize_keeps_earliest_of_duplicate_content() {
        let versions = normalize(vec![v(T0522_01, "aa"), v(T0513_01, "aa"), v(T0513_02, "bb")]);
        assert_eq!(versions, vec![v(T0513_01, "aa"), v(T0513_02, "bb")]);
    }

    const SLOT: u64 = SNAPSHOT_SLOT_SECS;

    #[test]
    fn timeline_has_one_point_per_slot_at_its_newest_version() {
        // the first slot holds hourly versions from before the slot throttle
        let players = vec![v(T0513_01, "p1"), v(T0513_01 + SLOT, "p2")];
        let alliances = vec![v(T0513_01, "a1"), v(T0522_01 + SLOT, "a2")];
        let towns = vec![v(T0513_02, "t1"), v(T0522_01, "t2")];
        assert_eq!(
            timeline_points(&[players, alliances, towns], true),
            vec![T0522_01, T0522_01 + SLOT]
        );
    }

    #[test]
    fn timeline_needs_every_file_and_islands() {
        let players = vec![v(T0522_01 + SLOT, "p1")];
        let alliances = vec![v(T0513_01, "a1")];
        let towns = vec![v(T0513_02, "t1"), v(T0513_02 + SLOT, "t2")];
        let per_file = [players, alliances, towns];
        assert_eq!(timeline_points(&per_file, true), vec![T0522_01 + SLOT]);
        assert!(timeline_points(&per_file, false).is_empty());
    }

    #[test]
    fn at_resolves_newest_version_not_after_t() {
        let towns = vec![v(T0513_02, "t1"), v(T0522_01, "t2")];
        assert_eq!(resolve_at(&towns, "towns.txt", T0522_01 - 1).unwrap().hash, "t1");
        assert_eq!(resolve_at(&towns, "towns.txt", T0522_01).unwrap().hash, "t2");
        assert_eq!(resolve_at(&towns, "towns.txt", T0513_01), None);
        let islands = vec![v(T0522_01, "i1")];
        assert_eq!(resolve_at(&islands, ISLANDS_FILE, T0513_01).unwrap().hash, "i1");
    }

    #[tokio::test]
    async fn record_dedupes_throttles_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("reflector-archive-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let archive = Archive::new(dir.clone());

        let first = b"1,a,0\n2,b,0\n";
        let reordered = b"2,b,0\n1,a,0\n";
        let changed = b"1,a,0\n2,b,5\n";
        assert_eq!(archive.record("us145", "towns.txt", T0513_02, first).await.unwrap(), RecordOutcome::Stored);
        assert_eq!(archive.record("us145", "towns.txt", T0522_01, reordered).await.unwrap(), RecordOutcome::Duplicate);
        assert_eq!(archive.record("us145", "towns.txt", T0522_01, changed).await.unwrap(), RecordOutcome::Throttled);
        let next_slot = T0513_02 + SLOT;
        assert_eq!(archive.record("us145", "towns.txt", next_slot, changed).await.unwrap(), RecordOutcome::Stored);
        assert_eq!(archive.record("us145", "towns.txt", T0522_01, b"from a lagging node\n").await.unwrap(), RecordOutcome::Throttled);

        let newest = archive.newest("us145", "towns.txt").await.unwrap();
        assert_eq!(newest.lm, next_slot);
        assert_eq!(archive.read_plain(&newest).await.unwrap().as_ref(), changed);
        let older = archive.at("us145", "towns.txt", next_slot - 1).await.unwrap();
        assert_eq!(archive.read_plain(&older).await.unwrap().as_ref(), first);

        let day = ISLANDS_MIN_INTERVAL_SECS;
        assert_eq!(archive.record("us145", ISLANDS_FILE, T0513_02, b"1,0,18,1,20,iron,wood\n").await.unwrap(), RecordOutcome::Stored);
        assert_eq!(archive.record("us145", ISLANDS_FILE, T0513_02 + 3600, b"1,0,18,1,19,iron,wood\n").await.unwrap(), RecordOutcome::Throttled);
        assert_eq!(archive.record("us145", ISLANDS_FILE, T0513_02 + day, b"1,0,18,1,19,iron,wood\n").await.unwrap(), RecordOutcome::Stored);

        // a fresh Archive (e.g. another instance) sees the same versions on disk
        let other = Archive::new(dir.clone());
        assert_eq!(other.versions("us145", "towns.txt").await.len(), 2);
        assert_eq!(other.versions("us145", ISLANDS_FILE).await.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn listing_ttl_override_picks_up_external_versions() {
        let dir = std::env::temp_dir().join(format!("reflector-archive-ttl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let reader = Archive::with_listing_ttl(dir.clone(), Duration::from_millis(20));
        let writer = Archive::new(dir.clone());

        assert!(reader.versions("us145", "towns.txt").await.is_empty());
        writer
            .record("us145", "towns.txt", T0513_02, b"1,a,0\n")
            .await
            .unwrap();
        // Still cached while under 20ms TTL, then refreshes once TTL elapses.
        tokio::time::sleep(Duration::from_millis(35)).await;
        assert_eq!(reader.versions("us145", "towns.txt").await.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
