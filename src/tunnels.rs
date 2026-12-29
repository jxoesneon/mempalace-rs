//! Explicit room-to-room tunnels, persisted in the palace SQLite database.
//!
//! This is the Rust forward-port of upstream `mempalace.palace_graph`'s
//! explicit tunnel API and the reviewable proposal/prune flow in
//! `mempalace.tunnels_tool`. Upstream v3.13.0 stores records in
//! `tunnels.json`; the Rust port stores the same fields in a persistent
//! `tunnels` table beside the drawers in `vectors.db`.

use anyhow::{anyhow, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use crate::config::MempalaceConfig;
use crate::hallways::{list_hallways, Hallway};

pub const TUNNELS_SCHEMA_VERSION: i32 = 1;
pub const DEFAULT_MAX_TUNNELS: usize = 60;
pub const ENTITY_TUNNEL_MIN_COUNT: usize = 3;
pub const PROPOSAL_SCHEMA_VERSION: i32 = 2;

const MAX_STRENGTH: f64 = 5.0;
const POTENTIATION_INCREMENT: f64 = 0.05;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TunnelEndpoint {
    pub wing: String,
    pub room: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub drawer_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Tunnel {
    pub id: String,
    pub source: TunnelEndpoint,
    pub target: TunnelEndpoint,
    pub label: String,
    pub kind: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub strength: f64,
    pub stability: f64,
    pub last_activated: String,
    pub access_count: i64,
}

/// Wing normalization matching upstream `config.normalize_wing_name`.
pub fn normalize_wing_name(name: &str) -> String {
    let mut slug = String::new();
    let mut in_invalid_run = false;
    for c in name.to_lowercase().chars() {
        let c = if c == ' ' || c == '-' { '_' } else { c };
        if c.is_alphanumeric() || matches!(c, '_' | '.' | '\'') {
            slug.push(c);
            in_invalid_run = false;
        } else if !in_invalid_run {
            slug.push('_');
            in_invalid_run = true;
        }
    }
    while slug.contains("..") {
        slug = slug.replace("..", ".");
    }
    slug.chars()
        .take(120)
        .collect::<String>()
        .trim_matches(|c| c == '_' || c == '.' || c == '\'')
        .to_string()
}

fn normalized_or_original(value: &str) -> String {
    let normalized = normalize_wing_name(value);
    if normalized.is_empty() {
        value.to_string()
    } else {
        normalized
    }
}

/// SQL for the persistent explicit-tunnel table. Kept separate so tests and
/// maintenance commands can migrate a database without constructing embedders.
pub fn ensure_tunnels_schema(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS tunnels (
            id TEXT PRIMARY KEY,
            source_wing TEXT NOT NULL,
            source_room TEXT NOT NULL,
            source_drawer_id TEXT,
            target_wing TEXT NOT NULL,
            target_room TEXT NOT NULL,
            target_drawer_id TEXT,
            label TEXT NOT NULL DEFAULT '',
            kind TEXT NOT NULL DEFAULT 'explicit',
            created_at TEXT NOT NULL,
            updated_at TEXT,
            strength REAL NOT NULL DEFAULT 1.0,
            stability REAL NOT NULL DEFAULT 1.0,
            last_activated TEXT,
            access_count INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_tunnels_source ON tunnels(source_wing, source_room);
        CREATE INDEX IF NOT EXISTS idx_tunnels_target ON tunnels(target_wing, target_room);
        INSERT OR IGNORE INTO palace_meta (key, value) VALUES ('tunnels_schema_version', '1');",
    )?;
    Ok(())
}

fn utc_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

fn open_tunnels_db(config: &MempalaceConfig) -> Result<Connection> {
    let path = config.vectors_db_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    crate::vector_storage::VectorStorage::ensure_schema(&conn)?;
    ensure_tunnels_schema(&conn)?;
    Ok(conn)
}

fn require_name<'a>(value: &'a str, field: &str) -> Result<&'a str> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("{field} must be a non-empty string"));
    }
    Ok(trimmed)
}

