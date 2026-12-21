//! Unicode cell canvas, layering, and vertical/horizontal layout for Mermaid flowcharts.

use std::collections::{BTreeMap, BTreeSet};

use crate::tui::text::{char_display_width, visible_width, wrap_plain_cols};

use super::{EdgeStyle, FlowGraph, FlowNode, MAX_CANVAS_ROWS, NodeShape};

const UP: u8 = 1;
const RIGHT: u8 = 2;
const DOWN: u8 = 4;
const LEFT: u8 = 8;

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

    fn put_text(&mut self, x: usize, y: usize, text: &str, style: Style) {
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
            let row = &self.cells[row_start..row_start + self.width];
            let mut last_non_empty = 0usize;
            for (x, cell) in row.iter().enumerate() {
                if !matches!(cell, Cell::Empty) {
                    last_non_empty = x + 1;
                }
            }
            let limit = last_non_empty.min(max_w);
            let mut line = String::new();
            let mut cur_style = Style::Plain;
            for cell in &row[..limit] {
                let (ch, style) = match *cell {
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

pub(super) fn assign_layers(graph: &FlowGraph) -> (Vec<Vec<usize>>, Vec<usize>, BTreeSet<usize>) {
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

    let mut state = vec![0u8; n];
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
                    let avg = sum.checked_div(cnt).unwrap_or(usize::MAX);
                    (avg, u)
                };
                score(a).cmp(&score(b))
            });
        }
    }

    (layers, layer_of, back_edges)
}

#[derive(Clone)]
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

