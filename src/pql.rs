//! Palace Query Language (PQL) and Command DSL parser for the lightweight MCP server.
//!
//! Grammar and error strings are ported from upstream `mempalace/query_parser.py`
//! (MemPalace/mempalace develop v3.13.0). Search-control words count only when
//! written in uppercase and outside quotes, matching upstream.

use serde_json::{json, Map, Value};
use std::error::Error;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryParseError(pub String);

impl fmt::Display for QueryParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for QueryParseError {}

fn parse_error(message: impl Into<String>) -> QueryParseError {
    QueryParseError(message.into())
}

#[derive(Debug, Clone)]
pub struct Token {
    pub text: String,
    pub literal: String,
    pub quoted: bool,
    pub start: usize,
    pub end: usize,
}

impl Token {
    fn bare(text: &str, start: usize, end: usize) -> Self {
        Self {
            text: text.to_string(),
            literal: text.to_string(),
            quoted: false,
            start,
            end,
        }
    }

    fn upper(&self) -> String {
        self.text.to_uppercase()
    }
}

fn char_at(text: &str, pos: usize) -> Option<char> {
    text.get(pos..)?.chars().next()
}

fn starts_at(text: &str, pos: usize, needle: &str) -> bool {
    text.get(pos..).is_some_and(|s| s.starts_with(needle))
}

/// Tokenize a DSL string, preserving quoted blocks and source spans.
pub fn tokenize_dsl(input: &str) -> Vec<Token> {
    let text = input.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if text.starts_with('{') && text.ends_with('}') {
        return vec![Token::bare(text, 0, text.len())];
    }

    let mut tokens = Vec::new();
    let mut pos = 0usize;
    let len = text.len();
    while pos < len {
        while pos < len {
            let Some(ch) = char_at(text, pos) else { break };
            if !ch.is_whitespace() {
                break;
            }
            pos += ch.len_utf8();
        }
        if pos >= len {
            break;
        }

        let Some(ch) = char_at(text, pos) else { break };
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let start_pos = pos;
            pos += ch.len_utf8();
            let mut escaped = false;
            let mut interpreted = String::new();
            let mut literal = String::new();
            while pos < len {
                let Some(c) = char_at(text, pos) else { break };
                pos += c.len_utf8();
                if escaped {
                    match c {
                        '"' | '\'' | '\\' => {
                            interpreted.push(c);
                            literal.push(c);
                        }
                        'n' => {
                            interpreted.push('\n');
                            literal.push_str("\\n");
                        }
                        't' => {
                            interpreted.push('\t');
                            literal.push_str("\\t");
                        }
                        'r' => {
                            interpreted.push('\r');
                            literal.push_str("\\r");
                        }
                        other => {
                            interpreted.push('\\');
                            interpreted.push(other);
                            literal.push('\\');
                            literal.push(other);
                        }
                    }
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == quote {
                    break;
                } else {
                    interpreted.push(c);
                    literal.push(c);
                }
            }
            tokens.push(Token {
                text: interpreted,
                literal,
                quoted: true,
                start: start_pos,
                end: pos,
            });
            continue;
        }

        if starts_at(text, pos, "->") || starts_at(text, pos, "=>") {
            tokens.push(Token::bare(&text[pos..pos + 2], pos, pos + 2));
            pos += 2;
            continue;
        }

        if ch == ':'
            && (pos + 1 >= len || char_at(text, pos + 1).is_some_and(|next| next.is_whitespace()))
        {
            tokens.push(Token::bare(":", pos, pos + 1));
            pos += 1;
            continue;
        }

        let start_pos = pos;
        while pos < len {
            let Some(c) = char_at(text, pos) else { break };
            if c.is_whitespace() || c == '"' || c == '\'' {
                break;
            }
            if starts_at(text, pos, "->") || starts_at(text, pos, "=>") {
                break;
            }
            if c == ':'
                && (pos + 1 >= len
                    || char_at(text, pos + 1).is_some_and(|next| next.is_whitespace()))
            {
                break;
            }
            pos += c.len_utf8();
        }
        if pos > start_pos {
            tokens.push(Token::bare(&text[start_pos..pos], start_pos, pos));
        }
    }
    tokens
}

fn stored_text(token: &Token) -> String {
    if token.quoted {
        token.literal.clone()
    } else {
        token.text.clone()
    }
}

fn verbatim_span(source: &str, tokens: &[Token]) -> String {
    if tokens.is_empty() {
        return String::new();
    }
    let mut out = stored_text(&tokens[0]);
    for pair in tokens.windows(2) {
        let prev = &pair[0];
        let tok = &pair[1];
        let gap = source.get(prev.end..tok.start).unwrap_or(" ");
        if gap.trim().is_empty() {
            out.push_str(gap);
        } else {
            out.push(' ');
        }
        out.push_str(&stored_text(tok));
    }
    out
}

fn parse_i32_upstream(token: &str) -> Result<i64, QueryParseError> {
    token.parse::<i64>().map_err(|_| {
        parse_error(format!(
            "invalid literal for int() with base 10: '{}'",
            token
        ))
    })
}

fn parse_float_upstream(token: &str) -> Result<f64, QueryParseError> {
    token
        .parse::<f64>()
        .map_err(|_| parse_error(format!("could not convert string to float: '{}'", token)))
}

fn insert(params: &mut Map<String, Value>, key: &str, value: Value) {
    params.insert(key.to_string(), value);
}

fn parse_val_text(text: &str) -> Value {
    let lower = text.to_lowercase();
    match lower.as_str() {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        "none" | "null" => Value::Null,
        _ => {
            if let Ok(i) = text.parse::<i64>() {
                json!(i)
            } else if let Ok(f) = text.parse::<f64>() {
                json!(f)
            } else {
                Value::String(text.to_string())
            }
        }
    }
}

fn opaque_key(key: &str) -> bool {
    matches!(key, "content" | "document" | "text" | "entry" | "diff")
}

fn put_key_value(params: &mut Map<String, Value>, tok: &Token) {
    if let Some((key, value)) = tok.text.split_once(':') {
        let key = key.to_lowercase();
        if opaque_key(&key) {
            insert(params, &key, Value::String(value.to_string()));
        } else {
            insert(params, &key, parse_val_text(value));
        }
    }
}

fn is_pql_key(key: &str) -> bool {
    matches!(
        key,
        "STREAM"
            | "ROOM"
            | "TOPIC"
            | "TYPE"
            | "STATUS"
            | "FROM"
            | "TO"
            | "LIMIT"
            | "SINCE"
            | "BEFORE"
            | "CORRELATION"
            | "ORDER"
            | "PROJECT"
            | "GOAL"
            | "BRANCH"
            | "BASE"
            | "DONE"
            | "CONTENT"
            | "KIND"
            | "TIMEOUT"
            | "AGENT"
            | "TO_AGENT"
            | "FROM_AGENT"
            | "CORRELATION_ID"
            | "SINCE_EVENT_ID"
            | "BEFORE_EVENT_ID"
            | "BASE_COMMIT"
            | "TIMEOUT_MS"
            | "CREATED_BY"
            | "EVENT_ID"
            | "ARTIFACT_ID"
            | "ID"
            | "BY"
            | "DIFF"
            | "EVENT_TYPE"
            | "SINCE_ID"
            | "BEFORE_ID"
            | "SINCE_CREATED_AT"
            | "BEFORE_CREATED_AT"
            | "WING"
            | "TITLE"
            | "DRAWER"
            | "CLOSET"
            | "DRAWER_ID"
            | "DOCUMENT"
            | "TEXT"
            | "SUBJECT"
            | "PREDICATE"
            | "OBJECT"
            | "OLD_OBJECT"
            | "NEW_OBJECT"
            | "ENDED"
            | "AT"
            | "DATE"
            | "VALID_FROM"
            | "VALID_TO"
            | "QUERY"
            | "DEPTH"
    )
}