fn endpoint_key(wing: &str, room: &str) -> String {
    format!("{wing}/{room}")
}

/// Symmetric upstream tunnel id: endpoints are sorted before hashing.
pub fn canonical_tunnel_id(
    source_wing: &str,
    source_room: &str,
    target_wing: &str,
    target_room: &str,
) -> String {
    let a = endpoint_key(source_wing, source_room);
    let b = endpoint_key(target_wing, target_room);
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    hex::encode(Sha256::digest(format!("{first}↔{second}").as_bytes()))[..16].to_string()
}

fn row_to_tunnel(row: &rusqlite::Row<'_>) -> rusqlite::Result<Tunnel> {
    let created_at: String = row.get(9)?;
    Ok(Tunnel {
        id: row.get(0)?,
        source: TunnelEndpoint {
            wing: row.get(1)?,
            room: row.get(2)?,
            drawer_id: row.get(3)?,
        },
        target: TunnelEndpoint {
            wing: row.get(4)?,
            room: row.get(5)?,
            drawer_id: row.get(6)?,
        },
        label: row.get(7)?,
        kind: row.get(8)?,
        created_at: created_at.clone(),
        updated_at: row.get(10)?,
        strength: row.get(11)?,
        stability: row.get(12)?,
        last_activated: row.get::<_, Option<String>>(13)?.unwrap_or(created_at),
        access_count: row.get(14)?,
    })
}

const TUNNEL_SELECT: &str = "SELECT id, source_wing, source_room, source_drawer_id, target_wing, target_room, target_drawer_id, label, kind, created_at, updated_at, strength, stability, last_activated, access_count FROM tunnels";

fn room_exists(conn: &Connection, wing: &str, room: &str) -> Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memories WHERE wing = ?1 AND room = ?2",
        params![wing, room],
        |r| r.get(0),
    )?;
    Ok(count > 0)
}

#[allow(clippy::too_many_arguments)]
pub fn create_tunnel(
    config: &MempalaceConfig,
    source_wing: &str,
    source_room: &str,
    target_wing: &str,
    target_room: &str,
    label: &str,
    source_drawer_id: Option<&str>,
    target_drawer_id: Option<&str>,
    kind: &str,
) -> Result<Tunnel> {
    let source_wing = require_name(source_wing, "source_wing")?;
    let source_room = require_name(source_room, "source_room")?;
    let target_wing = require_name(target_wing, "target_wing")?;
    let target_room = require_name(target_room, "target_room")?;

    let conn = open_tunnels_db(config)?;
    if kind == "explicit" {
        if !room_exists(&conn, source_wing, source_room)? {
            return Err(anyhow!(
                "Source room '{source_room}' does not exist in wing '{source_wing}'"
            ));
        }
        if !room_exists(&conn, target_wing, target_room)? {
            return Err(anyhow!(
                "Target room '{target_room}' does not exist in wing '{target_wing}'"
            ));
        }
    }

    let id = canonical_tunnel_id(source_wing, source_room, target_wing, target_room);
    let now = utc_now();
    let existing: Option<Tunnel> = conn
        .query_row(
            &format!("{TUNNEL_SELECT} WHERE id = ?1"),
            params![id],
            row_to_tunnel,
        )
        .optional()?;

    if let Some(existing) = existing {
        conn.execute(
            "UPDATE tunnels SET label = ?2, source_drawer_id = ?3, target_drawer_id = ?4, kind = ?5, updated_at = ?6 WHERE id = ?1",
            params![
                id,
                label,
                source_drawer_id,
                target_drawer_id,
                kind,
                now
            ],
        )?;
        let _ = existing;
        return Ok(conn.query_row(
            &format!("{TUNNEL_SELECT} WHERE id = ?1"),
            params![id],
            row_to_tunnel,
        )?);
    }

    conn.execute(
        "INSERT INTO tunnels (
            id, source_wing, source_room, source_drawer_id,
            target_wing, target_room, target_drawer_id,
            label, kind, created_at, updated_at, strength, stability, last_activated, access_count
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, 1.0, 1.0, ?10, 0)",
        params![
            id,
            source_wing,
            source_room,
            source_drawer_id,
            target_wing,
            target_room,
            target_drawer_id,
            label,
            kind,
            now
        ],
    )?;

    Ok(Tunnel {
        id,
        source: TunnelEndpoint {
            wing: source_wing.to_string(),
            room: source_room.to_string(),
            drawer_id: source_drawer_id.map(str::to_string),
        },
        target: TunnelEndpoint {
            wing: target_wing.to_string(),
            room: target_room.to_string(),
            drawer_id: target_drawer_id.map(str::to_string),
        },
        label: label.to_string(),
        kind: kind.to_string(),
        created_at: now.clone(),
        updated_at: None,
        strength: 1.0,
        stability: 1.0,
        last_activated: now,
        access_count: 0,
    })
}

