use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    extract::{Path as AxumPath, Query},
    http::{header, HeaderMap, Response, StatusCode},
    response::{AppendHeaders, IntoResponse},
    Extension, Json,
};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use tokio::fs;
use tracing::warn;

use crate::{
    archive::{
        self, Archive, RecordOutcome, Version, ALL_DATAFILES, ISLANDS_FILE, TIMELINE_FILES,
    },
    ensure_world_config_cached, get_live_with_outcome, world_config, AppState, ArchiveWriteOutcome,
    LiveFetchSource, SERVER_REGEX,
};

const ADMIN_SECRET_HEADER: &str = "x-reflector-admin-secret";
const DEFAULT_STATS_LIMIT: usize = 60;
const MAX_STATS_LIMIT: usize = 200;
const MAX_UNCACHED_STATS_PER_CALL: usize = 40;
const STATS_CACHE_FILE: &str = "snapshot-stats.json";
const SLOTS_7D: u64 = 28;
const SLOTS_30D: u64 = 120;

static STATS_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let ab = if i < a.len() { a[i] } else { 0 };
        let bb = if i < b.len() { b[i] } else { 0 };
        diff |= usize::from(ab ^ bb);
    }
    diff == 0
}

fn verify_admin_secret(headers: &HeaderMap, state: &AppState) -> Result<(), StatusCode> {
    let Some(expected) = state.config.admin_secret.as_deref().filter(|s| !s.is_empty()) else {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    };
    let provided = headers
        .get(ADMIN_SECRET_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided.is_empty() || !constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    Ok(())
}

fn normalize_valid_server(server: &str) -> Result<String, StatusCode> {
    if !SERVER_REGEX.is_match(server) {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(server.to_ascii_lowercase())
}

fn no_store_json<T: Serialize>(payload: T) -> Response<Body> {
    (
        StatusCode::OK,
        AppendHeaders([(header::CACHE_CONTROL, "no-store")]),
        Json(payload),
    )
        .into_response()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorldsResponse {
    pub archive_enabled: bool,
    pub generated_at: u64,
    pub total_bytes: u64,
    pub worlds: Vec<ReflectorWorldSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReflectorWorldSummary {
    pub world_id: String,
    pub timeline_count: usize,
    pub first_snapshot_at: Option<u64>,
    pub latest_snapshot_at: Option<u64>,
    pub total_bytes: u64,
    pub has_world_config: bool,
    pub ram_cached_files: usize,
    pub expected_slots_7d: u64,
    pub present_slots_7d: u64,
    pub files: BTreeMap<String, ReflectorFileSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReflectorFileSummary {
    pub count: usize,
    pub total_bytes: u64,
    pub newest_lm: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorldDetailResponse {
    pub world_id: String,
    pub has_archive: bool,
    pub world_config: Option<world_config::WorldConfig>,
    pub cache: AdminWorldCacheInfo,
    pub storage: AdminWorldStorageInfo,
    pub coverage: AdminWorldCoverageInfo,
    pub timeline: Vec<AdminTimelineEntry>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorldCacheInfo {
    pub ram_files: Vec<String>,
    pub failed_files: Vec<String>,
    pub expiry_secs: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorldStorageInfo {
    pub total_bytes: u64,
    pub total_files: usize,
    pub by_file: BTreeMap<String, AdminFileStorageSummary>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminFileStorageSummary {
    pub count: usize,
    pub total_bytes: u64,
    pub newest_lm: Option<u64>,
    pub newest_hash: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorldCoverageInfo {
    pub expected_slots_7d: u64,
    pub present_slots_7d: u64,
    pub missing_slots_7d: u64,
    pub expected_slots_30d: u64,
    pub present_slots_30d: u64,
    pub missing_slots_30d: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminTimelineEntry {
    pub ts: u64,
    pub total_bytes: u64,
    pub files: BTreeMap<String, Option<AdminTimelineFileRef>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminTimelineFileRef {
    pub lm: u64,
    pub hash: String,
    pub bytes: u64,
    pub changed: bool,
}

#[derive(Debug, Deserialize)]
pub struct StatsQuery {
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CachedSnapshotStats {
    pub towns: u64,
    pub ghost_towns: u64,
    pub players: u64,
    pub active_players: u64,
    pub alliances: u64,
    pub total_points: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotStatsPoint {
    pub ts: u64,
    pub towns: u64,
    pub ghost_towns: u64,
    pub players: u64,
    pub active_players: u64,
    pub alliances: u64,
    pub total_points: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminWorldStatsResponse {
    pub world_id: String,
    pub total_timeline_points: usize,
    pub computed_count: usize,
    pub partial: bool,
    pub points: Vec<SnapshotStatsPoint>,
}

#[derive(Debug, Deserialize)]
pub struct CaptureQuery {
    pub force: Option<String>,
}

impl CaptureQuery {
    fn is_force(&self) -> bool {
        matches!(
            self.force.as_deref().map(str::trim),
            Some("1" | "true" | "TRUE" | "yes")
        )
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminCaptureFileResult {
    pub ok: bool,
    pub outcome: &'static str,
    pub lm: Option<u64>,
    pub bytes: Option<u64>,
    pub hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminCaptureResponse {
    pub world_id: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub outcome: &'static str,
    pub timeline_count: usize,
    pub latest_snapshot_at: Option<u64>,
    pub files: BTreeMap<String, AdminCaptureFileResult>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdminCacheBustResponse {
    pub world_id: String,
    pub cleared_ram_entries: usize,
    pub cleared_failed_entries: usize,
    pub cleared_world_config: bool,
    pub cleared_disk_files: usize,
}

struct LoadedWorldVersions {
    players: Vec<Version>,
    alliances: Vec<Version>,
    towns: Vec<Version>,
    islands: Vec<Version>,
}

impl LoadedWorldVersions {
    async fn load(archive: &Archive, server: &str) -> Self {
        let (players, alliances, towns, islands) = tokio::join!(
            archive.versions(server, "players.txt"),
            archive.versions(server, "alliances.txt"),
            archive.versions(server, "towns.txt"),
            archive.versions(server, ISLANDS_FILE),
        );
        Self {
            players,
            alliances,
            towns,
            islands,
        }
    }

    fn timeline(&self) -> Vec<u64> {
        let per_file = [
            self.players.clone(),
            self.alliances.clone(),
            self.towns.clone(),
        ];
        archive::timeline_points(&per_file, !self.islands.is_empty())
    }

    fn by_name(&self, name: &str) -> &[Version] {
        match name {
            "players.txt" => &self.players,
            "alliances.txt" => &self.alliances,
            "towns.txt" => &self.towns,
            ISLANDS_FILE => &self.islands,
            _ => &[],
        }
    }
}

fn compute_slot_coverage(timeline: &[u64], now_secs: u64, window_slots: u64) -> (u64, u64, u64) {
    let Some(&first_ts) = timeline.first() else {
        return (0, 0, 0);
    };
    let now_slot = archive::slot(now_secs);
    let first_slot = archive::slot(first_ts);
    let window_start = first_slot.max(now_slot.saturating_sub(window_slots.saturating_sub(1)));
    if window_start > now_slot {
        return (0, 0, 0);
    }
    let expected = now_slot.saturating_sub(window_start) + 1;
    let present_slots: HashSet<u64> = timeline
        .iter()
        .map(|&ts| archive::slot(ts))
        .filter(|&s| s >= window_start && s <= now_slot)
        .collect();
    let present = present_slots.len() as u64;
    let missing = expected.saturating_sub(present);
    (expected, present, missing)
}

async fn count_world_ram_files(state: &AppState, server: &str) -> usize {
    let prefix = format!("{server}/");
    let expiry = state.config.cache_expiry;
    state
        .cache
        .read()
        .await
        .iter()
        .filter(|(k, entry)| k.starts_with(&prefix) && entry.timestamp.elapsed() < expiry)
        .count()
}

async fn has_world_config_stored(state: &AppState, server: &str) -> bool {
    if state.world_config_cache.read().await.contains_key(server) {
        return true;
    }
    fs::metadata(world_config::config_path(&state.world_config_dir, server))
        .await
        .is_ok()
}

async fn load_stored_world_config(state: &AppState, server: &str) -> Option<world_config::WorldConfig> {
    if let Some(bytes) = state.world_config_cache.read().await.get(server).cloned() {
        return serde_json::from_slice(&bytes).ok();
    }
    let stored = world_config::read_stored(&state.world_config_dir, server).await?;
    serde_json::from_slice(&stored).ok()
}

pub async fn handle_admin_worlds(
    headers: HeaderMap,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if let Err(status) = verify_admin_secret(&headers, &state) {
        return status.into_response();
    }

    let generated_at = now_unix_secs();
    let Some(archive) = &state.archive else {
        return no_store_json(AdminWorldsResponse {
            archive_enabled: false,
            generated_at,
            total_bytes: 0,
            worlds: Vec::new(),
        });
    };

    let world_ids = archive.list_worlds().await;
    let mut worlds = Vec::with_capacity(world_ids.len());
    let mut grand_total_bytes: u64 = 0;

    for world_id in world_ids {
        let loaded = LoadedWorldVersions::load(archive, &world_id).await;
        let timeline = loaded.timeline();
        let mut files = BTreeMap::new();
        let mut world_bytes: u64 = 0;

        for file in ALL_DATAFILES {
            let versions = loaded.by_name(file);
            let file_bytes: u64 = versions.iter().map(|v| v.bytes).sum();
            world_bytes = world_bytes.saturating_add(file_bytes);
            files.insert(
                file.to_owned(),
                ReflectorFileSummary {
                    count: versions.len(),
                    total_bytes: file_bytes,
                    newest_lm: versions.last().map(|v| v.lm),
                },
            );
        }

        grand_total_bytes = grand_total_bytes.saturating_add(world_bytes);
        let (has_world_config, ram_cached_files) = tokio::join!(
            has_world_config_stored(&state, &world_id),
            count_world_ram_files(&state, &world_id),
        );
        let (expected_slots_7d, present_slots_7d, _) =
            compute_slot_coverage(&timeline, generated_at, SLOTS_7D);

        worlds.push(ReflectorWorldSummary {
            world_id,
            timeline_count: timeline.len(),
            first_snapshot_at: timeline.first().copied(),
            latest_snapshot_at: timeline.last().copied(),
            total_bytes: world_bytes,
            has_world_config,
            ram_cached_files,
            expected_slots_7d,
            present_slots_7d,
            files,
        });
    }

    no_store_json(AdminWorldsResponse {
        archive_enabled: true,
        generated_at,
        total_bytes: grand_total_bytes,
        worlds,
    })
}

pub async fn handle_admin_world_detail(
    headers: HeaderMap,
    AxumPath(server): AxumPath<String>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if let Err(status) = verify_admin_secret(&headers, &state) {
        return status.into_response();
    }
    let server = match normalize_valid_server(&server) {
        Ok(s) => s,
        Err(status) => return status.into_response(),
    };

    let prefix = format!("{server}/");
    let expiry = state.config.cache_expiry;
    let mut ram_files: Vec<String> = state
        .cache
        .read()
        .await
        .iter()
        .filter_map(|(k, entry)| {
            if entry.timestamp.elapsed() < expiry {
                k.strip_prefix(&prefix).map(str::to_owned)
            } else {
                None
            }
        })
        .collect();
    ram_files.sort_unstable();

    let mut failed_files: Vec<String> = state
        .failed_cache
        .read()
        .await
        .iter()
        .filter_map(|(k, failed_at)| {
            if failed_at.elapsed() < expiry {
                k.strip_prefix(&prefix).map(str::to_owned)
            } else {
                None
            }
        })
        .collect();
    failed_files.sort_unstable();

    let world_config = load_stored_world_config(&state, &server).await;

    let mut by_file = BTreeMap::new();
    let mut total_bytes: u64 = 0;
    let mut total_files: usize = 0;
    let mut timeline_entries = Vec::new();
    let mut coverage = AdminWorldCoverageInfo {
        expected_slots_7d: 0,
        present_slots_7d: 0,
        missing_slots_7d: 0,
        expected_slots_30d: 0,
        present_slots_30d: 0,
        missing_slots_30d: 0,
    };
    let mut has_archive = false;

    if let Some(archive) = &state.archive {
        let loaded = LoadedWorldVersions::load(archive, &server).await;
        for file in ALL_DATAFILES {
            let versions = loaded.by_name(file);
            let file_bytes: u64 = versions.iter().map(|v| v.bytes).sum();
            total_bytes = total_bytes.saturating_add(file_bytes);
            total_files = total_files.saturating_add(versions.len());
            if !versions.is_empty() {
                has_archive = true;
            }
            by_file.insert(
                file.to_owned(),
                AdminFileStorageSummary {
                    count: versions.len(),
                    total_bytes: file_bytes,
                    newest_lm: versions.last().map(|v| v.lm),
                    newest_hash: versions.last().map(|v| v.hash.clone()),
                },
            );
        }

        let timeline = loaded.timeline();
        let now_secs = now_unix_secs();
        let (e7, p7, m7) = compute_slot_coverage(&timeline, now_secs, SLOTS_7D);
        let (e30, p30, m30) = compute_slot_coverage(&timeline, now_secs, SLOTS_30D);
        coverage = AdminWorldCoverageInfo {
            expected_slots_7d: e7,
            present_slots_7d: p7,
            missing_slots_7d: m7,
            expected_slots_30d: e30,
            present_slots_30d: p30,
            missing_slots_30d: m30,
        };

        let mut prev_hashes: HashMap<&'static str, String> = HashMap::new();
        timeline_entries.reserve(timeline.len());
        for &ts in &timeline {
            let mut files_map = BTreeMap::new();
            let mut point_bytes: u64 = 0;
            for file in ALL_DATAFILES {
                let resolved = archive::resolve_at(loaded.by_name(file), file, ts);
                let entry = resolved.map(|v| {
                    point_bytes = point_bytes.saturating_add(v.bytes);
                    let changed = prev_hashes
                        .get(file)
                        .is_none_or(|prev| prev != &v.hash);
                    prev_hashes.insert(file, v.hash.clone());
                    AdminTimelineFileRef {
                        lm: v.lm,
                        hash: v.hash.clone(),
                        bytes: v.bytes,
                        changed,
                    }
                });
                files_map.insert(file.to_owned(), entry);
            }
            timeline_entries.push(AdminTimelineEntry {
                ts,
                total_bytes: point_bytes,
                files: files_map,
            });
        }
    } else {
        for file in ALL_DATAFILES {
            by_file.insert(
                file.to_owned(),
                AdminFileStorageSummary {
                    count: 0,
                    total_bytes: 0,
                    newest_lm: None,
                    newest_hash: None,
                },
            );
        }
    }

    no_store_json(AdminWorldDetailResponse {
        world_id: server,
        has_archive,
        world_config,
        cache: AdminWorldCacheInfo {
            ram_files,
            failed_files,
            expiry_secs: expiry.as_secs(),
        },
        storage: AdminWorldStorageInfo {
            total_bytes,
            total_files,
            by_file,
        },
        coverage,
        timeline: timeline_entries,
    })
}

fn stats_cache_path(archive: &Archive, server: &str) -> PathBuf {
    archive.root_dir().join(server).join(STATS_CACHE_FILE)
}

async fn read_stats_cache(path: &Path) -> HashMap<String, CachedSnapshotStats> {
    let Ok(raw) = fs::read(path).await else {
        return HashMap::new();
    };
    serde_json::from_slice(&raw).unwrap_or_default()
}

async fn write_stats_cache(
    path: &Path,
    cache: &HashMap<String, CachedSnapshotStats>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let bytes = serde_json::to_vec(cache)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let seq = STATS_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp, &bytes).await?;
    if let Err(err) = fs::rename(&tmp, path).await {
        let _ = fs::remove_file(&tmp).await;
        return Err(err);
    }
    Ok(())
}

fn read_lossy_lines<F>(path: &Path, mut visit: F) -> std::io::Result<()>
where
    F: FnMut(&str),
{
    let mut reader = BufReader::new(GzDecoder::new(File::open(path)?));
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        let line = String::from_utf8_lossy(&buf);
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            visit(trimmed);
        }
    }
    Ok(())
}

fn parse_stats_from_gz_files(
    players_path: &Path,
    alliances_path: &Path,
    towns_path: &Path,
) -> std::io::Result<CachedSnapshotStats> {
    let mut players: u64 = 0;
    let mut active_players: u64 = 0;
    read_lossy_lines(players_path, |trimmed| {
        let mut cols = trimmed.split(',');
        let id_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let _name = cols.next();
        let _alliance_id = cols.next();
        let points_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let rank_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let towns_val = cols.next().and_then(|c| c.trim().parse::<u64>().ok());
        if id_ok && points_ok && rank_ok {
            if let Some(town_count) = towns_val {
                players = players.saturating_add(1);
                if town_count > 0 {
                    active_players = active_players.saturating_add(1);
                }
            }
        }
    })?;

    let mut alliances: u64 = 0;
    read_lossy_lines(alliances_path, |trimmed| {
        let mut cols = trimmed.split(',');
        let id_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let _name = cols.next();
        let points_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let towns_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let members_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let rank_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        if id_ok && points_ok && towns_ok && members_ok && rank_ok {
            alliances = alliances.saturating_add(1);
        }
    })?;

    let mut towns: u64 = 0;
    let mut ghost_towns: u64 = 0;
    let mut total_points: u64 = 0;
    read_lossy_lines(towns_path, |trimmed| {
        let mut cols = trimmed.split(',');
        let id_ok = cols.next().is_some_and(|c| c.trim().parse::<u64>().is_ok());
        let player_col = cols.next().map(str::trim);
        let _name = cols.next();
        let _ix = cols.next();
        let _iy = cols.next();
        let _slot = cols.next();
        let points_val = cols.next().and_then(|c| c.trim().parse::<u64>().ok());
        if id_ok {
            if let (Some(p_col), Some(pts)) = (player_col, points_val) {
                let is_ghost = p_col.is_empty();
                if is_ghost || p_col.parse::<u64>().is_ok() {
                    towns = towns.saturating_add(1);
                    if is_ghost {
                        ghost_towns = ghost_towns.saturating_add(1);
                    }
                    total_points = total_points.saturating_add(pts);
                }
            }
        }
    })?;

    Ok(CachedSnapshotStats {
        towns,
        ghost_towns,
        players,
        active_players,
        alliances,
        total_points,
    })
}

async fn compute_and_cache_stats(
    archive: &Archive,
    server: &str,
    limit: usize,
    max_uncached: usize,
) -> AdminWorldStatsResponse {
    let loaded = LoadedWorldVersions::load(archive, server).await;
    let timeline = loaded.timeline();
    let total_timeline_points = timeline.len();
    if timeline.is_empty() {
        return AdminWorldStatsResponse {
            world_id: server.to_owned(),
            total_timeline_points: 0,
            computed_count: 0,
            partial: false,
            points: Vec::new(),
        };
    }

    let cache_path = stats_cache_path(archive, server);
    let mut cache = read_stats_cache(&cache_path).await;

    let start_idx = timeline.len().saturating_sub(limit);
    let selected = &timeline[start_idx..];

    let mut to_compute: Vec<(String, PathBuf, PathBuf, PathBuf)> = Vec::new();
    let mut queued_keys: HashSet<String> = HashSet::new();

    // Walk newest-first so recent trend points always materialize first.
    for &ts in selected.iter().rev() {
        if to_compute.len() >= max_uncached {
            break;
        }
        let (Some(p), Some(a), Some(t)) = (
            archive::resolve_at(&loaded.players, TIMELINE_FILES[0], ts),
            archive::resolve_at(&loaded.alliances, TIMELINE_FILES[1], ts),
            archive::resolve_at(&loaded.towns, TIMELINE_FILES[2], ts),
        ) else {
            continue;
        };
        let key = format!("{}:{}:{}", p.hash, a.hash, t.hash);
        if !cache.contains_key(&key) && queued_keys.insert(key.clone()) {
            to_compute.push((key, p.path.clone(), a.path.clone(), t.path.clone()));
        }
    }

    let mut cache_dirty = false;
    if !to_compute.is_empty() {
        let computed = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(to_compute.len());
            for (key, p_path, a_path, t_path) in to_compute {
                match parse_stats_from_gz_files(&p_path, &a_path, &t_path) {
                    Ok(stats) => out.push((key, stats)),
                    Err(err) => warn!(result = "warn", reason = "snapshot stats parse", %err, key),
                }
            }
            out
        })
        .await;

        if let Ok(entries) = computed {
            for (key, stats) in entries {
                cache.insert(key, stats);
                cache_dirty = true;
            }
        }
    }

    if cache_dirty {
        if let Err(err) = write_stats_cache(&cache_path, &cache).await {
            warn!(result = "warn", reason = "snapshot stats cache write", %err, server);
        }
    }

    let mut computed_count: usize = 0;
    for &ts in &timeline {
        if let (Some(p), Some(a), Some(t)) = (
            archive::resolve_at(&loaded.players, TIMELINE_FILES[0], ts),
            archive::resolve_at(&loaded.alliances, TIMELINE_FILES[1], ts),
            archive::resolve_at(&loaded.towns, TIMELINE_FILES[2], ts),
        ) {
            let key = format!("{}:{}:{}", p.hash, a.hash, t.hash);
            if cache.contains_key(&key) {
                computed_count = computed_count.saturating_add(1);
            }
        }
    }

    let mut points = Vec::with_capacity(selected.len());
    for &ts in selected {
        if let (Some(p), Some(a), Some(t)) = (
            archive::resolve_at(&loaded.players, TIMELINE_FILES[0], ts),
            archive::resolve_at(&loaded.alliances, TIMELINE_FILES[1], ts),
            archive::resolve_at(&loaded.towns, TIMELINE_FILES[2], ts),
        ) {
            let key = format!("{}:{}:{}", p.hash, a.hash, t.hash);
            if let Some(st) = cache.get(&key) {
                points.push(SnapshotStatsPoint {
                    ts,
                    towns: st.towns,
                    ghost_towns: st.ghost_towns,
                    players: st.players,
                    active_players: st.active_players,
                    alliances: st.alliances,
                    total_points: st.total_points,
                });
            }
        }
    }

    let partial = points.len() < selected.len();
    AdminWorldStatsResponse {
        world_id: server.to_owned(),
        total_timeline_points,
        computed_count,
        partial,
        points,
    }
}

pub async fn handle_admin_world_stats(
    headers: HeaderMap,
    AxumPath(server): AxumPath<String>,
    Query(query): Query<StatsQuery>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if let Err(status) = verify_admin_secret(&headers, &state) {
        return status.into_response();
    }
    let server = match normalize_valid_server(&server) {
        Ok(s) => s,
        Err(status) => return status.into_response(),
    };
    let limit = query
        .limit
        .unwrap_or(DEFAULT_STATS_LIMIT)
        .clamp(1, MAX_STATS_LIMIT);

    let Some(archive) = &state.archive else {
        return no_store_json(AdminWorldStatsResponse {
            world_id: server,
            total_timeline_points: 0,
            computed_count: 0,
            partial: false,
            points: Vec::new(),
        });
    };

    let response =
        compute_and_cache_stats(archive, &server, limit, MAX_UNCACHED_STATS_PER_CALL).await;
    no_store_json(response)
}

fn outcome_label(source: LiveFetchSource, archive_outcome: ArchiveWriteOutcome) -> &'static str {
    match archive_outcome {
        ArchiveWriteOutcome::Recorded(RecordOutcome::Stored) => "stored",
        ArchiveWriteOutcome::Recorded(RecordOutcome::Duplicate) => "duplicate",
        ArchiveWriteOutcome::Recorded(RecordOutcome::Throttled) => "throttled",
        ArchiveWriteOutcome::Failed => "failed",
        ArchiveWriteOutcome::Disabled => match source {
            LiveFetchSource::RamCache | LiveFetchSource::DiskCache | LiveFetchSource::Upstream => {
                "cached"
            }
        },
    }
}

pub async fn handle_admin_world_capture(
    headers: HeaderMap,
    AxumPath(server): AxumPath<String>,
    Query(query): Query<CaptureQuery>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if let Err(status) = verify_admin_secret(&headers, &state) {
        return status.into_response();
    }
    let server = match normalize_valid_server(&server) {
        Ok(s) => s,
        Err(status) => return status.into_response(),
    };

    let started = Instant::now();
    let force = query.is_force();
    let max_age = if force {
        Duration::ZERO
    } else {
        state.config.capture_max_age
    };

    let (r_players, r_alliances, r_towns, r_islands) = tokio::join!(
        get_live_with_outcome(&state, &server, "players.txt", max_age, force),
        get_live_with_outcome(&state, &server, "alliances.txt", max_age, force),
        get_live_with_outcome(&state, &server, "towns.txt", max_age, force),
        get_live_with_outcome(&state, &server, ISLANDS_FILE, max_age, force),
    );

    // Best-effort populate immutable world-config.json when missing so L2 metadata appears.
    if !has_world_config_stored(&state, &server).await {
        let _ = ensure_world_config_cached(&state, &server).await;
    }

    let results = [
        ("players.txt", r_players),
        ("alliances.txt", r_alliances),
        ("towns.txt", r_towns),
        (ISLANDS_FILE, r_islands),
    ];

    let mut files = BTreeMap::new();
    let mut all_ok = true;
    let mut any_stored = false;

    for (name, res) in results {
        match res {
            Ok(outcome) => {
                let archive_failed = matches!(outcome.archive_outcome, ArchiveWriteOutcome::Failed);
                let label = outcome_label(outcome.source, outcome.archive_outcome);
                if matches!(
                    outcome.archive_outcome,
                    ArchiveWriteOutcome::Recorded(RecordOutcome::Stored)
                ) {
                    any_stored = true;
                }
                if archive_failed {
                    all_ok = false;
                }
                files.insert(
                    name.to_owned(),
                    AdminCaptureFileResult {
                        ok: !archive_failed,
                        outcome: label,
                        lm: Some(outcome.last_modified),
                        bytes: Some(outcome.bytes),
                        hash: outcome.hash,
                        error: archive_failed.then(|| "Archive write failed".to_owned()),
                    },
                );
            }
            Err(status) => {
                all_ok = false;
                files.insert(
                    name.to_owned(),
                    AdminCaptureFileResult {
                        ok: false,
                        outcome: "failed",
                        lm: None,
                        bytes: None,
                        hash: None,
                        error: Some(format!("Upstream returned HTTP {}", status.as_u16())),
                    },
                );
            }
        }
    }

    let mut timeline_count: usize = 0;
    let mut latest_snapshot_at: Option<u64> = None;

    if let Some(archive) = &state.archive {
        if any_stored {
            archive.invalidate_server(&server).await;
            let _ = compute_and_cache_stats(archive, &server, 1, 1).await;
        }
        let timeline = archive.timeline(&server).await;
        timeline_count = timeline.len();
        latest_snapshot_at = timeline.last().copied();
    }

    let outcome = if !all_ok {
        "failed"
    } else if any_stored {
        "stored"
    } else {
        "no_change"
    };

    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    no_store_json(AdminCaptureResponse {
        world_id: server,
        ok: all_ok,
        duration_ms,
        outcome,
        timeline_count,
        latest_snapshot_at,
        files,
    })
}

async fn remove_disk_cache_for_server(cache_dir: &Path, server: &str) -> usize {
    let dir = cache_dir.join(server);
    let Ok(mut entries) = fs::read_dir(&dir).await else {
        return 0;
    };
    let mut removed: usize = 0;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if fs::remove_file(&path).await.is_ok() {
            removed = removed.saturating_add(1);
        }
    }
    let _ = fs::remove_dir(&dir).await;
    removed
}

pub async fn handle_admin_world_cache_bust(
    headers: HeaderMap,
    AxumPath(server): AxumPath<String>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if let Err(status) = verify_admin_secret(&headers, &state) {
        return status.into_response();
    }
    let server = match normalize_valid_server(&server) {
        Ok(s) => s,
        Err(status) => return status.into_response(),
    };

    let prefix = format!("{server}/");
    let cleared_ram_entries = {
        let mut cache = state.cache.write().await;
        let before = cache.len();
        cache.retain(|k, _| !k.starts_with(&prefix));
        before.saturating_sub(cache.len())
    };
    let cleared_failed_entries = {
        let mut failed = state.failed_cache.write().await;
        let before = failed.len();
        failed.retain(|k, _| !k.starts_with(&prefix));
        before.saturating_sub(failed.len())
    };
    let cleared_world_config = state
        .world_config_cache
        .write()
        .await
        .remove(&server)
        .is_some();

    let cleared_disk_files = remove_disk_cache_for_server(&state.config.cache_dir, &server).await;

    if let Some(archive) = &state.archive {
        archive.invalidate_server(&server).await;
    }

    no_store_json(AdminCacheBustResponse {
        world_id: server,
        cleared_ram_entries,
        cleared_failed_entries,
        cleared_world_config,
        cleared_disk_files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{build_router, ReflectorConfig};
    use axum::{routing::get, Router};
    use reqwest::Client;
    use tokio::sync::RwLock;

    const SAMPLE_PLAYERS_V1: &str = "101,Alpha,10,5000,1,3\n102,Beta,,200,2,0\n103,Gamma,10,1200,3,1\n";
    const SAMPLE_ALLIANCES_V1: &str = "10,AllianceOne,6200,4,2,1\n";
    const SAMPLE_TOWNS_V1: &str = "1,101,TownA,500,500,1,2000\n2,101,TownB,500,500,2,3000\n3,,Ghost1,500,500,3,500\n4,103,TownC,501,500,1,1200\n";
    const SAMPLE_ISLANDS_V1: &str = "1,500,500,1,16,wood,iron\n";
    const SAMPLE_UNITS_JSON: &str = r#"{
        "sword": {"id":"sword","name":"Swordsman","speed":32,"build_time":270,"is_naval":false,"flying":false},
        "colonize_ship": {"id":"colonize_ship","name":"Colony ship","speed":12,"build_time":16200,"is_naval":true,"flying":false}
    }"#;

    fn make_test_state(
        tmp_base: &Path,
        upstream_url_template: String,
        admin_secret: Option<String>,
    ) -> Arc<AppState> {
        let cache_dir = tmp_base.join("cache");
        let snapshot_dir = tmp_base.join("snapshots");
        let screenshot_dir = snapshot_dir.join("screenshots");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&screenshot_dir).unwrap();

        Arc::new(AppState {
            started_at: Instant::now(),
            cache: RwLock::new(HashMap::new()),
            failed_cache: RwLock::new(HashMap::new()),
            world_config_cache: RwLock::new(HashMap::new()),
            entity_history_cache: crate::EntityHistoryCache::new(),
            client: Client::new(),
            config: ReflectorConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                upstream_url_template,
                cache_dir,
                cache_expiry: Duration::from_secs(900),
                capture_max_age: Duration::from_secs(300),
                listing_ttl: Duration::from_secs(60),
                admin_secret,
            },
            world_config_dir: snapshot_dir.clone(),
            screenshot_dir,
            archive: Some(Archive::with_listing_ttl(
                snapshot_dir,
                Duration::from_secs(60),
            )),
        })
    }

    #[test]
    fn constant_time_eq_checks_exact_bytes() {
        assert!(constant_time_eq(b"secret-123", b"secret-123"));
        assert!(!constant_time_eq(b"secret-123", b"secret-124"));
        assert!(!constant_time_eq(b"secret-123", b"secret-12"));
        assert!(!constant_time_eq(b"", b"a"));
    }

    #[test]
    fn slot_coverage_counts_present_and_missing_gaps() {
        let slot_secs = archive::SNAPSHOT_SLOT_SECS;
        let now = 200 * slot_secs + 120;
        // First snapshot 4 slots ago, missing 1 slot in the middle
        let timeline = vec![
            197 * slot_secs + 10,
            198 * slot_secs + 10,
            200 * slot_secs + 10,
        ];
        let (expected, present, missing) = compute_slot_coverage(&timeline, now, SLOTS_7D);
        assert_eq!(expected, 4);
        assert_eq!(present, 3);
        assert_eq!(missing, 1);
    }

    #[tokio::test]
    async fn admin_endpoints_fail_closed_when_secret_unset_or_wrong() {
        let tmp = std::env::temp_dir().join(format!(
            "gt-reflector-admin-auth-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        // 1. Secret unset -> 503
        let state_unset = make_test_state(&tmp, "http://127.0.0.1:1/{server}/{datafile}".to_owned(), None);
        let listener_unset = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_unset = listener_unset.local_addr().unwrap();
        let srv_unset = tokio::spawn(async move {
            let _ = axum::serve(listener_unset, build_router(state_unset)).await;
        });

        let client = Client::new();
        let resp = client
            .get(format!("http://{addr_unset}/admin/worlds"))
            .header(ADMIN_SECRET_HEADER, "anything")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        srv_unset.abort();

        // 2. Secret set -> missing/wrong header gets 401, valid header gets 200
        let state_set = make_test_state(
            &tmp,
            "http://127.0.0.1:1/{server}/{datafile}".to_owned(),
            Some("top-secret-token".to_owned()),
        );
        let listener_set = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_set = listener_set.local_addr().unwrap();
        let srv_set = tokio::spawn(async move {
            let _ = axum::serve(listener_set, build_router(state_set)).await;
        });

        assert_eq!(
            client
                .get(format!("http://{addr_set}/admin/worlds"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            client
                .get(format!("http://{addr_set}/admin/worlds"))
                .header(ADMIN_SECRET_HEADER, "wrong-secret")
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        let ok_resp = client
            .get(format!("http://{addr_set}/admin/worlds"))
            .header(ADMIN_SECRET_HEADER, "top-secret-token")
            .send()
            .await
            .unwrap();
        assert_eq!(ok_resp.status(), StatusCode::OK);

        srv_set.abort();
        let _ = fs::remove_dir_all(&tmp).await;
    }

    #[tokio::test]
    async fn admin_capture_detail_stats_and_cache_bust_end_to_end() {
        let tmp = std::env::temp_dir().join(format!(
            "gt-reflector-admin-e2e-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        // Mock upstream Grepolis server
        let upstream_router = Router::new().route(
            "/{server}/data/{datafile}",
            get(|AxumPath((server, datafile)): AxumPath<(String, String)>| async move {
                if server == "zz999" {
                    return StatusCode::NOT_FOUND.into_response();
                }
                let lm = "Sun, 27 Dec 2026 12:00:00 GMT";
                let body = match datafile.as_str() {
                    "players.txt" => SAMPLE_PLAYERS_V1,
                    "alliances.txt" => SAMPLE_ALLIANCES_V1,
                    "towns.txt" => SAMPLE_TOWNS_V1,
                    "islands.txt" => SAMPLE_ISLANDS_V1,
                    "units.json.gz" => SAMPLE_UNITS_JSON,
                    _ => return StatusCode::NOT_FOUND.into_response(),
                };
                (
                    StatusCode::OK,
                    AppendHeaders([(header::LAST_MODIFIED, lm)]),
                    body,
                )
                    .into_response()
            }),
        );
        let up_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_addr = up_listener.local_addr().unwrap();
        let up_srv = tokio::spawn(async move {
            let _ = axum::serve(up_listener, upstream_router).await;
        });

        let secret = "admin-test-secret";
        let state = make_test_state(
            &tmp,
            format!("http://{up_addr}/{{server}}/data/{{datafile}}"),
            Some(secret.to_owned()),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, build_router(state)).await;
        });

        let client = Client::new();
        async fn read_json(resp: reqwest::Response) -> serde_json::Value {
            serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap()
        }

        // 1. Capture us145 -> stored
        let cap1 = read_json(
            client
                .post(format!("http://{addr}/admin/worlds/us145/capture?force=1"))
                .header(ADMIN_SECRET_HEADER, secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(cap1["ok"], true);
        assert_eq!(cap1["outcome"], "stored");
        assert_eq!(cap1["timelineCount"], 1);
        assert_eq!(cap1["files"]["players.txt"]["outcome"], "stored");

        // 2. Capture again with force=1 -> same data -> no_change (duplicate)
        let cap2 = read_json(
            client
                .post(format!("http://{addr}/admin/worlds/us145/capture?force=1"))
                .header(ADMIN_SECRET_HEADER, secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(cap2["ok"], true);
        assert_eq!(cap2["outcome"], "no_change");
        assert_eq!(cap2["files"]["towns.txt"]["outcome"], "duplicate");

        // 3. Capture missing world zz999 -> failed
        let cap_fail = read_json(
            client
                .post(format!("http://{addr}/admin/worlds/zz999/capture?force=1"))
                .header(ADMIN_SECRET_HEADER, secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(cap_fail["ok"], false);
        assert_eq!(cap_fail["outcome"], "failed");

        // 4. GET /admin/worlds lists us145 only (ignores screenshots dir & failed zz999)
        let worlds = read_json(
            client
                .get(format!("http://{addr}/admin/worlds"))
                .header(ADMIN_SECRET_HEADER, secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(worlds["archiveEnabled"], true);
        assert_eq!(worlds["worlds"].as_array().unwrap().len(), 1);
        assert_eq!(worlds["worlds"][0]["worldId"], "us145");
        assert_eq!(worlds["worlds"][0]["hasWorldConfig"], true);
        assert_eq!(worlds["worlds"][0]["timelineCount"], 1);

        // 5. GET /admin/worlds/us145 returns L2 detail with timeline, coverage, storage, worldConfig
        let detail = read_json(
            client
                .get(format!("http://{addr}/admin/worlds/us145"))
                .header(ADMIN_SECRET_HEADER, secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(detail["hasArchive"], true);
        assert_eq!(detail["worldConfig"]["worldSpeed"], 4.0);
        assert_eq!(detail["timeline"].as_array().unwrap().len(), 1);
        assert_eq!(detail["timeline"][0]["files"]["players.txt"]["changed"], true);

        // 6. GET /admin/worlds/us145/stats parses exact counts and persists snapshot-stats.json
        let stats = read_json(
            client
                .get(format!("http://{addr}/admin/worlds/us145/stats?limit=60"))
                .header(ADMIN_SECRET_HEADER, secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(stats["totalTimelinePoints"], 1);
        assert_eq!(stats["computedCount"], 1);
        assert_eq!(stats["partial"], false);
        assert_eq!(stats["points"][0]["towns"], 4);
        assert_eq!(stats["points"][0]["ghostTowns"], 1);
        assert_eq!(stats["points"][0]["players"], 3);
        assert_eq!(stats["points"][0]["activePlayers"], 2);
        assert_eq!(stats["points"][0]["alliances"], 1);
        assert_eq!(stats["points"][0]["totalPoints"], 6700);
        assert!(tmp.join("snapshots/us145/snapshot-stats.json").exists());

        // 7. POST /admin/worlds/us145/cache-bust clears caches without touching archived snapshots
        let bust = read_json(
            client
                .post(format!("http://{addr}/admin/worlds/us145/cache-bust"))
                .header(ADMIN_SECRET_HEADER, secret)
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(bust["worldId"], "us145");
        assert!(bust["clearedRamEntries"].as_u64().unwrap() >= 4);
        assert!(bust["clearedDiskFiles"].as_u64().unwrap() >= 4);
        assert_eq!(bust["clearedWorldConfig"], true);

        // Archive timeline still intact after cache-bust!
        let history = read_json(
            client
                .get(format!("http://{addr}/us145/history"))
                .send()
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(history["snapshots"].as_array().unwrap().len(), 1);

        srv.abort();
        up_srv.abort();
        let _ = fs::remove_dir_all(&tmp).await;
    }

    #[tokio::test]
    async fn stats_backfill_caps_uncached_work_and_persists_progress() {
        let tmp = std::env::temp_dir().join(format!(
            "gt-reflector-stats-cap-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let archive = Archive::new(tmp.clone());
        let base_ts = 1_789_000_000_u64;
        let slot = archive::SNAPSHOT_SLOT_SECS;

        archive
            .record("en100", ISLANDS_FILE, base_ts, SAMPLE_ISLANDS_V1.as_bytes())
            .await
            .unwrap();
        for idx in 0..3_u64 {
            let ts = base_ts + idx * slot;
            let players = format!("101,Alpha,10,{},1,1\n", 1000 + idx * 100);
            let towns = format!("1,101,TownA,500,500,1,{}\n", 1000 + idx * 100);
            archive
                .record("en100", "players.txt", ts, players.as_bytes())
                .await
                .unwrap();
            archive
                .record("en100", "alliances.txt", ts, SAMPLE_ALLIANCES_V1.as_bytes())
                .await
                .unwrap();
            archive
                .record("en100", "towns.txt", ts, towns.as_bytes())
                .await
                .unwrap();
        }

        // First call capped at 2 uncached -> returns newest 2 points, partial = true
        let pass1 = compute_and_cache_stats(&archive, "en100", 10, 2).await;
        assert_eq!(pass1.total_timeline_points, 3);
        assert_eq!(pass1.computed_count, 2);
        assert!(pass1.partial);
        assert_eq!(pass1.points.len(), 2);
        assert_eq!(pass1.points[0].total_points, 1100);
        assert_eq!(pass1.points[1].total_points, 1200);

        // Second call finishes remaining 1 from disk cache + computes oldest -> partial = false
        let pass2 = compute_and_cache_stats(&archive, "en100", 10, 2).await;
        assert_eq!(pass2.total_timeline_points, 3);
        assert_eq!(pass2.computed_count, 3);
        assert!(!pass2.partial);
        assert_eq!(pass2.points.len(), 3);
        assert_eq!(pass2.points[0].total_points, 1000);

        let _ = fs::remove_dir_all(&tmp).await;
    }

    #[test]
    fn outcome_label_surfaces_archive_failures_and_disabled_mode() {
        assert_eq!(
            outcome_label(LiveFetchSource::Upstream, ArchiveWriteOutcome::Failed),
            "failed"
        );
        assert_eq!(
            outcome_label(LiveFetchSource::Upstream, ArchiveWriteOutcome::Disabled),
            "cached"
        );
        assert_eq!(
            outcome_label(
                LiveFetchSource::Upstream,
                ArchiveWriteOutcome::Recorded(RecordOutcome::Stored)
            ),
            "stored"
        );
    }
}
