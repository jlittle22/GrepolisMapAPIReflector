#![warn(clippy::pedantic)]

mod admin;
mod archive;
mod canvas;
mod entity_history;
mod font5x7;
mod minimap;
mod offset_data;
mod screenshot;
mod world_config;

use archive::{Archive, RecordOutcome};
use entity_history::{
    empty_response_bytes, query_entity_history, EntityHistoryCache, EntityKind, HistoryRange,
};
use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Path, Query},
    http::{header, HeaderValue, Method, Response, StatusCode},
    response::{AppendHeaders, IntoResponse},
    routing::{get, post},
    Extension, Json, Router,
};
use bytes::Bytes;
use lazy_static::lazy_static;
use regex::Regex;
use reqwest::{redirect::Policy, Client};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{fs, sync::RwLock};
use tower_http::cors::CorsLayer;
use tracing::{info, warn};

const DEFAULT_LISTEN_ADDR: &str = "0.0.0.0:3000";
const DEFAULT_UPSTREAM_URL_TEMPLATE: &str = "https://{server}.grepolis.com/data/{datafile}";
const DEFAULT_CACHE_DIR: &str = "./cache";
const DEFAULT_CACHE_EXPIRY_SECS: u64 = 15 * 60; // 15 minutes
/// `/capture` refetches anything older than this, so a scheduled capture always checks
/// upstream instead of archiving whatever a visitor happened to leave in the cache.
const DEFAULT_CAPTURE_MAX_AGE_SECS: u64 = 5 * 60;
const DEFAULT_LISTING_TTL_SECS: u64 = 60;
const MAX_FILES_IN_RAM_CACHE: usize = 25;
/// largest screenshot scene accepted, in bytes
const MAX_SCREENSHOT_SCENE: usize = 8 * 1024 * 1024;
/// most towns a minimap URL may list
const MAX_MINIMAP_TOWNS: usize = 2000;
lazy_static! {
    static ref SERVER_REGEX: Regex = Regex::new(r"^[a-zA-Z]{2}\d{1,3}$").unwrap();
    /// `1868-3135-3503.png`: the town ids to highlight
    static ref MINIMAP_REGEX: Regex = Regex::new(r"^\d{1,9}(-\d{1,9})*\.png$").unwrap();
    /// `0123456789abcdef.png`, see `screenshot::id`
    static ref SCREENSHOT_REGEX: Regex = Regex::new(r"^[0-9a-f]{16}\.png$").unwrap();
    static ref DATAFILE_WHITELIST: Vec<&'static str> =
        vec!["players.txt", "towns.txt", "alliances.txt", "islands.txt"];
}

const ALLOWED_CORS_ORIGINS: [&str; 2] = [
    "https://grasstouchers.gg",
    "https://map.grasstouchers.gg",
];

fn build_cors_layer() -> CorsLayer {
    let origins: Vec<HeaderValue> = ALLOWED_CORS_ORIGINS
        .iter()
        .map(|origin| origin.parse::<HeaderValue>().unwrap())
        .collect();
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([Method::GET, Method::POST])
}

fn build_router(app_state: Arc<AppState>) -> Router {
    Router::new()
        .route("/health", get(handle_health))
        .route("/admin/worlds", get(admin::handle_admin_worlds))
        .route("/admin/worlds/{server}", get(admin::handle_admin_world_detail))
        .route(
            "/admin/worlds/{server}/stats",
            get(admin::handle_admin_world_stats),
        )
        .route(
            "/admin/worlds/{server}/capture",
            post(admin::handle_admin_world_capture),
        )
        .route(
            "/admin/worlds/{server}/cache-bust",
            post(admin::handle_admin_world_cache_bust),
        )
        .route(
            "/screenshots",
            post(handle_screenshot_upload).layer(DefaultBodyLimit::max(MAX_SCREENSHOT_SCENE)),
        )
        .route("/screenshots/{file}", get(handle_screenshot))
        .route("/{server}/world-config.json", get(handle_world_config))
        .route("/{server}/history", get(handle_history))
        .route("/{server}/entity-history", get(handle_entity_history))
        .route("/{server}/capture", get(handle_capture))
        .route("/{server}/minimap/{towns}", get(handle_minimap))
        .route("/{server}/{datafile}", get(handle_request))
        .layer(build_cors_layer())
        .layer(Extension(app_state))
}