fn parse_key_value_tokens(tokens: &[Token]) -> Map<String, Value> {
    let mut result = Map::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = &tokens[i];
        if tok.text.is_empty() || tok.text == ":" {
            i += 1;
            continue;
        }
        if !tok.quoted
            && matches!(
                tok.upper().as_str(),
                "APPLY" | "COMMIT" | "PREVIEW" | "DRY_RUN"
            )
        {
            insert(&mut result, &tok.text.to_lowercase(), json!(true));
            i += 1;
            continue;
        }
        if tok.text.is_empty() || tok.text == ":" {
            i += 1;
            continue;
        }

        if tok.text.ends_with(':') && tok.text.len() > 1 && i + 1 < tokens.len() {
            let key = tok.text[..tok.text.len() - 1].to_lowercase();
            if !key.is_empty() {
                let value = if opaque_key(&key) {
                    Value::String(stored_text(&tokens[i + 1]))
                } else {
                    parse_val_text(&tokens[i + 1].text)
                };
                insert(&mut result, &key, value);
            }
            i += 2;
            continue;
        }

        if tok.text.contains(':')
            && !tok.text.starts_with("http://")
            && !tok.text.starts_with("https://")
            && !tok.quoted
        {
            put_key_value(&mut result, tok);
            i += 1;
            continue;
        }

        if i + 2 < tokens.len() && tokens[i + 1].text == ":" {
            let key = tok.text.to_lowercase();
            let value = if opaque_key(&key) {
                Value::String(stored_text(&tokens[i + 2]))
            } else {
                parse_val_text(&tokens[i + 2].text)
            };
            insert(&mut result, &key, value);
            i += 3;
            continue;
        }

        if is_pql_key(&tok.upper()) && i + 1 < tokens.len() {
            let key = tok.text.to_lowercase();
            let value = if opaque_key(&key) {
                Value::String(stored_text(&tokens[i + 1]))
            } else {
                parse_val_text(&tokens[i + 1].text)
            };
            insert(&mut result, &key, value);
            i += 2;
            continue;
        }

        i += 1;
    }
    result
}

fn split_object_and_flags(tokens: &[Token], flags: &[&str]) -> (Vec<Token>, Vec<Token>) {
    let mut object = Vec::new();
    let mut flag_tokens = Vec::new();
    let mut in_flags = false;
    for tok in tokens {
        let known = !tok.quoted
            && (flags.iter().any(|flag| tok.upper() == *flag)
                || tok
                    .text
                    .split_once(':')
                    .is_some_and(|(key, _)| flags.iter().any(|flag| key.to_uppercase() == *flag)));
        if !in_flags && known {
            in_flags = true;
        }
        if in_flags {
            flag_tokens.push(tok.clone());
        } else {
            object.push(tok.clone());
        }
    }
    (object, flag_tokens)
}

fn object_string(tokens: &[Token]) -> String {
    tokens
        .iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse input to `palace_query`, returning `(target, params)` like upstream.
pub fn parse_query_input(input: &Value) -> Result<(String, Map<String, Value>), QueryParseError> {
    if input.is_object() {
        let obj = input.as_object().expect("checked object");
        let mut params = obj.clone();
        let selector = obj
            .get("target")
            .or_else(|| obj.get("action"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let mut command_keys: Vec<&str> = vec!["command", "input", "dsl", "pql"];
        if selector != "search" && selector != "find" {
            command_keys.insert(0, "query");
        }
        for key in command_keys {
            if let Some(command) = obj.get(key).and_then(Value::as_str) {
                let stripped = command.trim();
                let first = stripped
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_uppercase();
                if matches!(
                    first.as_str(),
                    "FIND"
                        | "SEARCH"
                        | "TAXONOMY"
                        | "WINGS"
                        | "ROOMS"
                        | "DRAWER"
                        | "DRAWERS"
                        | "CHECK"
                        | "AAAK"
                        | "KG"
                        | "TRAVERSE"
                        | "TUNNELS"
                        | "TUNNEL"
                        | "FOLLOW"
                        | "HALLWAYS"
                        | "HALLWAY"
                        | "GRAPH"
                        | "DIARY"
                        | "STATUS"
                        | "FILED"
                        | "SETTINGS"
                ) {
                    let (op, mut parsed) = parse_query_dsl(stripped)?;
                    for (pk, pv) in params.iter() {
                        if pk != key && pk != "target" && pk != "action" && !parsed.contains_key(pk)
                        {
                            parsed.insert(pk.clone(), pv.clone());
                        }
                    }
                    return Ok((op, parsed));
                }
            }
        }

        let target = params
            .remove("target")
            .or_else(|| params.remove("action"))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| {
                if params.contains_key("query")
                    || params.contains_key("content")
                    || params.contains_key("text")
                {
                    "search".to_string()
                } else if params.contains_key("drawer_id") {
                    "drawer".to_string()
                } else if params.contains_key("entity") {
                    "kg_query".to_string()
                } else if params.contains_key("status") {
                    "status".to_string()
                } else if params.contains_key("taxonomy") {
                    "taxonomy".to_string()
                } else if params.contains_key("wings") {
                    "wings".to_string()
                } else if params.contains_key("rooms") {
                    "rooms".to_string()
                } else if params.contains_key("tunnels") {
                    "list_tunnels".to_string()
                } else {
                    "search".to_string()
                }
            });
        let lower = target.to_lowercase();
        if matches!(lower.as_str(), "search" | "find") && !params.contains_key("query") {
            if let Some(v) = params.remove("content") {
                insert(&mut params, "query", v);
            } else if let Some(v) = params.remove("text") {
                insert(&mut params, "query", v);
            }
        }
        let normalized = match lower.as_str() {
            "search" | "find" => "search",
            "list_tunnels" | "tunnels" => "list_tunnels",
            "list_drawers" | "drawers" => "drawers",
            "list_hallways" | "hallways" => "list_hallways",
            "list_wings" | "wings" => "wings",
            "list_rooms" | "rooms" => "rooms",
            "taxonomy" | "get_taxonomy" => "taxonomy",
            "kg_stats" | "kg_statistics" => "kg_stats",
            "graph_stats" | "stats" => "graph_stats",
            other => other,
        };
        return Ok((normalized.to_string(), params));
    }

    if let Some(s) = input.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if value.is_object() {
                    return parse_query_input(&value);
                }
            }
        }
        return parse_query_dsl(trimmed);
    }

    Err(parse_error(format!(
        "Expected string or dict query input, got {}",
        match input {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Number(_) => "int",
            Value::Array(_) => "list",
            _ => "object",
        }
    )))
}

