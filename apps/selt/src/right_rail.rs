//! Vertical right-hand mode rail (`38px`) for switching or collapsing the
//! mutually exclusive right-side workspace pane.

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, Icon, Tx, col, el, icon, text};
use selt_runtime::plan_board::{BoardSessionStatus, PlanTaskState};
use selt_runtime::verify::VerifyState;

use crate::app::{AppState, RightPane};
use crate::notifications::{AttentionEntry, AttentionKind};
use crate::theme::SeltPalette;

static EDITOR_ICON: Icon = Icon {
    name: "right-rail-editor",
    view: 24.0,
    body: r#"<path d="M14 3H7a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h10a2 2 0 0 0 2-2V8z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"/><path d="M14 3v5h5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"/>"#,
};

static BROWSER_ICON: Icon = Icon {
    name: "right-rail-browser",
    view: 24.0,
    body: r#"<rect x="3" y="4" width="18" height="16" rx="2" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M3 9h18" fill="none" stroke="currentColor" stroke-width="1.8"/>"#,
};

static SHELL_ICON: Icon = Icon {
    name: "right-rail-shell",
    view: 24.0,
    body: r#"<path d="M5 7l5 5-5 5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/><path d="M12 17h7" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/>"#,
};

static PLAN_ICON: Icon = Icon {
    name: "right-rail-plan-board",
    view: 24.0,
    body: r#"<rect x="4" y="4" width="7" height="7" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.8"/><rect x="13" y="4" width="7" height="7" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.8"/><rect x="4" y="13" width="7" height="7" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.8"/><rect x="13" y="13" width="7" height="7" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.8"/>"#,
};

