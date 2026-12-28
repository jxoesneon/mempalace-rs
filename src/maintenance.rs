//! Wing, room, and knowledge-graph maintenance commands.
//!
//! These implementations keep the upstream reviewable plan-then-apply
//! contracts local-only. Where upstream calls an optional LLM for semantic
//! naming, this port uses deterministic local lexical heuristics unless the
//! operator edits the generated plan.

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::config::MempalaceConfig;
use crate::tunnels::{existing_wings, normalize_wing_name};

pub const SPLIT_SCHEMA_VERSION: u8 = 1;
pub const ROOM_SET_SCHEMA_VERSION: u8 = 2;
pub const KG_NORMALIZE_SCHEMA_VERSION: u8 = 1;

fn utc_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn ensure_kg_maintenance_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entities (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            type TEXT DEFAULT 'unknown',
            properties TEXT DEFAULT '{}',
            created_at TEXT DEFAULT CURRENT_TIMESTAMP
        );
        CREATE TABLE IF NOT EXISTS triples (
            id TEXT PRIMARY KEY,
            subject TEXT NOT NULL,
            predicate TEXT NOT NULL,
            object TEXT NOT NULL,
            valid_from TEXT,
            valid_to TEXT,
            confidence REAL DEFAULT 1.0,
            source_closet TEXT,
            source_file TEXT,
            source_drawer_id TEXT,
            extracted_at TEXT DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_triples_subject ON triples(subject);
        CREATE INDEX IF NOT EXISTS idx_triples_object ON triples(object);
        CREATE INDEX IF NOT EXISTS idx_triples_predicate ON triples(predicate);
        CREATE INDEX IF NOT EXISTS idx_triples_valid ON triples(valid_from, valid_to);",
    )?;
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(triples)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    if !cols.iter().any(|c| c == "source_drawer_id") {
        conn.execute("ALTER TABLE triples ADD COLUMN source_drawer_id TEXT", [])?;
    }
    Ok(())
}

pub fn ensure_maintenance_schema(conn: &Connection) -> Result<()> {
    crate::vector_storage::VectorStorage::ensure_schema(conn)?;
    crate::tunnels::ensure_tunnels_schema(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS entities (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            type TEXT DEFAULT 'unknown',
            properties TEXT DEFAULT '{}',
            created_at TEXT DEFAULT CURRENT_TIMESTAMP
        );
        CREATE TABLE IF NOT EXISTS triples (
            id TEXT PRIMARY KEY,
            subject TEXT NOT NULL,
            predicate TEXT NOT NULL,
            object TEXT NOT NULL,
            valid_from TEXT,
            valid_to TEXT,
            confidence REAL DEFAULT 1.0,
            source_closet TEXT,
            source_file TEXT,
            source_drawer_id TEXT,
            extracted_at TEXT DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_triples_subject ON triples(subject);
        CREATE INDEX IF NOT EXISTS idx_triples_object ON triples(object);
        CREATE INDEX IF NOT EXISTS idx_triples_predicate ON triples(predicate);
        CREATE INDEX IF NOT EXISTS idx_triples_valid ON triples(valid_from, valid_to);",
    )?;
    let cols: Vec<String> = conn
        .prepare("PRAGMA table_info(triples)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(|r| r.ok())
        .collect();
    if !cols.iter().any(|c| c == "source_drawer_id") {
        conn.execute("ALTER TABLE triples ADD COLUMN source_drawer_id TEXT", [])?;
    }
    Ok(())
}

fn open_palace_db(config: &MempalaceConfig) -> Result<Connection> {
    if let Some(parent) = config.vectors_db_path().parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(config.vectors_db_path())?;
    ensure_maintenance_schema(&conn)?;
    Ok(conn)
}

fn open_knowledge_db(config: &MempalaceConfig) -> Result<Connection> {
    if let Some(parent) = config.knowledge_db_path().parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(config.knowledge_db_path())?;
    ensure_kg_maintenance_schema(&conn)?;
    Ok(conn)
}

fn artifact_path(config: &MempalaceConfig, wing: &str, stem: &str, extension: &str) -> PathBuf {
    config
        .palace_dir()
        .join(if stem == "rooms" { "rooms" } else { stem })
        .join(format!("{wing}{extension}"))
}

fn split_plan_path(config: &MempalaceConfig, wing: &str) -> PathBuf {
    config
        .palace_dir()
        .join("wings")
        .join(format!("split-{wing}.json"))
}

fn normalize_plan_path(config: &MempalaceConfig) -> PathBuf {
    config.palace_dir().join("kg").join("normalize.json")
}

fn write_json_private(path: &Path, value: &Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(value)?)?;
    Ok(())
}

fn read_json(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path).with_context(|| {
        format!(
            "plan not found at {}; run without --yes first",
            path.display()
        )
    })?;
    Ok(serde_json::from_str(&text)?)
}