fn search_keyword(tok: &Token) -> Option<&'static str> {
    if tok.quoted || tok.text.to_uppercase() != tok.text {
        return None;
    }
    match tok.text.as_str() {
        "IN" => Some("IN"),
        "LIMIT" => Some("LIMIT"),
        "SINCE" => Some("SINCE"),
        "BEFORE" => Some("BEFORE"),
        "MAX_DIST" => Some("MAX_DIST"),
        "MAX_DISTANCE" => Some("MAX_DISTANCE"),
        "STRATEGY" => Some("STRATEGY"),
        "SOURCE" => Some("SOURCE"),
        "CONTEXT" => Some("CONTEXT"),
        _ => None,
    }
}

fn parse_query_dsl(raw_text: &str) -> Result<(String, Map<String, Value>), QueryParseError> {
    if raw_text.is_empty() {
        return Ok(("status".to_string(), Map::new()));
    }
    let tokens = tokenize_dsl(raw_text);
    if tokens.is_empty() {
        return Ok(("status".to_string(), Map::new()));
    }
    let first = tokens[0].upper();

    if first == "STATUS" || first == "INFO" {
        return Ok(("status".to_string(), Map::new()));
    }
    if first == "FILED" || first == "MEMORIES_FILED" || first == "MEMORIES_FILED_AWAY" {
        return Ok(("filed".to_string(), Map::new()));
    }
    if first == "SETTINGS" || first == "HOOK_SETTINGS" {
        return Ok(("settings".to_string(), Map::new()));
    }
    if first == "AAAK" || first == "AAAK_SPEC" || first == "SPEC" {
        return Ok(("aaak_spec".to_string(), Map::new()));
    }

    if first == "TAXONOMY" {
        let mut params = Map::new();
        if tokens.len() > 2 && tokens[1].upper() == "IN" {
            insert(&mut params, "wing", json!(tokens[2].text));
        } else if tokens.len() > 1 && !tokens[1].upper().starts_with("IN") {
            insert(&mut params, "wing", json!(tokens[1].text));
        }
        return Ok(("taxonomy".to_string(), params));
    }

    if first == "WINGS" {
        return Ok(("wings".to_string(), Map::new()));
    }

    if first == "ROOMS" {
        let mut params = Map::new();
        if tokens.len() > 2 && tokens[1].upper() == "IN" {
            insert(&mut params, "wing", json!(tokens[2].text));
        } else if tokens.len() > 1 {
            insert(&mut params, "wing", json!(tokens[1].text));
        }
        return Ok(("rooms".to_string(), params));
    }

    if first == "DRAWER" {
        if tokens.len() < 2 {
            return Err(parse_error(
                "DRAWER requires a drawer_id (e.g. 'DRAWER drw_123')",
            ));
        }
        let mut params = Map::new();
        insert(&mut params, "drawer_id", json!(tokens[1].text));
        return Ok(("drawer".to_string(), params));
    }

    if first == "DRAWERS" {
        let mut params = Map::new();
        let mut i = 1usize;
        while i < tokens.len() {
            let upper = tokens[i].upper();
            if upper == "IN" && i + 1 < tokens.len() {
                let loc = &tokens[i + 1].text;
                if let Some((wing, room)) = loc.split_once('/') {
                    insert(&mut params, "wing", json!(wing));
                    insert(&mut params, "room", json!(room));
                } else {
                    insert(&mut params, "wing", json!(loc));
                }
                i += 2;
            } else if upper == "LIMIT" && i + 1 < tokens.len() {
                insert(
                    &mut params,
                    "limit",
                    json!(parse_i32_upstream(&tokens[i + 1].text)?),
                );
                i += 2;
            } else if upper == "OFFSET" && i + 1 < tokens.len() {
                insert(
                    &mut params,
                    "offset",
                    json!(parse_i32_upstream(&tokens[i + 1].text)?),
                );
                i += 2;
            } else if upper == "SINCE" && i + 1 < tokens.len() {
                insert(&mut params, "since", json!(tokens[i + 1].text));
                i += 2;
            } else if upper == "BEFORE" && i + 1 < tokens.len() {
                insert(&mut params, "before", json!(tokens[i + 1].text));
                i += 2;
            } else if tokens[i].text.contains(':') {
                put_key_value(&mut params, &tokens[i]);
                i += 1;
            } else {
                i += 1;
            }
        }
        return Ok(("drawers".to_string(), params));
    }

    if first == "CHECK_DUP"
        || first == "CHECK_DUPLICATE"
        || (first == "CHECK"
            && tokens.len() > 1
            && matches!(tokens[1].upper().as_str(), "DUP" | "DUPLICATE"))
    {
        let start_idx = if first == "CHECK" { 2 } else { 1 };
        if tokens.len() <= start_idx {
            return Err(parse_error("CHECK DUP requires content string"));
        }
        let mut threshold = 0.9;
        if tokens.len() > start_idx + 2 && tokens[start_idx + 1].upper() == "THRESHOLD" {
            threshold = parse_float_upstream(&tokens[start_idx + 2].text)?;
        }
        let mut params = Map::new();
        insert(
            &mut params,
            "content",
            json!(stored_text(&tokens[start_idx])),
        );
        insert(&mut params, "threshold", json!(threshold));
        return Ok(("check_duplicate".to_string(), params));
    }

    if first == "KG" {
        if tokens.len() > 1 && tokens[1].upper() == "STATS" {
            return Ok(("kg_stats".to_string(), Map::new()));
        }
        if tokens.len() > 1 && tokens[1].upper() == "TIMELINE" {
            let entity = tokens[2..]
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            let mut params = Map::new();
            if !entity.is_empty() {
                insert(&mut params, "entity", json!(entity));
            }
            return Ok(("kg_timeline".to_string(), params));
        }
        if tokens.len() < 2 {
            return Err(parse_error(
                "KG query requires an entity name (e.g. 'KG Max')",
            ));
        }

        let arrow_positions: Vec<usize> = tokens
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(idx, t)| (t.text == "->").then_some(idx))
            .collect();
        if arrow_positions.len() >= 2 {
            let a = arrow_positions[0];
            let b = arrow_positions[1];
            let entity = object_string(&tokens[1..a]);
            let predicate = object_string(&tokens[a + 1..b]);
            let object = object_string(&tokens[b + 1..]);
            if entity.is_empty() || predicate.is_empty() || object.is_empty() {
                return Err(parse_error(
                    "KG traversal requires 'entity -> relation -> entity'",
                ));
            }
            let mut params = Map::new();
            insert(&mut params, "entity", json!(entity));
            insert(&mut params, "predicate", json!(predicate));
            insert(&mut params, "object", json!(object));
            insert(&mut params, "direction", json!("outgoing"));
            return Ok(("kg_query".to_string(), params));
        }

        let mut entity_tokens = Vec::new();
        let mut i = 1usize;
        while i < tokens.len() {
            let upper = tokens[i].upper();
            if (upper == "AS" && i + 1 < tokens.len() && tokens[i + 1].upper() == "OF")
                || upper == "AS_OF"
                || upper == "DIRECTION"
            {
                break;
            }
            entity_tokens.push(tokens[i].clone());
            i += 1;
        }
        if entity_tokens.is_empty() {
            return Err(parse_error(
                "KG query requires an entity name (e.g. 'KG Max')",
            ));
        }
        let mut params = Map::new();
        insert(&mut params, "entity", json!(object_string(&entity_tokens)));
        while i < tokens.len() {
            let upper = tokens[i].upper();
            if upper == "AS" && i + 2 < tokens.len() && tokens[i + 1].upper() == "OF" {
                insert(&mut params, "as_of", json!(tokens[i + 2].text));
                i += 3;
            } else if upper == "AS_OF" && i + 1 < tokens.len() {
                insert(&mut params, "as_of", json!(tokens[i + 1].text));
                i += 2;
            } else if upper == "DIRECTION" && i + 1 < tokens.len() {
                insert(
                    &mut params,
                    "direction",
                    json!(tokens[i + 1].text.to_lowercase()),
                );
                i += 2;
            } else if tokens[i].text.contains(':') {
                put_key_value(&mut params, &tokens[i]);
                i += 1;
            } else {
                i += 1;
            }
        }
        return Ok(("kg_query".to_string(), params));
    }

    if first == "TRAVERSE" {
        if tokens.len() < 2 {
            return Err(parse_error(
                "TRAVERSE requires start_room (e.g. 'TRAVERSE auth-setup')",
            ));
        }
        let mut hops = 2;
        if tokens.len() > 3 && tokens[2].upper() == "HOPS" {
            hops = parse_i32_upstream(&tokens[3].text)?;
        }
        let mut params = Map::new();
        insert(&mut params, "start_room", json!(tokens[1].text));
        insert(&mut params, "max_hops", json!(hops));
        return Ok(("traverse".to_string(), params));
    }

    if first == "TUNNELS" {
        let mut params = Map::new();
        let mut i = 1usize;
        while i < tokens.len() {
            let upper = tokens[i].upper();
            if upper == "BETWEEN" && i + 3 < tokens.len() && tokens[i + 2].upper() == "AND" {
                insert(&mut params, "wing_a", json!(tokens[i + 1].text));
                insert(&mut params, "wing_b", json!(tokens[i + 3].text));
                i += 4;
            } else if upper == "IN" && i + 1 < tokens.len() {
                insert(&mut params, "wing", json!(tokens[i + 1].text));
                i += 2;
            } else if tokens[i].text.contains(':') {
                put_key_value(&mut params, &tokens[i]);
                i += 1;
            } else {
                insert(&mut params, "wing", json!(tokens[i].text));
                i += 1;
            }
        }
        if params.contains_key("wing_a") && params.contains_key("wing_b") {
            return Ok(("find_tunnels".to_string(), params));
        }
        return Ok(("list_tunnels".to_string(), params));
    }

    if first == "FOLLOW" {
        if tokens.len() < 2 {
            return Err(parse_error("FOLLOW requires wing/room or wing room"));
        }
        let loc = &tokens[1].text;
        let mut params = Map::new();
        if let Some((wing, room)) = loc.split_once('/') {
            insert(&mut params, "wing", json!(wing));
            insert(&mut params, "room", json!(room));
            return Ok(("follow_tunnels".to_string(), params));
        }
        if tokens.len() >= 3 {
            insert(&mut params, "wing", json!(tokens[1].text));
            insert(&mut params, "room", json!(tokens[2].text));
            return Ok(("follow_tunnels".to_string(), params));
        }
        return Err(parse_error("FOLLOW requires wing and room"));
    }

    if first == "HALLWAYS" {
        let mut params = Map::new();
        if tokens.len() > 2 && tokens[1].upper() == "IN" {
            insert(&mut params, "wing", json!(tokens[2].text));
        } else if tokens.len() > 1 {
            insert(&mut params, "wing", json!(tokens[1].text));
        }
        return Ok(("list_hallways".to_string(), params));
    }

    if first == "GRAPH" && tokens.len() > 1 && tokens[1].upper() == "STATS" {
        return Ok(("graph_stats".to_string(), Map::new()));
    }

    if first == "DIARY" {
        if tokens.len() < 2 {
            return Err(parse_error(
                "DIARY requires agent_name (e.g. 'DIARY antigravity')",
            ));
        }
        let mut params = Map::new();
        insert(&mut params, "agent_name", json!(tokens[1].text));
        let mut i = 2usize;
        while i < tokens.len() {
            let upper = tokens[i].upper();
            if (upper == "LAST" || upper == "LIMIT") && i + 1 < tokens.len() {
                insert(
                    &mut params,
                    "last_n",
                    json!(parse_i32_upstream(&tokens[i + 1].text)?),
                );
                i += 2;
            } else if upper == "IN" && i + 1 < tokens.len() {
                insert(&mut params, "wing", json!(tokens[i + 1].text));
                i += 2;
            } else if tokens[i].text.contains(':') {
                put_key_value(&mut params, &tokens[i]);
                i += 1;
            } else {
                i += 1;
            }
        }
        return Ok(("diary_read".to_string(), params));
    }

    let start_i = usize::from(first == "FIND" || first == "SEARCH");
    let mut search_tokens = Vec::new();
    let mut params = Map::new();
    let mut i = start_i;
    while i < tokens.len() {
        let tok = &tokens[i];
        match search_keyword(tok) {
            Some("IN") if i + 1 < tokens.len() => {
                let loc = &tokens[i + 1].text;
                if let Some((wing, room)) = loc.split_once('/') {
                    insert(&mut params, "wing", json!(wing));
                    insert(&mut params, "room", json!(room));
                } else {
                    insert(&mut params, "wing", json!(loc));
                }
                i += 2;
            }
            Some("LIMIT") if i + 1 < tokens.len() => {
                let limit = parse_i32_upstream(&tokens[i + 1].text)?;
                insert(&mut params, "limit", json!(limit));
                i += 2;
            }
            Some("SINCE") if i + 1 < tokens.len() => {
                insert(&mut params, "since", json!(tokens[i + 1].text));
                i += 2;
            }
            Some("BEFORE") if i + 1 < tokens.len() => {
                insert(&mut params, "before", json!(tokens[i + 1].text));
                i += 2;
            }
            Some("MAX_DIST") | Some("MAX_DISTANCE") if i + 1 < tokens.len() => {
                insert(
                    &mut params,
                    "max_distance",
                    json!(parse_float_upstream(&tokens[i + 1].text)?),
                );
                i += 2;
            }
            Some("STRATEGY") if i + 1 < tokens.len() => {
                insert(
                    &mut params,
                    "candidate_strategy",
                    json!(tokens[i + 1].text.to_lowercase()),
                );
                i += 2;
            }
            Some("SOURCE") if i + 1 < tokens.len() => {
                insert(&mut params, "source_file", json!(tokens[i + 1].text));
                i += 2;
            }
            Some("CONTEXT") if i + 1 < tokens.len() => {
                insert(&mut params, "context", json!(tokens[i + 1].text));
                i += 2;
            }
            _ if tok.text.contains(':') && !tok.text.starts_with("http") && !tok.quoted => {
                put_key_value(&mut params, tok);
                i += 1;
            }
            _ => {
                search_tokens.push(tok.clone());
                i += 1;
            }
        }
    }

    let mut query = search_tokens
        .iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    if query.is_empty() {
        if let Some(value) = params.remove("query") {
            query = value.as_str().unwrap_or("").to_string();
        }
    }
    insert(&mut params, "query", json!(query));
    Ok(("search".to_string(), params))
}

