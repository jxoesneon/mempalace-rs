//! Palace organization audit.
//!
//! Forward port of the scoring spirit in upstream `mempalace/palace_audit.py`:
//! analyze rooms, naming, tunnels, hallways, and the knowledge graph, then
//! emit both machine-readable metrics and actionable findings.

use anyhow::Result;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::config::MempalaceConfig;
use crate::hallways::list_hallways;
use crate::tunnels::{existing_wings, list_tunnels};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditFinding {
    pub dimension: String,
    pub severity: String,
    pub message: String,
    pub command: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditSection {
    pub score: Option<u8>,
    pub metrics: serde_json::Value,
    pub findings: Vec<AuditFinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditReport {
    pub schema_version: u8,
    pub palace_path: String,
    pub wing_count: usize,
    pub memory_count: usize,
    pub overall_score: u8,
    pub sections: BTreeMap<String, AuditSection>,
    pub findings: Vec<AuditFinding>,
}

fn finding(
    dimension: &str,
    severity: &str,
    message: impl Into<String>,
    command: Option<String>,
) -> AuditFinding {
    AuditFinding {
        dimension: dimension.to_string(),
        severity: severity.to_string(),
        message: message.into(),
        command,
    }
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .map(|n| n > 0)
    .unwrap_or(false)
}

fn score_rooms(rows: &[(String, String, i64)]) -> (u8, Vec<AuditFinding>, serde_json::Value) {
    let mut per_wing: HashMap<String, Vec<(String, i64)>> = HashMap::new();
    for (wing, room, count) in rows {
        per_wing
            .entry(wing.clone())
            .or_default()
            .push((room.clone(), *count));
    }
    let mut overloaded = Vec::new();
    let mut generic = Vec::new();
    let mut score = 100i32;
    for (wing, rooms) in &per_wing {
        let total: i64 = rooms.iter().map(|(_, n)| *n).sum();
        if total == 0 {
            continue;
        }
        let largest = rooms.iter().map(|(_, n)| *n).max().unwrap_or(0);
        if rooms.len() > 18 || largest * 100 / total.max(1) > 55 {
            overloaded.push(wing.clone());
            score -= 12;
        }
        let generic_count: i64 = rooms
            .iter()
            .filter(|(room, _)| {
                matches!(
                    room.as_str(),
                    "general" | "misc" | "other" | "notes" | "technical"
                )
            })
            .map(|(_, n)| *n)
            .sum();
        if generic_count * 100 / total.max(1) > 40 {
            generic.push(wing.clone());
            score -= 15;
        }
    }
    let mut findings = Vec::new();
    for wing in overloaded {
        findings.push(finding(
            "rooms",
            "medium",
            format!("Wing '{wing}' is concentrated in too few or too many rooms; consider splitting or rebalancing it."),
            Some(format!("mempalace rooms apply --wing {wing}")),
        ));
    }
    for wing in generic {
        findings.push(finding(
            "rooms",
            "medium",
            format!("Wing '{wing}' keeps much of its memory in generic rooms."),
            Some(format!("mempalace rooms propose --wing {wing}")),
        ));
    }
    (
        score.clamp(0, 100) as u8,
        findings,
        serde_json::json!({
            "wings": per_wing.len(),
            "rooms": rows.len(),
            "total_memories": rows.iter().map(|(_,_,n)| *n).sum::<i64>(),
        }),
    )
}

fn score_naming(rows: &[(String, String, i64)]) -> (u8, Vec<AuditFinding>, serde_json::Value) {
    let generic_names = ["general", "misc", "other", "notes", "untitled", "technical"];
    let total: i64 = rows.iter().map(|(_, _, n)| *n).sum();
    let generic_total: i64 = rows
        .iter()
        .filter(|(_, room, _)| generic_names.contains(&room.as_str()))
        .map(|(_, _, n)| *n)
        .sum();
    let pct = if total == 0 {
        0
    } else {
        generic_total * 100 / total
    };
    let score = (100i32 - pct as i32).clamp(0, 100) as u8;
    let mut findings = Vec::new();
    if pct > 25 {
        findings.push(finding(
            "naming",
            "high",
            format!("{pct}% of drawers are in generic room names, which weakens spatial recall."),
            None,
        ));
    }
    (
        score,
        findings,
        serde_json::json!({
            "generic_room_memories": generic_total,
            "generic_room_percent": pct,
        }),
    )
}

fn score_tunnels(
    config: &MempalaceConfig,
    wings: &BTreeSet<String>,
) -> Result<(Option<u8>, Vec<AuditFinding>, serde_json::Value)> {
    let tunnels = list_tunnels(config, None)?;
    let explicit = tunnels.iter().filter(|t| t.kind == "explicit").count();
    let total = tunnels.len();
    let connected_wings: BTreeSet<String> = tunnels
        .iter()
        .flat_map(|t| [t.source.wing.clone(), t.target.wing.clone()])
        .map(|w| crate::tunnels::normalize_wing_name(&w))
        .collect();
    let linkable = wings.len() >= 2;
    if !linkable && total == 0 {
        return Ok((
            None,
            vec![],
            serde_json::json!({"tunnels": 0, "reason": "one-or-zero-wings"}),
        ));
    }
    let coverage = if wings.is_empty() {
        0.0
    } else {
        connected_wings.len() as f64 / wings.len() as f64
    };
    let density = (total as f64 / (wings.len().max(1) as f64 * 2.0)).min(1.0);
    let score = ((coverage * 70.0) + (density * 30.0))
        .round()
        .clamp(0.0, 100.0) as u8;
    let mut findings = Vec::new();
    if explicit == 0 {
        findings.push(finding(
            "tunnels",
            "medium",
            "No explicit tunnels connect related rooms across wings.",
            Some("mempalace tunnels propose".to_string()),
        ));
    }
    if total > 0 && coverage < 0.5 {
        findings.push(finding(
            "tunnels",
            "low",
            "Tunnels cover less than half of the populated wings.",
            Some("mempalace tunnels propose".to_string()),
        ));
    }
    Ok((
        Some(score),
        findings,
        serde_json::json!({
            "tunnels": total,
            "explicit_tunnels": explicit,
            "connected_wings": connected_wings.len(),
            "coverage": coverage,
        }),
    ))
}

fn score_hallways(
    config: &MempalaceConfig,
    rows: &[(String, String, i64)],
) -> (u8, Vec<AuditFinding>, serde_json::Value) {
    let total_memories: i64 = rows.iter().map(|(_, _, n)| *n).sum();
    let hallways = list_hallways(config, None);
    let artifact_share = if total_memories == 0 {
        0
    } else {
        ((hallways.len() as i64 * 100) / (total_memories * 5).max(1)).min(100)
    };
    let score = artifact_share.clamp(0, 100) as u8;
    let mut findings = Vec::new();
    if hallways.is_empty() && total_memories > 0 {
        findings.push(finding(
            "hallways",
            "low",
            "No hallway co-occurrence artifacts have been computed.",
            Some("mempalace hallways list --rebuild".to_string()),
        ));
    }
    (
        score,
        findings,
        serde_json::json!({
            "hallways": hallways.len(),
            "artifact_share": artifact_share,
        }),
    )
}

fn score_kg(conn: &Connection) -> (Option<u8>, Vec<AuditFinding>, serde_json::Value) {
    if !table_exists(conn, "triples") {
        return (
            None,
            vec![],
            serde_json::json!({"reason": "triples-table-absent"}),
        );
    }
    let total: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM triples WHERE valid_to IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if total == 0 {
        return (
            None,
            vec![],
            serde_json::json!({"facts": 0, "reason": "empty"}),
        );
    }
    let mut stmt = match conn.prepare(
        "SELECT predicate, COUNT(*) FROM triples WHERE valid_to IS NULL GROUP BY predicate",
    ) {
        Ok(stmt) => stmt,
        Err(_) => return (None, vec![], serde_json::json!({"reason": "query-error"})),
    };
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
        .map(|rows| rows.filter_map(|r| r.ok()).collect::<Vec<_>>())
        .unwrap_or_default();
    let unique = rows.len();
    let reused: i64 = rows.iter().filter(|(_, n)| *n > 1).map(|(_, n)| *n).sum();
    let reuse_pct = if total == 0 { 0 } else { reused * 100 / total };
    let score = ((reuse_pct as f64 * 0.75) + ((unique.min(12) as f64 / 12.0) * 25.0))
        .round()
        .clamp(0.0, 100.0) as u8;
    let mut findings = Vec::new();
    let one_off = rows.iter().filter(|(_, n)| *n == 1).count();
    if one_off > unique / 2 {
        findings.push(finding(
            "kg",
            "medium",
            format!("{one_off} of {unique} predicates are one-off spellings."),
            Some("mempalace kg normalize".to_string()),
        ));
    }
    (
        Some(score),
        findings,
        serde_json::json!({
            "facts": total,
            "unique_predicates": unique,
            "predicate_reuse_percent": reuse_pct,
        }),
    )
}

pub fn audit_palace(config: &MempalaceConfig) -> Result<AuditReport> {
    let db_path = config.vectors_db_path();
    let conn = Connection::open(&db_path)?;
    crate::vector_storage::VectorStorage::ensure_schema(&conn)?;
    crate::tunnels::ensure_tunnels_schema(&conn)?;
    crate::maintenance::ensure_maintenance_schema(&conn)?;

    let mut stmt = conn.prepare("SELECT wing, room, COUNT(*) FROM memories GROUP BY wing, room")?;
    let room_rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .filter_map(|r| r.ok())
        .collect::<Vec<_>>();
    let memory_count = room_rows.iter().map(|(_, _, n)| *n).sum::<i64>() as usize;
    let wings = existing_wings(config)?;

    let (rooms_score, mut rooms_findings, rooms_metrics) = score_rooms(&room_rows);
    let (naming_score, mut naming_findings, naming_metrics) = score_naming(&room_rows);
    let (tunnel_score, mut tunnel_findings, tunnel_metrics) = score_tunnels(config, &wings)?;
    let (hallway_score, mut hallway_findings, hallway_metrics) = score_hallways(config, &room_rows);
    let kg_conn = Connection::open(config.knowledge_db_path())?;
    crate::maintenance::ensure_kg_maintenance_schema(&kg_conn)?;
    let (kg_score, mut kg_findings, kg_metrics) = score_kg(&kg_conn);

    let mut sections = BTreeMap::new();
    let mut all_findings = Vec::new();
    all_findings.append(&mut rooms_findings);
    all_findings.append(&mut naming_findings);
    all_findings.append(&mut tunnel_findings);
    all_findings.append(&mut hallway_findings);
    all_findings.append(&mut kg_findings);
    let rooms_len = all_findings.len();
    let _ = rooms_len;

    sections.insert(
        "rooms".to_string(),
        AuditSection {
            score: Some(rooms_score),
            metrics: rooms_metrics,
            findings: all_findings
                .iter()
                .filter(|f| f.dimension == "rooms")
                .cloned()
                .collect(),
        },
    );
    sections.insert(
        "naming".to_string(),
        AuditSection {
            score: Some(naming_score),
            metrics: naming_metrics,
            findings: all_findings
                .iter()
                .filter(|f| f.dimension == "naming")
                .cloned()
                .collect(),
        },
    );
    sections.insert(
        "tunnels".to_string(),
        AuditSection {
            score: tunnel_score,
            metrics: tunnel_metrics,
            findings: all_findings
                .iter()
                .filter(|f| f.dimension == "tunnels")
                .cloned()
                .collect(),
        },
    );
    sections.insert(
        "hallways".to_string(),
        AuditSection {
            score: Some(hallway_score),
            metrics: hallway_metrics,
            findings: all_findings
                .iter()
                .filter(|f| f.dimension == "hallways")
                .cloned()
                .collect(),
        },
    );
    sections.insert(
        "kg".to_string(),
        AuditSection {
            score: kg_score,
            metrics: kg_metrics,
            findings: all_findings
                .iter()
                .filter(|f| f.dimension == "kg")
                .cloned()
                .collect(),
        },
    );

    let scores = sections
        .values()
        .filter_map(|s| s.score)
        .collect::<Vec<_>>();
    let overall = if scores.is_empty() {
        0
    } else {
        (scores.iter().map(|s| *s as u32).sum::<u32>() / scores.len() as u32) as u8
    };

    Ok(AuditReport {
        schema_version: 1,
        palace_path: config.palace_dir().to_string_lossy().to_string(),
        wing_count: wings.len(),
        memory_count,
        overall_score: overall,
        sections,
        findings: all_findings,
    })
}
