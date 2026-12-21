//! Lightweight Mermaid `flowchart`/`graph` to Unicode box-drawing renderer.
//!
//! Converts simple Mermaid flowcharts (`TD`, `TB`, `BT`, `LR`, `RL`) into
//! ANSI-styled, terminal-width-aware Unicode diagrams without external deps.
//! Falls back cleanly (`None`) for unsupported diagram types, malformed syntax,
//! or graphs that exceed size bounds.

use std::collections::{BTreeMap, BTreeSet};

use crate::tui::text::{char_display_width, visible_width, wrap_plain_cols};

const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_NODES: usize = 32;
const MAX_EDGES: usize = 64;
const MAX_CANVAS_ROWS: usize = 120;
const MIN_USABLE_WIDTH: usize = 20;

const UP: u8 = 1;
const RIGHT: u8 = 2;
const DOWN: u8 = 4;
const LEFT: u8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Direction {
    Td,
    Bt,
    Lr,
    Rl,
}

impl Direction {
    fn is_horizontal(self) -> bool {
        matches!(self, Self::Lr | Self::Rl)
    }

    fn is_reversed(self) -> bool {
        matches!(self, Self::Bt | Self::Rl)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeShape {
    Rect,
    Rounded,
    Decision,
    Cylinder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EdgeStyle {
    Solid,
    Dashed,
    Thick,
}

#[derive(Debug, Clone)]
struct FlowNode {
    id: String,
    label: String,
    shape: NodeShape,
    explicit_label: bool,
}

#[derive(Debug, Clone)]
struct FlowEdge {
    from: usize,
    to: usize,
    label: Option<String>,
    style: EdgeStyle,
    directed: bool,
    bidirectional: bool,
}

#[derive(Debug, Clone)]
struct FlowGraph {
    direction: Direction,
    nodes: Vec<FlowNode>,
    edges: Vec<FlowEdge>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Plain,
    Dim,
    Bold,
    Cyan,
    Amber,
    Green,
}

impl Style {
    fn ansi_code(self) -> &'static str {
        match self {
            Self::Plain => "\x1b[0m",
            Self::Dim => "\x1b[90m",
            Self::Bold => "\x1b[1m",
            Self::Cyan => "\x1b[36m",
            Self::Amber => "\x1b[33m",
            Self::Green => "\x1b[32m",
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Cell {
    Empty,
    Char {
        ch: char,
        style: Style,
    },
    WideCont,
    Wire {
        mask: u8,
        edge_style: EdgeStyle,
        style: Style,
    },
}

struct CellCanvas {
    width: usize,
    height: usize,
    cells: Vec<Cell>,
}

impl CellCanvas {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            cells: vec![Cell::Empty; width * height],
        }
    }

    fn in_bounds(&self, x: usize, y: usize) -> bool {
        x < self.width && y < self.height
    }

    fn set_char(&mut self, x: usize, y: usize, ch: char, style: Style) {
        if !self.in_bounds(x, y) {
            return;
        }
        let idx = y * self.width + x;
        self.cells[idx] = Cell::Char { ch, style };
    }

    fn or_wire(&mut self, x: usize, y: usize, bits: u8, edge_style: EdgeStyle, style: Style) {
        if !self.in_bounds(x, y) {
            return;
        }
        let idx = y * self.width + x;
        match self.cells[idx] {
            Cell::Wire {
                mask,
                edge_style: existing_edge,
                style: existing_style,
            } => {
                let merged_edge = match (existing_edge, edge_style) {
                    (EdgeStyle::Thick, _) | (_, EdgeStyle::Thick) => EdgeStyle::Thick,
                    (EdgeStyle::Solid, _) | (_, EdgeStyle::Solid) => EdgeStyle::Solid,
                    _ => EdgeStyle::Dashed,
                };
                let merged_style = if existing_style == Style::Plain {
                    style
                } else {
                    existing_style
                };
                self.cells[idx] = Cell::Wire {
                    mask: mask | bits,
                    edge_style: merged_edge,
                    style: merged_style,
                };
            }
            Cell::Char { ch, style: cstyle } => {
                // Attach orthogonal wires cleanly onto box borders using T-junctions.
                let junction = match (ch, bits) {
                    ('─', b) if (b & DOWN) != 0 && (b & UP) == 0 => Some('┬'),
                    ('─', b) if (b & UP) != 0 && (b & DOWN) == 0 => Some('┴'),
                    ('─', b) if (b & UP) != 0 && (b & DOWN) != 0 => Some('┼'),
                    ('│', b) if (b & RIGHT) != 0 && (b & LEFT) == 0 => Some('├'),
                    ('│', b) if (b & LEFT) != 0 && (b & RIGHT) == 0 => Some('┤'),
                    ('│', b) if (b & LEFT) != 0 && (b & RIGHT) != 0 => Some('┼'),
                    _ => None,
                };
                if let Some(jch) = junction {
                    self.cells[idx] = Cell::Char {
                        ch: jch,
                        style: cstyle,
                    };
                }
            }
            Cell::Empty => {
                self.cells[idx] = Cell::Wire {
                    mask: bits,
                    edge_style,
                    style,
                };
            }
            Cell::WideCont => {}
        }
    }

    fn draw_hline(&mut self, x0: usize, x1: usize, y: usize, edge_style: EdgeStyle, style: Style) {
        let (lo, hi) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        if lo == hi {
            return;
        }
        for x in lo..=hi {
            let mut bits = 0u8;
            if x > lo {
                bits |= LEFT;
            }
            if x < hi {
                bits |= RIGHT;
            }
            self.or_wire(x, y, bits, edge_style, style);
        }
    }

    fn draw_vline(&mut self, x: usize, y0: usize, y1: usize, edge_style: EdgeStyle, style: Style) {
        let (lo, hi) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
        if lo == hi {
            return;
        }
        for y in lo..=hi {
            let mut bits = 0u8;
            if y > lo {
                bits |= UP;
            }
            if y < hi {
                bits |= DOWN;
            }
            self.or_wire(x, y, bits, edge_style, style);
        }
    }

    fn is_range_empty(&self, x: usize, y: usize, width: usize) -> bool {
        if y >= self.height || x.saturating_add(width) > self.width {
            return false;
        }
        (x..x + width).all(|col| matches!(self.cells[y * self.width + col], Cell::Empty))
    }

    fn put_text(&mut self, x: usize, y: usize, text: &str, style: Style, overwrite_wires: bool) {
        if y >= self.height {
            return;
        }
        let mut col = x;
        for ch in text.chars() {
            let w = char_display_width(ch);
            if w == 0 {
                continue;
            }
            if col + w > self.width {
                break;
            }
            let idx = y * self.width + col;
            if !overwrite_wires && !matches!(self.cells[idx], Cell::Empty) {
                col += w;
                continue;
            }
            self.cells[idx] = Cell::Char { ch, style };
            if w == 2 && col + 1 < self.width {
                self.cells[idx + 1] = Cell::WideCont;
            }
            col += w;
        }
    }

    fn to_ansi_lines(&self, max_w: usize) -> Vec<String> {
        let mut out = Vec::with_capacity(self.height);
        for y in 0..self.height {
            let row_start = y * self.width;
            let mut last_non_empty = 0usize;
            for x in 0..self.width {
                if !matches!(self.cells[row_start + x], Cell::Empty) {
                    last_non_empty = x + 1;
                }
            }
            let limit = last_non_empty.min(max_w);
            let mut line = String::new();
            let mut cur_style = Style::Plain;
            for x in 0..limit {
                let (ch, style) = match self.cells[row_start + x] {
                    Cell::Empty => (' ', Style::Plain),
                    Cell::WideCont => continue,
                    Cell::Char { ch, style } => (ch, style),
                    Cell::Wire {
                        mask,
                        edge_style,
                        style,
                    } => (wire_char(mask, edge_style), style),
                };
                if ch == ' ' && style == Style::Plain {
                    if cur_style != Style::Plain {
                        line.push_str("\x1b[0m");
                        cur_style = Style::Plain;
                    }
                    line.push(' ');
                    continue;
                }
                if style != cur_style {
                    if cur_style != Style::Plain {
                        line.push_str("\x1b[0m");
                    }
                    if style != Style::Plain {
                        line.push_str(style.ansi_code());
                    }
                    cur_style = style;
                }
                line.push(ch);
            }
            if cur_style != Style::Plain {
                line.push_str("\x1b[0m");
            }
            out.push(line);
        }
        // Trim leading/trailing completely blank rows.
        while out.first().is_some_and(|l| l.is_empty()) {
            out.remove(0);
        }
        while out.last().is_some_and(|l| l.is_empty()) {
            out.pop();
        }
        out
    }
}

fn wire_char(mask: u8, edge_style: EdgeStyle) -> char {
    match mask {
        m if m == (UP | DOWN) || m == UP || m == DOWN => match edge_style {
            EdgeStyle::Dashed => '┆',
            EdgeStyle::Thick => '┃',
            EdgeStyle::Solid => '│',
        },
        m if m == (LEFT | RIGHT) || m == LEFT || m == RIGHT => match edge_style {
            EdgeStyle::Dashed => '┄',
            EdgeStyle::Thick => '━',
            EdgeStyle::Solid => '─',
        },
        m if m == (DOWN | RIGHT) => '╭',
        m if m == (DOWN | LEFT) => '╮',
        m if m == (UP | RIGHT) => '╰',
        m if m == (UP | LEFT) => '╯',
        m if m == (LEFT | RIGHT | DOWN) => '┬',
        m if m == (LEFT | RIGHT | UP) => '┴',
        m if m == (UP | DOWN | RIGHT) => '├',
        m if m == (UP | DOWN | LEFT) => '┤',
        _ => '┼',
    }
}

/// Render a Mermaid `flowchart`/`graph` source block into ANSI-styled Unicode lines.
/// Returns `None` if the source is not a supported flowchart, exceeds bounds, or cannot
/// fit cleanly within `max_w`.
pub(crate) fn render_mermaid_flowchart(source: &str, max_w: usize) -> Option<Vec<String>> {
    if max_w < MIN_USABLE_WIDTH || source.len() > MAX_INPUT_BYTES {
        return None;
    }
    let graph = parse_flowchart(source)?;
    let (layers, layer_of, back_edges) = assign_layers(&graph);
    if layers.is_empty() {
        return None;
    }

    let rendered = if graph.direction.is_horizontal() {
        layout_horizontal(&graph, &layers, &layer_of, &back_edges, max_w)
            .or_else(|| layout_vertical(&graph, &layers, &layer_of, &back_edges, max_w))
    } else {
        layout_vertical(&graph, &layers, &layer_of, &back_edges, max_w)
    };

    let lines = rendered?;
    if lines.is_empty() || lines.len() > MAX_CANVAS_ROWS {
        return None;
    }
    if lines.iter().any(|l| visible_width(l) > max_w) {
        return None;
    }
    Some(lines)
}

// ---------------------------------------------------------------------------
// Parser
// ---------------------------------------------------------------------------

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

fn parse_flowchart(source: &str) -> Option<FlowGraph> {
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
    let unquoted = if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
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
    if first == '-' || first == '=' || first == '<' || first == '&' {
        return None;
    }
    let id_len = s
        .char_indices()
        .take_while(|&(_, c)| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
        .map(|(i, c)| i + c.len_utf8())
        .last()?;
    let id = &s[..id_len];
    let mut consumed = id_len;
    let after_id = &s[id_len..];

    const DELIMS: [(&str, &str, NodeShape); 7] = [
        ("[(", ")]", NodeShape::Cylinder),
        ("([", "])", NodeShape::Rounded),
        ("((", "))", NodeShape::Rounded),
        ("{{", "}}", NodeShape::Decision),
        ("[[", "]]", NodeShape::Rect),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
    ];

    let mut label: Option<String> = None;
    let mut shape: Option<NodeShape> = None;

    if after_id.starts_with('{') && !after_id.starts_with("{{") {
        if let Some(close_pos) = find_closing_delim(after_id, 1, "}") {
            label = Some(normalize_label_text(&after_id[1..close_pos]));
            shape = Some(NodeShape::Decision);
            consumed += close_pos + 1;
        }
    } else {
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

    // Inline labeled edges: `-- text -->`, `-- text ---`, `== text ==>`, `-. text .->`
    if let Some(rest) = s.strip_prefix("-- ") {
        if let Some(end_idx) = rest.find("-->") {
            let lbl = normalize_label_text(&rest[..end_idx]);
            return Some(ParsedEdge {
                label: (!lbl.is_empty()).then_some(lbl),
                style: EdgeStyle::Solid,
                directed: true,
                bidirectional: false,
                consumed: ws + 3 + end_idx + 3,
            });
        }
        if let Some(end_idx) = rest.find("---") {
            let lbl = normalize_label_text(&rest[..end_idx]);
            return Some(ParsedEdge {
                label: (!lbl.is_empty()).then_some(lbl),
                style: EdgeStyle::Solid,
                directed: false,
                bidirectional: false,
                consumed: ws + 3 + end_idx + 3,
            });
        }
    }
    if let Some(rest) = s.strip_prefix("== ")
        && let Some(end_idx) = rest.find("==>")
    {
        let lbl = normalize_label_text(&rest[..end_idx]);
        return Some(ParsedEdge {
            label: (!lbl.is_empty()).then_some(lbl),
            style: EdgeStyle::Thick,
            directed: true,
            bidirectional: false,
            consumed: ws + 3 + end_idx + 3,
        });
    }
    if let Some(rest) = s.strip_prefix("-.- ")
        && let Some(end_idx) = rest.find(".->")
    {
        let lbl = normalize_label_text(&rest[..end_idx]);
        return Some(ParsedEdge {
            label: (!lbl.is_empty()).then_some(lbl),
            style: EdgeStyle::Dashed,
            directed: true,
            bidirectional: false,
            consumed: ws + 4 + end_idx + 3,
        });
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

// ---------------------------------------------------------------------------
// Layering & crossing reduction
// ---------------------------------------------------------------------------

fn assign_layers(graph: &FlowGraph) -> (Vec<Vec<usize>>, Vec<usize>, BTreeSet<usize>) {
    let n = graph.nodes.len();
    let mut adj: Vec<Vec<(usize, usize)>> = vec![Vec::new(); n];
    let mut in_deg = vec![0usize; n];
    for (ei, e) in graph.edges.iter().enumerate() {
        if e.from == e.to {
            continue;
        }
        adj[e.from].push((e.to, ei));
        in_deg[e.to] += 1;
    }

    // DFS to classify back-edges deterministically so cycles cannot loop.
    let mut state = vec![0u8; n]; // 0 = unvisited, 1 = visiting, 2 = done
    let mut back_edges = BTreeSet::new();
    for (ei, e) in graph.edges.iter().enumerate() {
        if e.from == e.to {
            back_edges.insert(ei);
        }
    }

    fn dfs(
        u: usize,
        adj: &[Vec<(usize, usize)>],
        state: &mut [u8],
        back_edges: &mut BTreeSet<usize>,
    ) {
        state[u] = 1;
        for &(v, ei) in &adj[u] {
            match state[v] {
                1 => {
                    back_edges.insert(ei);
                }
                0 => dfs(v, adj, state, back_edges),
                _ => {}
            }
        }
        state[u] = 2;
    }

    for u in 0..n {
        if in_deg[u] == 0 && state[u] == 0 {
            dfs(u, &adj, &mut state, &mut back_edges);
        }
    }
    for u in 0..n {
        if state[u] == 0 {
            dfs(u, &adj, &mut state, &mut back_edges);
        }
    }

    // Longest-path layer assignment over the DAG formed by non-back edges.
    let mut layer_of = vec![0usize; n];
    for _ in 0..n {
        let mut changed = false;
        for (ei, e) in graph.edges.iter().enumerate() {
            if back_edges.contains(&ei) {
                continue;
            }
            if layer_of[e.to] < layer_of[e.from] + 1 {
                layer_of[e.to] = layer_of[e.from] + 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let max_layer = layer_of.iter().copied().max().unwrap_or(0);
    if graph.direction.is_reversed() {
        for l in &mut layer_of {
            *l = max_layer - *l;
        }
    }

    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_layer + 1];
    for (u, &l) in layer_of.iter().enumerate() {
        layers[l].push(u);
    }

    // Deterministic barycenter crossing reduction (2 sweeps).
    for _ in 0..2 {
        for l in 1..layers.len() {
            let prev_pos: BTreeMap<usize, usize> = layers[l - 1]
                .iter()
                .enumerate()
                .map(|(i, &u)| (u, i))
                .collect();
            layers[l].sort_by(|&a, &b| {
                let score = |u: usize| -> (usize, usize) {
                    let mut sum = 0usize;
                    let mut cnt = 0usize;
                    for (ei, e) in graph.edges.iter().enumerate() {
                        if back_edges.contains(&ei) {
                            continue;
                        }
                        if e.to == u
                            && let Some(&p) = prev_pos.get(&e.from)
                        {
                            sum += p * 100;
                            cnt += 1;
                        }
                    }
                    let avg = if cnt > 0 { sum / cnt } else { usize::MAX };
                    (avg, u)
                };
                score(a).cmp(&score(b))
            });
        }
    }

    (layers, layer_of, back_edges)
}

// ---------------------------------------------------------------------------
// Node box rendering
// ---------------------------------------------------------------------------

struct NodeBox {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    lines: Vec<String>,
    shape: NodeShape,
}

impl NodeBox {
    fn cx(&self) -> usize {
        self.x + self.w / 2
    }

    fn cy(&self) -> usize {
        self.y + self.h / 2
    }

    fn right(&self) -> usize {
        self.x + self.w - 1
    }

    fn bottom(&self) -> usize {
        self.y + self.h - 1
    }
}

fn prepare_node_lines(node: &FlowNode, inner_w: usize) -> Vec<String> {
    let prefix = match node.shape {
        NodeShape::Decision => "◆ ",
        NodeShape::Cylinder => "⛁ ",
        _ => "",
    };
    let mut wrapped = Vec::new();
    for (li, raw_line) in node.label.split('\n').enumerate() {
        let text = if li == 0 && !prefix.is_empty() {
            format!("{prefix}{raw_line}")
        } else {
            raw_line.to_string()
        };
        for part in wrap_plain_cols(&text, inner_w.max(4)) {
            wrapped.push(part);
        }
    }
    if wrapped.is_empty() {
        wrapped.push(node.id.clone());
    }
    wrapped
}

fn draw_box(canvas: &mut CellCanvas, b: &NodeBox) {
    let (tl, tr, bl, br, border_style) = match b.shape {
        NodeShape::Decision => ('╭', '╮', '╰', '╯', Style::Amber),
        NodeShape::Rounded | NodeShape::Cylinder => ('╭', '╮', '╰', '╯', Style::Cyan),
        NodeShape::Rect => ('┌', '┐', '└', '┘', Style::Dim),
    };
    let x1 = b.x + b.w - 1;
    let y1 = b.y + b.h - 1;
    canvas.set_char(b.x, b.y, tl, border_style);
    canvas.set_char(x1, b.y, tr, border_style);
    canvas.set_char(b.x, y1, bl, border_style);
    canvas.set_char(x1, y1, br, border_style);
    for x in (b.x + 1)..x1 {
        canvas.set_char(x, b.y, '─', border_style);
        canvas.set_char(x, y1, '─', border_style);
    }
    for y in (b.y + 1)..y1 {
        canvas.set_char(b.x, y, '│', border_style);
        canvas.set_char(x1, y, '│', border_style);
    }
    let text_style = if b.lines.len() == 1 {
        Style::Bold
    } else {
        Style::Plain
    };
    for (i, line) in b.lines.iter().enumerate() {
        let lw = visible_width(line);
        let avail = b.w.saturating_sub(2);
        let pad_left = avail.saturating_sub(lw) / 2;
        let tx = b.x + 1 + pad_left;
        let ty = b.y + 1 + i;
        if let Some(rest) = line.strip_prefix('◆')
            && b.shape == NodeShape::Decision
            && i == 0
        {
            canvas.put_text(tx, ty, "◆", Style::Amber, true);
            canvas.put_text(tx + char_display_width('◆'), ty, rest, text_style, true);
        } else if let Some(rest) = line.strip_prefix('⛁')
            && b.shape == NodeShape::Cylinder
            && i == 0
        {
            canvas.put_text(tx, ty, "⛁", Style::Cyan, true);
            canvas.put_text(tx + char_display_width('⛁'), ty, rest, text_style, true);
        } else {
            canvas.put_text(tx, ty, line, text_style, true);
        }
    }
}

fn edge_color(style: EdgeStyle) -> Style {
    match style {
        EdgeStyle::Solid => Style::Green,
        EdgeStyle::Dashed => Style::Dim,
        EdgeStyle::Thick => Style::Amber,
    }
}

fn truncate_cols(s: &str, max_w: usize) -> String {
    if visible_width(s) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let target = max_w.saturating_sub(1);
    for ch in s.chars() {
        let cw = char_display_width(ch);
        if w + cw > target {
            break;
        }
        out.push(ch);
        w += cw;
    }
    if max_w > 0 {
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------
// Vertical layout (TD / BT)
// ---------------------------------------------------------------------------

fn layout_vertical(
    graph: &FlowGraph,
    layers: &[Vec<usize>],
    layer_of: &[usize],
    back_edges: &BTreeSet<usize>,
    max_w: usize,
) -> Option<Vec<String>> {
    let max_cols_in_layer = layers.iter().map(Vec::len).max().unwrap_or(1);
    let h_gap = 3usize;
    let left_pad = 2usize;
    let skip_or_back_count = graph
        .edges
        .iter()
        .enumerate()
        .filter(|(ei, e)| back_edges.contains(ei) || layer_of[e.from].abs_diff(layer_of[e.to]) > 1)
        .count();
    let gutter_reserve = if skip_or_back_count > 0 {
        (skip_or_back_count * 2 + 4).min(max_w / 3)
    } else {
        0
    };

    let avail_for_boxes = max_w.saturating_sub(left_pad + gutter_reserve + 1);
    let gaps_w = max_cols_in_layer.saturating_sub(1) * h_gap;
    if avail_for_boxes <= gaps_w + max_cols_in_layer * 8 {
        return None;
    }
    let max_inner_allowed = ((avail_for_boxes - gaps_w) / max_cols_in_layer).saturating_sub(4);
    let inner_w = max_inner_allowed.clamp(6, 24);

    let node_lines: Vec<Vec<String>> = graph
        .nodes
        .iter()
        .map(|n| prepare_node_lines(n, inner_w))
        .collect();
    let box_ws: Vec<usize> = node_lines
        .iter()
        .map(|ls| {
            let max_lw = ls.iter().map(|s| visible_width(s)).max().unwrap_or(1);
            (max_lw + 4).max(8).min(inner_w + 4)
        })
        .collect();
    let box_hs: Vec<usize> = node_lines.iter().map(|ls| ls.len() + 2).collect();

    let layer_widths: Vec<usize> = layers
        .iter()
        .map(|layer| {
            let sum: usize = layer.iter().map(|&u| box_ws[u]).sum();
            sum + layer.len().saturating_sub(1) * h_gap
        })
        .collect();
    let widest = layer_widths.iter().copied().max().unwrap_or(0);
    if left_pad + widest >= max_w {
        return None;
    }

    // Determine routing band height between adjacent layers.
    let mut band_heights = vec![3usize; layers.len().saturating_sub(1)];
    for (ei, e) in graph.edges.iter().enumerate() {
        if back_edges.contains(&ei) {
            continue;
        }
        let l0 = layer_of[e.from];
        let l1 = layer_of[e.to];
        if l0.abs_diff(l1) == 1 {
            let band = l0.min(l1);
            if e.label.is_some() {
                band_heights[band] = band_heights[band].max(4);
            }
        }
    }

    let mut boxes: Vec<Option<NodeBox>> = vec![None; graph.nodes.len()];
    let mut cur_y = 0usize;
    for (li, layer) in layers.iter().enumerate() {
        let lw = layer_widths[li];
        let mut cur_x = left_pad + widest.saturating_sub(lw) / 2;
        let max_h = layer.iter().map(|&u| box_hs[u]).max().unwrap_or(3);
        for &u in layer {
            let bw = box_ws[u];
            let bh = box_hs[u];
            let by = cur_y + (max_h - bh) / 2;
            boxes[u] = Some(NodeBox {
                x: cur_x,
                y: by,
                w: bw,
                h: bh,
                lines: node_lines[u].clone(),
                shape: graph.nodes[u].shape,
            });
            cur_x += bw + h_gap;
        }
        cur_y += max_h;
        if li < band_heights.len() {
            cur_y += band_heights[li];
        }
    }
    let total_h = cur_y;
    if total_h > MAX_CANVAS_ROWS {
        return None;
    }

    let max_box_right = boxes
        .iter()
        .flatten()
        .map(NodeBox::right)
        .max()
        .unwrap_or(left_pad + widest);
    let canvas_w = max_w;
    let mut canvas = CellCanvas::new(canvas_w, total_h);

    for b in boxes.iter().flatten() {
        draw_box(&mut canvas, b);
    }

    // Track gutter lanes for skip-layer and back-edges.
    let mut gutter_lane = 0usize;
    for (ei, e) in graph.edges.iter().enumerate() {
        let Some(src) = boxes[e.from].as_ref() else {
            continue;
        };
        let Some(dst) = boxes[e.to].as_ref() else {
            continue;
        };
        let col = edge_color(e.style);
        let l0 = layer_of[e.from];
        let l1 = layer_of[e.to];

        if !back_edges.contains(&ei) && l0.abs_diff(l1) == 1 {
            let going_down = dst.y > src.y;
            let (sy, dy, arrow_end, arrow_start) = if going_down {
                (src.bottom(), dst.y, '▼', '▲')
            } else {
                (src.y, dst.bottom(), '▲', '▼')
            };
            let sx = src.cx();
            let dx = dst.cx();
            let mid_y = if going_down {
                sy + (dy.saturating_sub(sy)) / 2
            } else {
                dy + (sy.saturating_sub(dy)) / 2
            };

            if sx == dx {
                canvas.draw_vline(sx, sy, dy, e.style, col);
            } else {
                canvas.draw_vline(sx, sy, mid_y, e.style, col);
                canvas.draw_hline(sx, dx, mid_y, e.style, col);
                canvas.draw_vline(dx, mid_y, dy, e.style, col);
            }
            if e.directed {
                let ay = if going_down {
                    dy.saturating_sub(1)
                } else {
                    dy + 1
                };
                canvas.set_char(dx, ay, arrow_end, col);
            }
            if e.bidirectional {
                let ay = if going_down {
                    sy + 1
                } else {
                    sy.saturating_sub(1)
                };
                canvas.set_char(sx, ay, arrow_start, col);
            }
            if let Some(lbl) = &e.label {
                let lbl_max = (canvas_w / 3).max(8);
                let text = truncate_cols(lbl, lbl_max);
                let tw = visible_width(&text);
                let lx = if sx == dx {
                    (sx + 2).min(canvas_w.saturating_sub(tw))
                } else {
                    let lo = sx.min(dx);
                    let hi = sx.max(dx);
                    (lo + (hi - lo).saturating_sub(tw) / 2).min(canvas_w.saturating_sub(tw))
                };
                let ly = if sx == dx {
                    mid_y
                } else if mid_y > sy.min(dy) + 1 && canvas.is_range_empty(lx, mid_y - 1, tw) {
                    mid_y - 1
                } else {
                    mid_y
                };
                canvas.put_text(lx, ly, &text, Style::Amber, true);
            }
        } else {
            // Skip-layer or back-edge routed in right gutter.
            let gx = max_box_right + 2 + gutter_lane * 2;
            gutter_lane += 1;
            if gx >= canvas_w {
                continue;
            }
            let sy = src.cy();
            let dy = dst.cy();
            if e.from == e.to {
                let y2 = (sy + 1).min(total_h.saturating_sub(1));
                canvas.draw_hline(src.right(), gx, sy, e.style, col);
                canvas.draw_vline(gx, sy, y2, e.style, col);
                canvas.draw_hline(dst.right(), gx, y2, e.style, col);
                if e.directed && dst.right() + 1 < canvas_w {
                    canvas.set_char(dst.right() + 1, y2, '◀', col);
                }
            } else {
                canvas.draw_hline(src.right(), gx, sy, e.style, col);
                canvas.draw_vline(gx, sy, dy, e.style, col);
                canvas.draw_hline(dst.right(), gx, dy, e.style, col);
                if e.directed && dst.right() + 1 < canvas_w {
                    canvas.set_char(dst.right() + 1, dy, '◀', col);
                }
            }
            if let Some(lbl) = &e.label {
                let room = gx.saturating_sub(src.right() + 2);
                if room >= 2 {
                    let text = truncate_cols(lbl, room);
                    canvas.put_text(src.right() + 2, sy, &text, Style::Amber, true);
                }
            }
        }
    }

    Some(canvas.to_ansi_lines(max_w))
}

// ---------------------------------------------------------------------------
// Horizontal layout (LR / RL)
// ---------------------------------------------------------------------------

fn layout_horizontal(
    graph: &FlowGraph,
    layers: &[Vec<usize>],
    layer_of: &[usize],
    back_edges: &BTreeSet<usize>,
    max_w: usize,
) -> Option<Vec<String>> {
    let inner_w = 18usize;
    let node_lines: Vec<Vec<String>> = graph
        .nodes
        .iter()
        .map(|n| prepare_node_lines(n, inner_w))
        .collect();
    let box_ws: Vec<usize> = node_lines
        .iter()
        .map(|ls| {
            let max_lw = ls.iter().map(|s| visible_width(s)).max().unwrap_or(1);
            (max_lw + 4).max(8)
        })
        .collect();
    let box_hs: Vec<usize> = node_lines.iter().map(|ls| ls.len() + 2).collect();

    let col_widths: Vec<usize> = layers
        .iter()
        .map(|col| col.iter().map(|&u| box_ws[u]).max().unwrap_or(8))
        .collect();

    let mut band_widths = vec![5usize; layers.len().saturating_sub(1)];
    for (ei, e) in graph.edges.iter().enumerate() {
        if back_edges.contains(&ei) {
            continue;
        }
        let l0 = layer_of[e.from];
        let l1 = layer_of[e.to];
        if l0.abs_diff(l1) == 1 {
            let band = l0.min(l1);
            if let Some(lbl) = &e.label {
                let lw = visible_width(lbl).min(14);
                band_widths[band] = band_widths[band].max(lw + 4);
            }
        }
    }

    let total_w: usize =
        2 + col_widths.iter().sum::<usize>() + band_widths.iter().sum::<usize>() + 2;
    if total_w > max_w {
        return None;
    }

    let v_gap = 1usize;
    let col_heights: Vec<usize> = layers
        .iter()
        .map(|col| {
            let sum: usize = col.iter().map(|&u| box_hs[u]).sum();
            sum + col.len().saturating_sub(1) * v_gap
        })
        .collect();
    let tallest = col_heights.iter().copied().max().unwrap_or(3);
    let skip_or_back_count = graph
        .edges
        .iter()
        .enumerate()
        .filter(|(ei, e)| back_edges.contains(ei) || layer_of[e.from].abs_diff(layer_of[e.to]) > 1)
        .count();
    let total_h = tallest + if skip_or_back_count > 0 { 2 } else { 0 };
    if total_h > MAX_CANVAS_ROWS {
        return None;
    }

    let mut boxes: Vec<Option<NodeBox>> = vec![None; graph.nodes.len()];
    let mut cur_x = 2usize;
    for (li, layer) in layers.iter().enumerate() {
        let cw = col_widths[li];
        let ch = col_heights[li];
        let mut cur_y = tallest.saturating_sub(ch) / 2;
        for &u in layer {
            let bw = box_ws[u];
            let bh = box_hs[u];
            let bx = cur_x + (cw - bw) / 2;
            boxes[u] = Some(NodeBox {
                x: bx,
                y: cur_y,
                w: bw,
                h: bh,
                lines: node_lines[u].clone(),
                shape: graph.nodes[u].shape,
            });
            cur_y += bh + v_gap;
        }
        cur_x += cw;
        if li < band_widths.len() {
            cur_x += band_widths[li];
        }
    }

    let mut canvas = CellCanvas::new(total_w, total_h);
    for b in boxes.iter().flatten() {
        draw_box(&mut canvas, b);
    }

    for (ei, e) in graph.edges.iter().enumerate() {
        let Some(src) = boxes[e.from].as_ref() else {
            continue;
        };
        let Some(dst) = boxes[e.to].as_ref() else {
            continue;
        };
        let col = edge_color(e.style);
        let l0 = layer_of[e.from];
        let l1 = layer_of[e.to];

        if !back_edges.contains(&ei) && l0.abs_diff(l1) == 1 {
            let going_right = dst.x > src.x;
            let (sx, dx, arrow_end, arrow_start) = if going_right {
                (src.right(), dst.x, '▶', '◀')
            } else {
                (src.x, dst.right(), '◀', '▶')
            };
            let sy = src.cy();
            let dy = dst.cy();
            let mid_x = if going_right {
                sx + (dx.saturating_sub(sx)) / 2
            } else {
                dx + (sx.saturating_sub(dx)) / 2
            };

            if sy == dy {
                canvas.draw_hline(sx, dx, sy, e.style, col);
            } else {
                canvas.draw_hline(sx, mid_x, sy, e.style, col);
                canvas.draw_vline(mid_x, sy, dy, e.style, col);
                canvas.draw_hline(mid_x, dx, dy, e.style, col);
            }
            if e.directed {
                let ax = if going_right {
                    dx.saturating_sub(1)
                } else {
                    dx + 1
                };
                canvas.set_char(ax, dy, arrow_end, col);
            }
            if e.bidirectional {
                let ax = if going_right {
                    sx + 1
                } else {
                    sx.saturating_sub(1)
                };
                canvas.set_char(ax, sy, arrow_start, col);
            }
            if let Some(lbl) = &e.label {
                let text = truncate_cols(lbl, 14);
                let tw = visible_width(&text);
                let lx = sx.min(dx) + (sx.abs_diff(dx)).saturating_sub(tw) / 2;
                let ly = if sy == dy && sy > 0 && canvas.is_range_empty(lx, sy - 1, tw) {
                    sy - 1
                } else {
                    sy
                };
                canvas.put_text(lx, ly, &text, Style::Amber, true);
            }
        } else {
            // Skip-layer or back-edge routed along bottom gutter.
            let gy = total_h.saturating_sub(1);
            let sx = src.cx();
            let dx = dst.cx();
            canvas.draw_vline(sx, src.bottom(), gy, e.style, col);
            canvas.draw_hline(sx, dx, gy, e.style, col);
            canvas.draw_vline(dx, gy, dst.bottom(), e.style, col);
            if e.directed {
                canvas.set_char(dx, dst.bottom() + 1, '▲', col);
            }
        }
    }

    Some(canvas.to_ansi_lines(max_w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::selection::strip_ansi;

    #[test]
    fn renders_vertical_flowchart_with_branching_and_labels() {
        let src = r#"
            flowchart TD
                A[Inicio] --> B{¿Válido?}
                B -->|Sí| C(Guardar)
                B -->|No| D[Mostrar error]
        "#;
        let lines = render_mermaid_flowchart(src, 80).expect("should render flowchart");
        assert!(lines.len() >= 7);
        for line in &lines {
            assert!(
                visible_width(line) <= 80,
                "line exceeded width: {}",
                strip_ansi(line)
            );
        }
        let plain = strip_ansi(&lines.join("\n"));
        assert!(plain.contains("Inicio"));
        assert!(plain.contains("¿Válido?"));
        assert!(plain.contains("Guardar"));
        assert!(plain.contains("Mostrar error"));
        assert!(plain.contains("Sí"));
        assert!(plain.contains("No"));
        assert!(plain.contains('▼'));
        assert!(plain.contains('╭'));
        assert!(plain.contains('┌'));
    }

    #[test]
    fn horizontal_flowchart_renders_lr_wide_and_falls_back_td_narrow() {
        let src = "flowchart LR\n  A[Request] -->|auth| B{OK?}\n  B -->|yes| C[Respond]";
        let wide = render_mermaid_flowchart(src, 100).expect("wide LR");
        let wide_plain = strip_ansi(&wide.join("\n"));
        assert!(wide_plain.contains('▶'), "wide LR should use ▶ arrows");
        assert!(wide.iter().all(|l| visible_width(l) <= 100));

        let narrow = render_mermaid_flowchart(src, 42).expect("narrow fallback TD");
        let narrow_plain = strip_ansi(&narrow.join("\n"));
        assert!(
            narrow_plain.contains('▼'),
            "narrow LR should fall back to vertical ▼ arrows"
        );
        assert!(narrow.iter().all(|l| visible_width(l) <= 42));
    }

    #[test]
    fn handles_cycles_skip_edges_subgraphs_chains_fanout_and_styles() {
        let src = r#"
            %% sample diagram
            flowchart TD
                subgraph Main
                    A[Start] ==> B[Step 1] ==> C[End]
                    A -.->|skip| C
                    C --> A
                    D & E --> B
                end
                F["Line1<br/>Line2"] --> A
        "#;
        let lines = render_mermaid_flowchart(src, 80).expect("complex flowchart");
        let plain = strip_ansi(&lines.join("\n"));
        assert!(plain.contains("Start"));
        assert!(plain.contains("Step 1"));
        assert!(plain.contains("End"));
        assert!(plain.contains("Line1"));
        assert!(plain.contains("Line2"));
        assert!(lines.iter().all(|l| visible_width(l) <= 80));
    }

    #[test]
    fn rejects_non_flowchart_empty_and_oversized_graphs() {
        assert!(render_mermaid_flowchart("sequenceDiagram\nA->>B: hi", 80).is_none());
        assert!(render_mermaid_flowchart("erDiagram\nUSER ||--o{ ORDER : places", 80).is_none());
        assert!(render_mermaid_flowchart("gantt\ntitle Plan", 80).is_none());
        assert!(render_mermaid_flowchart("flowchart TD\n", 80).is_none());

        let mut big = String::from("flowchart TD\n");
        for i in 0..40 {
            big.push_str(&format!("N{i} --> N{}\n", i + 1));
        }
        assert!(render_mermaid_flowchart(&big, 80).is_none());
    }

    #[test]
    fn handles_wide_unicode_labels_within_width() {
        let src = "flowchart TD\n  A[日本語ノード] --> B[🚀 Lanzar]";
        let lines = render_mermaid_flowchart(src, 60).expect("unicode flowchart");
        let plain = strip_ansi(&lines.join("\n"));
        assert!(plain.contains("日本語"));
        assert!(plain.contains("Lanzar"));
        assert!(lines.iter().all(|l| visible_width(l) <= 60));
    }
}