fn measure_nodes(
    nodes: &[FlowNode],
    inner_w: usize,
    clamp_max: bool,
) -> (Vec<Vec<String>>, Vec<usize>, Vec<usize>) {
    let node_lines: Vec<Vec<String>> = nodes
        .iter()
        .map(|n| prepare_node_lines(n, inner_w))
        .collect();
    let box_ws: Vec<usize> = node_lines
        .iter()
        .map(|ls| {
            let max_lw = ls.iter().map(|s| visible_width(s)).max().unwrap_or(1);
            if clamp_max {
                (max_lw + 4).clamp(8, inner_w + 4)
            } else {
                (max_lw + 4).max(8)
            }
        })
        .collect();
    let box_hs: Vec<usize> = node_lines.iter().map(|ls| ls.len() + 2).collect();
    (node_lines, box_ws, box_hs)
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
            canvas.put_text(tx, ty, "◆", Style::Amber);
            canvas.put_text(tx + char_display_width('◆'), ty, rest, text_style);
        } else if let Some(rest) = line.strip_prefix('⛁')
            && b.shape == NodeShape::Cylinder
            && i == 0
        {
            canvas.put_text(tx, ty, "⛁", Style::Cyan);
            canvas.put_text(tx + char_display_width('⛁'), ty, rest, text_style);
        } else {
            canvas.put_text(tx, ty, line, text_style);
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

fn count_skip_or_back_edges(
    graph: &FlowGraph,
    layer_of: &[usize],
    back_edges: &BTreeSet<usize>,
) -> usize {
    graph
        .edges
        .iter()
        .enumerate()
        .filter(|(ei, e)| back_edges.contains(ei) || layer_of[e.from].abs_diff(layer_of[e.to]) > 1)
        .count()
}

pub(super) fn layout_vertical(
    graph: &FlowGraph,
    layers: &[Vec<usize>],
    layer_of: &[usize],
    back_edges: &BTreeSet<usize>,
    max_w: usize,
) -> Option<Vec<String>> {
    layout_vertical_with_spacing(graph, layers, layer_of, back_edges, max_w, 3, 2)
        .or_else(|| layout_vertical_with_spacing(graph, layers, layer_of, back_edges, max_w, 1, 0))
}

fn layout_vertical_with_spacing(
    graph: &FlowGraph,
    layers: &[Vec<usize>],
    layer_of: &[usize],
    back_edges: &BTreeSet<usize>,
    max_w: usize,
    h_gap: usize,
    left_pad: usize,
) -> Option<Vec<String>> {
    let max_cols_in_layer = layers.iter().map(Vec::len).max().unwrap_or(1);
    let skip_or_back_count = count_skip_or_back_edges(graph, layer_of, back_edges);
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

    let (node_lines, box_ws, box_hs) = measure_nodes(&graph.nodes, inner_w, true);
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

    let mut band_heights = vec![3usize; layers.len().saturating_sub(1)];
    for (ei, e) in graph.edges.iter().enumerate() {
        if back_edges.contains(&ei) {
            continue;
        }
        let l0 = layer_of[e.from];
        let l1 = layer_of[e.to];
        if l0.abs_diff(l1) == 1 && e.label.is_some() {
            let band = l0.min(l1);
            band_heights[band] = band_heights[band].max(4);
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
    let mut canvas = CellCanvas::new(max_w, total_h);
    for b in boxes.iter().flatten() {
        draw_box(&mut canvas, b);
    }

    let mut gutter_lane = 0usize;
    for (ei, e) in graph.edges.iter().enumerate() {
        let (Some(src), Some(dst)) = (boxes[e.from].as_ref(), boxes[e.to].as_ref()) else {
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
                let text = truncate_cols(lbl, (max_w / 3).max(8));
                let tw = visible_width(&text);
                let lx = if sx == dx {
                    (sx + 2).min(max_w.saturating_sub(tw))
                } else {
                    let lo = sx.min(dx);
                    let hi = sx.max(dx);
                    (lo + (hi - lo).saturating_sub(tw) / 2).min(max_w.saturating_sub(tw))
                };
                let ly = if sx == dx {
                    mid_y
                } else if mid_y > sy.min(dy) + 1 && canvas.is_range_empty(lx, mid_y - 1, tw) {
                    mid_y - 1
                } else {
                    mid_y
                };
                canvas.put_text(lx, ly, &text, Style::Amber);
            }
        } else {
            let gx = max_box_right + 2 + gutter_lane * 2;
            gutter_lane += 1;
            if gx >= max_w {
                return None;
            }
            let sy = src.cy();
            let dy = if e.from == e.to {
                (sy + 1).min(total_h.saturating_sub(1))
            } else {
                dst.cy()
            };
            canvas.draw_hline(src.right(), gx, sy, e.style, col);
            canvas.draw_vline(gx, sy, dy, e.style, col);
            canvas.draw_hline(dst.right(), gx, dy, e.style, col);
            if e.directed && dst.right() + 1 < max_w {
                canvas.set_char(dst.right() + 1, dy, '◀', col);
            }
            if let Some(lbl) = &e.label {
                let room = gx.saturating_sub(src.right() + 2);
                if room >= 2 {
                    let text = truncate_cols(lbl, room);
                    canvas.put_text(src.right() + 2, sy, &text, Style::Amber);
                }
            }
        }
    }

    Some(canvas.to_ansi_lines(max_w))
}

pub(super) fn layout_horizontal(
    graph: &FlowGraph,
    layers: &[Vec<usize>],
    layer_of: &[usize],
    back_edges: &BTreeSet<usize>,
    max_w: usize,
) -> Option<Vec<String>> {
    let skip_or_back_count = count_skip_or_back_edges(graph, layer_of, back_edges);
    // Avoid routing bottom-gutter skip/back edges across multi-row columns; fall back to vertical.
    if skip_or_back_count > 0 && layers.iter().any(|col| col.len() > 1) {
        return None;
    }

    let inner_w = 18usize;
    let (node_lines, box_ws, box_hs) = measure_nodes(&graph.nodes, inner_w, false);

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
        if l0.abs_diff(l1) == 1
            && let Some(lbl) = &e.label
        {
            let band = l0.min(l1);
            let lw = visible_width(lbl).min(14);
            band_widths[band] = band_widths[band].max(lw + 4);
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
    let total_h = tallest
        + if skip_or_back_count > 0 {
            2 + skip_or_back_count
        } else {
            0
        };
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

    let mut gutter_lane = 0usize;
    for (ei, e) in graph.edges.iter().enumerate() {
        let (Some(src), Some(dst)) = (boxes[e.from].as_ref(), boxes[e.to].as_ref()) else {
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
                canvas.put_text(lx, ly, &text, Style::Amber);
            }
        } else {
            let gy = tallest + 1 + gutter_lane;
            gutter_lane += 1;
            let sx = src.cx();
            let dx = dst.cx();
            canvas.draw_vline(sx, src.bottom(), gy, e.style, col);
            canvas.draw_hline(sx, dx, gy, e.style, col);
            canvas.draw_vline(dx, gy, dst.bottom(), e.style, col);
            if e.directed && dst.bottom() + 1 < gy {
                canvas.set_char(dx, dst.bottom() + 1, '▲', col);
            }
        }
    }

    Some(canvas.to_ansi_lines(max_w))
}