pub fn list_tunnels(config: &MempalaceConfig, wing: Option<&str>) -> Result<Vec<Tunnel>> {
    if !config.vectors_db_path().exists() {
        return Ok(vec![]);
    }
    let conn = open_tunnels_db(config)?;
    let mut stmt = conn.prepare(&format!("{TUNNEL_SELECT} ORDER BY created_at ASC, id ASC"))?;
    let rows = stmt.query_map([], row_to_tunnel)?;
    let mut out = Vec::new();
    let filter = wing.map(normalized_or_original);
    for row in rows {
        let tunnel = row?;
        if let Some(ref wanted) = filter {
            let source_matches = normalized_or_original(&tunnel.source.wing) == *wanted;
            let target_matches = normalized_or_original(&tunnel.target.wing) == *wanted;
            if !source_matches && !target_matches {
                continue;
            }
        }
        out.push(tunnel);
    }
    Ok(out)
}

pub fn delete_tunnel(config: &MempalaceConfig, tunnel_id: &str) -> Result<bool> {
    if tunnel_id.trim().is_empty() {
        return Err(anyhow!("tunnel_id is required"));
    }
    let conn = open_tunnels_db(config)?;
    Ok(conn.execute("DELETE FROM tunnels WHERE id = ?1", params![tunnel_id])? > 0)
}

fn record_traversal(conn: &Connection, tunnel_ids: &[String]) -> Result<()> {
    let now = utc_now();
    for id in tunnel_ids {
        conn.execute(
            "UPDATE tunnels SET access_count = access_count + 1, strength = MIN(?2, strength + ?3), last_activated = ?4 WHERE id = ?1",
            params![id, MAX_STRENGTH, POTENTIATION_INCREMENT, now],
        )?;
    }
    Ok(())
}

/// Follow explicit tunnels from one room. The returned shape mirrors upstream:
/// a bare array of connection objects, not a wrapper object.
pub fn follow_tunnels(
    config: &MempalaceConfig,
    wing: &str,
    room: &str,
    record: bool,
) -> Result<Vec<serde_json::Value>> {
    let wing = require_name(wing, "wing")?;
    let room = require_name(room, "room")?;
    if room.chars().count() > 200 {
        return Err(anyhow!("room must be at most 200 characters"));
    }
    if room.chars().any(|c| c.is_control()) {
        return Err(anyhow!("room must not contain control characters"));
    }

    let tunnels = list_tunnels(config, None)?;
    let wanted = normalized_or_original(wing);
    let mut connections = Vec::new();
    let conn = open_tunnels_db(config)?;

    for tunnel in tunnels {
        let (direction, connected_wing, connected_room, drawer_id) = if normalized_or_original(
            &tunnel.source.wing,
        ) == wanted
            && tunnel.source.room == room
        {
            (
                "outgoing",
                tunnel.target.wing.clone(),
                tunnel.target.room.clone(),
                tunnel.target.drawer_id.clone(),
            )
        } else if normalized_or_original(&tunnel.target.wing) == wanted
            && tunnel.target.room == room
        {
            (
                "incoming",
                tunnel.source.wing.clone(),
                tunnel.source.room.clone(),
                tunnel.source.drawer_id.clone(),
            )
        } else {
            continue;
        };

        let mut item = serde_json::json!({
            "direction": direction,
            "connected_wing": connected_wing,
            "connected_room": connected_room,
            "label": tunnel.label,
            "drawer_id": drawer_id,
            "tunnel_id": tunnel.id,
        });
        if let Some(drawer_id) = item["drawer_id"]
            .as_str()
            .and_then(|s| s.parse::<i64>().ok())
        {
            if let Ok(Some(content)) = conn
                .query_row(
                    "SELECT text_content FROM memories WHERE id = ?1",
                    params![drawer_id],
                    |r| r.get::<_, String>(0),
                )
                .optional()
            {
                item["drawer_preview"] =
                    serde_json::json!(content.chars().take(300).collect::<String>());
            }
        }
        connections.push(item);
    }

    if record && !connections.is_empty() {
        let ids = connections
            .iter()
            .filter_map(|c| c["tunnel_id"].as_str().map(str::to_string))
            .collect::<Vec<_>>();
        record_traversal(&conn, &ids)?;
    }
    Ok(connections)
}