#[tokio::main]
async fn main() {
    // Initialize the tracing subscriber
    tracing_subscriber::fmt::init();
    // let subscriber = tracing_subscriber::fmt().json().finish();
    // tracing::subscriber::set_global_default(subscriber).unwrap();

    // Initialize the config, cache, and HTTP client
    let config = ReflectorConfig::from_env();
    let listen_address = config.listen_addr.clone();
    let app_state = Arc::new(AppState::new(config).await);

    let app = build_router(app_state);

    // run our app with hyper, listening globally on port 3000 by default
    info!("listening on {listen_address}");
    let listener = tokio::net::TcpListener::bind(&listen_address)
        .await
        .expect("Failed to build tokio TCP listener");
    axum::serve(listener, app)
        .await
        .expect("Failed to start axum server");
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReflectorConfig {
    listen_addr: String,
    upstream_url_template: String,
    cache_dir: PathBuf,
    cache_expiry: Duration,
    capture_max_age: Duration,
    listing_ttl: Duration,
    admin_secret: Option<String>,
}

impl ReflectorConfig {
    fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let non_empty = |key: &str| {
            lookup(key)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        };
        let parse_secs = |key: &str, default_secs: u64| -> Duration {
            match non_empty(key) {
                Some(raw) => match raw.parse::<u64>() {
                    Ok(secs) => Duration::from_secs(secs),
                    Err(err) => {
                        warn!(
                            env = key,
                            value = %raw,
                            %err,
                            default_secs,
                            "invalid duration env var; falling back to default"
                        );
                        Duration::from_secs(default_secs)
                    }
                },
                None => Duration::from_secs(default_secs),
            }
        };

        let listen_addr =
            non_empty("LISTEN_ADDR").unwrap_or_else(|| DEFAULT_LISTEN_ADDR.to_owned());
        let upstream_url_template = non_empty("UPSTREAM_URL_TEMPLATE")
            .unwrap_or_else(|| DEFAULT_UPSTREAM_URL_TEMPLATE.to_owned());
        let cache_dir = PathBuf::from(
            non_empty("CACHE_DIR").unwrap_or_else(|| DEFAULT_CACHE_DIR.to_owned()),
        );
        let cache_expiry = parse_secs("CACHE_EXPIRY_SECS", DEFAULT_CACHE_EXPIRY_SECS);
        let capture_max_age = parse_secs("CAPTURE_MAX_AGE_SECS", DEFAULT_CAPTURE_MAX_AGE_SECS);
        let listing_ttl = parse_secs("LISTING_TTL_SECS", DEFAULT_LISTING_TTL_SECS);
        let admin_secret = non_empty("REFLECTOR_ADMIN_SECRET");

        Self {
            listen_addr,
            upstream_url_template,
            cache_dir,
            cache_expiry,
            capture_max_age,
            listing_ttl,
            admin_secret,
        }
    }

    fn upstream_url(&self, server: &str, datafile: &str) -> String {
        self.upstream_url_template
            .replace("{server}", server)
            .replace("{datafile}", datafile)
    }
}

struct AppState {
    started_at: Instant,
    cache: RwLock<HashMap<String, CacheEntry>>,
    failed_cache: RwLock<HashMap<String, Instant>>,
    /// Immutable per-world speed & unit config JSON, fetched once per world.
    world_config_cache: RwLock<HashMap<String, Bytes>>,
    entity_history_cache: EntityHistoryCache,
    client: Client,
    config: ReflectorConfig,
    /// Persistent directory for write-once `{server}/world-config.json` (GCS mount if configured).
    world_config_dir: PathBuf,
    /// rendered screenshots, `ID.png`
    screenshot_dir: PathBuf,
    archive: Option<Archive>,
}