fn strip_json_comments(text: &str) -> String {
    text.lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Extract the project key carried by a transcript path, following upstream
/// `wing_split.project_key` for Claude project paths. Codex cwd recovery is
/// intentionally omitted when the file is absent locally.
pub fn project_key(source_file: Option<&str>) -> Option<String> {
    let source = source_file?;
    let normalized = source.replace('\\', "/");
    for marker in ["/.claude/projects/", "/.config/claude/projects/"] {
        if let Some(pos) = normalized.find(marker) {
            let rest = &normalized[pos + marker.len()..];
            let key = rest.split('/').next().unwrap_or_default();
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
    }
    if normalized.contains("/.codex/sessions/") {
        if let Ok(file) = std::fs::read_to_string(source) {
            for line in file.lines().take(3) {
                if let Ok(obj) = serde_json::from_str::<Value>(&strip_json_comments(line)) {
                    let mut holders = vec![&obj];
                    if let Some(payload) = obj.get("payload") {
                        holders.push(payload);
                    }
                    for holder in holders {
                        if let Some(cwd) = holder.get("cwd").and_then(Value::as_str) {
                            let base = cwd.replace('\\', "/");
                            let base = base
                                .trim_end_matches('/')
                                .rsplit('/')
                                .next()
                                .unwrap_or_default();
                            if !base.is_empty() {
                                return Some(base.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

/// Resolve a transcript project key to a wing, porting upstream segment and
/// worktree rules closely enough for deterministic local operation.
pub fn resolve_target(key: &str, existing_wings: &BTreeSet<String>) -> (String, String) {
    let mut key = key.to_string();
    for marker in ["-claude-worktrees-", "--worktrees-"] {
        if let Some(pos) = key.to_lowercase().find(marker) {
            if pos > 0 {
                key = key[..pos].trim_end_matches('-').to_string();
            }
        }
    }
    let lowered = key.to_lowercase().trim_matches('-').to_string();
    let mut best: Option<&String> = None;
    for wing in existing_wings {
        let norm = normalize_wing_name(wing);
        for variant in [norm.clone(), norm.replace('_', "-")] {
            if !variant.is_empty()
                && (lowered == variant || lowered.ends_with(&format!("-{variant}")))
                && best
                    .map(|current| normalize_wing_name(current).len() < norm.len())
                    .unwrap_or(true)
            {
                best = Some(wing);
            }
        }
    }
    if let Some(wing) = best {
        return (wing.clone(), "existing".to_string());
    }

    let body = key.trim_matches('-');
    let body = if body.len() > 2
        && body.as_bytes().get(1) == Some(&b'-')
        && body.as_bytes().get(2) == Some(&b'-')
    {
        &body[3..]
    } else {
        body
    };
    let segments: Vec<&str> = body.split('-').filter(|s| !s.is_empty()).collect();
    let root_markers = [
        "dev",
        "projects",
        "claude-projects",
        "src",
        "repos",
        "code",
        "work",
    ];
    let mut tail: &[&str] = &segments;
    for i in (0..segments.len()).rev() {
        if root_markers.contains(&segments[i].to_ascii_lowercase().as_str()) {
            tail = &segments[i + 1..];
            break;
        }
    }
    if tail.is_empty()
        && segments.len() > 2
        && matches!(segments[0].to_ascii_lowercase().as_str(), "users" | "home")
    {
        tail = &segments[2..];
    }
    let name = normalize_wing_name(&tail.join("_"));
    let fallback = normalize_wing_name(body);
    (
        if name.is_empty() { fallback } else { name },
        "derived".to_string(),
    )
}

pub fn plan_wing_split(config: &MempalaceConfig, wing: &str) -> Result<Value> {
    let conn = open_palace_db(config)?;
    let mut stmt = conn.prepare(
        "SELECT source_file, COUNT(*) FROM memories WHERE wing = ?1 GROUP BY source_file",
    )?;
    let rows = stmt
        .query_map(params![wing], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, i64>(1)?))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut unresolved = 0i64;
    for (source, count) in rows {
        if let Some(key) = project_key(source.as_deref()) {
            *counts.entry(key).or_insert(0) += count;
        } else {
            unresolved += count;
        }
    }
    let existing = existing_wings(config)?;
    let existing: BTreeSet<String> = existing.into_iter().filter(|w| w != wing).collect();
    let mut projects = serde_json::Map::new();
    let mut ordered: Vec<_> = counts.into_iter().collect();
    ordered.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    for (key, count) in ordered {
        let (target, how) = resolve_target(&key, &existing);
        projects.insert(key, json!({"target": target, "how": how, "drawers": count}));
    }
    Ok(json!({
        "schema_version": SPLIT_SCHEMA_VERSION,
        "wing": wing,
        "planned_at": utc_now(),
        "projects": projects,
        "unresolved": unresolved,
    }))
}

pub fn save_split_plan(config: &MempalaceConfig, plan: &Value) -> Result<PathBuf> {
    let wing = plan["wing"]
        .as_str()
        .ok_or_else(|| anyhow!("split plan missing wing"))?;
    let path = split_plan_path(config, wing);
    write_json_private(&path, plan)?;
    Ok(path)
}

pub fn load_split_plan(config: &MempalaceConfig, wing: &str) -> Result<Value> {
    let plan = read_json(&split_plan_path(config, wing))?;
    if plan["wing"].as_str() != Some(wing) {
        return Err(anyhow!(
            "plan is for wing {:?}, not {:?}; re-run without --yes",
            plan["wing"].as_str(),
            wing
        ));
    }
    if plan["projects"]
        .as_object()
        .map(|o| o.is_empty())
        .unwrap_or(true)
    {
        return Err(anyhow!("split plan has no projects"));
    }
    Ok(plan)
}

pub fn apply_wing_split(config: &MempalaceConfig, plan: &Value) -> Result<Value> {
    let wing = plan["wing"]
        .as_str()
        .ok_or_else(|| anyhow!("split plan missing wing"))?;
    let projects = plan["projects"]
        .as_object()
        .ok_or_else(|| anyhow!("split plan missing projects"))?;
    let conn = open_palace_db(config)?;
    let mut stmt = conn.prepare("SELECT id, source_file FROM memories WHERE wing = ?1")?;
    let rows = stmt
        .query_map(params![wing], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();
    let mut targets = HashMap::new();
    for (key, entry) in projects {
        if let Some(target) = entry["target"].as_str() {
            targets.insert(key.clone(), target.to_string());
        }
    }
    let tx = conn.unchecked_transaction()?;
    let mut moved = 0usize;
    let mut skipped = 0usize;
    let mut per_target: BTreeMap<String, usize> = BTreeMap::new();
    for (id, source) in rows {
        let target = project_key(source.as_deref()).and_then(|key| targets.get(&key).cloned());
        match target {
            Some(target) if target != wing => {
                tx.execute(
                    "UPDATE memories SET wing = ?2 WHERE id = ?1",
                    params![id, target],
                )?;
                *per_target.entry(target).or_insert(0) += 1;
                moved += 1;
            }
            _ => skipped += 1,
        }
    }
    tx.commit()?;
    Ok(json!({"wing": wing, "moved": moved, "skipped": skipped, "targets": per_target}))
}

fn keyword_tokens(text: &str) -> Vec<String> {
    let stop: HashSet<&str> = [
        "the",
        "and",
        "for",
        "with",
        "from",
        "that",
        "this",
        "user",
        "assistant",
        "a",
        "an",
        "to",
        "of",
        "in",
        "on",
        "is",
        "are",
    ]
    .into_iter()
    .collect();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for token in text
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(|s| s.trim_matches(['-', '_']).to_ascii_lowercase())
        .filter(|s| s.len() >= 4 && !stop.contains(s.as_str()))
    {
        *counts.entry(token).or_insert(0) += 1;
    }
    let mut pairs: Vec<_> = counts.into_iter().collect();
    pairs.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    pairs.into_iter().map(|(word, _)| word).collect()
}

fn room_set_path(config: &MempalaceConfig, wing: &str) -> PathBuf {
    artifact_path(config, wing, "rooms", ".json")
}

pub fn propose_rooms(
    config: &MempalaceConfig,
    wing: &str,
    sample: usize,
    seed: u64,
    max_rooms: usize,
) -> Result<Value> {
    let conn = open_palace_db(config)?;
    let mut stmt =
        conn.prepare("SELECT id, room, text_content FROM memories WHERE wing = ?1 ORDER BY id")?;
    let mut rows = stmt
        .query_map(params![wing], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return Err(anyhow!("wing '{wing}' has no drawers"));
    }
    // Reproducible deterministic sample without adding an RNG dependency: hash
    // the id with the seed and sort by that stable key.
    rows.sort_by_key(|(id, _, _)| {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        (id, seed).hash(&mut h);
        h.finish()
    });
    rows.truncate(sample.max(1));
    let corpus = rows
        .iter()
        .map(|(_, _, text)| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let tokens = keyword_tokens(&corpus);
    let room_count = max_rooms.clamp(4, 12).min(tokens.len().max(4));
    let mut rooms = Vec::new();
    let mut used = HashSet::new();
    for token in tokens {
        if rooms.len() >= room_count {
            break;
        }
        if used.contains(&token) {
            continue;
        }
        used.insert(token.clone());
        let exemplars: Vec<String> = rows
            .iter()
            .filter(|(_, _, text)| text.to_ascii_lowercase().contains(&token))
            .take(3)
            .map(|(id, _, _)| id.to_string())
            .collect();
        rooms.push(json!({
            "name": normalize_wing_name(&token).replace('_', "-"),
            "description": format!("Memories about {token} in wing {wing}."),
            "keywords": [token],
            "exemplars": exemplars,
        }));
    }
    if rooms.is_empty() {
        rooms.push(json!({"name":"general","description":"General memories.","keywords":[],"exemplars":[]}));
    }
    let plan = json!({
        "schema_version": ROOM_SET_SCHEMA_VERSION,
        "wing": wing,
        "proposed_at": utc_now(),
        "sample_size": rows.len(),
        "rooms": rooms,
    });
    write_json_private(&room_set_path(config, wing), &plan)?;
    Ok(plan)
}

fn lexical_score(text: &str, keywords: &[String]) -> usize {
    let lowered = text.to_ascii_lowercase();
    keywords.iter().map(|k| lowered.matches(k).count()).sum()
}

pub fn apply_rooms(
    config: &MempalaceConfig,
    wing: &str,
    threshold: f64,
    from_rooms: Option<HashSet<String>>,
    apply: bool,
    show: usize,
) -> Result<Value> {
    let plan = read_json(&room_set_path(config, wing))?;
    if plan["wing"].as_str() != Some(wing) {
        return Err(anyhow!("room set is for another wing"));
    }
    let mut specs = Vec::new();
    for raw in plan["rooms"].as_array().cloned().unwrap_or_default() {
        let name = raw["name"].as_str().unwrap_or_default().to_string();
        let keywords = raw["keywords"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<_>>();
        if !name.is_empty() {
            specs.push((name, keywords));
        }
    }
    if specs.is_empty() {
        return Err(anyhow!("room set has no rooms"));
    }
    let conn = open_palace_db(config)?;
    let mut stmt =
        conn.prepare("SELECT id, room, text_content FROM memories WHERE wing = ?1 ORDER BY id")?;
    let rows = stmt
        .query_map(params![wing], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();

    let mut moves: Vec<(i64, String, String, f64)> = Vec::new();
    let mut unchanged = 0usize;
    let mut below_threshold = 0usize;
    for (id, old_room, text) in rows {
        let eligible = from_rooms
            .as_ref()
            .map(|set| set.contains(&old_room))
            .unwrap_or(true);
        if !eligible {
            unchanged += 1;
            continue;
        }
        let mut best: Option<(String, usize)> = None;
        for (name, keywords) in &specs {
            let mut keys = keywords.clone();
            keys.push(name.replace('-', " "));
            let score = lexical_score(&text, &keys);
            if best.as_ref().map(|(_, n)| score > *n).unwrap_or(true) {
                best = Some((name.clone(), score));
            }
        }
        let Some((target, raw_score)) = best else {
            continue;
        };
        let similarity = (raw_score as f64 / 3.0).min(1.0);
        if target == old_room {
            unchanged += 1;
        } else if similarity < threshold {
            below_threshold += 1;
        } else {
            moves.push((id, old_room, target, similarity));
        }
    }

    let mut examples = serde_json::Map::new();
    if !apply && show > 0 {
        for (_, target, _, _) in &moves {
            let entry = examples.entry(target.clone()).or_insert_with(|| json!([]));
            if entry.as_array().map(|a| a.len()).unwrap_or(0) < show {
                let id = moves
                    .iter()
                    .find(|(_, _, t, _)| t == target)
                    .map(|m| m.0)
                    .unwrap_or_default();
                entry.as_array_mut().unwrap().push(json!(id.to_string()));
            }
        }
    }
    if apply {
        let tx = conn.unchecked_transaction()?;
        for (id, _, target, _) in &moves {
            tx.execute(
                "UPDATE memories SET room = ?2 WHERE id = ?1",
                params![id, target],
            )?;
        }
        tx.commit()?;
    }
    let mut per_room: BTreeMap<String, usize> = BTreeMap::new();
    for (_, _, target, _) in &moves {
        *per_room.entry(target.clone()).or_insert(0) += 1;
    }
    Ok(json!({
        "wing": wing,
        "dry_run": !apply,
        "moves": moves.len(),
        "unchanged": unchanged,
        "below_threshold": below_threshold,
        "per_room": per_room,
        "examples": examples,
    }))
}

pub fn default_kg_vocabulary() -> Vec<String> {
    [
        "works_on",
        "owns",
        "depends_on",
        "uses",
        "decided",
        "status",
        "located_in",
        "measured",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let mut dp: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = dp[0];
        dp[0] = i + 1;
        for (j, cb) in b.chars().enumerate() {
            let old = dp[j + 1];
            dp[j + 1] = if ca == cb {
                prev
            } else {
                1 + prev.min(dp[j]).min(dp[j + 1])
            };
            prev = old;
        }
    }
    dp[b.len()]
}

fn normalize_predicate_local(predicate: &str, vocabulary: &[String]) -> String {
    let p = predicate.to_ascii_lowercase().replace(' ', "_");
    if vocabulary.iter().any(|v| v == &p) {
        return p;
    }
    vocabulary
        .iter()
        .min_by_key(|v| edit_distance(&p, v))
        .cloned()
        .unwrap_or(p)
}

pub fn plan_kg_normalize(
    config: &MempalaceConfig,
    vocabulary: Option<Vec<String>>,
) -> Result<Value> {
    let vocab = vocabulary.unwrap_or_else(default_kg_vocabulary);
    let conn = open_knowledge_db(config)?;
    let mut stmt = conn.prepare("SELECT predicate, COUNT(*) FROM triples WHERE valid_to IS NULL GROUP BY predicate ORDER BY COUNT(*) DESC")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();
    let mut mappings = Vec::new();
    for (predicate, count) in rows {
        let normalized = normalize_predicate_local(&predicate, &vocab);
        if normalized != predicate {
            mappings.push(json!({"from": predicate, "to": normalized, "facts": count}));
        }
    }
    let plan = json!({
        "schema_version": KG_NORMALIZE_SCHEMA_VERSION,
        "planned_at": utc_now(),
        "vocabulary": vocab,
        "mappings": mappings,
        "note": "Generated by deterministic local normalization; edit before --yes if desired.",
    });
    write_json_private(&normalize_plan_path(config), &plan)?;
    Ok(plan)
}

pub fn apply_kg_normalize(config: &MempalaceConfig) -> Result<Value> {
    let plan = read_json(&normalize_plan_path(config))?;
    let mappings = plan["mappings"].as_array().cloned().unwrap_or_default();
    if mappings.is_empty() {
        return Ok(json!({"updated": 0, "mappings": 0}));
    }
    let conn = open_knowledge_db(config)?;
    let tx = conn.unchecked_transaction()?;
    let mut updated = 0usize;
    for mapping in &mappings {
        let from = mapping["from"].as_str().unwrap_or_default();
        let to = mapping["to"].as_str().unwrap_or_default();
        if from.is_empty() || to.is_empty() {
            continue;
        }
        updated += tx.execute(
            "UPDATE triples SET predicate = ?2 WHERE predicate = ?1",
            params![from, to],
        )?;
    }
    tx.commit()?;
    Ok(json!({"updated": updated, "mappings": mappings.len()}))
}

fn legacy_rows(
    path: &Path,
) -> Result<
    Vec<(
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        f64,
        Option<String>,
        Option<String>,
    )>,
> {
    let conn = Connection::open(path)?;
    if conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='triples'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        == 0
    {
        return Err(anyhow!("legacy graph has no triples table"));
    }
    let mut stmt = conn.prepare("SELECT subject, predicate, object, valid_from, valid_to, confidence, source_closet, source_file FROM triples")?;
    Ok(stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, f64>(5).unwrap_or(1.0),
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect())
}

fn entity_id(name: &str) -> String {
    name.to_lowercase().replace(' ', "_").replace('\'', "")
}

pub fn import_legacy_kg(config: &MempalaceConfig, source: &Path, apply: bool) -> Result<Value> {
    let rows = legacy_rows(source)?;
    let conn = open_knowledge_db(config)?;
    let mut seen = HashSet::new();
    {
        let mut stmt =
            conn.prepare("SELECT subject, predicate, object FROM triples WHERE valid_to IS NULL")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            if let Ok(row) = row {
                seen.insert(row);
            }
        }
    }
    let candidates: Vec<_> = rows
        .into_iter()
        .filter(|(s, p, o, _, valid_to, _, _, _)| {
            valid_to.is_none() && !seen.contains(&(s.clone(), p.clone(), o.clone()))
        })
        .collect();
    let mut inserted = 0usize;
    if apply {
        let tx = conn.unchecked_transaction()?;
        for (
            subject,
            predicate,
            object,
            valid_from,
            valid_to,
            confidence,
            source_closet,
            source_file,
        ) in &candidates
        {
            let sid = entity_id(subject);
            let oid = entity_id(object);
            tx.execute(
                "INSERT OR IGNORE INTO entities (id, name) VALUES (?1, ?2)",
                params![sid, subject],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO entities (id, name) VALUES (?1, ?2)",
                params![oid, object],
            )?;
            let id = format!("legacy_{sid}_{predicate}_{oid}");
            tx.execute(
                "INSERT OR IGNORE INTO triples (id, subject, predicate, object, valid_from, valid_to, confidence, source_closet, source_file)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![id, sid, predicate, oid, valid_from, valid_to, confidence, source_closet, source_file],
            )?;
            inserted += 1;
        }
        tx.commit()?;
    }
    Ok(json!({
        "source": source.to_string_lossy(),
        "candidates": candidates.len(),
        "inserted": inserted,
        "dry_run": !apply,
    }))
}

pub fn split_plan_targets(plan: &Value) -> BTreeMap<String, usize> {
    let mut out = BTreeMap::new();
    if let Some(projects) = plan["projects"].as_object() {
        for entry in projects.values() {
            if let Some(target) = entry["target"].as_str() {
                *out.entry(target.to_string()).or_insert(0) +=
                    entry["drawers"].as_u64().unwrap_or(0) as usize;
            }
        }
    }
    out
}