fn is_generic_entity(entity: &str) -> bool {
    let e = entity.trim().to_ascii_lowercase();
    matches!(
        e.as_str(),
        "content"
            | "thinking"
            | "text"
            | "user"
            | "assistant"
            | "server"
            | "data"
            | "file"
            | "files"
            | "code"
            | "webfetch"
            | "compose.yml"
    )
}

fn proposal_path(config: &MempalaceConfig) -> PathBuf {
    config.palace_dir().join("tunnels").join("proposal.json")
}

fn entity_candidates(
    hallways: &[Hallway],
    min_count: usize,
) -> HashMap<String, HashMap<String, (String, usize)>> {
    let mut by_entity: HashMap<String, HashMap<String, (String, usize)>> = HashMap::new();
    let mut all_wings = HashSet::new();
    for hallway in hallways {
        let wing_norm = normalize_wing_name(&hallway.wing);
        if wing_norm.is_empty() {
            continue;
        }
        all_wings.insert(wing_norm.clone());
        for entity in [&hallway.entity_a, &hallway.entity_b] {
            let entity = entity.trim();
            if entity.is_empty() || is_generic_entity(entity) {
                continue;
            }
            let wing_entry = by_entity
                .entry(entity.to_string())
                .or_default()
                .entry(wing_norm.clone())
                .or_insert((hallway.wing.clone(), hallway.co_occurrence_count));
            if hallway.co_occurrence_count > wing_entry.1 {
                *wing_entry = (hallway.wing.clone(), hallway.co_occurrence_count);
            }
        }
    }
    let ubiquity_cap = (all_wings.len() as f64 * 0.25) as usize;
    let ubiquity_cap = ubiquity_cap.max(3);
    by_entity.retain(|_, wings| {
        wings.retain(|_, (_, count)| *count >= min_count);
        wings.len() >= 2 && wings.len() <= ubiquity_cap
    });
    by_entity
}

fn tunnel_exists_for_entity(tunnels: &[Tunnel], wing_a: &str, wing_b: &str, entity: &str) -> bool {
    let room = format!("entity:{entity}");
    tunnels.iter().any(|t| {
        let a = (
            normalized_or_original(&t.source.wing),
            t.source.room.as_str(),
        );
        let b = (
            normalized_or_original(&t.target.wing),
            t.target.room.as_str(),
        );
        let wa = normalized_or_original(wing_a);
        let wb = normalized_or_original(wing_b);
        (a == (wa.clone(), room.as_str()) && b == (wb.clone(), room.as_str()))
            || (a == (wb, room.as_str()) && b == (wa, room.as_str()))
    })
}