impl AppState {
    async fn new(config: ReflectorConfig) -> Self {
        // Create the HTTP client with custom headers
        let client = Client::builder()
            .user_agent("YourCustomUserAgent")
            .gzip(true)
            .deflate(true)
            .redirect(Policy::none())
            .build()
            .expect("Failed to build reqwest client");
        // Set up the cache directory
        fs::create_dir_all(&config.cache_dir).await.unwrap();
        let archive = std::env::var_os("SNAPSHOT_DIR").map(|dir| {
            info!("archiving snapshots to {}", dir.to_string_lossy());
            Archive::with_listing_ttl(dir.into(), config.listing_ttl)
        });
        if archive.is_none() {
            info!("SNAPSHOT_DIR not set, snapshot archiving disabled");
        }
        // next to the archive so screenshots and immutable world configs outlive the container
        let world_config_dir: PathBuf = std::env::var_os("SNAPSHOT_DIR")
            .map_or_else(|| config.cache_dir.clone(), PathBuf::from);
        let screenshot_dir: PathBuf = std::env::var_os("SNAPSHOT_DIR").map_or_else(
            || "./screenshots".into(),
            |dir| PathBuf::from(dir).join("screenshots"),
        );
        fs::create_dir_all(&screenshot_dir).await.unwrap();
        Self {
            started_at: Instant::now(),
            cache: RwLock::new(HashMap::new()),
            failed_cache: RwLock::new(HashMap::new()),
            world_config_cache: RwLock::new(HashMap::new()),
            entity_history_cache: EntityHistoryCache::new(),
            client,
            config,
            world_config_dir,
            screenshot_dir,
            archive,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    status: &'static str,
    uptime_sec: u64,
    version: &'static str,
    cache: HealthCacheInfo,
    archive: HealthArchiveInfo,
    screenshots: HealthScreenshotsInfo,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthCacheInfo {
    ram_entries: usize,
    ram_capacity: usize,
    failed_entries: usize,
    world_configs_cached: usize,
    expiry_secs: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthArchiveInfo {
    enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthScreenshotsInfo {
    ready: bool,
}

async fn handle_health(Extension(state): Extension<Arc<AppState>>) -> Response<Body> {
    let ram_entries = state.cache.read().await.len();
    let failed_entries = state.failed_cache.read().await.len();
    let world_configs_cached = state.world_config_cache.read().await.len();
    let screenshots_ready = fs::metadata(&state.screenshot_dir)
        .await
        .is_ok_and(|meta| meta.is_dir());

    let payload = HealthResponse {
        status: "ok",
        uptime_sec: state.started_at.elapsed().as_secs(),
        version: env!("CARGO_PKG_VERSION"),
        cache: HealthCacheInfo {
            ram_entries,
            ram_capacity: MAX_FILES_IN_RAM_CACHE,
            failed_entries,
            world_configs_cached,
            expiry_secs: state.config.cache_expiry.as_secs(),
        },
        archive: HealthArchiveInfo {
            enabled: state.archive.is_some(),
        },
        screenshots: HealthScreenshotsInfo {
            ready: screenshots_ready,
        },
    };

    (
        StatusCode::OK,
        AppendHeaders([(header::CACHE_CONTROL, "no-store")]),
        Json(payload),
    )
        .into_response()
}

struct CacheEntry {
    data: Bytes,
    timestamp: Instant,
    /// upstream `Last-Modified` in unix seconds, 0 if unknown
    last_modified: u64,
}

#[derive(Deserialize)]
struct SnapshotQuery {
    at: Option<u64>,
}

#[derive(Serialize)]
struct History {
    server: String,
    snapshots: Vec<u64>,
}

async fn handle_request(
    Path((server, datafile)): Path<(String, String)>,
    Query(query): Query<SnapshotQuery>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    // Validate the server parameter
    if !SERVER_REGEX.is_match(&server) {
        return StatusCode::NOT_FOUND.into_response();
    }
    // Validate the datafile parameter
    if !DATAFILE_WHITELIST.contains(&datafile.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }

    if let Some(at) = query.at {
        return snapshot_at(&state, &server, &datafile, at).await;
    }
    match get_live(&state, &server, &datafile, state.config.cache_expiry).await {
        Ok((data, last_modified)) => {
            (StatusCode::OK, last_modified_header(last_modified), data).into_response()
        }
        Err(status) => status.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntityHistoryQuery {
    town_id: Option<u32>,
    island_id: Option<u32>,
    range: Option<String>,
}

async fn handle_history(
    Path(server): Path<String>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if !SERVER_REGEX.is_match(&server) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(archive) = &state.archive else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let snapshots = archive.timeline(&server).await;
    Json(History { server, snapshots }).into_response()
}

async fn handle_entity_history(
    Path(server): Path<String>,
    Query(query): Query<EntityHistoryQuery>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if !SERVER_REGEX.is_match(&server) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let server = server.to_ascii_lowercase();
    let (kind, id) = match (query.town_id, query.island_id) {
        (Some(tid), None) => (EntityKind::Town, tid),
        (None, Some(iid)) => (EntityKind::Island, iid),
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "error": "Specify either townId or islandId" })),
            )
                .into_response();
        }
    };
    let Some(range) = HistoryRange::parse(query.range.as_deref()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "Range must be 7d, 30d, or all" })),
        )
            .into_response();
    };

    let Some(archive) = &state.archive else {
        let bytes = empty_response_bytes(&server, kind, id, range, false);
        return (
            StatusCode::OK,
            AppendHeaders([
                (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ]),
            bytes,
        )
            .into_response();
    };

    let result = query_entity_history(
        archive,
        &state.entity_history_cache,
        &server,
        kind,
        id,
        range,
    )
    .await;

    let cache_control = if result.cacheable {
        "public, max-age=300"
    } else {
        "no-store"
    };

    (
        StatusCode::OK,
        AppendHeaders([
            (header::CONTENT_TYPE, "application/json; charset=utf-8"),
            (header::CACHE_CONTROL, cache_control),
        ]),
        result.bytes,
    )
        .into_response()
}