/// Parse input to `palace_exec`, returning `(action, params)` like upstream.
pub fn parse_exec_input(input: &Value) -> Result<(String, Map<String, Value>), QueryParseError> {
    if input.is_object() {
        let obj = input.as_object().expect("checked object");
        let mut params = obj.clone();
        for key in ["command", "input", "dsl", "pql"] {
            if let Some(command) = obj.get(key).and_then(Value::as_str) {
                let stripped = command.trim();
                let first = stripped
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_uppercase();
                if matches!(
                    first.as_str(),
                    "ADD"
                        | "UPDATE"
                        | "DELETE"
                        | "CREATE"
                        | "TUNNEL"
                        | "HALLWAY"
                        | "KG"
                        | "DIARY"
                        | "MINE"
                        | "SYNC"
                        | "CHECKPOINT"
                        | "RECONNECT"
                        | "SETTINGS"
                ) {
                    let (op, mut parsed) = parse_exec_dsl(stripped)?;
                    for (pk, pv) in params.iter() {
                        if pk != key && pk != "target" && pk != "action" && !parsed.contains_key(pk)
                        {
                            parsed.insert(pk.clone(), pv.clone());
                        }
                    }
                    return Ok((op, parsed));
                }
            }
        }

        let action = params
            .remove("action")
            .or_else(|| params.remove("target"))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| {
                if params.contains_key("drawer_id")
                    && (params.contains_key("content")
                        || params.contains_key("document")
                        || params.contains_key("text")
                        || params.contains_key("wing")
                        || params.contains_key("room"))
                {
                    "update_drawer".to_string()
                } else if params.contains_key("agent_name")
                    && (params.contains_key("entry") || params.contains_key("content"))
                {
                    "diary_write".to_string()
                } else if params.contains_key("content") || params.contains_key("document") {
                    "add_drawer".to_string()
                } else if params.contains_key("drawer_id") {
                    "delete_drawer".to_string()
                } else if params.contains_key("subject")
                    && params.contains_key("predicate")
                    && (params.contains_key("old_object") || params.contains_key("new_object"))
                {
                    "kg_supersede".to_string()
                } else if params.contains_key("subject")
                    && params.contains_key("predicate")
                    && (params.contains_key("object") || params.contains_key("obj"))
                {
                    "kg_add".to_string()
                } else if params.contains_key("items") {
                    "checkpoint".to_string()
                } else {
                    "add_drawer".to_string()
                }
            });
        let action_lower = action.to_lowercase();
        let normalized = match action_lower.as_str() {
            "add" | "add_drawer" | "create_drawer" => {
                if !params.contains_key("content") {
                    if let Some(v) = params.remove("document") {
                        insert(&mut params, "content", v);
                    } else if let Some(v) = params.remove("text") {
                        insert(&mut params, "content", v);
                    }
                }
                "add_drawer"
            }
            "kg_add" | "add_fact" | "add_triple" => {
                if !params.contains_key("object") {
                    if let Some(v) = params.remove("obj") {
                        insert(&mut params, "object", v);
                    }
                }
                "kg_add"
            }
            "kg_invalidate" | "invalidate" => {
                if !params.contains_key("ended") {
                    if let Some(v) = params.remove("valid_to") {
                        insert(&mut params, "ended", v);
                    }
                }
                "kg_invalidate"
            }
            "kg_supersede" | "supersede" => {
                if !params.contains_key("old_object") {
                    if let Some(v) = params.remove("old") {
                        insert(&mut params, "old_object", v);
                    }
                }
                if !params.contains_key("new_object") {
                    if let Some(v) = params.remove("new") {
                        insert(&mut params, "new_object", v);
                    }
                }
                "kg_supersede"
            }
            other => other,
        };
        return Ok((normalized.to_string(), params));
    }

    if let Some(s) = input.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if value.is_object() {
                    return parse_exec_input(&value);
                }
            }
        }
        return parse_exec_dsl(trimmed);
    }

    Err(parse_error(format!(
        "Expected string or dict exec input, got {}",
        match input {
            Value::Null => "null",
            Value::Bool(_) => "bool",
            Value::Number(_) => "int",
            Value::Array(_) => "list",
            _ => "object",
        }
    )))
}

