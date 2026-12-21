//! Lightweight Mermaid `flowchart`/`graph` to Unicode box-drawing renderer.
//!
//! Converts simple Mermaid flowcharts (`TD`, `TB`, `BT`, `LR`, `RL`) into
//! ANSI-styled, terminal-width-aware Unicode diagrams without external deps.
//! Falls back cleanly (`None`) for unsupported diagram types, malformed syntax,
//! or graphs that exceed size bounds.

mod layout;
mod parser;

use crate::tui::text::visible_width;

pub(super) const MAX_INPUT_BYTES: usize = 16 * 1024;
pub(super) const MAX_NODES: usize = 32;
pub(super) const MAX_EDGES: usize = 64;
pub(super) const MAX_CANVAS_ROWS: usize = 120;
pub(super) const MIN_USABLE_WIDTH: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Td,
    Bt,
    Lr,
    Rl,
}

impl Direction {
    pub(super) fn is_horizontal(self) -> bool {
        matches!(self, Self::Lr | Self::Rl)
    }

    pub(super) fn is_reversed(self) -> bool {
        matches!(self, Self::Bt | Self::Rl)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeShape {
    Rect,
    Rounded,
    Decision,
    Cylinder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EdgeStyle {
    Solid,
    Dashed,
    Thick,
}

#[derive(Debug, Clone)]
pub(super) struct FlowNode {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) shape: NodeShape,
    pub(super) explicit_label: bool,
}

#[derive(Debug, Clone)]
pub(super) struct FlowEdge {
    pub(super) from: usize,
    pub(super) to: usize,
    pub(super) label: Option<String>,
    pub(super) style: EdgeStyle,
    pub(super) directed: bool,
    pub(super) bidirectional: bool,
}

#[derive(Debug, Clone)]
pub(super) struct FlowGraph {
    pub(super) direction: Direction,
    pub(super) nodes: Vec<FlowNode>,
    pub(super) edges: Vec<FlowEdge>,
}

/// Render a Mermaid `flowchart`/`graph` source block into ANSI-styled Unicode lines.
/// Returns `None` if the source is not a supported flowchart, exceeds bounds, or cannot
/// fit cleanly within `max_w`.
#[cfg(test)]
pub(crate) fn render_mermaid_flowchart(source: &str, max_w: usize) -> Option<Vec<String>> {
    render_mermaid_flowchart_for_tag(source, max_w, false)
}

/// Like [`render_mermaid_flowchart`], optionally assuming `flowchart TD` when the opening
/// line omits an explicit header (used for ` ```flowchart ` fences).
pub(crate) fn render_mermaid_flowchart_for_tag(
    source: &str,
    max_w: usize,
    default_flowchart: bool,
) -> Option<Vec<String>> {
    if max_w < MIN_USABLE_WIDTH || source.len() > MAX_INPUT_BYTES {
        return None;
    }
    let graph = parser::parse_flowchart(source, default_flowchart)?;
    let (layers, layer_of, back_edges) = layout::assign_layers(&graph);
    if layers.is_empty() {
        return None;
    }

    let rendered = if graph.direction.is_horizontal() {
        layout::layout_horizontal(&graph, &layers, &layer_of, &back_edges, max_w)
            .or_else(|| layout::layout_vertical(&graph, &layers, &layer_of, &back_edges, max_w))
    } else {
        layout::layout_vertical(&graph, &layers, &layer_of, &back_edges, max_w)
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
    fn supports_hyphenated_ids_inline_labels_and_lr_multirow_back_edge_fallback() {
        let src = r#"
            flowchart TD
                auth-check[Auth] -- yes --> save-db[(DB)]
                auth-check -- no --> show-err(Error)
        "#;
        let lines = render_mermaid_flowchart(src, 80).expect("hyphenated IDs should parse");
        let plain = strip_ansi(&lines.join("\n"));
        assert!(plain.contains("Auth"));
        assert!(plain.contains("DB"));
        assert!(plain.contains("Error"));
        assert!(plain.contains("yes"));
        assert!(plain.contains("no"));

        // Multi-row LR with a back-edge falls back to vertical so its gutter never crosses boxes.
        let lr_cycle = r#"
            flowchart LR
                A[Start] --> B[Branch 1]
                A --> C[Branch 2]
                B --> A
        "#;
        let lr_lines = render_mermaid_flowchart(lr_cycle, 100).expect("LR cycle fallback");
        let lr_plain = strip_ansi(&lr_lines.join("\n"));
        assert!(lr_plain.contains('▼'));
        assert!(lr_lines.iter().all(|l| visible_width(l) <= 100));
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

    #[test]
    fn supports_implicit_header_unicode_ids_classes_frontmatter_and_compact_layout() {
        let implicit = "Decisión{¿Reintentar?} -. sí .-> Acción[Confirmar]:::ok";
        let lines = render_mermaid_flowchart_for_tag(implicit, 60, true)
            .expect("implicit flowchart header should render");
        let plain = strip_ansi(&lines.join("\n"));
        assert!(plain.contains("¿Reintentar?"));
        assert!(plain.contains("Confirmar"));
        assert!(plain.contains("sí"));

        let fm = "---\ntitle: Flujo\n---\nflowchart TD;\n  Inicio([Start]) ----> Fin((Done))";
        let fm_lines = render_mermaid_flowchart(fm, 60).expect("frontmatter + semicolon header");
        let fm_plain = strip_ansi(&fm_lines.join("\n"));
        assert!(fm_plain.contains("Start"));
        assert!(fm_plain.contains("Done"));

        // Compact narrow vertical layout (h_gap=1, left_pad=0 fallback).
        let compact = "flowchart TD\n  A[Alpha] --> B[Beta]\n  A --> C[Gamma]";
        let narrow = render_mermaid_flowchart(compact, 24).expect("compact narrow fallback");
        assert!(narrow.iter().all(|l| visible_width(l) <= 24));
    }
}
