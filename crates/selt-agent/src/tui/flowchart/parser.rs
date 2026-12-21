//! Mermaid `flowchart`/`graph` subset parser.

use std::collections::BTreeMap;

use super::{Direction, EdgeStyle, FlowEdge, FlowGraph, FlowNode, MAX_EDGES, MAX_NODES, NodeShape};

fn strip_inline_comment(line: &str) -> &str {
    let mut in_quote = false;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => in_quote = !in_quote,
            b'%' if !in_quote && bytes.get(i + 1) == Some(&b'%') => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn split_semicolons(line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut depth = 0i32;
    for (i, ch) in line.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            '[' | '(' | '{' if !in_quote => depth += 1,
            ']' | ')' | '}' if !in_quote => depth = (depth - 1).max(0),
            ';' if !in_quote && depth == 0 => {
                let slice = line[start..i].trim();
                if !slice.is_empty() {
                    parts.push(slice);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn is_ignored_directive(stmt: &str) -> bool {
    let first = stmt.split_whitespace().next().unwrap_or("");
    matches!(
        first.to_ascii_lowercase().as_str(),
        "subgraph" | "end" | "classdef" | "class" | "style" | "linkstyle" | "click" | "direction"
    )
}

fn parse_header(line: &str) -> Option<Direction> {
    let mut parts = line.split_whitespace();
    let kind = parts.next()?.to_ascii_lowercase();
    if kind != "flowchart" && kind != "graph" {
        return None;
    }
    let dir = match parts.next().unwrap_or("TD").to_ascii_uppercase().as_str() {
        "TD" | "TB" => Direction::Td,
        "BT" => Direction::Bt,
        "LR" => Direction::Lr,
        "RL" => Direction::Rl,
        _ => return None,
    };
    Some(dir)
}

pub(super) fn parse_flowchart(source: &str) -> Option<FlowGraph> {
    let mut direction: Option<Direction> = None;
    let mut nodes: Vec<FlowNode> = Vec::new();
    let mut node_ids: BTreeMap<String, usize> = BTreeMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();

    for raw_line in source.lines() {
        let line = strip_inline_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if direction.is_none() {
            direction = Some(parse_header(line)?);
            continue;
        }
        for stmt in split_semicolons(line) {
            if is_ignored_directive(stmt) {
                continue;
            }
            if !parse_statement(stmt, &mut nodes, &mut node_ids, &mut edges) {
                return None;
            }
            if nodes.len() > MAX_NODES || edges.len() > MAX_EDGES {
                return None;
            }
        }
    }

    let direction = direction?;
    if nodes.is_empty() {
        return None;
    }
    Some(FlowGraph {
        direction,
        nodes,
        edges,
    })
}

fn intern_node(
    nodes: &mut Vec<FlowNode>,
    node_ids: &mut BTreeMap<String, usize>,
    id: &str,
    label: Option<String>,
    shape: Option<NodeShape>,
) -> usize {
    if let Some(&idx) = node_ids.get(id) {
        if let Some(new_label) = label
            && !nodes[idx].explicit_label
        {
            nodes[idx].label = new_label;
            nodes[idx].explicit_label = true;
            if let Some(s) = shape {
                nodes[idx].shape = s;
            }
        }
        return idx;
    }
    let idx = nodes.len();
    let explicit_label = label.is_some();
    nodes.push(FlowNode {
        id: id.to_string(),
        label: label.unwrap_or_else(|| id.to_string()),
        shape: shape.unwrap_or(NodeShape::Rect),
        explicit_label,
    });
    node_ids.insert(id.to_string(), idx);
    idx
}

fn normalize_label_text(raw: &str) -> String {
    let trimmed = raw.trim();
    let unquoted = trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(trimmed);
    unquoted
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("<br>", "\n")
        .replace("<BR/>", "\n")
        .replace("<BR>", "\n")
        .replace("\\n", "\n")
        .trim()
        .to_string()
}

fn find_closing_delim(s: &str, open_len: usize, close: &str) -> Option<usize> {
    let mut in_quote = false;
    let rest = &s[open_len..];
    let mut i = 0usize;
    while i < rest.len() {
        let ch = rest[i..].chars().next()?;
        if ch == '"' {
            in_quote = !in_quote;
            i += 1;
            continue;
        }
        if !in_quote && rest[i..].starts_with(close) {
            return Some(open_len + i);
        }
        i += ch.len_utf8();
    }
    None
}

fn scan_node_id_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_alphanumeric() || b == b'_' || b == b'.' {
            i += 1;
            continue;
        }
        // Allow single hyphens inside node IDs (e.g. `auth-check`) without eating arrows (`-->`, `->`, `-.->`, `---`).
        if b == b'-'
            && i > 0
            && let Some(&next) = bytes.get(i + 1)
            && (next.is_ascii_alphanumeric() || next == b'_')
        {
            i += 1;
            continue;
        }
        break;
    }
    i
}

fn parse_node_ref(
    input: &str,
    nodes: &mut Vec<FlowNode>,
    node_ids: &mut BTreeMap<String, usize>,
) -> Option<(usize, usize)> {
    let s = input.trim_start();
    let lead_ws = input.len() - s.len();
    if s.is_empty() {
        return None;
    }
    let first = s.chars().next()?;
    if matches!(first, '-' | '=' | '<' | '&') {
        return None;
    }
    let id_len = scan_node_id_len(s);
    if id_len == 0 {
        return None;
    }
    let id = &s[..id_len];
    let mut consumed = id_len;
    let after_id = &s[id_len..];

    const DELIMS: [(&str, &str, NodeShape); 8] = [
        ("[(", ")]", NodeShape::Cylinder),
        ("([", "])", NodeShape::Rounded),
        ("((", "))", NodeShape::Rounded),
        ("{{", "}}", NodeShape::Decision),
        ("[[", "]]", NodeShape::Rect),
        ("{", "}", NodeShape::Decision),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
    ];

    let mut label: Option<String> = None;
    let mut shape: Option<NodeShape> = None;

    for (open, close, shp) in DELIMS {
        if after_id.starts_with(open)
            && let Some(close_pos) = find_closing_delim(after_id, open.len(), close)
        {
            label = Some(normalize_label_text(&after_id[open.len()..close_pos]));
            shape = Some(shp);
            consumed += close_pos + close.len();
            break;
        }
    }

    let idx = intern_node(nodes, node_ids, id, label, shape);
    Some((idx, lead_ws + consumed))
}

fn parse_node_group(
    input: &str,
    nodes: &mut Vec<FlowNode>,
    node_ids: &mut BTreeMap<String, usize>,
) -> Option<(Vec<usize>, usize)> {
    let mut group = Vec::new();
    let mut pos = 0usize;
    loop {
        let (idx, used) = parse_node_ref(&input[pos..], nodes, node_ids)?;
        group.push(idx);
        pos += used;
        let rest = input[pos..].trim_start();
        let ws = input[pos..].len() - rest.len();
        if let Some(after_amp) = rest.strip_prefix('&') {
            pos += ws + 1 + (after_amp.len() - after_amp.trim_start().len());
            continue;
        }
        break;
    }
    Some((group, pos))
}

struct ParsedEdge {
    label: Option<String>,
    style: EdgeStyle,
    directed: bool,
    bidirectional: bool,
    consumed: usize,
}

fn parse_pipe_label(after_op: &str) -> (Option<String>, usize) {
    let trimmed = after_op.trim_start();
    let ws = after_op.len() - trimmed.len();
    if let Some(inner_start) = trimmed.strip_prefix('|')
        && let Some(end_rel) = inner_start.find('|')
    {
        let lbl = normalize_label_text(&inner_start[..end_rel]);
        let opt = (!lbl.is_empty()).then_some(lbl);
        return (opt, ws + 1 + end_rel + 1);
    }
    (None, 0)
}

fn parse_edge_op(input: &str) -> Option<ParsedEdge> {
    let s = input.trim_start();
    let ws = input.len() - s.len();

    const INLINE_LABEL_OPS: [(&str, &str, EdgeStyle, bool); 4] = [
        ("-- ", "-->", EdgeStyle::Solid, true),
        ("-- ", "---", EdgeStyle::Solid, false),
        ("== ", "==>", EdgeStyle::Thick, true),
        ("-.- ", ".->", EdgeStyle::Dashed, true),
    ];

    for (open, close, style, directed) in INLINE_LABEL_OPS {
        if let Some(rest) = s.strip_prefix(open)
            && let Some(end_idx) = rest.find(close)
        {
            let lbl = normalize_label_text(&rest[..end_idx]);
            return Some(ParsedEdge {
                label: (!lbl.is_empty()).then_some(lbl),
                style,
                directed,
                bidirectional: false,
                consumed: ws + open.len() + end_idx + close.len(),
            });
        }
    }

    const OPS: [(&str, EdgeStyle, bool, bool); 9] = [
        ("<-->", EdgeStyle::Solid, true, true),
        ("--->", EdgeStyle::Solid, true, false),
        ("-.->", EdgeStyle::Dashed, true, false),
        ("==>", EdgeStyle::Thick, true, false),
        ("-->", EdgeStyle::Solid, true, false),
        ("-.-", EdgeStyle::Dashed, false, false),
        ("===", EdgeStyle::Thick, false, false),
        ("---", EdgeStyle::Solid, false, false),
        ("->", EdgeStyle::Solid, true, false),
    ];

    for (op, style, directed, bidirectional) in OPS {
        if let Some(after_op) = s.strip_prefix(op) {
            let (label, lbl_len) = parse_pipe_label(after_op);
            return Some(ParsedEdge {
                label,
                style,
                directed,
                bidirectional,
                consumed: ws + op.len() + lbl_len,
            });
        }
    }
    None
}

fn parse_statement(
    stmt: &str,
    nodes: &mut Vec<FlowNode>,
    node_ids: &mut BTreeMap<String, usize>,
    edges: &mut Vec<FlowEdge>,
) -> bool {
    let Some((mut current_group, mut pos)) = parse_node_group(stmt, nodes, node_ids) else {
        return false;
    };
    while pos < stmt.len() {
        let rest = &stmt[pos..];
        if rest.trim().is_empty() {
            break;
        }
        let Some(edge) = parse_edge_op(rest) else {
            return false;
        };
        pos += edge.consumed;
        let Some((next_group, used)) = parse_node_group(&stmt[pos..], nodes, node_ids) else {
            return false;
        };
        pos += used;
        for &from in &current_group {
            for &to in &next_group {
                edges.push(FlowEdge {
                    from,
                    to,
                    label: edge.label.clone(),
                    style: edge.style,
                    directed: edge.directed,
                    bidirectional: edge.bidirectional,
                });
            }
        }
        current_group = next_group;
    }
    true
}