fn parse_kg_supersede_tokens(tokens: &[Token]) -> Result<Map<String, Value>, QueryParseError> {
    let Some(double_arrow) = tokens.iter().position(|tok| tok.text == "=>") else {
        return Err(parse_error("KG SUPERSEDE requires 'old_val => new_val'"));
    };
    let before_arrow = &tokens[..double_arrow];
    let after_arrow = &tokens[double_arrow + 1..];

    let (subject, predicate, old_value) =
        if let Some(arrow_idx) = before_arrow.iter().position(|tok| tok.text == "->") {
            let subject = object_string(&before_arrow[..arrow_idx]);
            let pred_and_old = &before_arrow[arrow_idx + 1..];
            if let Some(colon_idx) = pred_and_old.iter().position(|tok| tok.text == ":") {
                (
                    subject,
                    object_string(&pred_and_old[..colon_idx]),
                    object_string(&pred_and_old[colon_idx + 1..]),
                )
            } else if pred_and_old.len() >= 2 {
                (
                    subject,
                    pred_and_old[0].text.clone(),
                    object_string(&pred_and_old[1..]),
                )
            } else {
                return Err(parse_error("KG SUPERSEDE requires predicate and old_value"));
            }
        } else {
            if before_arrow.len() < 3 {
                return Err(parse_error(
                    "KG SUPERSEDE requires subject, predicate, and old_value",
                ));
            }
            (
                before_arrow[0].text.clone(),
                before_arrow[1].text.clone(),
                object_string(&before_arrow[2..]),
            )
        };

    let (new_tokens, flag_tokens) = split_object_and_flags(after_arrow, &["AT", "DATE"]);
    let new_value = object_string(&new_tokens);
    let kv = parse_key_value_tokens(&flag_tokens);
    let mut params = Map::new();
    insert(&mut params, "subject", json!(subject));
    insert(&mut params, "predicate", json!(predicate));
    insert(&mut params, "old_object", json!(old_value));
    insert(&mut params, "new_object", json!(new_value));
    if let Some(value) = kv.get("at") {
        insert(&mut params, "at", value.clone());
    }
    Ok(params)
}

