//! MCP tool capability classification ported from upstream
//! `mempalace/tool_capabilities.py` at MemPalace/mempalace develop v3.13.0.
//!
//! Read-only mode refuses every non-read tool except tools explicitly marked
//! `read_only_allowed` upstream (currently only `mempalace_reconnect`). Unknown
//! tools fail closed.

/// Upstream capability class for an MCP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCapability {
    Read,
    Write,
    Maintenance,
    Unknown,
}

/// Classify a tool using the upstream capability registry. Rust-only aliases
/// are classified consistently with their upstream counterparts.
pub fn classify_tool(name: &str) -> ToolCapability {
    match name {
        "mempalace_status"
        | "mempalace_list_wings"
        | "mempalace_list_rooms"
        | "mempalace_get_taxonomy"
        | "mempalace_get_aaak_spec"
        | "mempalace_kg_query"
        | "mempalace_kg_timeline"
        | "mempalace_kg_stats"
        | "mempalace_traverse"
        | "mempalace_traverse_graph"
        | "mempalace_find_tunnels"
        | "mempalace_graph_stats"
        | "mempalace_mesh_peers"
        | "mempalace_list_tunnels"
        | "mempalace_list_hallways"
        | "mempalace_follow_tunnels"
        | "mempalace_search"
        | "mempalace_check_duplicate"
        | "mempalace_get_drawer"
        | "mempalace_get_drawers"
        | "mempalace_list_drawers"
        | "mempalace_diary_read"
        | "mempalace_event_list"
        | "mempalace_event_wait"
        | "mempalace_artifact_get" => ToolCapability::Read,

        "mempalace_kg_add"
        | "mempalace_kg_invalidate"
        | "mempalace_kg_supersede"
        | "mempalace_create_tunnel"
        | "mempalace_delete_tunnel"
        | "mempalace_delete_hallway"
        | "mempalace_add_drawer"
        | "mempalace_checkpoint"
        | "mempalace_delete_drawer"
        | "mempalace_delete_drawers"
        | "mempalace_delete_by_source"
        | "mempalace_update_drawer"
        | "mempalace_diary_write"
        | "mempalace_hook_settings"
        | "mempalace_memories_filed_away"
        | "mempalace_event_append"
        | "mempalace_task_create"
        | "mempalace_event_ack"
        | "mempalace_artifact_put"
        | "mempalace_patch_submit" => ToolCapability::Write,

        "mempalace_mine" | "mempalace_sync" | "mempalace_reconnect" => ToolCapability::Maintenance,

        _ => ToolCapability::Unknown,
    }
}

pub fn is_read_tool(name: &str) -> bool {
    classify_tool(name) == ToolCapability::Read
}

/// Whether read-only mode refuses this tool. Reconnect is upstream's sole
/// `read_only_allowed` non-read because it is how a replica picks up external
/// writes; unknown tools fail closed.
pub fn read_only_refused(name: &str) -> bool {
    name != "mempalace_reconnect" && !is_read_tool(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_classification_examples() {
        assert_eq!(classify_tool("mempalace_search"), ToolCapability::Read);
        assert_eq!(classify_tool("mempalace_add_drawer"), ToolCapability::Write);
        assert_eq!(classify_tool("mempalace_mine"), ToolCapability::Maintenance);
        assert_eq!(classify_tool("mempalace_bogus"), ToolCapability::Unknown);
    }

    #[test]
    fn read_only_rules_fail_closed_except_reconnect() {
        assert!(!read_only_refused("mempalace_search"));
        assert!(read_only_refused("mempalace_add_drawer"));
        assert!(read_only_refused("mempalace_bogus"));
        assert!(!read_only_refused("mempalace_reconnect"));
    }
}
