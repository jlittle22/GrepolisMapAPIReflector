use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::time::Instant;

use bytes::Bytes;
use flate2::read::GzDecoder;
use serde::Serialize;
use tokio::sync::{RwLock, Semaphore};

use crate::archive::{Archive, Version, ISLANDS_FILE};

const MAX_SCANNED_SNAPSHOTS: usize = 160;
const MAX_CACHE_ENTRIES: usize = 256;
const MAX_CONCURRENT_SCANS: usize = 4;
const MAX_ISLAND_EVENTS: usize = 60;
const MAX_TOP_ALLIANCES: usize = 6;
const DAYS_7_SECS: u64 = 7 * 24 * 60 * 60;
const DAYS_30_SECS: u64 = 30 * 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntityKind {
    Town,
    Island,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HistoryRange {
    Days7,
    Days30,
    All,
}

impl HistoryRange {
    pub fn parse(raw: Option<&str>) -> Option<Self> {
        match raw.map(str::trim) {
            None | Some("") | Some("7d") => Some(Self::Days7),
            Some("30d") => Some(Self::Days30),
            Some("all") => Some(Self::All),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::All => "all",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    server: String,
    kind: EntityKind,
    id: u32,
    range: HistoryRange,
    newest_ts: u64,
}

struct CachedPayload {
    bytes: Bytes,
    last_used: Instant,
}

pub struct EntityHistoryResult {
    pub bytes: Bytes,
    pub cacheable: bool,
}

pub struct EntityHistoryCache {
    entries: RwLock<HashMap<CacheKey, CachedPayload>>,
    scan_permits: Semaphore,
}

impl EntityHistoryCache {
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            scan_permits: Semaphore::new(MAX_CONCURRENT_SCANS),
        }
    }

    async fn get(&self, key: &CacheKey) -> Option<Bytes> {
        let mut map = self.entries.write().await;
        if let Some(entry) = map.get_mut(key) {
            entry.last_used = Instant::now();
            return Some(entry.bytes.clone());
        }
        None
    }

    async fn insert(&self, key: CacheKey, bytes: Bytes) {
        let mut map = self.entries.write().await;
        if map.len() >= MAX_CACHE_ENTRIES && !map.contains_key(&key) {
            if let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest_key);
            }
        }
        map.insert(
            key,
            CachedPayload {
                bytes,
                last_used: Instant::now(),
            },
        );
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TownHistoryPoint {
    pub ts: u64,
    pub points: u32,
    pub player_id: Option<u32>,
    pub player_name: Option<String>,
    pub alliance_id: Option<u32>,
    pub alliance_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TownHistoryEvent {
    pub ts: u64,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub from_player_name: Option<String>,
    pub to_player_name: Option<String>,
    pub from_alliance_name: Option<String>,
    pub to_alliance_name: Option<String>,
    pub points: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TownHistoryResponse {
    pub server: String,
    pub kind: &'static str,
    pub id: u32,
    pub range: &'static str,
    pub archive_enabled: bool,
    pub points: Vec<TownHistoryPoint>,
    pub events: Vec<TownHistoryEvent>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IslandAllianceSummary {
    pub alliance_id: Option<u32>,
    pub alliance_name: Option<String>,
    pub towns: usize,
    pub points: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IslandHistoryPoint {
    pub ts: u64,
    pub town_count: usize,
    pub ghost_count: usize,
    pub total_points: u64,
    pub top_alliances: Vec<IslandAllianceSummary>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IslandHistoryEvent {
    pub ts: u64,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub town_id: u32,
    pub town_name: String,
    pub from_player_name: Option<String>,
    pub to_player_name: Option<String>,
    pub from_alliance_name: Option<String>,
    pub to_alliance_name: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IslandHistoryResponse {
    pub server: String,
    pub kind: &'static str,
    pub id: u32,
    pub range: &'static str,
    pub archive_enabled: bool,
    pub points: Vec<IslandHistoryPoint>,
    pub events: Vec<IslandHistoryEvent>,
}

#[derive(Debug, Clone)]
struct RawTownRow {
    town_id: u32,
    player_id: Option<u32>,
    name: String,
    points: u32,
}

#[derive(Debug, Clone)]
struct RawPlayerMeta {
    name: String,
    alliance_id: Option<u32>,
}

pub fn empty_response_bytes(
    server: &str,
    kind: EntityKind,
    id: u32,
    range: HistoryRange,
    archive_enabled: bool,
) -> Bytes {
    match kind {
        EntityKind::Town => {
            let body = TownHistoryResponse {
                server: server.to_owned(),
                kind: "town",
                id,
                range: range.as_str(),
                archive_enabled,
                points: Vec::new(),
                events: Vec::new(),
            };
            Bytes::from(serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec()))
        }
        EntityKind::Island => {
            let body = IslandHistoryResponse {
                server: server.to_owned(),
                kind: "island",
                id,
                range: range.as_str(),
                archive_enabled,
                points: Vec::new(),
                events: Vec::new(),
            };
            Bytes::from(serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec()))
        }
    }
}

/// Filters a sorted (oldest-first) timeline by `range` and uniformly caps to
/// `MAX_SCANNED_SNAPSHOTS` while preserving both the earliest and newest timestamps.
pub fn select_timestamps(timeline: &[u64], range: HistoryRange) -> Vec<u64> {
    let Some(&newest) = timeline.last() else {
        return Vec::new();
    };
    let filtered: Vec<u64> = match range {
        HistoryRange::Days7 => {
            let cutoff = newest.saturating_sub(DAYS_7_SECS);
            timeline.iter().copied().filter(|&ts| ts >= cutoff).collect()
        }
        HistoryRange::Days30 => {
            let cutoff = newest.saturating_sub(DAYS_30_SECS);
            timeline.iter().copied().filter(|&ts| ts >= cutoff).collect()
        }
        HistoryRange::All => timeline.to_vec(),
    };
    if filtered.len() <= MAX_SCANNED_SNAPSHOTS {
        return filtered;
    }
    let last_idx = filtered.len() - 1;
    let step_denom = MAX_SCANNED_SNAPSHOTS - 1;
    let mut sampled = Vec::with_capacity(MAX_SCANNED_SNAPSHOTS);
    for i in 0..MAX_SCANNED_SNAPSHOTS {
        let idx = (i * last_idx) / step_denom;
        let ts = filtered[idx];
        if sampled.last().copied() != Some(ts) {
            sampled.push(ts);
        }
    }
    sampled
}

/// Decodes Grepolis URL-encoded CSV names (`+` as space, `%XX` hex bytes -> UTF-8).
pub fn decode_grepolis_name(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn trim_line(line: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = line.len();
    while s < e && line[s] <= b' ' {
        s += 1;
    }
    while e > s && line[e - 1] <= b' ' {
        e -= 1;
    }
    &line[s..e]
}

fn parse_u32_bytes(slice: &[u8]) -> Option<u32> {
    std::str::from_utf8(slice).ok()?.trim().parse::<u32>().ok()
}

fn parse_i32_bytes(slice: &[u8]) -> Option<i32> {
    std::str::from_utf8(slice).ok()?.trim().parse::<i32>().ok()
}

fn parse_town_row(line: &[u8]) -> Option<RawTownRow> {
    // Format: id,player_id,name,island_x,island_y,slot_number,points
    let mut cols = line.splitn(7, |&b| b == b',');
    let town_id = parse_u32_bytes(cols.next()?)?;
    let player_raw = cols.next()?;
    let player_id = if player_raw.is_empty() {
        None
    } else {
        parse_u32_bytes(player_raw)
    };
    let name_raw = std::str::from_utf8(cols.next()?).ok()?;
    let _x = cols.next()?;
    let _y = cols.next()?;
    let _slot = cols.next()?;
    let points_col = cols.next()?;
    let points_slice = points_col.split(|&b| b == b',').next()?;
    let points = parse_u32_bytes(points_slice)?;
    Some(RawTownRow {
        town_id,
        player_id,
        name: decode_grepolis_name(name_raw),
        points,
    })
}

/// Streams lines from a `.txt.gz` archive file without allocating the full decompressed file
/// in memory. Stops early when `on_line` returns `false`.
fn for_each_gz_line<F>(path: &Path, mut on_line: F) -> std::io::Result<()>
where
    F: FnMut(&[u8]) -> bool,
{
    let file = File::open(path)?;
    let mut reader = BufReader::new(GzDecoder::new(file));
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let line = trim_line(&buf);
        if line.is_empty() {
            continue;
        }
        if !on_line(line) {
            break;
        }
    }
    Ok(())
}

fn scan_single_town_file(path: &Path, town_prefix: &[u8]) -> std::io::Result<Option<RawTownRow>> {
    let mut found = None;
    for_each_gz_line(path, |line| {
        if line.starts_with(town_prefix) {
            found = parse_town_row(line);
            return false;
        }
        true
    })?;
    Ok(found)
}

fn scan_island_coords_file(path: &Path, island_prefix: &[u8]) -> std::io::Result<Option<(i32, i32)>> {
    // Format: id,x,y,island_type,available_towns,resource_plus,resource_minus
    let mut found = None;
    for_each_gz_line(path, |line| {
        if line.starts_with(island_prefix) {
            let mut cols = line.splitn(4, |&b| b == b',');
            if let (Some(_id), Some(x_b), Some(y_b)) = (cols.next(), cols.next(), cols.next()) {
                if let (Some(x), Some(y)) = (parse_i32_bytes(x_b), parse_i32_bytes(y_b)) {
                    found = Some((x, y));
                }
            }
            return false;
        }
        true
    })?;
    Ok(found)
}

fn scan_island_towns_file(
    path: &Path,
    x_bytes: &[u8],
    y_bytes: &[u8],
) -> std::io::Result<Vec<RawTownRow>> {
    let mut out = Vec::new();
    for_each_gz_line(path, |line| {
        // Quick column scan: id(0), player(1), name(2), x(3), y(4), slot(5), points(6)
        let mut cols = line.splitn(7, |&b| b == b',');
        let (Some(c0), Some(c1), Some(c2), Some(c3)) =
            (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            return true;
        };
        if c3 != x_bytes {
            return true;
        }
        let (Some(c4), Some(_c5), Some(c6)) = (cols.next(), cols.next(), cols.next()) else {
            return true;
        };
        if c4 != y_bytes {
            return true;
        }
        let Some(town_id) = parse_u32_bytes(c0) else {
            return true;
        };
        let player_id = if c1.is_empty() {
            None
        } else {
            parse_u32_bytes(c1)
        };
        let Ok(name_raw) = std::str::from_utf8(c2) else {
            return true;
        };
        let Some(points) = parse_u32_bytes(c6.split(|&b| b == b',').next().unwrap_or(c6)) else {
            return true;
        };
        out.push(RawTownRow {
            town_id,
            player_id,
            name: decode_grepolis_name(name_raw),
            points,
        });
        true
    })?;
    Ok(out)
}

fn scan_players_subset_file(
    path: &Path,
    needed: &HashSet<u32>,
) -> std::io::Result<HashMap<u32, RawPlayerMeta>> {
    // Format: id,name,alliance_id,points,rank,towns
    let mut map = HashMap::with_capacity(needed.len());
    if needed.is_empty() {
        return Ok(map);
    }
    for_each_gz_line(path, |line| {
        let mut cols = line.splitn(4, |&b| b == b',');
        let Some(id_bytes) = cols.next() else {
            return true;
        };
        let Some(id) = parse_u32_bytes(id_bytes) else {
            return true;
        };
        if !needed.contains(&id) {
            return true;
        }
        let Some(name_bytes) = cols.next() else {
            return true;
        };
        let Ok(name_raw) = std::str::from_utf8(name_bytes) else {
            return true;
        };
        let alliance_raw = cols.next().unwrap_or(b"");
        let alliance_id = if alliance_raw.is_empty() {
            None
        } else {
            parse_u32_bytes(alliance_raw)
        };
        map.insert(
            id,
            RawPlayerMeta {
                name: decode_grepolis_name(name_raw),
                alliance_id,
            },
        );
        map.len() < needed.len()
    })?;
    Ok(map)
}

fn scan_alliances_subset_file(
    path: &Path,
    needed: &HashSet<u32>,
) -> std::io::Result<HashMap<u32, String>> {
    // Format: id,name,points,towns,members,rank
    let mut map = HashMap::with_capacity(needed.len());
    if needed.is_empty() {
        return Ok(map);
    }
    for_each_gz_line(path, |line| {
        let mut cols = line.splitn(3, |&b| b == b',');
        let Some(id_bytes) = cols.next() else {
            return true;
        };
        let Some(id) = parse_u32_bytes(id_bytes) else {
            return true;
        };
        if !needed.contains(&id) {
            return true;
        }
        let Some(name_bytes) = cols.next() else {
            return true;
        };
        let Ok(name_raw) = std::str::from_utf8(name_bytes) else {
            return true;
        };
        map.insert(id, decode_grepolis_name(name_raw));
        map.len() < needed.len()
    })?;
    Ok(map)
}

fn resolve_version_at<'a>(versions: &'a [Version], t: u64) -> Option<&'a Version> {
    versions.iter().rev().find(|v| v.lm <= t)
}

pub async fn query_entity_history(
    archive: &Archive,
    cache: &EntityHistoryCache,
    server: &str,
    kind: EntityKind,
    id: u32,
    range: HistoryRange,
) -> EntityHistoryResult {
    let timeline = archive.timeline(server).await;
    let Some(&newest_ts) = timeline.last() else {
        return EntityHistoryResult {
            bytes: empty_response_bytes(server, kind, id, range, true),
            cacheable: false,
        };
    };

    let cache_key = CacheKey {
        server: server.to_owned(),
        kind,
        id,
        range,
        newest_ts,
    };
    if let Some(hit) = cache.get(&cache_key).await {
        return EntityHistoryResult {
            bytes: hit,
            cacheable: true,
        };
    }

    let timestamps = select_timestamps(&timeline, range);
    if timestamps.is_empty() {
        return EntityHistoryResult {
            bytes: empty_response_bytes(server, kind, id, range, true),
            cacheable: false,
        };
    }

    // Bound concurrent cold disk/gzip scans so spikes never starve the Tokio runtime or RAM.
    let _permit = cache.scan_permits.acquire().await.ok();
    // Re-check cache in case an in-flight request for the exact same key populated it while waiting.
    if let Some(hit) = cache.get(&cache_key).await {
        return EntityHistoryResult {
            bytes: hit,
            cacheable: true,
        };
    }

    let town_versions = archive.versions(server, "towns.txt").await;
    let player_versions = archive.versions(server, "players.txt").await;
    let alliance_versions = archive.versions(server, "alliances.txt").await;
    let island_versions = if kind == EntityKind::Island {
        archive.versions(server, ISLANDS_FILE).await
    } else {
        Vec::new()
    };

    let server_owned = server.to_owned();
    let result = tokio::task::spawn_blocking(move || match kind {
        EntityKind::Town => build_town_history_blocking(
            &server_owned,
            id,
            range,
            &timestamps,
            &town_versions,
            &player_versions,
            &alliance_versions,
        ),
        EntityKind::Island => build_island_history_blocking(
            &server_owned,
            id,
            range,
            &timestamps,
            &island_versions,
            &town_versions,
            &player_versions,
            &alliance_versions,
        ),
    })
    .await
    .unwrap_or_else(|_| EntityHistoryResult {
        bytes: empty_response_bytes(server, kind, id, range, true),
        cacheable: false,
    });

    if result.cacheable {
        cache.insert(cache_key, result.bytes.clone()).await;
    }
    result
}

#[derive(Clone)]
enum TownSnapshotScan {
    Present(RawTownRow),
    Absent,
    IoError,
}

#[allow(clippy::too_many_arguments)]
fn build_town_history_blocking(
    server: &str,
    town_id: u32,
    range: HistoryRange,
    timestamps: &[u64],
    town_versions: &[Version],
    player_versions: &[Version],
    alliance_versions: &[Version],
) -> EntityHistoryResult {
    let town_prefix = format!("{town_id},").into_bytes();
    let mut had_io_error = false;

    // 1. Scan each unique towns.txt version once for `town_id`
    let mut town_by_path: HashMap<PathBuf, TownSnapshotScan> = HashMap::new();
    let mut per_ts_rows: Vec<(u64, TownSnapshotScan)> = Vec::with_capacity(timestamps.len());
    let mut needed_players_by_path: HashMap<PathBuf, (Version, HashSet<u32>)> = HashMap::new();

    for &ts in timestamps {
        let Some(tv) = resolve_version_at(town_versions, ts) else {
            per_ts_rows.push((ts, TownSnapshotScan::Absent));
            continue;
        };
        let scan = if let Some(cached) = town_by_path.get(&tv.path) {
            cached.clone()
        } else {
            let scanned = match scan_single_town_file(&tv.path, &town_prefix) {
                Ok(Some(row)) => TownSnapshotScan::Present(row),
                Ok(None) => TownSnapshotScan::Absent,
                Err(_) => {
                    had_io_error = true;
                    TownSnapshotScan::IoError
                }
            };
            town_by_path.insert(tv.path.clone(), scanned.clone());
            scanned
        };
        if let TownSnapshotScan::Present(ref row) = scan {
            if let Some(pid) = row.player_id {
                if let Some(pv) = resolve_version_at(player_versions, ts) {
                    needed_players_by_path
                        .entry(pv.path.clone())
                        .or_insert_with(|| (pv.clone(), HashSet::new()))
                        .1
                        .insert(pid);
                }
            }
        }
        per_ts_rows.push((ts, scan));
    }

    // 2. Resolve only referenced players per unique players.txt version
    let mut players_by_path: HashMap<PathBuf, HashMap<u32, RawPlayerMeta>> = HashMap::new();
    for (path, (pv, needed)) in needed_players_by_path {
        match scan_players_subset_file(&pv.path, &needed) {
            Ok(map) => {
                players_by_path.insert(path, map);
            }
            Err(_) => {
                had_io_error = true;
            }
        }
    }

    // 3. Collect needed alliance IDs per unique alliances.txt version
    let mut needed_alliances_by_path: HashMap<PathBuf, (Version, HashSet<u32>)> = HashMap::new();
    for (ts, scan) in &per_ts_rows {
        let TownSnapshotScan::Present(row) = scan else {
            continue;
        };
        let Some(pid) = row.player_id else {
            continue;
        };
        let Some(pv) = resolve_version_at(player_versions, *ts) else {
            continue;
        };
        let Some(aid) = players_by_path
            .get(&pv.path)
            .and_then(|m| m.get(&pid))
            .and_then(|p| p.alliance_id)
        else {
            continue;
        };
        if let Some(av) = resolve_version_at(alliance_versions, *ts) {
            needed_alliances_by_path
                .entry(av.path.clone())
                .or_insert_with(|| (av.clone(), HashSet::new()))
                .1
                .insert(aid);
        }
    }

    let mut alliances_by_path: HashMap<PathBuf, HashMap<u32, String>> = HashMap::new();
    for (path, (av, needed)) in needed_alliances_by_path {
        match scan_alliances_subset_file(&av.path, &needed) {
            Ok(map) => {
                alliances_by_path.insert(path, map);
            }
            Err(_) => {
                had_io_error = true;
            }
        }
    }

    // 4. Assemble points and ownership/conquest events (skipping IoError timestamps cleanly
    // without resetting `prev_present` so transient read failures never fabricate `founded` events)
    let mut points = Vec::with_capacity(per_ts_rows.len());
    let mut events = Vec::new();
    let mut seen_any_readable = false;
    let mut prev_present = false;
    let mut prev_point: Option<TownHistoryPoint> = None;

    for (ts, scan) in per_ts_rows {
        let row = match scan {
            TownSnapshotScan::IoError => continue,
            TownSnapshotScan::Absent => {
                seen_any_readable = true;
                prev_present = false;
                prev_point = None;
                continue;
            }
            TownSnapshotScan::Present(row) => row,
        };

        let player_meta = row.player_id.and_then(|pid| {
            let pv = resolve_version_at(player_versions, ts)?;
            players_by_path.get(&pv.path)?.get(&pid).cloned()
        });
        let player_name = player_meta.as_ref().map(|p| p.name.clone());
        let alliance_id = player_meta.as_ref().and_then(|p| p.alliance_id);
        let alliance_name = alliance_id.and_then(|aid| {
            let av = resolve_version_at(alliance_versions, ts)?;
            alliances_by_path.get(&av.path)?.get(&aid).cloned()
        });

        let curr = TownHistoryPoint {
            ts,
            points: row.points,
            player_id: row.player_id,
            player_name,
            alliance_id,
            alliance_name,
        };

        if seen_any_readable && !prev_present {
            events.push(TownHistoryEvent {
                ts,
                kind: "founded",
                from_player_name: None,
                to_player_name: curr.player_name.clone(),
                from_alliance_name: None,
                to_alliance_name: curr.alliance_name.clone(),
                points: curr.points,
            });
        } else if let Some(prev) = &prev_point {
            if prev.player_id.is_some() && curr.player_id.is_none() {
                events.push(TownHistoryEvent {
                    ts,
                    kind: "ghosted",
                    from_player_name: prev.player_name.clone(),
                    to_player_name: None,
                    from_alliance_name: prev.alliance_name.clone(),
                    to_alliance_name: None,
                    points: curr.points,
                });
            } else if prev.player_id != curr.player_id && curr.player_id.is_some() {
                events.push(TownHistoryEvent {
                    ts,
                    kind: "conquest",
                    from_player_name: prev.player_name.clone(),
                    to_player_name: curr.player_name.clone(),
                    from_alliance_name: prev.alliance_name.clone(),
                    to_alliance_name: curr.alliance_name.clone(),
                    points: curr.points,
                });
            } else if prev.player_id == curr.player_id
                && curr.player_id.is_some()
                && prev.alliance_id != curr.alliance_id
            {
                events.push(TownHistoryEvent {
                    ts,
                    kind: "alliance_change",
                    from_player_name: prev.player_name.clone(),
                    to_player_name: curr.player_name.clone(),
                    from_alliance_name: prev.alliance_name.clone(),
                    to_alliance_name: curr.alliance_name.clone(),
                    points: curr.points,
                });
            }
        }

        seen_any_readable = true;
        prev_present = true;
        prev_point = Some(curr.clone());
        points.push(curr);
    }

    // Most recent events first for UI display
    events.reverse();

    let resp = TownHistoryResponse {
        server: server.to_owned(),
        kind: "town",
        id: town_id,
        range: range.as_str(),
        archive_enabled: true,
        points,
        events,
    };
    EntityHistoryResult {
        bytes: Bytes::from(serde_json::to_vec(&resp).unwrap_or_else(|_| b"{}".to_vec())),
        cacheable: !had_io_error,
    }
}

#[derive(Clone)]
enum IslandSnapshotScan {
    Rows(Vec<RawTownRow>),
    IoError,
}

#[allow(clippy::too_many_arguments)]
fn build_island_history_blocking(
    server: &str,
    island_id: u32,
    range: HistoryRange,
    timestamps: &[u64],
    island_versions: &[Version],
    town_versions: &[Version],
    player_versions: &[Version],
    alliance_versions: &[Version],
) -> EntityHistoryResult {
    // Resolve static (x, y) coordinates once from newest islands.txt snapshot
    let island_prefix = format!("{island_id},").into_bytes();
    let Some(newest_islands) = island_versions.last() else {
        return EntityHistoryResult {
            bytes: empty_response_bytes(server, EntityKind::Island, island_id, range, true),
            cacheable: false,
        };
    };
    let coords = match scan_island_coords_file(&newest_islands.path, &island_prefix) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return EntityHistoryResult {
                bytes: empty_response_bytes(server, EntityKind::Island, island_id, range, true),
                cacheable: true,
            };
        }
        Err(_) => {
            return EntityHistoryResult {
                bytes: empty_response_bytes(server, EntityKind::Island, island_id, range, true),
                cacheable: false,
            };
        }
    };
    let (ix, iy) = coords;
    let x_bytes = ix.to_string().into_bytes();
    let y_bytes = iy.to_string().into_bytes();
    let mut had_io_error = false;

    // 1. Scan unique towns.txt versions for cities on (ix, iy)
    let mut island_towns_by_path: HashMap<PathBuf, IslandSnapshotScan> = HashMap::new();
    let mut per_ts_towns: Vec<(u64, IslandSnapshotScan)> = Vec::with_capacity(timestamps.len());
    let mut needed_players_by_path: HashMap<PathBuf, (Version, HashSet<u32>)> = HashMap::new();

    for &ts in timestamps {
        let Some(tv) = resolve_version_at(town_versions, ts) else {
            per_ts_towns.push((ts, IslandSnapshotScan::Rows(Vec::new())));
            continue;
        };
        let scan = if let Some(cached) = island_towns_by_path.get(&tv.path) {
            cached.clone()
        } else {
            let scanned = match scan_island_towns_file(&tv.path, &x_bytes, &y_bytes) {
                Ok(rows) => IslandSnapshotScan::Rows(rows),
                Err(_) => {
                    had_io_error = true;
                    IslandSnapshotScan::IoError
                }
            };
            island_towns_by_path.insert(tv.path.clone(), scanned.clone());
            scanned
        };
        if let IslandSnapshotScan::Rows(ref rows) = scan {
            if let Some(pv) = resolve_version_at(player_versions, ts) {
                let entry = needed_players_by_path
                    .entry(pv.path.clone())
                    .or_insert_with(|| (pv.clone(), HashSet::new()));
                for row in rows {
                    if let Some(pid) = row.player_id {
                        entry.1.insert(pid);
                    }
                }
            }
        }
        per_ts_towns.push((ts, scan));
    }

    // 2. Resolve only referenced players
    let mut players_by_path: HashMap<PathBuf, HashMap<u32, RawPlayerMeta>> = HashMap::new();
    for (path, (pv, needed)) in needed_players_by_path {
        match scan_players_subset_file(&pv.path, &needed) {
            Ok(map) => {
                players_by_path.insert(path, map);
            }
            Err(_) => {
                had_io_error = true;
            }
        }
    }

    // 3. Resolve only referenced alliances
    let mut needed_alliances_by_path: HashMap<PathBuf, (Version, HashSet<u32>)> = HashMap::new();
    for (ts, scan) in &per_ts_towns {
        let IslandSnapshotScan::Rows(rows) = scan else {
            continue;
        };
        let Some(pv) = resolve_version_at(player_versions, *ts) else {
            continue;
        };
        let Some(pmap) = players_by_path.get(&pv.path) else {
            continue;
        };
        let Some(av) = resolve_version_at(alliance_versions, *ts) else {
            continue;
        };
        let entry = needed_alliances_by_path
            .entry(av.path.clone())
            .or_insert_with(|| (av.clone(), HashSet::new()));
        for row in rows {
            if let Some(aid) = row
                .player_id
                .and_then(|pid| pmap.get(&pid))
                .and_then(|p| p.alliance_id)
            {
                entry.1.insert(aid);
            }
        }
    }

    let mut alliances_by_path: HashMap<PathBuf, HashMap<u32, String>> = HashMap::new();
    for (path, (av, needed)) in needed_alliances_by_path {
        match scan_alliances_subset_file(&av.path, &needed) {
            Ok(map) => {
                alliances_by_path.insert(path, map);
            }
            Err(_) => {
                had_io_error = true;
            }
        }
    }

    // 4. Assemble points & conquest/ghost/founding events (skipping IoError timestamps cleanly
    // so transient read failures never produce 0-point drops or bogus founded events)
    #[derive(Clone)]
    struct ResolvedTown {
        name: String,
        player_id: Option<u32>,
        player_name: Option<String>,
        alliance_name: Option<String>,
    }

    let mut points = Vec::with_capacity(per_ts_towns.len());
    let mut events = Vec::new();
    let mut prev_map: Option<HashMap<u32, ResolvedTown>> = None;

    for (ts, scan) in per_ts_towns {
        let IslandSnapshotScan::Rows(rows) = scan else {
            continue;
        };
        let pmap = resolve_version_at(player_versions, ts).and_then(|pv| players_by_path.get(&pv.path));
        let amap =
            resolve_version_at(alliance_versions, ts).and_then(|av| alliances_by_path.get(&av.path));

        let mut ghost_count = 0usize;
        let mut total_points = 0u64;
        let mut alliance_agg: HashMap<Option<u32>, (Option<String>, usize, u64)> = HashMap::new();
        let mut curr_map: HashMap<u32, ResolvedTown> = HashMap::with_capacity(rows.len());

        for row in &rows {
            total_points += u64::from(row.points);
            if row.player_id.is_none() {
                ghost_count += 1;
            }
            let pmeta = row.player_id.and_then(|pid| pmap.and_then(|m| m.get(&pid)));
            let player_name = pmeta.map(|p| p.name.clone());
            let alliance_id = pmeta.and_then(|p| p.alliance_id);
            let alliance_name =
                alliance_id.and_then(|aid| amap.and_then(|m| m.get(&aid)).cloned());

            if row.player_id.is_some() {
                let entry = alliance_agg
                    .entry(alliance_id)
                    .or_insert_with(|| (alliance_name.clone(), 0, 0));
                entry.1 += 1;
                entry.2 += u64::from(row.points);
            }

            curr_map.insert(
                row.town_id,
                ResolvedTown {
                    name: row.name.clone(),
                    player_id: row.player_id,
                    player_name,
                    alliance_name,
                },
            );
        }

        if let Some(prev) = &prev_map {
            for (&tid, curr_t) in &curr_map {
                match prev.get(&tid) {
                    None => {
                        events.push(IslandHistoryEvent {
                            ts,
                            kind: "founded",
                            town_id: tid,
                            town_name: curr_t.name.clone(),
                            from_player_name: None,
                            to_player_name: curr_t.player_name.clone(),
                            from_alliance_name: None,
                            to_alliance_name: curr_t.alliance_name.clone(),
                        });
                    }
                    Some(prev_t) => {
                        if prev_t.player_id.is_some() && curr_t.player_id.is_none() {
                            events.push(IslandHistoryEvent {
                                ts,
                                kind: "ghosted",
                                town_id: tid,
                                town_name: curr_t.name.clone(),
                                from_player_name: prev_t.player_name.clone(),
                                to_player_name: None,
                                from_alliance_name: prev_t.alliance_name.clone(),
                                to_alliance_name: None,
                            });
                        } else if prev_t.player_id != curr_t.player_id && curr_t.player_id.is_some()
                        {
                            events.push(IslandHistoryEvent {
                                ts,
                                kind: "conquest",
                                town_id: tid,
                                town_name: curr_t.name.clone(),
                                from_player_name: prev_t.player_name.clone(),
                                to_player_name: curr_t.player_name.clone(),
                                from_alliance_name: prev_t.alliance_name.clone(),
                                to_alliance_name: curr_t.alliance_name.clone(),
                            });
                        }
                    }
                }
            }
        }

        let mut top_alliances: Vec<IslandAllianceSummary> = alliance_agg
            .into_iter()
            .map(|(alliance_id, (alliance_name, towns, pts))| IslandAllianceSummary {
                alliance_id,
                alliance_name,
                towns,
                points: pts,
            })
            .collect();
        top_alliances.sort_by(|a, b| b.towns.cmp(&a.towns).then_with(|| b.points.cmp(&a.points)));
        top_alliances.truncate(MAX_TOP_ALLIANCES);

        points.push(IslandHistoryPoint {
            ts,
            town_count: rows.len(),
            ghost_count,
            total_points,
            top_alliances,
        });

        prev_map = Some(curr_map);
    }

    // Deterministic newest-first ordering (ties broken by ascending town_id)
    events.sort_by(|a, b| b.ts.cmp(&a.ts).then_with(|| a.town_id.cmp(&b.town_id)));
    events.truncate(MAX_ISLAND_EVENTS);

    let resp = IslandHistoryResponse {
        server: server.to_owned(),
        kind: "island",
        id: island_id,
        range: range.as_str(),
        archive_enabled: true,
        points,
        events,
    };
    EntityHistoryResult {
        bytes: Bytes::from(serde_json::to_vec(&resp).unwrap_or_else(|_| b"{}".to_vec())),
        cacheable: !had_io_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::fs;

    #[test]
    fn decodes_grepolis_plus_and_percent_names() {
        assert_eq!(decode_grepolis_name("55.The+Run%21"), "55.The Run!");
        assert_eq!(decode_grepolis_name("Alpha%20Squad"), "Alpha Squad");
        assert_eq!(decode_grepolis_name("100%25+Safe"), "100% Safe");
    }

    #[test]
    fn select_timestamps_respects_range_and_samples_preserving_endpoints() {
        let base = 1_780_000_000u64;
        let slot = 6 * 3600;
        let timeline: Vec<u64> = (0..300).map(|i| base + i * slot).collect();

        let d7 = select_timestamps(&timeline, HistoryRange::Days7);
        assert_eq!(d7.last(), timeline.last());
        assert!(d7.len() <= 30 && d7.len() >= 28);

        let all = select_timestamps(&timeline, HistoryRange::All);
        assert!(all.len() <= MAX_SCANNED_SNAPSHOTS);
        assert_eq!(all.first(), timeline.first());
        assert_eq!(all.last(), timeline.last());
    }

    #[tokio::test]
    async fn town_and_island_history_detect_growth_conquest_alliance_change_and_ghost() {
        let tmp = std::env::temp_dir().join(format!(
            "gtmap-entity-history-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let archive = Archive::with_listing_ttl(tmp.clone(), std::time::Duration::from_secs(60));
        let cache = EntityHistoryCache::new();

        let t0 = 1_789_000_000u64;
        let step = 6 * 3600;

        archive
            .record("us145", "islands.txt", t0, b"5001,550,550,17,18,wood,iron\n")
            .await
            .unwrap();

        // Snapshot 0: town 100 owned by Alice (ally Alpha), points 5000
        archive
            .record("us145", "alliances.txt", t0, b"10,Alpha+One,50000,10,5,1\n20,Beta+Two,40000,8,4,2\n")
            .await
            .unwrap();
        archive
            .record("us145", "players.txt", t0, b"1,Alice,10,5000,1,1\n2,Bob,20,4000,2,1\n")
            .await
            .unwrap();
        archive
            .record("us145", "towns.txt", t0, b"100,1,Front+City,550,550,0,5000\n")
            .await
            .unwrap();

        // Snapshot 1: Alice switches to Beta Two, city grows to 5400, town 101 founded by Bob
        archive
            .record("us145", "alliances.txt", t0 + step, b"10,Alpha+One,45000,9,4,2\n20,Beta+Two,46000,9,5,1\n")
            .await
            .unwrap();
        archive
            .record("us145", "players.txt", t0 + step, b"1,Alice,20,5400,1,1\n2,Bob,20,5000,2,2\n")
            .await
            .unwrap();
        archive
            .record(
                "us145",
                "towns.txt",
                t0 + step,
                b"100,1,Front+City,550,550,0,5400\n101,2,New+Colony,550,550,1,1200\n",
            )
            .await
            .unwrap();

        // Snapshot 2: Bob conquers town 100 (points 5300); town 101 ghosts
        archive
            .record("us145", "alliances.txt", t0 + 2 * step, b"10,Alpha+One,45000,9,4,2\n20,Beta+Two,52000,10,5,1\n")
            .await
            .unwrap();
        archive
            .record("us145", "players.txt", t0 + 2 * step, b"1,Alice,20,0,5,0\n2,Bob,20,10300,1,2\n")
            .await
            .unwrap();
        archive
            .record(
                "us145",
                "towns.txt",
                t0 + 2 * step,
                b"100,2,Front+City,550,550,0,5300\n101,,New+Colony,550,550,1,1150\n",
            )
            .await
            .unwrap();

        // Verify Town 100 history
        let town_res = query_entity_history(
            &archive,
            &cache,
            "us145",
            EntityKind::Town,
            100,
            HistoryRange::Days7,
        )
        .await;
        assert!(town_res.cacheable);
        let town_json: serde_json::Value = serde_json::from_slice(&town_res.bytes).unwrap();
        assert_eq!(town_json["kind"], "town");
        assert_eq!(town_json["archiveEnabled"], true);
        assert_eq!(town_json["points"].as_array().unwrap().len(), 3);
        assert_eq!(town_json["points"][0]["points"], 5000);
        assert_eq!(town_json["points"][0]["allianceName"], "Alpha One");
        assert_eq!(town_json["points"][2]["playerName"], "Bob");
        assert_eq!(town_json["points"][2]["points"], 5300);

        let events = town_json["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "conquest");
        assert_eq!(events[0]["fromPlayerName"], "Alice");
        assert_eq!(events[0]["toPlayerName"], "Bob");
        assert_eq!(events[1]["type"], "alliance_change");
        assert_eq!(events[1]["fromAllianceName"], "Alpha One");
        assert_eq!(events[1]["toAllianceName"], "Beta Two");

        // Verify Island 5001 history
        let isl_res = query_entity_history(
            &archive,
            &cache,
            "us145",
            EntityKind::Island,
            5001,
            HistoryRange::Days7,
        )
        .await;
        assert!(isl_res.cacheable);
        let isl_json: serde_json::Value = serde_json::from_slice(&isl_res.bytes).unwrap();
        assert_eq!(isl_json["kind"], "island");
        assert_eq!(isl_json["points"].as_array().unwrap().len(), 3);
        assert_eq!(isl_json["points"][0]["townCount"], 1);
        assert_eq!(isl_json["points"][2]["townCount"], 2);
        assert_eq!(isl_json["points"][2]["ghostCount"], 1);
        assert_eq!(isl_json["points"][2]["totalPoints"], 6450);

        let isl_events = isl_json["events"].as_array().unwrap();
        assert_eq!(isl_events.len(), 3); // conquest (100), ghosted (101), founded (101)
        assert_eq!(isl_events[0]["townId"], 100); // deterministic tie-break: lower town_id first at same ts
        assert_eq!(isl_events[1]["townId"], 101);
        assert!(isl_events.iter().any(|e| e["type"] == "conquest" && e["townId"] == 100));
        assert!(isl_events.iter().any(|e| e["type"] == "ghosted" && e["townId"] == 101));
        assert!(isl_events.iter().any(|e| e["type"] == "founded" && e["townId"] == 101));

        // Corrupt middle snapshot's towns.txt.gz and verify transient I/O errors skip cleanly
        // without synthesizing false `founded` events or `0`-point drops and mark `cacheable=false`
        let town_versions = archive.versions("us145", "towns.txt").await;
        fs::write(&town_versions[1].path, b"not-valid-gzip").await.unwrap();
        let fresh_cache = EntityHistoryCache::new();
        let corrupt_town = query_entity_history(
            &archive,
            &fresh_cache,
            "us145",
            EntityKind::Town,
            100,
            HistoryRange::Days7,
        )
        .await;
        assert!(!corrupt_town.cacheable);
        let corrupt_town_json: serde_json::Value =
            serde_json::from_slice(&corrupt_town.bytes).unwrap();
        assert_eq!(corrupt_town_json["points"].as_array().unwrap().len(), 2);
        assert!(!corrupt_town_json["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "founded"));

        let corrupt_isl = query_entity_history(
            &archive,
            &fresh_cache,
            "us145",
            EntityKind::Island,
            5001,
            HistoryRange::Days7,
        )
        .await;
        assert!(!corrupt_isl.cacheable);
        let corrupt_isl_json: serde_json::Value =
            serde_json::from_slice(&corrupt_isl.bytes).unwrap();
        assert_eq!(corrupt_isl_json["points"].as_array().unwrap().len(), 2);
        assert!(corrupt_isl_json["points"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["totalPoints"].as_u64().unwrap() > 0));

        let _ = fs::remove_dir_all(&tmp).await;
    }
}