fn parse_exec_dsl(raw_text: &str) -> Result<(String, Map<String, Value>), QueryParseError> {
    if raw_text.is_empty() {
        return Err(parse_error("Empty exec command"));
    }
    let tokens = tokenize_dsl(raw_text);
    if tokens.is_empty() {
        return Err(parse_error("Empty exec command"));
    }
    let first = tokens[0].upper();

    if first == "RECONNECT" {
        return Ok(("reconnect".to_string(), Map::new()));
    }
    if first == "SETTINGS" {
        return Ok((
            "hook_settings".to_string(),
            parse_key_value_tokens(&tokens[1..]),
        ));
    }
    if first == "ADD" {
        let mut params = Map::new();
        let mut content_tokens = Vec::new();
        let mut i = 1usize;
        while i < tokens.len() {
            let tok = &tokens[i];
            let upper = tok.upper();
            if upper == "IN" && i + 1 < tokens.len() {
                let loc = &tokens[i + 1].text;
                if let Some((wing, room)) = loc.split_once('/') {
                    insert(&mut params, "wing", json!(wing));
                    insert(&mut params, "room", json!(room));
                } else {
                    insert(&mut params, "wing", json!(loc));
                }
                i += 2;
            } else if upper == "SOURCE" && i + 1 < tokens.len() {
                insert(&mut params, "source_file", json!(tokens[i + 1].text));
                i += 2;
            } else if upper == "ADDED_BY" && i + 1 < tokens.len() {
                insert(&mut params, "added_by", json!(tokens[i + 1].text));
                i += 2;
            } else if tok.text.contains(':') && !tok.quoted {
                put_key_value(&mut params, tok);
                i += 1;
            } else {
                content_tokens.push(tok.clone());
                i += 1;
            }
        }
        if !content_tokens.is_empty() && !params.contains_key("content") {
            insert(
                &mut params,
                "content",
                json!(verbatim_span(raw_text, &content_tokens)),
            );
        }
        if params
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
        {
            return Err(parse_error("ADD requires content to store"));
        }
        if params
            .get("wing")
            .and_then(Value::as_str)
            .unwrap_or("")
            .is_empty()
            || params
                .get("room")
                .and_then(Value::as_str)
                .unwrap_or("")
                .is_empty()
        {
            return Err(parse_error(
                "ADD requires wing and room (e.g. 'ADD IN backend/auth \"content\"')",
            ));
        }
        return Ok(("add_drawer".to_string(), params));
    }

    if first == "KG" {
        if tokens.len() < 2 {
            return Err(parse_error("KG requires ADD, INVALIDATE, or SUPERSEDE"));
        }
        let kg_op = tokens[1].upper();
        if kg_op == "ADD" || kg_op == "INVALIDATE" || kg_op == "DELETE" {
            let remaining = &tokens[2..];
            let arrows: Vec<usize> = remaining
                .iter()
                .enumerate()
                .filter_map(|(idx, t)| (t.text == "->").then_some(idx))
                .collect();
            let (subject, predicate, obj_and_flags) = if arrows.len() >= 2 {
                (
                    object_string(&remaining[..arrows[0]]),
                    object_string(&remaining[arrows[0] + 1..arrows[1]]),
                    &remaining[arrows[1] + 1..],
                )
            } else if remaining.len() >= 3 {
                (
                    remaining[0].text.clone(),
                    remaining[1].text.clone(),
                    &remaining[2..],
                )
            } else {
                return Err(parse_error(format!(
                    "KG {} requires 'subject -> predicate -> object' or 'subject predicate object'",
                    if kg_op == "ADD" { "ADD" } else { "INVALIDATE" }
                )));
            };
            let flags: &[&str] = if kg_op == "ADD" {
                &["FROM", "TO", "VALID_FROM", "VALID_TO", "CLOSET", "DRAWER"]
            } else {
                &["ENDED", "AT", "DATE"]
            };
            let (obj_tokens, flag_tokens) = split_object_and_flags(obj_and_flags, flags);
            let object = object_string(&obj_tokens);
            let kv = parse_key_value_tokens(&flag_tokens);
            let mut params = Map::new();
            insert(&mut params, "subject", json!(subject));
            insert(&mut params, "predicate", json!(predicate));
            insert(&mut params, "object", json!(object));
            if kg_op == "ADD" {
                for (source, dest) in [
                    ("from", "valid_from"),
                    ("valid_from", "valid_from"),
                    ("to", "valid_to"),
                    ("valid_to", "valid_to"),
                    ("closet", "source_closet"),
                    ("drawer", "source_drawer_id"),
                ] {
                    if let Some(value) = kv.get(source) {
                        insert(&mut params, dest, value.clone());
                    }
                }
                return Ok(("kg_add".to_string(), params));
            }
            if let Some(value) = kv.get("ended") {
                insert(&mut params, "ended", value.clone());
            }
            return Ok(("kg_invalidate".to_string(), params));
        }
        if kg_op == "SUPERSEDE" {
            let params = parse_kg_supersede_tokens(&tokens[2..])?;
            return Ok(("kg_supersede".to_string(), params));
        }
    }

    Err(parse_error(format!(
        "Unrecognized palace_exec action or command: '{}'",
        first
    )))
}

fn move_alias(params: &mut Map<String, Value>, alias: &str, canonical: &str) {
    if let Some(value) = params.remove(alias) {
        if !params.contains_key(canonical) {
            insert(params, canonical, value);
        }
    }
}

fn canonicalize_agent_aliases(params: &mut Map<String, Value>, writer_filter: bool) {
    if writer_filter {
        move_alias(params, "from", "writer");
    } else {
        move_alias(params, "from", "from_agent");
    }
    move_alias(params, "to", "to_agent");
}

fn canonicalize_event_cursor_aliases(params: &mut Map<String, Value>) {
    move_alias(params, "since_id", "since_event_id");
    move_alias(params, "before_id", "before_event_id");
    move_alias(params, "correlation", "correlation_id");
}

fn normalize_order(params: &mut Map<String, Value>, validate: bool) -> Result<(), QueryParseError> {
    if let Some(value) = params.get("order").cloned() {
        if value.is_null() {
            return Ok(());
        }
        let mut order = value.as_str().unwrap_or("").to_lowercase();
        order = order.trim().to_string();
        if matches!(order.as_str(), "latest" | "recent" | "tail") {
            order = "desc".to_string();
        } else if matches!(order.as_str(), "head" | "oldest" | "from_start") {
            order = "asc".to_string();
        }
        if validate && !matches!(order.as_str(), "asc" | "desc") {
            return Err(parse_error(format!(
                "Invalid order '{order}'; must be 'asc' or 'desc'"
            )));
        }
        insert(params, "order", json!(order));
    }
    Ok(())
}

fn parse_event_list_params(
    tokens: &[Token],
    inbox: bool,
) -> Result<Map<String, Value>, QueryParseError> {
    let mut kv = parse_key_value_tokens(tokens);
    for tok in tokens {
        if tok.quoted {
            continue;
        }
        match tok.upper().as_str() {
            "DESC" | "LATEST" | "RECENT" | "TAIL" => {
                kv.remove(&tok.text.to_lowercase());
                if !kv.contains_key("order") {
                    insert(&mut kv, "order", json!("desc"));
                }
            }
            "ASC" | "HEAD" | "OLDEST" | "FROM_START" => {
                kv.remove(&tok.text.to_lowercase());
                if !kv.contains_key("order") {
                    insert(&mut kv, "order", json!("asc"));
                }
            }
            _ => {}
        }
    }
    canonicalize_agent_aliases(&mut kv, true);
    canonicalize_event_cursor_aliases(&mut kv);
    if inbox {
        if !kv.contains_key("order") && !kv.contains_key("since_event_id") {
            insert(&mut kv, "order", json!("desc"));
        }
        if !kv.contains_key("preview") {
            insert(&mut kv, "preview", json!(true));
        }
    }
    normalize_order(&mut kv, true)?;
    Ok(kv)
}

