//! Native Rune GPU view builder for `TerminalManager`.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use alacritty_terminal::term::TermMode;
use alacritty_terminal::vte::ansi::CursorShape;
use rune::tok::{TextStyle, radius, space, type_};
use rune::{
    Align, Color, Cursor, El, Icon, ImePurpose, Key, KeyEvent, Phase, PointerPress, TextEdit, Tx,
    WheelEvent, col, el, icon, row, text, text_input,
};
use selt_editor::kit::{SeltPalette, code_font_family, palette};
use selt_runtime::activity::ActivityStatus;
use selt_shared::preferences::ThemeId;

use crate::emulator::RenderedLine;
use crate::find::find_overlay_with_prefix;
use crate::links::TerminalLinkTarget;
use crate::state::{CursorPrefixCacheKey, TerminalManager, TerminalTabKind};
use crate::theme::terminal_theme;

thread_local! {
    static ROW_MEMO_KEYS: RefCell<std::collections::HashMap<String, Vec<Rc<str>>>> =
        RefCell::new(std::collections::HashMap::new());
}

fn row_memo_key(key_prefix: &str, row_idx: usize) -> Rc<str> {
    ROW_MEMO_KEYS.with(|cache| {
        let mut map = cache.borrow_mut();
        let keys = map.entry(key_prefix.to_string()).or_default();
        while keys.len() <= row_idx {
            let idx = keys.len();
            keys.push(Rc::from(format!("{key_prefix}term-row-{idx}")));
        }
        Rc::clone(&keys[row_idx])
    })
}

fn measure_cursor_prefix(
    mgr: &TerminalManager,
    line: &RenderedLine,
    byte_offset: usize,
    mono: TextStyle,
) -> f32 {
    let end = byte_offset.min(line.text.len());
    let end = line.text.floor_char_boundary(end);
    let prefix = &line.text[..end];
    if prefix.is_empty() {
        return 0.0;
    }
    let font_size = mgr.font_size.clamp(10, 20);
    let epoch = rune::text::font_epoch();
    if let Some(cached) = mgr.cached_cursor_prefix.borrow().get(
        font_size,
        &mgr.font_family,
        epoch,
        line.content_hash,
        end,
    ) {
        return cached;
    }
    let end_u32 = u32::try_from(end).unwrap_or(u32::MAX);
    let has_styled_prefix = line
        .spans
        .iter()
        .any(|sp| sp.start < end_u32 && (sp.weight.is_some() || sp.italic));
    let width = if has_styled_prefix {
        let clipped_spans: Vec<rune::Span> = line
            .spans
            .iter()
            .filter(|sp| sp.start < end_u32 && (sp.weight.is_some() || sp.italic))
            .map(|sp| {
                let mut s = sp.clone();
                s.end = s.end.min(end_u32);
                s
            })
            .collect();
        rune::text::measure(prefix, &clipped_spans, mono, None).0
    } else {
        rune::text::advance(prefix, mono)
    };
    mgr.cached_cursor_prefix.borrow_mut().insert(
        CursorPrefixCacheKey {
            font_size,
            font_family: mgr.font_family.clone(),
            font_epoch: epoch,
            line_hash: line.content_hash,
            byte_offset: end,
        },
        width,
    );
    width
}

pub type TerminalDragHook<S> = Rc<dyn Fn(&mut S, Phase, f32, f32, f32, f32, u32, bool, &mut Tx)>;
pub type TerminalMenuHook<S> = Rc<dyn Fn(&mut S, PointerPress, &mut Tx)>;
pub type TerminalTxHook<S> = Rc<dyn Fn(&mut S, &mut Tx)>;
pub type TerminalArgHook<S, A> = Rc<dyn Fn(&mut S, A, &mut Tx)>;
pub type TerminalMoveTabHook<S> = Rc<dyn Fn(&mut S, usize, usize, &mut Tx)>;
pub type TerminalTabMenuHook<S> = Rc<dyn Fn(&mut S, usize, f32, f32, &mut Tx)>;
pub type TerminalWheelHook<S> = Rc<dyn Fn(&mut S, WheelEvent, &mut Tx) -> bool>;
pub type TerminalKeyHook<S> = Rc<dyn Fn(&mut S, &KeyEvent, &mut Tx) -> bool>;

#[derive(Clone)]
pub struct TerminalHooks<S: 'static> {
    pub get: Rc<dyn Fn(&S) -> &TerminalManager>,
    pub get_find_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub get_tab_rename_mut: Rc<dyn Fn(&mut S) -> &mut TextEdit>,
    pub has_project: Rc<dyn Fn(&S) -> bool>,
    pub on_new_tab: TerminalTxHook<S>,
    pub on_new_agent: TerminalTxHook<S>,
    pub on_new_shell: TerminalTxHook<S>,
    pub on_open_folder: TerminalTxHook<S>,
    pub on_activate_tab: TerminalArgHook<S, usize>,
    pub on_close_tab: TerminalArgHook<S, usize>,
    pub on_move_tab: TerminalMoveTabHook<S>,
    pub on_begin_tab_rename: TerminalArgHook<S, usize>,
    pub on_commit_tab_rename: TerminalTxHook<S>,
    pub on_cancel_tab_rename: TerminalTxHook<S>,
    pub on_tab_context_menu: TerminalTabMenuHook<S>,
    pub on_toggle_find: TerminalTxHook<S>,
    pub on_find_step: TerminalArgHook<S, i32>,
    pub on_jump_bottom: TerminalTxHook<S>,
    pub on_viewport_layout: TerminalArgHook<S, [f32; 4]>,
    pub on_wheel: TerminalWheelHook<S>,
    pub on_focus: TerminalTxHook<S>,
    pub on_key: TerminalKeyHook<S>,
    pub on_paste: TerminalArgHook<S, String>,
    pub on_selection_drag: TerminalDragHook<S>,
    pub on_selection_drag_cancel: TerminalTxHook<S>,
    pub on_copy: TerminalTxHook<S>,
    pub on_select_all: TerminalTxHook<S>,
    pub on_open_link: TerminalArgHook<S, TerminalLinkTarget>,
    pub on_transcript_fold: TerminalArgHook<S, u64>,
    pub is_ime_active: Rc<dyn Fn(&S) -> bool>,
    pub is_drop_hover: Rc<dyn Fn(&S) -> bool>,
    pub on_drop_hover: TerminalArgHook<S, bool>,
    pub on_drop_files: TerminalArgHook<S, Vec<std::path::PathBuf>>,
    pub on_context_menu: TerminalMenuHook<S>,
    pub is_expanded: Rc<dyn Fn(&S) -> bool>,
    pub on_toggle_expand: TerminalTxHook<S>,
    pub on_minimize: TerminalTxHook<S>,
}