pub fn propose_tunnels(
    config: &MempalaceConfig,
    max_tunnels: usize,
    min_count: Option<usize>,
) -> Result<serde_json::Value> {
    let wings = existing_wings(config)?;
    let hallways = list_hallways(config, None);
    let existing = list_tunnels(config, None)?;
    let candidates = entity_candidates(&hallways, min_count.unwrap_or(ENTITY_TUNNEL_MIN_COUNT));
    let mut entity_spellings = candidates.keys().cloned().collect::<Vec<_>>();
    entity_spellings.sort();
    let mut rows = Vec::new();

    for (entity, per_wing) in candidates {
        let mut present: Vec<_> = per_wing
            .into_iter()
            .filter(|(norm, _)| wings.contains(norm))
            .collect();
        present.sort_by_key(|(_, (_, count))| std::cmp::Reverse(*count));
        for i in 0..present.len() {
            for j in (i + 1)..present.len() {
                let (_, (wing_a, count_a)) = &present[i];
                let (_, (wing_b, count_b)) = &present[j];
                if tunnel_exists_for_entity(&existing, wing_a, wing_b, &entity) {
                    continue;
                }
                rows.push(serde_json::json!({
                    "entity": entity,
                    "wing_a": wing_a,
                    "wing_b": wing_b,
                    "strength": (*count_a).min(*count_b),
                    "counts": { wing_a: count_a, wing_b: count_b }
                }));
            }
        }
    }
    rows.sort_by(|a, b| {
        b["strength"]
            .as_u64()
            .cmp(&a["strength"].as_u64())
            .then_with(|| a["entity"].as_str().cmp(&b["entity"].as_str()))
            .then_with(|| a["wing_a"].as_str().cmp(&b["wing_a"].as_str()))
            .then_with(|| a["wing_b"].as_str().cmp(&b["wing_b"].as_str()))
    });

    let mut covered = HashSet::new();
    for tunnel in &existing {
        covered.insert(normalize_wing_name(&tunnel.source.wing));
        covered.insert(normalize_wing_name(&tunnel.target.wing));
    }
    let mut chosen = Vec::new();
    let mut chosen_indexes = BTreeSet::new();
    for (idx, row) in rows.iter().enumerate() {
        if chosen.len() >= max_tunnels {
            break;
        }
        let wa = normalize_wing_name(row["wing_a"].as_str().unwrap_or_default());
        let wb = normalize_wing_name(row["wing_b"].as_str().unwrap_or_default());
        if !covered.contains(&wa) || !covered.contains(&wb) {
            covered.insert(wa);
            covered.insert(wb);
            chosen.push(row.clone());
            chosen_indexes.insert(idx);
        }
    }
    for (idx, row) in rows.iter().enumerate() {
        if chosen.len() >= max_tunnels {
            break;
        }
        if !chosen_indexes.contains(&idx) {
            chosen.push(row.clone());
        }
    }

    Ok(serde_json::json!({
        "schema_version": PROPOSAL_SCHEMA_VERSION,
        "planned_at": utc_now(),
        "candidates": rows.len(),
        "entity_spellings": entity_spellings,
        "tunnels": chosen,
    }))
}

pub fn save_tunnel_proposal(config: &MempalaceConfig, plan: &serde_json::Value) -> Result<PathBuf> {
    let path = proposal_path(config);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(plan)?)?;
    Ok(path)
}

pub fn load_tunnel_proposal(config: &MempalaceConfig) -> Result<serde_json::Value> {
    let path = proposal_path(config);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        anyhow!(
            "No proposal at {}. Run without --yes first ({e})",
            path.display()
        )
    })?;
    let plan: serde_json::Value = serde_json::from_str(&text)?;
    let rows = plan["tunnels"].as_array().cloned().unwrap_or_default();
    if rows.is_empty() {
        return Err(anyhow!("tunnel proposal has no tunnels"));
    }
    for row in rows {
        for key in ["entity", "wing_a", "wing_b"] {
            if row[key].as_str().unwrap_or_default().trim().is_empty() {
                return Err(anyhow!("proposal row is missing '{key}'"));
            }
        }
    }
    Ok(plan)
}

