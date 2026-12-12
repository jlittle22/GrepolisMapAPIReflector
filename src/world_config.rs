use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use tokio::fs;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UnitSpeedEntry {
    pub id: String,
    pub name: String,
    pub speed: f64,
    pub is_naval: bool,
    pub flying: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WorldConfig {
    pub server: String,
    pub world_speed: f64,
    pub unit_speed: f64,
    pub setup_seconds: f64,
    pub units: Vec<UnitSpeedEntry>,
}

#[derive(Debug, Deserialize)]
struct RawUnit {
    id: Option<String>,
    name: Option<String>,
    speed: Option<f64>,
    build_time: Option<f64>,
    is_naval: Option<bool>,
    flying: Option<bool>,
    is_npc_unit_only: Option<bool>,
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn unit_category_order(u: &UnitSpeedEntry) -> u8 {
    if u.is_naval {
        0
    } else if u.flying {
        1
    } else {
        2
    }
}

/// Decompresses gzip-encoded bytes (detected via the `1f 8b` magic header) or returns plain bytes.
pub fn maybe_gunzip(raw: &[u8]) -> Result<Vec<u8>, String> {
    if raw.len() >= 2 && raw[0] == 0x1f && raw[1] == 0x8b {
        let mut decoder = GzDecoder::new(raw);
        let mut out = Vec::new();
        decoder
            .read_to_end(&mut out)
            .map_err(|err| format!("gzip decode failed: {err}"))?;
        Ok(out)
    } else {
        Ok(raw.to_vec())
    }
}

/// Parses Grepolis's `/data/units.json(.gz)` into a compact immutable [`WorldConfig`].
pub fn parse_units_json(server: &str, raw_bytes: &[u8]) -> Result<WorldConfig, String> {
    let plain = maybe_gunzip(raw_bytes)?;
    let map: HashMap<String, RawUnit> =
        serde_json::from_slice(&plain).map_err(|err| format!("invalid units.json: {err}"))?;

    let cs_speed = map.get("colonize_ship").and_then(|u| u.speed);
    let sword_speed = map.get("sword").and_then(|u| u.speed);
    let unit_speed = if let Some(s) = cs_speed.filter(|&s| s > 0.0) {
        round2(s / 3.0)
    } else if let Some(s) = sword_speed.filter(|&s| s > 0.0) {
        round2(s / 8.0)
    } else {
        1.0
    };

    let sword_bt = map.get("sword").and_then(|u| u.build_time);
    let cs_bt = map.get("colonize_ship").and_then(|u| u.build_time);
    let world_speed = if let Some(bt) = sword_bt.filter(|&bt| bt > 0.0) {
        round2(1080.0 / bt)
    } else if let Some(bt) = cs_bt.filter(|&bt| bt > 0.0) {
        round2(64800.0 / bt)
    } else {
        unit_speed
    };

    let mut units: Vec<UnitSpeedEntry> = map
        .into_iter()
        .filter_map(|(key, u)| {
            let speed = u.speed?;
            if speed <= 0.0 || u.is_npc_unit_only == Some(true) {
                return None;
            }
            let id = u.id.unwrap_or(key);
            let name = u.name.unwrap_or_else(|| id.clone());
            Some(UnitSpeedEntry {
                id,
                name,
                speed,
                is_naval: u.is_naval.unwrap_or(false),
                flying: u.flying.unwrap_or(false),
            })
        })
        .collect();

    if units.is_empty() {
        return Err("units.json contained no movable units".to_string());
    }

    units.sort_by(|a, b| {
        unit_category_order(a)
            .cmp(&unit_category_order(b))
            .then_with(|| a.speed.total_cmp(&b.speed))
            .then_with(|| a.id.cmp(&b.id))
    });

    Ok(WorldConfig {
        server: server.to_ascii_lowercase(),
        world_speed,
        unit_speed,
        setup_seconds: round2(900.0 / unit_speed),
        units,
    })
}

pub fn config_path(base_dir: &Path, server: &str) -> PathBuf {
    base_dir
        .join(server.to_ascii_lowercase())
        .join("world-config.json")
}

/// Reads an already-stored immutable world config from disk / GCS FUSE mount if present.
pub async fn read_stored(base_dir: &Path, server: &str) -> Option<Vec<u8>> {
    let path = config_path(base_dir, server);
    fs::read(path).await.ok()
}

/// Persists the world config ONCE per world using an atomic temp-file + rename write.
/// If the file already exists (e.g. written by another instance), leaves it untouched.
pub async fn write_once(base_dir: &Path, server: &str, json_bytes: &[u8]) -> std::io::Result<()> {
    let path = config_path(base_dir, server);
    if fs::metadata(&path).await.is_ok() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    fs::write(&tmp_path, json_bytes).await?;
    if let Err(err) = fs::rename(&tmp_path, &path).await {
        let _ = fs::remove_file(&tmp_path).await;
        if fs::metadata(&path).await.is_ok() {
            return Ok(());
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;

    const SAMPLE_US145: &str = r#"{
        "militia": {"id":"militia","name":"Militia","speed":0,"build_time":2,"is_naval":false,"is_npc_unit_only":false},
        "sword": {"id":"sword","name":"Swordsman","speed":32,"build_time":270,"is_naval":false,"flying":null,"is_npc_unit_only":false},
        "colonize_ship": {"id":"colonize_ship","name":"Colony ship","speed":12,"build_time":16200,"is_naval":true,"flying":false,"is_npc_unit_only":false},
        "harpy": {"id":"harpy","name":"Harpy","speed":112,"build_time":2520,"is_naval":false,"flying":true,"is_npc_unit_only":false},
        "npc_boss": {"id":"npc_boss","name":"NPC","speed":50,"build_time":100,"is_naval":false,"flying":false,"is_npc_unit_only":true}
    }"#;

    #[test]
    fn parses_us145_units_and_derives_4x_speeds() {
        let cfg = parse_units_json("US145", SAMPLE_US145.as_bytes()).expect("should parse");
        assert_eq!(cfg.server, "us145");
        assert!((cfg.unit_speed - 4.0).abs() < 1e-6);
        assert!((cfg.world_speed - 4.0).abs() < 1e-6);
        assert!((cfg.setup_seconds - 225.0).abs() < 1e-6);
        // militia (speed 0) and npc_boss (npc only) excluded; sorted naval -> flying -> land
        let ids: Vec<&str> = cfg.units.iter().map(|u| u.id.as_str()).collect();
        assert_eq!(ids, vec!["colonize_ship", "harpy", "sword"]);
    }

    #[test]
    fn parses_split_world_and_unit_speeds() {
        let raw = r#"{
            "sword": {"id":"sword","name":"Swordsman","speed":24,"build_time":540,"is_naval":false,"flying":false},
            "colonize_ship": {"id":"colonize_ship","name":"Colony ship","speed":9,"build_time":32400,"is_naval":true,"flying":false}
        }"#;
        let cfg = parse_units_json("en999", raw.as_bytes()).expect("should parse");
        assert!((cfg.unit_speed - 3.0).abs() < 1e-6);
        assert!((cfg.world_speed - 2.0).abs() < 1e-6);
        assert!((cfg.setup_seconds - 300.0).abs() < 1e-6);
    }

    #[test]
    fn decodes_gzip_units_payload() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(SAMPLE_US145.as_bytes()).unwrap();
        let gz = encoder.finish().unwrap();
        let cfg = parse_units_json("us145", &gz).expect("should gunzip and parse");
        assert!((cfg.unit_speed - 4.0).abs() < 1e-6);
        assert_eq!(cfg.units.len(), 3);
    }

    #[tokio::test]
    async fn write_once_persists_and_does_not_overwrite() {
        let tmp = std::env::temp_dir().join(format!("gtmap-wc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp).await;

        let first = br#"{"server":"us145","unitSpeed":4}"#;
        let second = br#"{"server":"us145","unitSpeed":99}"#;

        write_once(&tmp, "US145", first).await.unwrap();
        write_once(&tmp, "us145", second).await.unwrap();

        let stored = read_stored(&tmp, "us145").await.expect("stored");
        assert_eq!(stored, first);

        let _ = fs::remove_dir_all(&tmp).await;
    }
}