fn require_fields(
    params: &Map<String, Value>,
    prefix: &str,
    fields: &[&str],
) -> Result<(), QueryParseError> {
    for field in fields {
        if !params.contains_key(*field) {
            return Err(parse_error(format!(
                "{prefix} missing required field: '{field}'"
            )));
        }
    }
    Ok(())
}

/// Parse the coordination subset exposed by this Rust port.
pub fn parse_coordinate_input(
    input: &Value,
) -> Result<(String, Map<String, Value>), QueryParseError> {
    if input.is_object() {
        let obj = input.as_object().expect("checked object");
        let mut params = obj.clone();
        for key in ["command", "input", "dsl", "pql"] {
            if let Some(command) = obj.get(key).and_then(Value::as_str) {
                let stripped = command.trim();
                let first = stripped
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_uppercase();
                if matches!(
                    first.as_str(),
                    "TASK"
                        | "EVENT"
                        | "EVENTS"
                        | "LOGSTREAM"
                        | "INBOX"
                        | "ARTIFACT"
                        | "PATCH"
                        | "PEERS"
                        | "MESH"
                ) {
                    let (action, mut parsed) = parse_coordinate_dsl(stripped)?;
                    for (pk, pv) in params.iter() {
                        if pk != key
                            && pk != "command"
                            && pk != "input"
                            && pk != "dsl"
                            && pk != "pql"
                            && pk != "action"
                            && pk != "target"
                            && !parsed.contains_key(pk)
                        {
                            parsed.insert(pk.clone(), pv.clone());
                        }
                    }
                    canonicalize_structured_coordinate(&action, &mut parsed)?;
                    return Ok((action, parsed));
                }
            }
        }

        let inferred = if params.contains_key("goal")
            || params.contains_key("branch")
            || params.contains_key("base_commit")
        {
            "task_create"
        } else if params.contains_key("event_type")
            || (params.contains_key("stream")
                && params.contains_key("room")
                && params.contains_key("type"))
        {
            "event_append"
        } else if params.contains_key("artifact_id") {
            "artifact_get"
        } else if params.contains_key("kind")
            && params.contains_key("content")
            && params.contains_key("created_by")
        {
            "artifact_put"
        } else if params.contains_key("diff") {
            "patch_submit"
        } else if params.contains_key("peers") || params.contains_key("mesh") {
            "mesh_peers"
        } else {
            "event_list"
        };
        let action = params
            .remove("action")
            .or_else(|| params.remove("target"))
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| inferred.to_string())
            .to_lowercase();
        let mut is_inbox = false;
        let normalized = match action.as_str() {
            "task" | "create_task" | "task_create" => "task_create",
            "event" | "append_event" | "event_append" | "emit" => "event_append",
            "events" | "list_events" | "event_list" | "logstream" => "event_list",
            "inbox" | "event_inbox" => {
                is_inbox = true;
                "event_list"
            }
            "ack" | "event_ack" => "event_ack",
            "peers" | "mesh" => "mesh_peers",
            other => other,
        };
        canonicalize_structured_coordinate(normalized, &mut params)?;
        if is_inbox {
            if !params.contains_key("order") && !params.contains_key("since_event_id") {
                insert(&mut params, "order", json!("desc"));
            }
            if !params.contains_key("preview") {
                insert(&mut params, "preview", json!(true));
            }
        }
        normalize_order(&mut params, normalized == "event_list")?;
        return Ok((normalized.to_string(), params));
    }
    if let Some(s) = input.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if value.is_object() {
                    return parse_coordinate_input(&value);
                }
            }
        }
        if trimmed.is_empty() {
            return Ok(("event_list".to_string(), Map::new()));
        }
        return parse_coordinate_dsl(trimmed);
    }
    Err(parse_error("Expected string or dict coordinate input"))
}

fn canonicalize_structured_coordinate(
    action: &str,
    params: &mut Map<String, Value>,
) -> Result<(), QueryParseError> {
    canonicalize_agent_aliases(params, matches!(action, "event_list" | "event_wait"));
    canonicalize_event_cursor_aliases(params);
    if action == "event_list" {
        if let Some(since) = params.remove("since") {
            if !params.contains_key("since_event_id") && !params.contains_key("since_created_at") {
                let raw = since.as_str().unwrap_or("");
                if raw.len() >= 10
                    && raw.as_bytes().get(4) == Some(&b'-')
                    && raw.as_bytes().get(7) == Some(&b'-')
                {
                    insert(params, "since_created_at", since);
                } else if raw.starts_with("evt_") {
                    insert(params, "since_event_id", since);
                } else {
                    return Err(parse_error(
                        "EVENT LIST since: is ambiguous; use since_id:<event_id> or a YYYY-MM-DD timestamp",
                    ));
                }
            }
        }
        if let Some(before) = params.remove("before") {
            if !params.contains_key("before_event_id") {
                let raw = before.as_str().unwrap_or("");
                if raw.starts_with("evt_") {
                    insert(params, "before_event_id", before);
                } else {
                    return Err(parse_error(
                        "EVENT LIST before: is not a resume cursor; use before_id:<event_id>",
                    ));
                }
            }
        }
    }
    move_alias(params, "base", "base_commit");
    if action == "event_ack" {
        move_alias(params, "id", "event_id");
    }
    if action == "event_append" {
        move_alias(params, "event_type", "type");
    } else {
        params.remove("event_type");
    }
    if action == "patch_submit" {
        move_alias(params, "diff", "content");
    } else {
        params.remove("diff");
    }
    Ok(())
}