static SELT_MARK: Icon = Icon {
    name: "selt-mark",
    view: 1024.0,
    body: r#"<path d="M300 316 L548 512 L338 678" fill="none" stroke="currentColor" stroke-width="76" stroke-linecap="round" stroke-linejoin="round"/><circle cx="300" cy="316" r="62" fill="currentColor"/><circle cx="300" cy="708" r="50" fill="none" stroke="currentColor" stroke-width="40"/><circle cx="548" cy="512" r="88" fill="currentColor"/><rect x="640" y="652" width="168" height="64" rx="14" fill="currentColor"/>"#,
};

fn kbd_chip(key_label: &str, p: SeltPalette) -> El {
    el().h(20.0)
        .px(6.0)
        .center()
        .radius(4.0)
        .fill(p.bg_raised)
        .child(
            text(key_label)
                .font(TextStyle::new(10.5, 500.0).mono())
                .color(p.text_dim),
        )
}

fn empty_hint(keys: &[&str], label: &str, p: SeltPalette) -> El {
    let mut item = row().shrink_by(0.0).center_y().gap(4.0);
    for k in keys {
        item = item.child(kbd_chip(k, p));
    }
    item.child(
        text(label)
            .font(TextStyle::new(11.0, 400.0))
            .color(p.text_dim),
    )
}

pub(crate) fn prefixed_key(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}{name}")
    }
}

fn empty_action_btn<S: 'static>(
    key: String,
    label: &'static str,
    primary: bool,
    p: SeltPalette,
    on_press: TerminalTxHook<S>,
) -> El {
    el().key(key)
        .role("button")
        .label(label)
        .focusable(true)
        .h(32.0)
        .px(14.0)
        .center()
        .radius(7.0)
        .cursor(Cursor::Pointer)
        .fill(if primary { p.accent } else { p.bg_raised })
        .hover(if primary { p.accent } else { p.bg_hover })
        .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx))
        .child(
            text(label)
                .font(TextStyle::new(12.5, if primary { 600.0 } else { 500.0 }))
                .color(if primary { p.on_accent } else { p.text })
                .a11y_hidden(),
        )
}

fn empty_placeholder<S: 'static>(
    has_project: bool,
    p: SeltPalette,
    hooks: &TerminalHooks<S>,
    key_prefix: &str,
) -> El {
    let mut actions = row()
        .max_w_full()
        .min_w(0.0)
        .center()
        .gap(space::S2)
        .flex_wrap()
        .child(empty_action_btn(
            prefixed_key(key_prefix, "terminal-empty-agent"),
            "New chat",
            true,
            p,
            hooks.on_new_agent.clone(),
        ))
        .child(empty_action_btn(
            prefixed_key(key_prefix, "terminal-empty-shell"),
            "Open shell",
            false,
            p,
            hooks.on_new_shell.clone(),
        ));
    let mod_key = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    };
    let shift_key = if cfg!(target_os = "macos") {
        "⇧"
    } else {
        "Shift+"
    };
    if has_project {
        return col()
            .key(prefixed_key(key_prefix, "terminal-empty"))
            .grow(1.0)
            .w_full()
            .min_w(0.0)
            .center()
            .gap(10.0)
            .padding(space::S6)
            .child(
                text("No terminal open")
                    .font(TextStyle::new(15.0, 500.0))
                    .color(p.text)
                    .max_w_full()
                    .min_w(0.0)
                    .wrap(),
            )
            .child(
                text("Start a chat or open a shell.")
                    .font(TextStyle::new(12.5, 400.0))
                    .color(p.text_dim)
                    .max_w_full()
                    .min_w(0.0)
                    .wrap(),
            )
            .child(
                row()
                    .key(prefixed_key(key_prefix, "terminal-empty-hints"))
                    .max_w_full()
                    .min_w(0.0)
                    .center()
                    .gap(12.0)
                    .flex_wrap()
                    .child(empty_hint(&[mod_key, "T"], "new terminal", p))
                    .child(empty_hint(&[mod_key, shift_key, "T"], "new chat", p))
                    .child(empty_hint(&[mod_key, "K"], "commands", p))
                    .child(empty_hint(&[mod_key, "P"], "files", p)),
            )
            .child(actions)
            .child(
                text("Drop files onto the terminal to attach them · Drag the divider to resize panes")
                    .font(TextStyle::new(11.0, 400.0))
                    .color(p.text_dim)
                    .max_w_full()
                    .min_w(0.0)
                    .wrap(),
            );
    }

    actions = actions.child(empty_action_btn(
        prefixed_key(key_prefix, "terminal-empty-open-folder"),
        "Open folder",
        false,
        p,
        hooks.on_open_folder.clone(),
    ));

    col()
        .key(prefixed_key(key_prefix, "terminal-empty"))
        .grow(1.0)
        .w_full()
        .min_w(0.0)
        .center()
        .gap(12.0)
        .padding(space::S6)
        .child(icon(&SELT_MARK, 46.0).color(p.accent).a11y_hidden())
        .child(text("Selt").font(TextStyle::new(24.0, 300.0)).color(p.text))
        .child(
            text("Start a chat right away, or open a folder to edit code beside the agent.")
                .font(TextStyle::new(12.5, 400.0))
                .color(p.text_dim)
                .max_w_full()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            row()
                .key(prefixed_key(key_prefix, "terminal-empty-hints"))
                .max_w_full()
                .min_w(0.0)
                .center()
                .gap(12.0)
                .flex_wrap()
                .child(empty_hint(&[mod_key, "T"], "new chat", p))
                .child(empty_hint(&[mod_key, "O"], "open folder", p))
                .child(empty_hint(&["@"], "attach file", p))
                .child(empty_hint(&["/"], "commands", p)),
        )
        .child(actions)
        .child(
            text("Drop files onto the terminal to attach them · Drag the divider to resize panes")
                .font(TextStyle::new(11.0, 400.0))
                .color(p.text_dim)
                .max_w_full()
                .min_w(0.0)
                .wrap(),
        )
}

fn activity_color(status: ActivityStatus, p: SeltPalette) -> Color {
    match status {
        ActivityStatus::Working => p.accent,
        ActivityStatus::Blocked => p.yellow,
        ActivityStatus::Idle => p.green,
        ActivityStatus::Unknown => p.text_dim,
    }
}