/// Immutable per-world speed & unit metadata, fetched once from Grepolis `units.json.gz`
/// and stored permanently under `{world_config_dir}/{server}/world-config.json` + RAM.
async fn handle_world_config(
    Path(server): Path<String>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if !SERVER_REGEX.is_match(&server) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let server = server.to_ascii_lowercase();
    let json_headers = [
        (header::CONTENT_TYPE, "application/json; charset=utf-8"),
        (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
    ];

    // 1. Permanent in-memory cache
    if let Some(cached) = state.world_config_cache.read().await.get(&server).cloned() {
        return (StatusCode::OK, json_headers, cached).into_response();
    }

    // 2. Write-once persistent storage (GCS FUSE mount or local cache)
    if let Some(stored) = world_config::read_stored(&state.world_config_dir, &server).await {
        let bytes = Bytes::from(stored);
        state
            .world_config_cache
            .write()
            .await
            .insert(server.clone(), bytes.clone());
        info!(
            result = "success",
            reason = "world-config disk cache",
            server
        );
        return (StatusCode::OK, json_headers, bytes).into_response();
    }

    // 3. First time ever seeing this world: fetch units.json.gz once from Grepolis
    let cache_key = format!("{server}/world-config.json");
    if let Some(failed_at) = get_from_failed_cache(&state, &cache_key).await {
        if failed_at.elapsed() < state.config.cache_expiry {
            return StatusCode::BAD_GATEWAY.into_response();
        }
    }

    let Some((raw_bytes, _)) = fetch_upstream(&state, &server, "units.json.gz").await else {
        update_failed_cache(&state, &cache_key).await;
        warn!(result = "fail", reason = "units.json.gz upstream", server);
        return StatusCode::BAD_GATEWAY.into_response();
    };

    let config = match world_config::parse_units_json(&server, &raw_bytes) {
        Ok(cfg) => cfg,
        Err(reason) => {
            warn!(result = "fail", reason = "units.json parse", %reason, server);
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };

    let Ok(serialized) = serde_json::to_vec(&config) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if let Err(err) = world_config::write_once(&state.world_config_dir, &server, &serialized).await
    {
        warn!(result = "warn", reason = "world-config persist failed", %err, server);
    }

    let bytes = Bytes::from(serialized);
    state
        .world_config_cache
        .write()
        .await
        .insert(server.clone(), bytes.clone());
    info!(
        result = "success",
        reason = "world-config fetched once",
        server,
        unit_speed = config.unit_speed,
        world_speed = config.world_speed,
        units = config.units.len()
    );
    (StatusCode::OK, json_headers, bytes).into_response()
}

async fn handle_capture(
    Path(server): Path<String>,
    Extension(state): Extension<Arc<AppState>>,
) -> StatusCode {
    if !SERVER_REGEX.is_match(&server) {
        return StatusCode::NOT_FOUND;
    }
    let max_age = state.config.capture_max_age;
    let results = tokio::join!(
        get_live(&state, &server, "players.txt", max_age),
        get_live(&state, &server, "alliances.txt", max_age),
        get_live(&state, &server, "towns.txt", max_age),
        get_live(&state, &server, "islands.txt", max_age),
    );
    if [results.0, results.1, results.2, results.3]
        .iter()
        .all(Result::is_ok)
    {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::BAD_GATEWAY
    }
}

/// Render a screenshot scene (see `screenshot`) and store it as `ID.png`. Answers with the id,
/// which the map has already worked out and copied as a link.
async fn handle_screenshot_upload(
    Extension(state): Extension<Arc<AppState>>,
    scene: Bytes,
) -> Response<Body> {
    let id = screenshot::id(&scene);
    let path = state.screenshot_dir.join(format!("{id}.png"));
    if fs::metadata(&path).await.is_ok() {
        return (StatusCode::OK, id).into_response();
    }
    let Ok(scene) = String::from_utf8(scene.to_vec()) else {
        return (StatusCode::BAD_REQUEST, "scene isn't UTF-8").into_response();
    };
    let png = match tokio::task::spawn_blocking(move || screenshot::render(&scene)).await {
        Ok(Ok(png)) => png,
        Ok(Err(reason)) => {
            warn!(result = "fail", reason = "bad screenshot scene", %reason);
            return (StatusCode::BAD_REQUEST, reason).into_response();
        }
        Err(err) => {
            warn!(result = "fail", reason = "screenshot render panicked", %err);
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    if let Err(err) = fs::write(&path, &png).await {
        warn!(result = "fail", reason = "screenshot write", %err, id);
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    info!(
        result = "success",
        reason = "screenshot stored",
        id,
        bytes = png.len()
    );
    (StatusCode::CREATED, id).into_response()
}

async fn handle_screenshot(
    Path(file): Path<String>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if !SCREENSHOT_REGEX.is_match(&file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match fs::read(state.screenshot_dir.join(&file)).await {
        Ok(png) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                // the id is the scene's hash, so a stored screenshot never changes
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            png,
        )
            .into_response(),
        Err(_) => StatusCode::NOT_FOUND.into_response(),
    }
}

/// A PNG minimap of the current data zoomed to the given towns, see `minimap::render`.
async fn handle_minimap(
    Path((server, towns)): Path<(String, String)>,
    Extension(state): Extension<Arc<AppState>>,
) -> Response<Body> {
    if !SERVER_REGEX.is_match(&server) || !MINIMAP_REGEX.is_match(&towns) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let selected: HashSet<u32> = towns
        .trim_end_matches(".png")
        .split('-')
        .filter_map(|id| id.parse().ok())
        .collect();
    if selected.len() > MAX_MINIMAP_TOWNS {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let max_age = state.config.cache_expiry;
    let (towns_txt, islands_txt) = tokio::join!(
        get_live(&state, &server, "towns.txt", max_age),
        get_live(&state, &server, "islands.txt", max_age),
    );
    let (Ok((towns_txt, _)), Ok((islands_txt, _))) = (towns_txt, islands_txt) else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let towns_txt = String::from_utf8_lossy(&towns_txt);
    let islands_txt = String::from_utf8_lossy(&islands_txt);
    match minimap::render(&towns_txt, &islands_txt, &selected) {
        Some(png) => {
            info!(
                result = "success",
                reason = "minimap",
                server,
                towns = selected.len()
            );
            (
                [
                    (header::CONTENT_TYPE, "image/png"),
                    // towns rarely move, and forums may fetch the image on every view
                    (header::CACHE_CONTROL, "public, max-age=3600"),
                ],
                png,
            )
                .into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Serve an archived version as-is; the stored gzip becomes the response's content encoding.
async fn snapshot_at(state: &AppState, server: &str, datafile: &str, at: u64) -> Response<Body> {
    let Some(archive) = &state.archive else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(version) = archive.at(server, datafile, at).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match archive.read_gz(&version).await {
        Ok(gz) => (
            [
                (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
                (header::CONTENT_ENCODING, "gzip"),
            ],
            last_modified_header(version.lm),
            gz,
        )
            .into_response(),
        Err(err) => {
            warn!(result = "fail", reason = "archive read", %err, server, datafile);
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Populates the immutable per-world speed & unit config once if not already cached.
pub(crate) async fn ensure_world_config_cached(state: &AppState, server: &str) -> Option<Bytes> {
    let server = server.to_ascii_lowercase();
    if let Some(cached) = state.world_config_cache.read().await.get(&server).cloned() {
        return Some(cached);
    }
    if let Some(stored) = world_config::read_stored(&state.world_config_dir, &server).await {
        let bytes = Bytes::from(stored);
        state
            .world_config_cache
            .write()
            .await
            .insert(server, bytes.clone());
        return Some(bytes);
    }
    let (raw_bytes, _) = fetch_upstream(state, &server, "units.json.gz").await?;
    let config = world_config::parse_units_json(&server, &raw_bytes).ok()?;
    let serialized = serde_json::to_vec(&config).ok()?;
    if let Err(err) = world_config::write_once(&state.world_config_dir, &server, &serialized).await
    {
        warn!(result = "warn", reason = "world-config persist failed", %err, server);
    }
    let bytes = Bytes::from(serialized);
    state
        .world_config_cache
        .write()
        .await
        .insert(server, bytes.clone());
    Some(bytes)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveFetchSource {
    RamCache,
    DiskCache,
    Upstream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ArchiveWriteOutcome {
    Disabled,
    Recorded(RecordOutcome),
    Failed,
}

pub(crate) struct LiveFetchOutcome {
    pub data: Bytes,
    pub last_modified: u64,
    pub bytes: u64,
    pub hash: Option<String>,
    pub source: LiveFetchSource,
    pub archive_outcome: ArchiveWriteOutcome,
}

pub(crate) async fn get_live_with_outcome(
    state: &AppState,
    server: &str,
    datafile: &str,
    max_age: Duration,
    bypass_failed_cache: bool,
) -> Result<LiveFetchOutcome, StatusCode> {
    let cache_key = format!("{server}/{datafile}");

    // Check if there is a cached failure
    if !bypass_failed_cache {
        if let Some(failed_response) = get_from_failed_cache(state, &cache_key).await {
            if failed_response.elapsed() < state.config.cache_expiry {
                info!(result = "fail", reason = "cache", server, datafile);
                return Err(StatusCode::BAD_GATEWAY);
            }
        }
    }

    // Check if response is cached in RAM
    if !max_age.is_zero() {
        if let Some((data, last_modified)) = get_from_ram_cache(state, &cache_key, max_age).await {
            info!(result = "success", reason = "ram cache", server, datafile);
            let bytes = data.len() as u64;
            return Ok(LiveFetchOutcome {
                data,
                last_modified,
                bytes,
                hash: None,
                source: LiveFetchSource::RamCache,
                archive_outcome: ArchiveWriteOutcome::Disabled,
            });
        }
        // Check if response is cached on disk
        if let Some((data, last_modified)) = get_from_disk_cache(state, &cache_key, max_age).await
        {
            info!(result = "success", reason = "file cache", server, datafile);
            update_ram_cache(state, &cache_key, &data, last_modified).await;
            let bytes = data.len() as u64;
            return Ok(LiveFetchOutcome {
                data,
                last_modified,
                bytes,
                hash: None,
                source: LiveFetchSource::DiskCache,
                archive_outcome: ArchiveWriteOutcome::Disabled,
            });
        }
    }

    // Fetch from the external API
    let Some((data, last_modified)) = fetch_upstream(state, server, datafile).await else {
        update_failed_cache(state, &cache_key).await;
        info!(result = "fail", reason = "upstream", server, datafile);
        return Err(StatusCode::BAD_GATEWAY);
    };
    let (data, last_modified, archive_outcome) =
        archive_and_pick_newest(state, server, datafile, last_modified, data).await;
    let (data, last_modified) = keep_newer_cached(state, &cache_key, data, last_modified).await;
    let hash = Some(archive::canonical_hash(&data));
    update_disk_cache(state, &cache_key, &data, last_modified).await;
    update_ram_cache(state, &cache_key, &data, last_modified).await;
    let bytes = data.len() as u64;
    info!(result = "success", reason = "upstream", server, datafile);
    Ok(LiveFetchOutcome {
        data,
        last_modified,
        bytes,
        hash,
        source: LiveFetchSource::Upstream,
        archive_outcome,
    })
}

async fn get_live(
    state: &AppState,
    server: &str,
    datafile: &str,
    max_age: Duration,
) -> Result<(Bytes, u64), StatusCode> {
    let outcome = get_live_with_outcome(state, server, datafile, max_age, false).await?;
    Ok((outcome.data, outcome.last_modified))
}

/// `Last-Modified` for a copy upstream generated at `last_modified` (unix seconds), if known.
fn last_modified_header(last_modified: u64) -> AppendHeaders<Option<(header::HeaderName, String)>> {
    AppendHeaders((last_modified > 0).then(|| {
        (
            header::LAST_MODIFIED,
            httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(last_modified)),
        )
    }))
}

/// Upstream round-robins between nodes that regenerate at different times, so a fetch can
/// return an older copy than one already archived. Never hand that older copy out.
async fn archive_and_pick_newest(
    state: &AppState,
    server: &str,
    datafile: &str,
    last_modified: u64,
    data: Bytes,
) -> (Bytes, u64, ArchiveWriteOutcome) {
    let Some(archive) = &state.archive else {
        return (data, last_modified, ArchiveWriteOutcome::Disabled);
    };
    let recorded = match archive.record(server, datafile, last_modified, &data).await {
        Ok(outcome) => {
            info!(archive = ?outcome, last_modified, server, datafile);
            ArchiveWriteOutcome::Recorded(outcome)
        }
        Err(err) => {
            warn!(archive = "error", %err, server, datafile);
            ArchiveWriteOutcome::Failed
        }
    };
    if let Some(newest) = archive.newest(server, datafile).await {
        if newest.lm > last_modified {
            match archive.read_plain(&newest).await {
                Ok(newer) => return (newer, newest.lm, recorded),
                Err(err) => warn!(archive = "error", %err, server, datafile),
            }
        }
    }
    (data, last_modified, recorded)
}

/// The archive keeps only one version per 6-hour slot, so it can't stop a lagging node's copy
/// from replacing a newer one fetched earlier in the slot. The RAM cache still holds what this
/// instance served last, even once expired; keep serving that if it's newer.
async fn keep_newer_cached(
    state: &AppState,
    cache_key: &str,
    data: Bytes,
    last_modified: u64,
) -> (Bytes, u64) {
    let cache = state.cache.read().await;
    match cache.get(cache_key) {
        Some(entry) if entry.last_modified > last_modified => {
            (entry.data.clone(), entry.last_modified)
        }
        _ => (data, last_modified),
    }
}

async fn get_from_ram_cache(
    state: &AppState,
    cache_key: &str,
    max_age: Duration,
) -> Option<(Bytes, u64)> {
    let cache = state.cache.read().await;
    if let Some(entry) = cache.get(cache_key) {
        if entry.timestamp.elapsed() < max_age {
            // Cache hit
            return Some((entry.data.clone(), entry.last_modified));
        }
    }
    None
}

async fn get_from_disk_cache(
    state: &AppState,
    cache_key: &str,
    max_age: Duration,
) -> Option<(Bytes, u64)> {
    let cache_path = state.config.cache_dir.join(cache_key);
    if let Ok(metadata) = fs::metadata(&cache_path).await {
        if metadata.is_file() {
            if let Ok(modified) = metadata.modified() {
                if let Ok(elapsed) = modified.elapsed() {
                    if elapsed < max_age {
                        if let Ok(data) = fs::read(&cache_path).await {
                            let last_modified = fs::read_to_string(last_modified_path(&cache_path))
                                .await
                                .ok()
                                .and_then(|text| text.trim().parse().ok())
                                .unwrap_or(0);
                            return Some((Bytes::from(data), last_modified));
                        }
                    }
                }
            }
        }
    }
    None
}

async fn get_from_failed_cache(state: &AppState, cache_key: &str) -> Option<Instant> {
    let cache = state.failed_cache.read().await;
    cache.get(cache_key).copied()
}

async fn update_failed_cache(state: &AppState, cache_key: &str) {
    let mut cache = state.failed_cache.write().await;
    cache.insert(cache_key.to_string(), Instant::now());
}

/// Returns the body and upstream's `Last-Modified` in unix seconds (now, if absent).
async fn fetch_upstream(state: &AppState, server: &str, datafile: &str) -> Option<(Bytes, u64)> {
    let url = state.config.upstream_url(server, datafile);

    // Perform the HTTP GET request with custom headers
    let response = state.client.get(&url).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let last_modified = response
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok())
        .unwrap_or_else(SystemTime::now)
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since_epoch| since_epoch.as_secs());
    let data = response.bytes().await.ok()?;
    Some((data, last_modified))
}

async fn update_ram_cache(state: &AppState, cache_key: &str, data: &Bytes, last_modified: u64) {
    let mut cache = state.cache.write().await;
    // If the cache exceeds MAX_FILES_IN_RAM_CACHE, remove the least recently used entry
    if cache.len() >= MAX_FILES_IN_RAM_CACHE {
        // Simple LRU implementation
        if let Some(oldest_key) = cache
            .iter()
            .min_by_key(|entry| entry.1.timestamp)
            .map(|(k, _)| k.clone())
        {
            cache.remove(&oldest_key);
        }
    }
    // Insert the new entry
    cache.insert(
        cache_key.to_string(),
        CacheEntry {
            data: data.clone(),
            timestamp: Instant::now(),
            last_modified,
        },
    );
}

async fn update_disk_cache(state: &AppState, cache_key: &str, data: &Bytes, last_modified: u64) {
    let cache_path = state.config.cache_dir.join(cache_key);
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent).await.ok();
    }
    fs::write(last_modified_path(&cache_path), last_modified.to_string())
        .await
        .ok();
    fs::write(cache_path, data).await.ok();
}

/// The disk cache keeps each file's `Last-Modified` next to it, in `FILE.last-modified`.
fn last_modified_path(cache_path: &std::path::Path) -> PathBuf {
    let mut path = cache_path.as_os_str().to_owned();
    path.push(".last-modified");
    path.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_uses_exact_production_defaults_when_unset() {
        let cfg = ReflectorConfig::from_lookup(|_| None);
        assert_eq!(cfg.listen_addr, "0.0.0.0:3000");
        assert_eq!(
            cfg.upstream_url_template,
            "https://{server}.grepolis.com/data/{datafile}"
        );
        assert_eq!(cfg.cache_dir, PathBuf::from("./cache"));
        assert_eq!(cfg.cache_expiry, Duration::from_secs(900));
        assert_eq!(cfg.capture_max_age, Duration::from_secs(300));
        assert_eq!(cfg.listing_ttl, Duration::from_secs(60));
        assert_eq!(
            cfg.upstream_url("us145", "players.txt"),
            "https://us145.grepolis.com/data/players.txt"
        );
    }

    #[test]
    fn config_applies_valid_env_overrides() {
        let cfg = ReflectorConfig::from_lookup(|key| match key {
            "LISTEN_ADDR" => Some("127.0.0.1:4321".to_owned()),
            "UPSTREAM_URL_TEMPLATE" => {
                Some("http://127.0.0.1:9999/inst/a/{server}/data/{datafile}".to_owned())
            }
            "CACHE_DIR" => Some("/tmp/custom-cache".to_owned()),
            "CACHE_EXPIRY_SECS" => Some("2".to_owned()),
            "CAPTURE_MAX_AGE_SECS" => Some("0".to_owned()),
            "LISTING_TTL_SECS" => Some("1".to_owned()),
            _ => None,
        });
        assert_eq!(cfg.listen_addr, "127.0.0.1:4321");
        assert_eq!(cfg.cache_dir, PathBuf::from("/tmp/custom-cache"));
        assert_eq!(cfg.cache_expiry, Duration::from_secs(2));
        assert_eq!(cfg.capture_max_age, Duration::from_secs(0));
        assert_eq!(cfg.listing_ttl, Duration::from_secs(1));
        assert_eq!(
            cfg.upstream_url("en200", "units.json.gz"),
            "http://127.0.0.1:9999/inst/a/en200/data/units.json.gz"
        );
    }

    #[test]
    fn config_falls_back_on_empty_or_invalid_values() {
        let cfg = ReflectorConfig::from_lookup(|key| match key {
            "LISTEN_ADDR" => Some("   ".to_owned()),
            "UPSTREAM_URL_TEMPLATE" => Some(String::new()),
            "CACHE_DIR" => Some(" ".to_owned()),
            "CACHE_EXPIRY_SECS" => Some("not-a-number".to_owned()),
            "CAPTURE_MAX_AGE_SECS" => Some("-5".to_owned()),
            "LISTING_TTL_SECS" => Some("abc".to_owned()),
            _ => None,
        });
        assert_eq!(cfg.listen_addr, DEFAULT_LISTEN_ADDR);
        assert_eq!(cfg.upstream_url_template, DEFAULT_UPSTREAM_URL_TEMPLATE);
        assert_eq!(cfg.cache_dir, PathBuf::from(DEFAULT_CACHE_DIR));
        assert_eq!(
            cfg.cache_expiry,
            Duration::from_secs(DEFAULT_CACHE_EXPIRY_SECS)
        );
        assert_eq!(
            cfg.capture_max_age,
            Duration::from_secs(DEFAULT_CAPTURE_MAX_AGE_SECS)
        );
        assert_eq!(
            cfg.listing_ttl,
            Duration::from_secs(DEFAULT_LISTING_TTL_SECS)
        );
    }

    #[tokio::test]
    async fn cors_allows_root_and_legacy_map_origins_only() {
        let app = Router::new()
            .route("/ping", get(|| async { "ok" }))
            .layer(build_cors_layer());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        for origin in ALLOWED_CORS_ORIGINS {
            let resp = client
                .get(format!("http://{addr}/ping"))
                .header("Origin", origin)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(
                resp.headers()
                    .get("access-control-allow-origin")
                    .and_then(|v| v.to_str().ok()),
                Some(origin),
            );
        }

        let blocked = client
            .get(format!("http://{addr}/ping"))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::OK);
        assert!(blocked.headers().get("access-control-allow-origin").is_none());

        server.abort();
    }

    #[tokio::test]
    async fn health_endpoint_returns_cache_archive_and_screenshot_readiness() {
        let tmp_base = std::env::temp_dir().join(format!(
            "gt-reflector-health-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache_dir = tmp_base.join("cache");
        let screenshot_dir = tmp_base.join("screenshots");
        fs::create_dir_all(&cache_dir).await.unwrap();
        fs::create_dir_all(&screenshot_dir).await.unwrap();

        let state = Arc::new(AppState {
            started_at: Instant::now(),
            cache: RwLock::new(HashMap::new()),
            failed_cache: RwLock::new(HashMap::new()),
            world_config_cache: RwLock::new(HashMap::new()),
            entity_history_cache: EntityHistoryCache::new(),
            client: Client::new(),
            config: ReflectorConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                upstream_url_template: DEFAULT_UPSTREAM_URL_TEMPLATE.to_owned(),
                cache_dir: cache_dir.clone(),
                cache_expiry: Duration::from_secs(900),
                capture_max_age: Duration::from_secs(300),
                listing_ttl: Duration::from_secs(60),
                admin_secret: None,
            },
            world_config_dir: cache_dir,
            screenshot_dir: screenshot_dir.clone(),
            archive: Some(Archive::with_listing_ttl(
                tmp_base.clone(),
                Duration::from_secs(60),
            )),
        });

        state.cache.write().await.insert(
            "us145:towns.txt".to_owned(),
            CacheEntry {
                data: Bytes::from_static(b"ok"),
                timestamp: Instant::now(),
                last_modified: 0,
            },
        );
        state
            .world_config_cache
            .write()
            .await
            .insert("us145".to_owned(), Bytes::from_static(b"{}"));

        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();
        let resp = client
            .get(format!("http://{addr}/health"))
            .header("Origin", "https://grasstouchers.gg")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://grasstouchers.gg")
        );

        let body: serde_json::Value =
            serde_json::from_slice(&resp.bytes().await.unwrap()).unwrap();
        assert_eq!(body["status"], "ok");
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["cache"]["ramEntries"], 1);
        assert_eq!(body["cache"]["ramCapacity"], MAX_FILES_IN_RAM_CACHE);
        assert_eq!(body["cache"]["failedEntries"], 0);
        assert_eq!(body["cache"]["worldConfigsCached"], 1);
        assert_eq!(body["cache"]["expirySecs"], 900);
        assert_eq!(body["archive"]["enabled"], true);
        assert_eq!(body["screenshots"]["ready"], true);

        // Removing screenshot dir flips screenshots.ready to false without failing /health
        fs::remove_dir_all(&screenshot_dir).await.unwrap();
        let resp2 = client
            .get(format!("http://{addr}/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let body2: serde_json::Value =
            serde_json::from_slice(&resp2.bytes().await.unwrap()).unwrap();
        assert_eq!(body2["screenshots"]["ready"], false);

        server.abort();
        let _ = fs::remove_dir_all(&tmp_base).await;
    }

    #[tokio::test]
    async fn entity_history_endpoint_validates_params_and_serves_archived_series() {
        let tmp_base = std::env::temp_dir().join(format!(
            "gtmap-reflector-eh-http-test-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cache_dir = tmp_base.join("cache");
        let screenshot_dir = tmp_base.join("screenshots");
        fs::create_dir_all(&cache_dir).await.unwrap();
        fs::create_dir_all(&screenshot_dir).await.unwrap();

        let archive = Archive::with_listing_ttl(tmp_base.clone(), Duration::from_secs(60));
        let t0 = 1_789_000_000u64;
        archive
            .record("us145", "islands.txt", t0, b"77,500,500,17,19,wood,stone\n")
            .await
            .unwrap();
        archive
            .record("us145", "alliances.txt", t0, b"9,Vanguard,10000,1,1,1\n")
            .await
            .unwrap();
        archive
            .record("us145", "players.txt", t0, b"5,Zeus,9,4200,1,1\n")
            .await
            .unwrap();
        archive
            .record("us145", "towns.txt", t0, b"901,5,Olympus,500,500,0,4200\n")
            .await
            .unwrap();

        let state = Arc::new(AppState {
            started_at: Instant::now(),
            cache: RwLock::new(HashMap::new()),
            failed_cache: RwLock::new(HashMap::new()),
            world_config_cache: RwLock::new(HashMap::new()),
            entity_history_cache: EntityHistoryCache::new(),
            client: Client::new(),
            config: ReflectorConfig {
                listen_addr: "127.0.0.1:0".to_owned(),
                upstream_url_template: DEFAULT_UPSTREAM_URL_TEMPLATE.to_owned(),
                cache_dir: cache_dir.clone(),
                cache_expiry: Duration::from_secs(900),
                capture_max_age: Duration::from_secs(300),
                listing_ttl: Duration::from_secs(60),
                admin_secret: None,
            },
            world_config_dir: cache_dir,
            screenshot_dir,
            archive: Some(archive),
        });

        let app = build_router(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = Client::new();

        // Missing ID -> 400
        let bad = client
            .get(format!("http://{addr}/us145/entity-history"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        // Invalid range -> 400
        let bad_range = client
            .get(format!("http://{addr}/us145/entity-history?townId=901&range=99d"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_range.status(), StatusCode::BAD_REQUEST);

        // Valid townId -> 200
        let ok = client
            .get(format!("http://{addr}/us145/entity-history?townId=901&range=7d"))
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body: serde_json::Value = serde_json::from_slice(&ok.bytes().await.unwrap()).unwrap();
        assert_eq!(body["kind"], "town");
        assert_eq!(body["id"], 901);
        assert_eq!(body["points"][0]["points"], 4200);
        assert_eq!(body["points"][0]["playerName"], "Zeus");
        assert_eq!(body["points"][0]["allianceName"], "Vanguard");

        server.abort();
        let _ = fs::remove_dir_all(&tmp_base).await;
    }
}