pub fn apply_tunnel_proposal(config: &MempalaceConfig, plan: &serde_json::Value) -> Result<usize> {
    let mut created = 0usize;
    for row in plan["tunnels"].as_array().cloned().unwrap_or_default() {
        let entity = row["entity"].as_str().unwrap_or_default();
        let wing_a = row["wing_a"].as_str().unwrap_or_default();
        let wing_b = row["wing_b"].as_str().unwrap_or_default();
        if entity.is_empty() || wing_a.is_empty() || wing_b.is_empty() {
            continue;
        }
        let room = format!("entity:{entity}");
        create_tunnel(
            config,
            wing_a,
            &room,
            wing_b,
            &room,
            &format!("shared entity: {entity}"),
            None,
            None,
            "entity",
        )?;
        created += 1;
    }
    Ok(created)
}

pub fn existing_wings(config: &MempalaceConfig) -> Result<BTreeSet<String>> {
    let path = config.vectors_db_path();
    if !path.exists() {
        return Ok(BTreeSet::new());
    }
    let conn = Connection::open(path)?;
    crate::vector_storage::VectorStorage::ensure_schema(&conn)?;
    let mut stmt = conn.prepare("SELECT DISTINCT wing FROM memories ORDER BY wing")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    let mut out = BTreeSet::new();
    for row in rows {
        let wing = row?;
        let normalized = normalize_wing_name(&wing);
        out.insert(if normalized.is_empty() {
            wing
        } else {
            normalized
        });
    }
    Ok(out)
}

pub fn prune_tunnels(config: &MempalaceConfig, apply: bool) -> Result<serde_json::Value> {
    let wings = existing_wings(config)?;
    let tunnels = list_tunnels(config, None)?;
    let mut seen = HashSet::new();
    let mut remove = Vec::new();
    let mut generic = 0usize;
    let mut dangling = 0usize;
    let mut duplicates = 0usize;

    let mut ordered = tunnels.iter().collect::<Vec<_>>();
    ordered.sort_by(|a, b| {
        b.access_count
            .cmp(&a.access_count)
            .then_with(|| a.id.cmp(&b.id))
    });
    for tunnel in ordered {
        let mut bad = false;
        let mut is_generic = false;
        let mut is_dangling = false;
        for end in [&tunnel.source, &tunnel.target] {
            if end.room.starts_with("entity:") && is_generic_entity(&end.room[7..]) {
                is_generic = true;
                bad = true;
            }
            if !wings.contains(&normalized_or_original(&end.wing)) {
                is_dangling = true;
                bad = true;
            }
        }
        let endpoints = [
            endpoint_key(
                &normalized_or_original(&tunnel.source.wing),
                &tunnel.source.room,
            ),
            endpoint_key(
                &normalized_or_original(&tunnel.target.wing),
                &tunnel.target.room,
            ),
        ];
        let mut sorted = endpoints;
        sorted.sort();
        let key = sorted.join("↔");
        if !bad && !seen.insert(key) {
            duplicates += 1;
            bad = true;
        }
        if bad {
            if is_generic {
                generic += 1;
            }
            if is_dangling {
                dangling += 1;
            }
            remove.push(tunnel.id.clone());
        }
    }

    if apply && !remove.is_empty() {
        let conn = open_tunnels_db(config)?;
        let tx = conn.unchecked_transaction()?;
        for id in &remove {
            tx.execute("DELETE FROM tunnels WHERE id = ?1", params![id])?;
        }
        tx.commit()?;
    }

    Ok(serde_json::json!({
        "total": tunnels.len(),
        "generic": generic,
        "dangling": dangling,
        "duplicates": duplicates,
        "removed": if apply { remove.len() } else { 0 },
        "would_remove": remove.len(),
        "apply": apply,
        "removed_ids": remove,
    }))
}

pub fn tunnel_json(tunnel: &Tunnel) -> serde_json::Value {
    serde_json::to_value(tunnel).unwrap_or_else(|_| serde_json::json!({}))
}

pub fn hallway_entity_counts(hallways: &[Hallway]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for hallway in hallways {
        *counts.entry(hallway.entity_a.clone()).or_insert(0) += hallway.co_occurrence_count;
        *counts.entry(hallway.entity_b.clone()).or_insert(0) += hallway.co_occurrence_count;
    }
    counts
}