fn parse_coordinate_dsl(raw_text: &str) -> Result<(String, Map<String, Value>), QueryParseError> {
    if raw_text.is_empty() {
        return Ok(("event_list".to_string(), Map::new()));
    }
    let tokens = tokenize_dsl(raw_text);
    if tokens.is_empty() {
        return Ok(("event_list".to_string(), Map::new()));
    }
    let first = tokens[0].upper();
    if matches!(first.as_str(), "PEERS" | "MESH" | "MESH_PEERS") {
        return Ok(("mesh_peers".to_string(), Map::new()));
    }
    if first == "TASK"
        && tokens
            .get(1)
            .is_some_and(|t| matches!(t.upper().as_str(), "CREATE" | "REQUEST"))
    {
        let mut kv = parse_key_value_tokens(&tokens[2..]);
        canonicalize_agent_aliases(&mut kv, false);
        move_alias(&mut kv, "base", "base_commit");
        require_fields(
            &kv,
            "TASK CREATE",
            &[
                "project",
                "from_agent",
                "to_agent",
                "goal",
                "branch",
                "base_commit",
                "done",
            ],
        )?;
        return Ok(("task_create".to_string(), kv));
    }
    if first == "EVENT" && tokens.len() > 1 {
        let sub = tokens[1].upper();
        match sub.as_str() {
            "APPEND" | "EMIT" | "POST" => {
                let mut kv = parse_key_value_tokens(&tokens[2..]);
                canonicalize_agent_aliases(&mut kv, false);
                move_alias(&mut kv, "base", "base_commit");
                require_fields(
                    &kv,
                    "EVENT APPEND",
                    &["type", "stream", "room", "from_agent"],
                )?;
                return Ok(("event_append".to_string(), kv));
            }
            "LIST" | "FIND" => {
                return Ok((
                    "event_list".to_string(),
                    parse_event_list_params(&tokens[2..], false)?,
                ));
            }
            "INBOX" => {
                return Ok((
                    "event_list".to_string(),
                    parse_event_list_params(&tokens[2..], true)?,
                ));
            }
            "WAIT" => {
                let mut kv = parse_key_value_tokens(&tokens[2..]);
                canonicalize_agent_aliases(&mut kv, true);
                canonicalize_event_cursor_aliases(&mut kv);
                if let Some(timeout) = kv.remove("timeout") {
                    if !kv.contains_key("timeout_ms") {
                        let parsed = if let Some(number) = timeout.as_i64() {
                            number
                        } else {
                            let text = timeout.as_str().unwrap_or("0").to_string();
                            text.parse::<i64>().map_err(|_| {
                                parse_error(format!(
                                    "invalid literal for int() with base 10: '{text}'"
                                ))
                            })?
                        };
                        insert(&mut kv, "timeout_ms", json!(parsed));
                    }
                }
                return Ok(("event_wait".to_string(), kv));
            }
            "ACK" => {
                let mut kv = parse_key_value_tokens(&tokens[2..]);
                canonicalize_agent_aliases(&mut kv, false);
                move_alias(&mut kv, "id", "event_id");
                if !kv.contains_key("event_id") || !kv.contains_key("from_agent") {
                    return Err(parse_error(
                        "EVENT ACK requires 'event_id' and 'from_agent'",
                    ));
                }
                return Ok(("event_ack".to_string(), kv));
            }
            _ => {
                return Err(parse_error(format!(
                    "Unrecognized palace_coordinate command: '{sub}'"
                )))
            }
        }
    }
    if matches!(first.as_str(), "EVENTS" | "LOGSTREAM") {
        return Ok((
            "event_list".to_string(),
            parse_event_list_params(&tokens[1..], false)?,
        ));
    }
    if first == "INBOX" {
        return Ok((
            "event_list".to_string(),
            parse_event_list_params(&tokens[1..], true)?,
        ));
    }
    if first == "ARTIFACT" {
        if tokens.len() < 2 {
            return Err(parse_error("ARTIFACT requires PUT or GET (or artifact_id)"));
        }
        let sub = tokens[1].upper();
        if matches!(sub.as_str(), "PUT" | "ADD") {
            let mut kv = parse_key_value_tokens(&tokens[2..]);
            move_alias(&mut kv, "by", "created_by");
            require_fields(&kv, "ARTIFACT PUT", &["kind", "content", "created_by"])?;
            return Ok(("artifact_put".to_string(), kv));
        }
        if sub == "GET" {
            if tokens.len() < 3 {
                return Err(parse_error("ARTIFACT GET requires artifact_id"));
            }
            let mut kv = Map::new();
            insert(&mut kv, "artifact_id", json!(tokens[2].text));
            return Ok(("artifact_get".to_string(), kv));
        }
        let mut kv = Map::new();
        insert(&mut kv, "artifact_id", json!(tokens[1].text));
        return Ok(("artifact_get".to_string(), kv));
    }
    if first == "PATCH"
        && tokens
            .get(1)
            .is_some_and(|t| matches!(t.upper().as_str(), "SUBMIT" | "READY"))
    {
        let mut kv = parse_key_value_tokens(&tokens[2..]);
        canonicalize_agent_aliases(&mut kv, false);
        move_alias(&mut kv, "diff", "content");
        move_alias(&mut kv, "base", "base_commit");
        require_fields(&kv, "PATCH SUBMIT", &["content", "from_agent", "stream"])?;
        return Ok(("patch_submit".to_string(), kv));
    }
    Err(parse_error(format!(
        "Unrecognized palace_coordinate command: '{first}'"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_find_scope_and_limit() {
        let (target, params) =
            parse_query_input(&json!("FIND \"auth\" IN backend/auth LIMIT 5")).unwrap();
        assert_eq!(target, "search");
        assert_eq!(params["query"], "auth");
        assert_eq!(params["wing"], "backend");
        assert_eq!(params["room"], "auth");
        assert_eq!(params["limit"], 5);
    }

    #[test]
    fn lowercase_in_is_search_text() {
        let (_target, params) = parse_query_input(&json!("FIND auth in backend LIMIT 5")).unwrap();
        assert_eq!(params["query"], "auth in backend");
        assert!(params.get("wing").is_none());
    }

    #[test]
    fn parses_add() {
        let (action, params) = parse_exec_input(&json!("ADD IN backend/auth \"fact\"")).unwrap();
        assert_eq!(action, "add_drawer");
        assert_eq!(params["wing"], "backend");
        assert_eq!(params["room"], "auth");
        assert_eq!(params["content"], "fact");
    }

    #[test]
    fn parses_kg_add_arrows() {
        let (action, params) =
            parse_exec_input(&json!("KG ADD Alice -> loves -> chess FROM 2026-01-01")).unwrap();
        assert_eq!(action, "kg_add");
        assert_eq!(params["subject"], "Alice");
        assert_eq!(params["predicate"], "loves");
        assert_eq!(params["object"], "chess");
        assert_eq!(params["valid_from"], "2026-01-01");
    }

    #[test]
    fn parses_coordinate_event_aliases() {
        let (action, params) = parse_coordinate_input(&json!(
            r#"EVENT APPEND type:task.request stream:project/mempalace room:delegation from:agent1 to:agent2 body:"hello""#
        ))
        .unwrap();
        assert_eq!(action, "event_append");
        assert_eq!(params["from_agent"], "agent1");
        assert_eq!(params["to_agent"], "agent2");

        let (action, params) = parse_coordinate_input(&json!(
            "EVENT LIST stream:project/mempalace from:agent2 ASC"
        ))
        .unwrap();
        assert_eq!(action, "event_list");
        assert_eq!(params["writer"], "agent2");
        assert!(params.get("from_agent").is_none());
        assert_eq!(params["order"], "asc");
    }

    #[test]
    fn parses_event_wait_numeric_timeout() {
        let (action, params) =
            parse_coordinate_input(&json!("EVENT WAIT correlation:task_1 timeout:5000")).unwrap();
        assert_eq!(action, "event_wait");
        assert_eq!(params["correlation_id"], "task_1");
        assert_eq!(params["timeout_ms"], 5000);
    }

    #[test]
    fn parses_inbox_defaults_and_artifact_get() {
        let (action, params) = parse_coordinate_input(&json!("INBOX to:agent1")).unwrap();
        assert_eq!(action, "event_list");
        assert_eq!(params["order"], "desc");
        assert_eq!(params["preview"], true);

        let (action, params) = parse_coordinate_input(&json!("ARTIFACT GET art_123")).unwrap();
        assert_eq!(action, "artifact_get");
        assert_eq!(params["artifact_id"], "art_123");
    }

    #[test]
    fn add_errors_match_upstream() {
        let err = parse_exec_input(&json!("ADD IN backend/auth")).unwrap_err();
        assert_eq!(err.to_string(), "ADD requires content to store");
        let err = parse_exec_input(&json!("ADD \"fact\"")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "ADD requires wing and room (e.g. 'ADD IN backend/auth \"content\"')"
        );
    }
}