static REVIEW_ICON: Icon = Icon {
    name: "right-rail-review",
    view: 24.0,
    body: r#"<circle cx="6" cy="6" r="2.5" fill="none" stroke="currentColor" stroke-width="1.8"/><circle cx="18" cy="18" r="2.5" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M6 8.5V15a3 3 0 0 0 3 3h6.5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><path d="M15 6h3v3" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

static CHECKS_ICON: Icon = Icon {
    name: "right-rail-checks",
    view: 24.0,
    body: r#"<path d="M9 12l2 2 4-4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/><circle cx="12" cy="12" r="9" fill="none" stroke="currentColor" stroke-width="1.8"/>"#,
};

static WORLDLINES_ICON: Icon = Icon {
    name: "right-rail-worldlines",
    view: 24.0,
    body: r#"<circle cx="6" cy="12" r="2" fill="none" stroke="currentColor" stroke-width="1.8"/><circle cx="18" cy="6" r="2" fill="none" stroke="currentColor" stroke-width="1.8"/><circle cx="18" cy="18" r="2" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M8 12h4l4-6M12 12l4 6" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

static CLOCK_ICON: Icon = Icon {
    name: "right-rail-schedules",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M12 7.5v4.8l3.2 2" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

enum RailBadge {
    Dot(Color),
    Count(usize, Color),
}

fn rail_btn(
    key: &'static str,
    label: impl Into<String>,
    glyph: &'static Icon,
    active: bool,
    badge: Option<RailBadge>,
    target: RightPane,
    p: SeltPalette,
) -> El {
    let label = label.into();
    let mut btn = el()
        .key(key)
        .role("button")
        .label(label.clone())
        .help(label)
        .checked(active)
        .focusable(true)
        .size(28.0, 28.0)
        .shrink_by(0.0)
        .center()
        .radius(7.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.accent.alpha(0.14)
        } else {
            Color::TRANSPARENT
        })
        .hover(if active {
            p.accent.alpha(0.20)
        } else {
            p.bg_raised
        })
        .on_press(move |s: &mut AppState, tx: &mut Tx| s.toggle_right_rail_pane(target, tx))
        .child(
            icon(glyph, 15.0)
                .color(if active { p.accent } else { p.text_dim })
                .a11y_hidden(),
        );
    match badge {
        Some(RailBadge::Dot(dot_color)) => {
            btn = btn.child(
                el().key(format!("{key}-dot"))
                    .absolute(18.0, 3.0)
                    .size(7.0, 7.0)
                    .radius(3.5)
                    .fill(dot_color)
                    .border(1.5, p.bg)
                    .a11y_hidden(),
            );
        }
        Some(RailBadge::Count(count, badge_color)) => {
            let count_text = if count > 99 {
                "99+".to_string()
            } else {
                count.to_string()
            };
            btn = btn.child(
                el().key(format!("{key}-count"))
                    .absolute(14.0, 1.0)
                    .min_w(14.0)
                    .h(14.0)
                    .px(3.0)
                    .center()
                    .radius(999.0)
                    .fill(badge_color)
                    .border(1.5, p.bg)
                    .a11y_hidden()
                    .child(
                        text(count_text)
                            .font(TextStyle::new(9.0, 700.0).mono())
                            .color(p.on_accent)
                            .a11y_hidden(),
                    ),
            );
        }
        None => {}
    }
    btn
}

fn verify_dot(state: VerifyState, p: SeltPalette) -> Option<Color> {
    match state {
        VerifyState::Pass => Some(p.green),
        VerifyState::Fail | VerifyState::Timeout => Some(p.red),
        VerifyState::Running => Some(p.accent),
        VerifyState::Stale | VerifyState::Cancelled => Some(p.yellow),
        VerifyState::Untested => None,
    }
}

pub(crate) fn right_rail(
    state: &AppState,
    attention_items: &[AttentionEntry],
    p: SeltPalette,
) -> El {
    let active_proj =
        selt_shared::project_keys::canonicalize_project_key(&state.active_project_key());
    let right_open = !state.terminal_fullscreen;
    let active_pane = state.right_pane;

    let editor_dot = state
        .editor
        .tabs
        .iter()
        .any(|t| t.dirty)
        .then_some(p.accent);
    let preview_dot = attention_items
        .iter()
        .any(|e| e.kind == AttentionKind::PreviewHandoff && e.project_key == active_proj)
        .then_some(p.yellow);
    let shell_dot = state
        .shells
        .tabs
        .iter()
        .any(|t| t.project_key == active_proj && t.exited_code.is_none())
        .then_some(p.green);

    let plan_working = state.plan_board_ui.board_sessions.iter().any(|s| {
        s.project_key == active_proj
            && matches!(
                s.status,
                BoardSessionStatus::Working | BoardSessionStatus::StandBy
            )
    }) || state
        .plan_board_ui
        .tasks
        .iter()
        .any(|t| matches!(t.state, PlanTaskState::Active | PlanTaskState::Review));
    let plan_dot = plan_working.then_some(p.accent);

    let active_tid = state.terminals.active_tab().map(|t| t.id.as_str());
    let mod_count = state
        .timeline
        .modified_count_for_scope(&state.active_review_scope());
    let review_label = if mod_count > 0 {
        format!("Review · {mod_count} modified")
    } else {
        "Review".to_string()
    };
    let review_badge = (mod_count > 0).then_some(RailBadge::Count(mod_count, p.yellow));
    let checks_dot = active_tid.and_then(|tid| verify_dot(state.verify.info_for(tid).state, p));
    let worldlines_dot = state
        .active_root()
        .is_some_and(|r| !state.worldlines.comparisons_for_project(&r).is_empty())
        .then_some(p.accent);
    let schedules_dot = if state.schedules_ui.store.missed_count() > 0 {
        Some(p.yellow)
    } else if state.schedules_ui.store.global_enabled && state.schedules_ui.store.active_count() > 0
    {
        Some(p.green)
    } else {
        None
    };

    col()
        .key("right-rail")
        .w(38.0)
        .h_full()
        .min_h(0.0)
        .py(6.0)
        .gap(4.0)
        .items_center()
        .shrink_by(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(rail_btn(
            "right-rail-editor",
            "Editor",
            &EDITOR_ICON,
            right_open && active_pane == RightPane::Editor,
            editor_dot.map(RailBadge::Dot),
            RightPane::Editor,
            p,
        ))
        .child(rail_btn(
            "right-rail-preview",
            "Browser",
            &BROWSER_ICON,
            right_open && active_pane == RightPane::Preview,
            preview_dot.map(RailBadge::Dot),
            RightPane::Preview,
            p,
        ))
        .child(rail_btn(
            "right-rail-shell",
            "Terminal",
            &SHELL_ICON,
            right_open && active_pane == RightPane::Shell,
            shell_dot.map(RailBadge::Dot),
            RightPane::Shell,
            p,
        ))
        .child(
            el().key("right-rail-sep")
                .w(20.0)
                .h(1.0)
                .my(4.0)
                .shrink_by(0.0)
                .fill(p.border.alpha(0.55))
                .a11y_hidden(),
        )
        .child(rail_btn(
            "right-rail-plan-board",
            "Plan Board",
            &PLAN_ICON,
            right_open && active_pane == RightPane::PlanBoard,
            plan_dot.map(RailBadge::Dot),
            RightPane::PlanBoard,
            p,
        ))
        .child(rail_btn(
            "right-rail-review",
            review_label,
            &REVIEW_ICON,
            right_open && active_pane == RightPane::Review,
            review_badge,
            RightPane::Review,
            p,
        ))
        .child(rail_btn(
            "right-rail-checks",
            "Checks",
            &CHECKS_ICON,
            right_open && active_pane == RightPane::Checks,
            checks_dot.map(RailBadge::Dot),
            RightPane::Checks,
            p,
        ))
        .child(rail_btn(
            "right-rail-worldlines",
            "Worldlines",
            &WORLDLINES_ICON,
            right_open && active_pane == RightPane::Worldlines,
            worldlines_dot.map(RailBadge::Dot),
            RightPane::Worldlines,
            p,
        ))
        .child(rail_btn(
            "right-rail-schedules",
            "Schedules",
            &CLOCK_ICON,
            right_open && active_pane == RightPane::Schedules,
            schedules_dot.map(RailBadge::Dot),
            RightPane::Schedules,
            p,
        ))
}