fn truncate_tab_title(title: &str, max_chars: usize) -> String {
    let mut chars = title.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

fn tab_shell_badge(kind: &TerminalTabKind) -> Option<String> {
    match kind {
        TerminalTabKind::Shell { program } if !program.is_empty() => std::path::Path::new(program)
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_uppercase())
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn tab_bar<S: 'static>(
    mgr: &TerminalManager,
    expanded: bool,
    p: SeltPalette,
    hooks: &TerminalHooks<S>,
    key_prefix: &str,
) -> El {
    let mut list = row()
        .key(prefixed_key(key_prefix, "terminal-tab-list"))
        .h_full()
        .center_y()
        .gap(2.0);

    let visible = mgr.visible_tab_indices();
    let tab_count = visible.len();
    for (vis_idx, &idx) in visible.iter().enumerate() {
        let tab = &mgr.tabs[idx];
        let is_active = mgr.active == Some(idx);
        let status = mgr.activity.status_for(&tab.id);
        let dot_color = match (&tab.kind, status) {
            (TerminalTabKind::Shell { .. }, ActivityStatus::Unknown) => match tab.exited_code {
                None => p.green,
                Some(0) => p.text_dim,
                Some(_) => p.red,
            },
            _ => activity_color(status, p),
        };
        let on_activate = hooks.on_activate_tab.clone();
        let on_close = hooks.on_close_tab.clone();
        let on_move = hooks.on_move_tab.clone();
        let on_begin_rename = hooks.on_begin_tab_rename.clone();
        let on_tab_menu = hooks.on_tab_context_menu.clone();
        let visible_map = visible.clone();
        let is_renaming = mgr.tab_rename.target_tab_id.as_deref() == Some(tab.id.as_str());

        let mut wrap = row()
            .key(prefixed_key(
                key_prefix,
                &format!("terminal-tab-wrap-{vis_idx}"),
            ))
            .h_full()
            .shrink_by(0.0)
            .center_y()
            .gap(2.0)
            .fill(if is_active || is_renaming {
                p.accent.alpha(0.04)
            } else {
                Color::TRANSPARENT
            })
            .border_sides(
                [0.0, 0.0, 2.0, 0.0],
                if is_active || is_renaming {
                    p.accent
                } else {
                    Color::TRANSPARENT
                },
            );
        if !(is_active || is_renaming) {
            wrap = wrap.hover(p.bg_hover.alpha(0.55));
        }

        let dot = el()
            .key(prefixed_key(
                key_prefix,
                &format!("terminal-tab-dot-{vis_idx}"),
            ))
            .size(6.0, 6.0)
            .radius(3.0)
            .shrink_by(0.0)
            .fill(dot_color)
            .a11y_hidden();

        let shell_badge = tab_shell_badge(&tab.kind).map(|badge| {
            el().key(prefixed_key(
                key_prefix,
                &format!("terminal-tab-shell-{vis_idx}"),
            ))
            .h(16.0)
            .px(5.0)
            .shrink_by(0.0)
            .center()
            .radius(4.0)
            .fill(p.bg_raised)
            .a11y_hidden()
            .child(
                text(badge)
                    .font(TextStyle::new(9.5, 600.0).mono())
                    .color(p.text_dim)
                    .a11y_hidden(),
            )
        });

        if is_renaming {
            let get_rename_mut = hooks.get_tab_rename_mut.clone();
            let on_commit_submit = hooks.on_commit_tab_rename.clone();
            let on_commit_btn = hooks.on_commit_tab_rename.clone();
            let on_cancel_key = hooks.on_cancel_tab_rename.clone();
            let on_cancel_btn = hooks.on_cancel_tab_rename.clone();
            let mut group = row()
                .key(prefixed_key(key_prefix, &format!("terminal-tab-{vis_idx}")))
                .role("group")
                .label(format!("Terminal {}", tab.title))
                .checked(is_active)
                .focusable(false)
                .h_full()
                .px(8.0)
                .center_y()
                .gap(5.0)
                .child(dot);
            if let Some(badge_el) = shell_badge {
                group = group.child(badge_el);
            }
            group = group
                .child(
                    text_input(&mgr.tab_rename.edit, TextStyle::new(12.0, 400.0))
                        .key(prefixed_key(key_prefix, "terminal-tab-rename-input"))
                        .label("Session name")
                        .single_line()
                        .autofocus()
                        .align_y(Align::Center)
                        .w(148.0)
                        .h(24.0)
                        .px(6.0)
                        .radius(5.0)
                        .fill(p.bg)
                        .border(1.0, p.accent)
                        .color(p.text)
                        .on_edit(move |s: &mut S| get_rename_mut(s))
                        .on_submit(move |s: &mut S, tx: &mut Tx| on_commit_submit(s, tx))
                        .on_key_preview(move |s: &mut S, ev, tx| {
                            if ev.key == Key::Escape {
                                on_cancel_key(s, tx);
                                true
                            } else {
                                false
                            }
                        }),
                )
                .child(
                    el().key(prefixed_key(key_prefix, "terminal-tab-rename-confirm"))
                        .role("button")
                        .label("Confirm rename")
                        .focusable(true)
                        .size(20.0, 20.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(4.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_raised)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_commit_btn(s, tx))
                        .child(text("✓").font(type_::LABEL).color(p.accent).a11y_hidden()),
                )
                .child(
                    el().key(prefixed_key(key_prefix, "terminal-tab-rename-cancel"))
                        .role("button")
                        .label("Cancel rename")
                        .focusable(true)
                        .size(20.0, 20.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(4.0)
                        .cursor(Cursor::Pointer)
                        .hover(p.bg_raised)
                        .on_press(move |s: &mut S, tx: &mut Tx| on_cancel_btn(s, tx))
                        .child(text("×").font(type_::LABEL).color(p.text_dim).a11y_hidden()),
                );
            wrap = wrap.child(group);
        } else {
            let on_activate_press = hooks.on_activate_tab.clone();
            let mut body = row()
                .key(prefixed_key(key_prefix, &format!("terminal-tab-{vis_idx}")))
                .role("button")
                .label(format!("Terminal {}", tab.title))
                .checked(is_active)
                .focusable(true)
                .h_full()
                .pl(10.0)
                .pr(4.0)
                .center_y()
                .gap(7.0)
                .cursor(Cursor::Pointer)
                .on_press(move |s: &mut S, tx: &mut Tx| on_activate_press(s, idx, tx))
                .on_drag(move |s: &mut S, drag, tx| {
                    if drag.phase != Phase::Up || drag.cancelled() {
                        return;
                    }
                    if drag.dx.abs() >= 28.0 && tab_count > 1 {
                        let steps = (drag.dx / 96.0).round() as isize;
                        let steps = if steps == 0 {
                            if drag.dx > 0.0 { 1 } else { -1 }
                        } else {
                            steps
                        };
                        let target_vis =
                            (vis_idx as isize + steps).clamp(0, (tab_count - 1) as isize) as usize;
                        let target_idx = visible_map[target_vis];
                        if target_idx != idx {
                            on_move(s, idx, target_idx, tx);
                        }
                    } else {
                        on_activate(s, idx, tx);
                        if drag.clicks >= 2 {
                            on_begin_rename(s, idx, tx);
                        }
                    }
                })
                .on_secondary_press(move |s: &mut S, press, tx| {
                    on_tab_menu(s, idx, press.x, press.y, tx);
                })
                .child(dot);
            if let Some(badge_el) = shell_badge {
                body = body.child(badge_el);
            }
            body = body.child(
                text(truncate_tab_title(&tab.title, 26))
                    .font(TextStyle::new(12.0, if is_active { 600.0 } else { 500.0 }))
                    .max_w(190.0)
                    .min_w(0.0)
                    .truncate()
                    .color(if is_active { p.text } else { p.text_dim })
                    .a11y_hidden(),
            );
            let close_btn = el()
                .key(prefixed_key(
                    key_prefix,
                    &format!("terminal-tab-close-{vis_idx}"),
                ))
                .role("button")
                .label(format!("Close {}", tab.id))
                .focusable(true)
                .size(18.0, 18.0)
                .mr(4.0)
                .shrink_by(0.0)
                .center()
                .radius(4.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_raised)
                .on_press(move |s: &mut S, tx: &mut Tx| on_close(s, idx, tx))
                .child(
                    text("×")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(if is_active {
                            p.text_dim
                        } else {
                            p.text_dim.alpha(0.55)
                        })
                        .a11y_hidden(),
                );
            wrap = wrap.child(body).child(close_btn);
        }
        list = list.child(wrap);
    }

    let on_new = hooks.on_new_tab.clone();
    let on_expand = hooks.on_toggle_expand.clone();
    let on_min = hooks.on_minimize.clone();
    let on_tab_drop_hover = hooks.on_drop_hover.clone();
    let on_tab_drop_files = hooks.on_drop_files.clone();
    let expand_label = if expanded {
        "Restore split view"
    } else if key_prefix.is_empty() {
        "Maximize terminal"
    } else {
        "Expand terminal"
    };
    let expand_help = if expanded {
        if key_prefix.is_empty() {
            "Exit terminal fullscreen"
        } else {
            "Restore agent panel"
        }
    } else if key_prefix.is_empty() {
        "Maximize terminal (fullscreen)"
    } else {
        "Expand terminal (hide agent panel)"
    };

    let list_scroll = row()
        .key(prefixed_key(key_prefix, "terminal-tab-scroll"))
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .center_y()
        .scroll_x()
        .scroll_x_wheel(true)
        .child(list);

    row()
        .key(prefixed_key(key_prefix, "terminal-tabs"))
        .w_full()
        .h(42.0)
        .pl(10.0)
        .pr(8.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .on_drop_hover(move |s: &mut S, over: bool, tx: &mut Tx| on_tab_drop_hover(s, over, tx))
        .on_drop_files(
            move |s: &mut S, files: &[std::path::PathBuf], tx: &mut Tx| {
                on_tab_drop_files(s, files.to_vec(), tx);
            },
        )
        .child(list_scroll)
        .child(
            row()
                .key(prefixed_key(key_prefix, "terminal-tab-actions"))
                .gap(2.0)
                .shrink_by(0.0)
                .center_y()
                .child(icon_btn(
                    prefixed_key(key_prefix, "terminal-new"),
                    "+",
                    if key_prefix.is_empty() {
                        "New agent"
                    } else {
                        "New terminal"
                    },
                    false,
                    p,
                    on_new,
                ))
                .child(
                    icon_btn(
                        prefixed_key(key_prefix, "terminal-expand-toggle"),
                        if expanded { "⤡" } else { "⤢" },
                        expand_label,
                        expanded,
                        p,
                        on_expand,
                    )
                    .help(expand_help),
                )
                .child(icon_btn(
                    prefixed_key(key_prefix, "terminal-minimize"),
                    if key_prefix.is_empty() { "‹" } else { "×" },
                    if key_prefix.is_empty() {
                        "Minimize terminal"
                    } else {
                        "Close terminal"
                    },
                    false,
                    p,
                    on_min,
                )),
        )
}

fn icon_btn<S: 'static>(
    key: String,
    glyph: &'static str,
    a11y_label: &'static str,
    active: bool,
    p: SeltPalette,
    on_press: TerminalTxHook<S>,
) -> El {
    el().key(key)
        .role("button")
        .label(a11y_label)
        .checked(active)
        .focusable(true)
        .size(26.0, 26.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover)
        .on_press(move |s: &mut S, tx: &mut Tx| on_press(s, tx))
        .child(
            text(glyph)
                .font(TextStyle::new(13.5, 500.0))
                .color(if active { p.accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

pub fn terminal_pane<S: 'static>(s: &S, theme: ThemeId, hooks: &TerminalHooks<S>) -> El {
    terminal_pane_with_footer(s, theme, hooks, None)
}

pub fn terminal_pane_with_footer<S: 'static>(
    s: &S,
    theme: ThemeId,
    hooks: &TerminalHooks<S>,
    footer: Option<El>,
) -> El {
    terminal_pane_with_prefix(s, theme, hooks, footer, "")
}

pub fn terminal_pane_with_prefix<S: 'static>(
    s: &S,
    theme: ThemeId,
    hooks: &TerminalHooks<S>,
    footer: Option<El>,
    key_prefix: &str,
) -> El {
    let p = palette(theme);
    let mgr = (hooks.get)(s);
    let expanded = (hooks.is_expanded)(s);

    let mut root = col()
        .key(prefixed_key(key_prefix, "terminal-pane"))
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .h_full()
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(tab_bar(mgr, expanded, p, hooks, key_prefix));

    let Some(tab) = mgr.active_tab() else {
        return root.child(empty_placeholder(
            (hooks.has_project)(s),
            p,
            hooks,
            key_prefix,
        ));
    };

    let is_core_agent = matches!(tab.kind, TerminalTabKind::Agent { .. });
    let term_theme = terminal_theme(theme, is_core_agent);
    let highlights = mgr
        .find
        .open
        .then_some((mgr.find.matches.as_slice(), mgr.find.active_index));
    let snap = tab.emulator.snapshot(&term_theme, highlights);
    let effective_fg = snap.fg_override.unwrap_or(term_theme.fg);
    let effective_bg = snap.bg_override.unwrap_or(term_theme.bg);
    let cursor_color = snap.cursor_override.unwrap_or(term_theme.cursor);
    let (cell_w, line_h) = mgr.cell_metrics();
    let font_size = mgr.font_size.clamp(10, 20);
    let mono =
        TextStyle::new(f32::from(font_size), 400.0).family(code_font_family(&mgr.font_family));
    let on_layout = hooks.on_viewport_layout.clone();
    let on_wheel = hooks.on_wheel.clone();
    let on_focus = hooks.on_focus.clone();
    let on_key = hooks.on_key.clone();
    let on_paste = hooks.on_paste.clone();
    let on_sel_drag = hooks.on_selection_drag.clone();
    let on_sel_drag_cancel = hooks.on_selection_drag_cancel.clone();
    let on_copy = hooks.on_copy.clone();
    let on_select_all = hooks.on_select_all.clone();
    let on_open_link = hooks.on_open_link.clone();
    let on_transcript_fold = hooks.on_transcript_fold.clone();
    let ime_active = (hooks.is_ime_active)(s);
    let drop_hover = (hooks.is_drop_hover)(s);
    let on_drop_hover = hooks.on_drop_hover.clone();
    let on_drop_files = hooks.on_drop_files.clone();
    let on_context = hooks.on_context_menu.clone();
    let get_mgr = hooks.get.clone();
    let get_mgr_key = hooks.get.clone();

    let style_hash = {
        let mut h = DefaultHasher::new();
        font_size.hash(&mut h);
        mgr.font_family.hash(&mut h);
        rune::text::font_epoch().hash(&mut h);
        std::mem::discriminant(&term_theme.theme_id).hash(&mut h);
        term_theme.is_core_agent.hash(&mut h);
        line_h.to_bits().hash(&mut h);
        cell_w.to_bits().hash(&mut h);
        tab.id.hash(&mut h);
        effective_fg.r.to_bits().hash(&mut h);
        effective_fg.g.to_bits().hash(&mut h);
        effective_fg.b.to_bits().hash(&mut h);
        effective_fg.a.to_bits().hash(&mut h);
        h.finish()
    };

    let mut rows_col = col().w_full().px(12.0).py(10.0).gap(0.0);
    for (row_idx, line) in snap.lines.iter().enumerate() {
        let row_key = row_memo_key(key_prefix, row_idx);
        let row_ver = (style_hash, line.content_hash);
        let row_el = rune::memo(row_key, row_ver, || {
            let mut t = text(Rc::clone(&line.text))
                .font(mono)
                .color(effective_fg)
                .nowrap()
                .a11y_hidden();
            if !line.spans.is_empty() {
                t = t.spans_shared(Rc::clone(&line.spans));
            }
            if !line.strikes.is_empty() {
                t = t.strikes(line.strikes.iter().copied());
            }
            if !line.decorations.is_empty() {
                t = t.text_decorations(line.decorations.iter().copied());
            }
            let mut row_el = el().w_full().h(line_h);
            for &(col_start, col_end, bg_c) in line.bg_runs.iter() {
                row_el = row_el.child(
                    el().absolute((col_start as f32) * cell_w, 0.0)
                        .size(((col_end - col_start) as f32) * cell_w, line_h)
                        .fill(bg_c)
                        .a11y_hidden(),
                );
            }
            row_el.child(t)
        });
        rows_col = rows_col.child(row_el);
    }

    let mut viewport = col()
        .key(prefixed_key(key_prefix, "terminal-viewport"))
        .instant_changes()
        .role("region")
        .label(format!("Terminal {}", tab.id))
        .focusable(true)
        .focus_on_press()
        .cursor(Cursor::Text)
        .grow(1.0)
        .w_full()
        .min_h(0.0)
        .clip_rounded(0.0);
    if snap.bg_override.is_some() {
        viewport = viewport.fill(effective_bg);
    }
    viewport = viewport
        .on_layout_tx(move |s: &mut S, rect: [f32; 4], tx: &mut Tx| {
            on_layout(s, rect, tx);
        })
        .on_drag(move |s: &mut S, drag, tx| {
            if drag.cancelled() {
                on_sel_drag_cancel(s, tx);
                return;
            }
            let press_mods = drag.press_mods();
            let link_mod = if cfg!(target_os = "macos") {
                press_mods.cmd
            } else {
                press_mods.ctrl
            };
            if link_mod
                && matches!(drag.phase, Phase::Down | Phase::Move)
                && get_mgr(s).link_at_pixel(drag.x, drag.y).is_some()
            {
                return;
            }
            let is_click = drag.phase == Phase::Up
                && drag.clicks <= 1
                && (drag.x - drag.start_x).hypot(drag.y - drag.start_y) < 3.0
                && !get_mgr(s).drag_did_scroll();
            if is_click {
                let mgr_ref = get_mgr(s);
                let plain_core_alt = !link_mod
                    && !press_mods.alt
                    && !press_mods.shift
                    && !mgr_ref.drag_had_selection()
                    && mgr_ref.active_tab().is_some_and(|t| {
                        matches!(t.kind, TerminalTabKind::Agent { .. })
                            && t.emulator.mode_flags().contains(TermMode::ALT_SCREEN)
                    });
                if plain_core_alt
                    && !mgr_ref.is_in_agent_composer_band(drag.y)
                    && let Some(target) = mgr_ref.link_at_pixel(drag.x, drag.y)
                {
                    if let TerminalLinkTarget::TranscriptFold(id) = target {
                        on_transcript_fold(s, id, tx);
                    } else {
                        on_open_link(s, target, tx);
                    }
                    return;
                }
                if link_mod && let Some(target) = mgr_ref.link_at_pixel(drag.x, drag.y) {
                    if let TerminalLinkTarget::TranscriptFold(id) = target {
                        on_transcript_fold(s, id, tx);
                    } else {
                        on_open_link(s, target, tx);
                    }
                    return;
                }
            }
            on_sel_drag(
                s,
                drag.phase,
                drag.x,
                drag.y,
                drag.start_x,
                drag.start_y,
                drag.clicks,
                press_mods.shift,
                tx,
            );
        })
        .on_secondary_press(move |s: &mut S, press, tx| on_context(s, press, tx))
        .on_wheel(move |s: &mut S, ev: WheelEvent, tx: &mut Tx| on_wheel(s, ev, tx))
        .on_focus_change(move |s: &mut S, focused: bool, tx: &mut Tx| {
            if focused {
                on_focus(s, tx);
            }
        })
        .on_key(move |s: &mut S, ev: &KeyEvent, tx: &mut Tx| {
            let has_selection = get_mgr_key(s).has_any_selection();
            let is_letter = |target: char| {
                matches!(&ev.key, rune::Key::Text(t) if t.len() == 1 && t.chars().next().is_some_and(|c| c.eq_ignore_ascii_case(&target)))
                    || matches!(ev.key, rune::Key::Command(c) if c.eq_ignore_ascii_case(&target))
            };
            let copy_chord = !ev.mods.alt
                && ((has_selection && ev.is_command('c') && !ev.mods.shift)
                    || (!cfg!(target_os = "macos")
                        && ev.mods.ctrl
                        && ev.mods.shift
                        && is_letter('c')));
            if copy_chord {
                if has_selection {
                    on_copy(s, tx);
                }
                return true;
            }
            let select_all_chord = !ev.mods.alt
                && ((cfg!(target_os = "macos") && ev.is_command('a') && !ev.mods.shift)
                    || (!cfg!(target_os = "macos")
                        && ev.mods.ctrl
                        && ev.mods.shift
                        && is_letter('a')));
            if select_all_chord {
                on_select_all(s, tx);
                return true;
            }
            on_key(s, ev, tx)
        })
        .on_paste(move |s: &mut S, txt: &str, tx: &mut Tx| on_paste(s, txt.to_string(), tx))
        .on_drop_hover(move |s: &mut S, over: bool, tx: &mut Tx| on_drop_hover(s, over, tx))
        .on_drop_files(
            move |s: &mut S, files: &[std::path::PathBuf], tx: &mut Tx| {
                on_drop_files(s, files.to_vec(), tx);
            },
        )
        .child(rows_col);

    if let Some(overlay) = find_overlay_with_prefix(
        &mgr.find,
        mgr.last_viewport_width(),
        p,
        hooks.get_find_mut.clone(),
        hooks.on_find_step.clone(),
        hooks.on_toggle_find.clone(),
        key_prefix,
    ) {
        viewport = viewport.child(overlay);
    }

    if drop_hover {
        viewport = viewport.child(
            el().key(prefixed_key(key_prefix, "terminal-drop-highlight"))
                .absolute(0.0, 0.0)
                .w_full()
                .h_full()
                .center()
                .fill(p.accent.alpha(0.08))
                .border(2.0, p.accent)
                .radius(radius::SM)
                .child(
                    el().px(14.0)
                        .py(8.0)
                        .radius(radius::MD)
                        .fill(p.bg_panel)
                        .border(1.0, p.accent)
                        .child(
                            text("Drop files for the terminal")
                                .font(TextStyle::new(12.5, 500.0))
                                .color(p.text),
                        ),
                )
                .a11y_hidden(),
        );
    }

    let preedit_anchor = if let Some(cursor) = snap.cursor {
        let prefix_w = snap
            .lines
            .get(cursor.row)
            .map(|line| measure_cursor_prefix(mgr, line, cursor.byte_offset, mono))
            .unwrap_or_else(|| (cursor.col as f32) * cell_w);
        let cx = 12.0 + prefix_w + (cursor.trailing_cols as f32) * cell_w;
        let cy = 10.0 + (cursor.row as f32) * line_h;
        let cw = if cursor.wide { cell_w * 2.0 } else { cell_w };
        let cursor_glyph_color = if snap.cursor_override.is_some() {
            let lum = 0.2126 * cursor_color.r + 0.7152 * cursor_color.g + 0.0722 * cursor_color.b;
            if lum > 0.179 {
                Color::srgb(0x000000)
            } else {
                Color::srgb(0xffffff)
            }
        } else {
            term_theme.cursor_accent
        };
        let mut cursor_el = match cursor.shape {
            CursorShape::Block if ime_active => {
                let mut block = el()
                    .key(prefixed_key(key_prefix, "terminal-cursor"))
                    .instant_changes()
                    .absolute(cx, cy)
                    .size(cw, line_h)
                    .fill(cursor_color);
                if let Some(ch) = cursor.cell_char {
                    let mut buf = [0u8; 4];
                    let ch_str = ch.encode_utf8(&mut buf);
                    block = block.child(
                        text(ch_str)
                            .font(mono)
                            .color(cursor_glyph_color)
                            .nowrap()
                            .a11y_hidden(),
                    );
                }
                block
            }
            CursorShape::Block | CursorShape::HollowBlock => el()
                .key(prefixed_key(key_prefix, "terminal-cursor"))
                .instant_changes()
                .absolute(cx, cy)
                .size(cw, line_h)
                .border(1.0, cursor_color),
            CursorShape::Underline => el()
                .key(prefixed_key(key_prefix, "terminal-cursor"))
                .instant_changes()
                .absolute(cx, cy + line_h - 2.0)
                .size(cw, 2.0)
                .fill(if ime_active {
                    cursor_color
                } else {
                    cursor_color.alpha(0.5)
                }),
            CursorShape::Beam | CursorShape::Hidden => el()
                .key(prefixed_key(key_prefix, "terminal-cursor"))
                .instant_changes()
                .absolute(cx, cy + 1.0)
                .size(2.0, (line_h - 2.0).max(4.0))
                .fill(if ime_active {
                    cursor_color
                } else {
                    cursor_color.alpha(0.5)
                }),
        };
        if ime_active {
            cursor_el = cursor_el.ime_cursor().ime_purpose(ImePurpose::Terminal);
        }
        viewport = viewport.child(cursor_el);
        Some((cx, cy))
    } else if ime_active {
        viewport = viewport.child(
            el().key(prefixed_key(key_prefix, "terminal-ime-anchor"))
                .absolute(12.0, 10.0)
                .size(1.0, line_h)
                .ime_cursor()
                .ime_purpose(ImePurpose::Terminal)
                .a11y_hidden(),
        );
        Some((12.0, 10.0))
    } else {
        None
    };

    if let Some((px, py)) = preedit_anchor
        && let Some(preedit) = mgr.ime_preedit.as_deref().filter(|t| !t.is_empty())
    {
        viewport = viewport.child(
            el().key(prefixed_key(key_prefix, "terminal-ime-preedit"))
                .instant_changes()
                .absolute(px, py)
                .h(line_h)
                .fill(effective_bg)
                .border_sides([0.0, 0.0, 1.5, 0.0], cursor_color)
                .child(text(preedit).font(mono).color(effective_fg))
                .a11y_hidden(),
        );
    }

    if snap.history_size > 0 {
        let total = (snap.history_size + snap.rows).max(1) as f32;
        let viewport_h = mgr
            .last_viewport_px
            .map(|(_, h)| h)
            .unwrap_or(snap.rows as f32 * line_h + 20.0);
        let track_h = (viewport_h - 12.0).max(1.0);
        let min_thumb_frac = (20.0 / track_h).clamp(0.06, 1.0);
        let thumb_frac = (snap.rows as f32 / total).clamp(min_thumb_frac, 1.0);
        let scroll_frac =
            1.0 - (snap.display_offset as f32 / snap.history_size as f32).clamp(0.0, 1.0);
        let top_frac = scroll_frac * (1.0 - thumb_frac);
        let bottom_frac = (1.0 - top_frac - thumb_frac).max(0.0);
        let thumb_color = if snap.display_offset > 0 {
            p.accent.alpha(0.65)
        } else {
            p.text_dim.alpha(0.32)
        };
        viewport = viewport.child(
            el().key(prefixed_key(key_prefix, "terminal-scrollbar-track"))
                .pin(None, Some(6.0), Some(3.0), Some(6.0))
                .w(5.0)
                .a11y_hidden()
                .child(
                    el().key(prefixed_key(key_prefix, "terminal-scrollbar-thumb"))
                        .pin_frac(Some(0.0), Some(top_frac), Some(0.0), Some(bottom_frac))
                        .min_h(20.0_f32.min(track_h))
                        .radius(2.5)
                        .fill(thumb_color)
                        .a11y_hidden(),
                ),
        );
    }

    if snap.display_offset > 0 {
        let on_bottom = hooks.on_jump_bottom.clone();
        viewport = viewport.child(
            el().key(prefixed_key(key_prefix, "terminal-scroll-bottom"))
                .role("button")
                .label("Jump to latest output")
                .focusable(true)
                .pin(None, None, Some(14.0), Some(12.0))
                .h(24.0)
                .px(space::S2)
                .center()
                .radius(radius::MD)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .border(1.0, p.accent)
                .on_press(move |s: &mut S, tx: &mut Tx| on_bottom(s, tx))
                .child(
                    text(format!("↓ {} lines · Bottom", snap.display_offset))
                        .font(type_::LABEL)
                        .color(p.accent)
                        .a11y_hidden(),
                ),
        );
    }

    root = root.child(viewport);

    if let Some(code) = tab.exited_code {
        root = root.child(
            row()
                .key(prefixed_key(key_prefix, "terminal-exit-banner"))
                .w_full()
                .h(24.0)
                .px(space::S3)
                .center_y()
                .fill(p.bg_panel)
                .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
                .child(
                    text(format!("Process exited with code {code}"))
                        .font(type_::LABEL)
                        .color(if code == 0 { p.text_dim } else { p.red }),
                ),
        );
    }

    if let Some(foot) = footer {
        root = root.child(foot);
    }

    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    struct TestApp {
        mgr: TerminalManager,
    }

    fn hooks() -> TerminalHooks<TestApp> {
        TerminalHooks {
            get: Rc::new(|s| &s.mgr),
            get_find_mut: Rc::new(|s| &mut s.mgr.find.query),
            get_tab_rename_mut: Rc::new(|s| &mut s.mgr.tab_rename.edit),
            has_project: Rc::new(|_| false),
            on_new_tab: Rc::new(|_, _| {}),
            on_new_agent: Rc::new(|_, _| {}),
            on_new_shell: Rc::new(|_, _| {}),
            on_open_folder: Rc::new(|_, _| {}),
            on_activate_tab: Rc::new(|s, idx, _| s.mgr.activate_tab(idx)),
            on_close_tab: Rc::new(|s, idx, _| s.mgr.close_tab(idx)),
            on_move_tab: Rc::new(|s, from, to, _| s.mgr.move_tab(from, to)),
            on_begin_tab_rename: Rc::new(|s, idx, _| {
                s.mgr.start_tab_rename(idx);
            }),
            on_commit_tab_rename: Rc::new(|s, _| {
                s.mgr.commit_tab_rename();
            }),
            on_cancel_tab_rename: Rc::new(|s, _| s.mgr.cancel_tab_rename()),
            on_tab_context_menu: Rc::new(|_, _, _, _, _| {}),
            on_toggle_find: Rc::new(|s, _| {
                s.mgr.toggle_find();
            }),
            on_find_step: Rc::new(|s, dir, _| s.mgr.step_find(dir)),
            on_jump_bottom: Rc::new(|s, _| s.mgr.scroll_active_to_bottom()),
            on_viewport_layout: Rc::new(|s, rect, _| {
                s.mgr.resize_active_to_pixels(rect[2], rect[3]);
            }),
            on_wheel: Rc::new(|s, ev, _| s.mgr.handle_wheel(ev.dy, ev.x, ev.y)),
            on_focus: Rc::new(|_, _| {}),
            on_key: Rc::new(|s, ev, _| s.mgr.send_key(ev)),
            on_paste: Rc::new(|s, txt, _| s.mgr.send_paste(&txt)),
            on_selection_drag: Rc::new(|s, phase, x, y, dx, dy, clicks, _shift, _| {
                if s.mgr.handle_mouse_event(phase, x, y, false) {
                    return;
                }
                match phase {
                    Phase::Down => s.mgr.start_selection(x, y, clicks),
                    Phase::Move => s.mgr.update_selection(x, y),
                    Phase::Up if clicks == 1 && (x - dx).hypot(y - dy) < 3.0 => {
                        s.mgr.clear_selection();
                    }
                    Phase::Up => {}
                }
            }),
            on_selection_drag_cancel: Rc::new(|s, _| s.mgr.end_selection_drag()),
            on_copy: Rc::new(|_, _| {}),
            on_select_all: Rc::new(|s, _| s.mgr.select_all()),
            on_open_link: Rc::new(|_, _, _| {}),
            on_transcript_fold: Rc::new(|s, id, _| s.mgr.send_transcript_fold(id)),
            is_ime_active: Rc::new(|_| true),
            is_drop_hover: Rc::new(|_| false),
            on_drop_hover: Rc::new(|_, _, _| {}),
            on_drop_files: Rc::new(|_, _, _| {}),
            on_context_menu: Rc::new(|_, _, _| {}),
            is_expanded: Rc::new(|_| false),
            on_toggle_expand: Rc::new(|_, _| {}),
            on_minimize: Rc::new(|_, _| {}),
        }
    }

    #[test]
    fn terminal_pane_renders_ansi_grid_tabs_and_find_bar_in_rune_runtime() {
        let mut mgr = TerminalManager::new(None);
        mgr.seed_demo_tab("zsh", b"\x1b[32mok\x1b[0m selt-terminal rendered\r\n$ ");
        mgr.find.open = true;
        mgr.find.query.text = "selt-terminal".into();
        mgr.refresh_find();

        let mut rt = Runtime::new(
            TestApp { mgr },
            |s, _| terminal_pane(s, ThemeId::Dark, &hooks()),
            (640.0, 480.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        assert!(rt.presented("terminal-pane").is_some());
        assert!(rt.presented("terminal-tabs").is_some());
        assert!(rt.presented("terminal-tab-0").is_some());
        assert!(rt.presented("terminal-find-bar").is_some());
        assert!(rt.presented("terminal-viewport").is_some());
        assert!(rt.presented("terminal-cursor").is_some());

        rt.click("terminal-find-close");
        assert!(!rt.state.mgr.find.open);
        assert!(rt.find("terminal-find-bar").is_none());
    }

    #[test]
    fn terminal_cursor_tracks_shaped_text_width_when_typing_and_deleting() {
        let mut mgr = TerminalManager::new(None);
        // Simulate a 40-char agent composer line with right border and cursor at end of text.
        let typed = "probando el cursor escribiendo y borrando";
        let line = format!("│ {typed}          │");
        let col_1based = 3 + typed.chars().count(); // 1-based col right after `typed`
        let vt = format!("\x1b[1;1H{line}\x1b[1;{col_1based}H\x1b[?25h");
        mgr.seed_demo_tab("agent", vt.as_bytes());

        let mut rt = Runtime::new(
            TestApp { mgr },
            |s, _| terminal_pane(s, ThemeId::Dark, &hooks()),
            (720.0, 480.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let vp_rect = rt.presented("terminal-viewport").unwrap().0;
        let cur_rect = rt.presented("terminal-cursor").unwrap().0;
        let mono = TextStyle::new(13.0, 400.0).family(code_font_family(""));
        let expected_prefix = format!("│ {typed}");
        let expected_x = vp_rect[0] + 12.0 + rune::text::advance(&expected_prefix, mono);
        assert!(
            (cur_rect[0] - expected_x).abs() < 0.75,
            "cursor x {} must match shaped prefix x {} (diff={})",
            cur_rect[0],
            expected_x,
            cur_rect[0] - expected_x
        );

        // Now simulate deleting 10 chars with Backspace and verify cursor tracks back identically.
        let shorter = &typed[..typed.len() - 10];
        let shorter_col = 3 + shorter.chars().count();
        let vt2 = format!("\x1b[1;1H│ {shorter}                    │\x1b[1;{shorter_col}H");
        rt.update(|s, _| {
            s.mgr
                .active_tab_mut()
                .unwrap()
                .emulator
                .feed_bytes(vt2.as_bytes());
        });
        rt.frame(0.016);

        let cur_rect2 = rt.presented("terminal-cursor").unwrap().0;
        let expected_prefix2 = format!("│ {shorter}");
        let expected_x2 = vp_rect[0] + 12.0 + rune::text::advance(&expected_prefix2, mono);
        assert!(
            (cur_rect2[0] - expected_x2).abs() < 0.75,
            "after backspace cursor x {} must match shaped prefix x {}",
            cur_rect2[0],
            expected_x2
        );

        // Edge cases: trailing spaces (no right border), accents, emoji, bold span, and 2x scale.
        let vt_spaces = "\x1b[2J\x1b[1;1H$ echo   \x1b[1;10H";
        rt.update(|s, _| {
            s.mgr
                .active_tab_mut()
                .unwrap()
                .emulator
                .feed_bytes(vt_spaces.as_bytes());
        });
        rt.frame(0.032);
        let cur_spaces = rt.presented("terminal-cursor").unwrap().0;
        let (cell_w, _) = rt.state.mgr.cell_metrics();
        let expected_spaces_x =
            vp_rect[0] + 12.0 + rune::text::advance("$ echo", mono) + 3.0 * cell_w;
        assert!(
            (cur_spaces[0] - expected_spaces_x).abs() < 0.75,
            "trailing spaces cursor x {} must match {}",
            cur_spaces[0],
            expected_spaces_x
        );

        // Emoji + Spanish accents + bold bash prefix on composer line (`│ !café 🚀 ok` = 13 cols -> 1-based col 14).
        let vt_rich = "\x1b[2J\x1b[1;1H│ \x1b[1m!café 🚀 ok\x1b[0m        │\x1b[1;14H";
        rt.update(|s, _| {
            s.mgr
                .active_tab_mut()
                .unwrap()
                .emulator
                .feed_bytes(vt_rich.as_bytes());
        });
        rt.frame(0.048);
        let cur_rich = rt.presented("terminal-cursor").unwrap().0;
        let bold_start = "│ ".len();
        let rich_prefix = "│ !café 🚀 ok";
        let expected_rich_x = vp_rect[0]
            + 12.0
            + rune::text::measure(
                rich_prefix,
                &[rune::Span::new(bold_start, rich_prefix.len()).bold()],
                mono,
                None,
            )
            .0;
        assert!(
            (cur_rich[0] - expected_rich_x).abs() < 0.75,
            "rich bold+emoji cursor x {} must match {}",
            cur_rich[0],
            expected_rich_x
        );
    }

    #[test]
    fn wide_cursor_uses_two_cells_and_scrollback_shows_thumb_and_bottom_right_pill() {
        let mut mgr = TerminalManager::new(None);
        let mut vt = String::new();
        for i in 0..45 {
            vt.push_str(&format!("history line {i:02}\r\n"));
        }
        // Place cursor directly on a 2-cell wide CJK glyph ('漢').
        vt.push_str("ab漢cd\x1b[24;3H");
        mgr.seed_demo_tab("zsh", vt.as_bytes());

        let mut rt = Runtime::new(
            TestApp { mgr },
            |s, _| terminal_pane(s, ThemeId::Dark, &hooks()),
            (640.0, 480.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);

        let (cell_w, _) = rt.state.mgr.cell_metrics();
        let cur_rect = rt.presented("terminal-cursor").unwrap().0;
        assert!(
            (cur_rect[2] - cell_w * 2.0).abs() < 0.5,
            "cursor on wide glyph must be 2 cells wide: got {}, expected {}",
            cur_rect[2],
            cell_w * 2.0
        );
        assert!(
            rt.presented("terminal-scrollbar-thumb").is_some(),
            "scrollbar thumb must render when scrollback exists"
        );
        assert!(rt.presented("terminal-scroll-bottom").is_none());

        // Scroll up into history -> bottom-right jump-to-bottom pill appears.
        rt.update(|s, _| s.mgr.scroll_active(10));
        rt.frame(0.016);
        let vp_rect = rt.presented("terminal-viewport").unwrap().0;
        let pill_rect = rt
            .presented("terminal-scroll-bottom")
            .expect("jump-to-bottom pill when scrolled up")
            .0;
        assert!(
            pill_rect[0] > vp_rect[0] + vp_rect[2] * 0.5,
            "jump-to-bottom pill should be on the right side: pill={pill_rect:?} vp={vp_rect:?}"
        );
        assert!(
            pill_rect[1] > vp_rect[1] + vp_rect[3] * 0.5,
            "jump-to-bottom pill should be near the bottom: pill={pill_rect:?} vp={vp_rect:?}"
        );

        // Clicking the pill jumps back to live bottom and hides the pill.
        rt.click("terminal-scroll-bottom");
        rt.frame(0.032);
        assert_eq!(
            rt.state.mgr.active_tab().unwrap().emulator.display_offset(),
            0
        );
        assert!(rt.presented("terminal-scroll-bottom").is_none());
    }

    #[test]
    fn scrollbar_thumb_never_overflows_small_track_height() {
        let mut mgr = TerminalManager::new(None);
        let mut vt = String::new();
        for i in 0..200 {
            vt.push_str(&format!("history line {i:03}\r\n"));
        }
        mgr.seed_demo_tab("zsh", vt.as_bytes());
        mgr.resize_active_to_pixels(640.0, 90.0);

        let mut rt = Runtime::new(
            TestApp { mgr },
            |s, _| terminal_pane(s, ThemeId::Dark, &hooks()),
            (640.0, 120.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.frame(0.016);

        let track = rt
            .presented("terminal-scrollbar-track")
            .expect("scrollbar track")
            .0;
        let thumb = rt
            .presented("terminal-scrollbar-thumb")
            .expect("scrollbar thumb")
            .0;
        assert!(
            thumb[1] >= track[1] - 0.5 && thumb[1] + thumb[3] <= track[1] + track[3] + 0.5,
            "scrollbar thumb {thumb:?} overflowed track {track:?}"
        );
    }

    #[test]
    fn row_memo_keys_are_partitioned_by_prefix_and_reused() {
        let agent0 = row_memo_key("", 0);
        let shell0 = row_memo_key("shell-", 0);
        assert_ne!(agent0.as_ref(), shell0.as_ref());
        let shell2a = row_memo_key("shell-", 2);
        let shell2b = row_memo_key("shell-", 2);
        assert!(Rc::ptr_eq(&shell2a, &shell2b));
    }
}
