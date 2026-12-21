//! Settings > Agent & Alerts viewer and deleter for persistent `user` and `project` memories.
//!
//! Reads cached entries populated off `view()` via `refresh_settings_memories()`,
//! reusing `selt_shared::memory` as the single canonical owner.

use rune::tok::{TextStyle, radius, type_};
use rune::{Cursor, El, col, el, row, text};
use selt_editor::kit::SeltPalette;
use selt_shared::memory::{MemoryEntry, MemoryScope, clear_memories, delete_memory, list_memories};
use selt_shared::project_keys::GENERAL_WORKSPACE_KEY;

use crate::app::AppState;
use crate::notifications::ToastTone;
use crate::settings::{choice_pill, group_label};

pub(crate) struct SettingsMemoriesState {
    pub(crate) scope: MemoryScope,
    pub(crate) user_memories: Vec<MemoryEntry>,
    pub(crate) project_memories: Vec<MemoryEntry>,
    pub(crate) expanded: Option<(MemoryScope, String)>,
    pub(crate) confirm_clear: Option<MemoryScope>,
}

impl Default for SettingsMemoriesState {
    fn default() -> Self {
        Self {
            scope: MemoryScope::Project,
            user_memories: Vec::new(),
            project_memories: Vec::new(),
            expanded: None,
            confirm_clear: None,
        }
    }
}

impl AppState {
    fn settings_memories_root(&self) -> std::path::PathBuf {
        self.workspace.data_dir().join("memories")
    }

    pub(crate) fn refresh_settings_memories(&mut self) {
        let root = self.settings_memories_root();
        let proj_key = self.active_project_key();
        let proj_opt = (proj_key != GENERAL_WORKSPACE_KEY).then_some(proj_key.as_str());
        self.settings_memories.user_memories = list_memories(&root, Some(MemoryScope::User), None);
        self.settings_memories.project_memories =
            list_memories(&root, Some(MemoryScope::Project), proj_opt);
        if let Some((exp_scope, ref exp_slug)) = self.settings_memories.expanded {
            let still_exists = match exp_scope {
                MemoryScope::User => &self.settings_memories.user_memories,
                MemoryScope::Project => &self.settings_memories.project_memories,
            }
            .iter()
            .any(|e| e.slug == *exp_slug);
            if !still_exists {
                self.settings_memories.expanded = None;
            }
        }
        self.settings_memories.confirm_clear = None;
    }

    pub(crate) fn select_settings_memory_scope(&mut self, scope: MemoryScope) {
        self.settings_memories.scope = scope;
        self.settings_memories.confirm_clear = None;
    }

    pub(crate) fn toggle_settings_memory_expanded(&mut self, scope: MemoryScope, slug: &str) {
        let key = (scope, slug.to_string());
        if self.settings_memories.expanded.as_ref() == Some(&key) {
            self.settings_memories.expanded = None;
        } else {
            self.settings_memories.expanded = Some(key);
        }
    }

    pub(crate) fn delete_settings_memory(&mut self, scope: MemoryScope, slug: &str) {
        let root = self.settings_memories_root();
        let proj_key = self.active_project_key();
        let proj_opt = (scope == MemoryScope::Project && proj_key != GENERAL_WORKSPACE_KEY)
            .then_some(proj_key.as_str());
        match delete_memory(&root, scope, proj_opt, slug) {
            Ok(_) => {
                self.refresh_settings_memories();
                self.push_success_toast(format!("Deleted {} memory '{slug}'", scope.as_str()));
            }
            Err(err) => {
                self.push_toast(ToastTone::Error, format!("Delete memory failed: {err}"));
            }
        }
    }

    pub(crate) fn clear_settings_memories_step(&mut self, scope: MemoryScope) {
        let count = match scope {
            MemoryScope::User => self.settings_memories.user_memories.len(),
            MemoryScope::Project => self.settings_memories.project_memories.len(),
        };
        if count == 0 {
            self.settings_memories.confirm_clear = None;
            return;
        }
        if self.settings_memories.confirm_clear != Some(scope) {
            self.settings_memories.confirm_clear = Some(scope);
            self.push_toast(
                ToastTone::Warning,
                format!(
                    "Click Confirm clear to delete {count} {} memor{}",
                    scope.as_str(),
                    if count == 1 { "y" } else { "ies" }
                ),
            );
            return;
        }
        let root = self.settings_memories_root();
        let proj_key = self.active_project_key();
        let proj_opt = (scope == MemoryScope::Project && proj_key != GENERAL_WORKSPACE_KEY)
            .then_some(proj_key.as_str());
        match clear_memories(&root, scope, proj_opt) {
            Ok(removed) => {
                self.refresh_settings_memories();
                self.push_success_toast(format!(
                    "Cleared {removed} {} memor{}",
                    scope.as_str(),
                    if removed == 1 { "y" } else { "ies" }
                ));
            }
            Err(err) => {
                self.settings_memories.confirm_clear = None;
                self.push_toast(ToastTone::Error, format!("Clear memories failed: {err}"));
            }
        }
    }
}

pub(crate) fn agent_memories_section(state: &AppState, p: SeltPalette) -> El {
    let mem = &state.settings_memories;
    let scope = mem.scope;
    let entries = match scope {
        MemoryScope::User => &mem.user_memories,
        MemoryScope::Project => &mem.project_memories,
    };
    let is_general = state.active_project_key() == GENERAL_WORKSPACE_KEY;
    let armed_clear = mem.confirm_clear == Some(scope);
    let has_entries = !entries.is_empty();

    let clear_btn = {
        let label = if armed_clear {
            "Confirm clear"
        } else {
            "Clear all"
        };
        let btn = el()
            .key("memory-clear-all")
            .role("button")
            .label(format!("Clear all {} memories", scope.as_str()))
            .focusable(has_entries)
            .h(22.0)
            .px(8.0)
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .fill(if has_entries {
                p.red.alpha(if armed_clear { 0.22 } else { 0.12 })
            } else {
                p.bg_raised
            })
            .child(
                text(label)
                    .font(type_::LABEL)
                    .color(if has_entries {
                        p.red
                    } else {
                        p.text_dim.alpha(0.55)
                    })
                    .a11y_hidden(),
            );
        if has_entries {
            btn.cursor(Cursor::Pointer)
                .hover(p.red.alpha(0.24))
                .on_press(move |s: &mut AppState| s.clear_settings_memories_step(scope))
        } else {
            btn
        }
    };

    let scope_pills = row()
        .w_full()
        .gap(6.0)
        .child(choice_pill(
            "memory-scope-project".into(),
            &format!("Project ({})", mem.project_memories.len()),
            TextStyle::new(11.0, 500.0),
            scope == MemoryScope::Project,
            p,
            |s, _| s.select_settings_memory_scope(MemoryScope::Project),
        ))
        .child(choice_pill(
            "memory-scope-user".into(),
            &format!("User ({})", mem.user_memories.len()),
            TextStyle::new(11.0, 500.0),
            scope == MemoryScope::User,
            p,
            |s, _| s.select_settings_memory_scope(MemoryScope::User),
        ));

    let mut box_el = col()
        .key("settings-memories-box")
        .w_full()
        .gap(8.0)
        .padding(14.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            row()
                .w_full()
                .center_y()
                .justify_between()
                .child(group_label("SAVED MEMORIES", p))
                .child(clear_btn),
        )
        .child(scope_pills);

    if entries.is_empty() {
        let empty_msg = if scope == MemoryScope::Project && is_general {
            "Open a project folder to view project memories. Use User scope for global preferences."
        } else if scope == MemoryScope::Project {
            "No saved memories for this project yet."
        } else {
            "No saved user memories yet."
        };
        box_el = box_el.child(
            text(empty_msg)
                .key("settings-memories-empty")
                .font(type_::BODY)
                .color(p.text_dim)
                .wrap(),
        );
        return box_el;
    }

    let mono = TextStyle::new(10.5, 500.0).mono();
    for (idx, entry) in entries.iter().enumerate() {
        let expanded = mem
            .expanded
            .as_ref()
            .is_some_and(|(s, slug)| *s == entry.scope && slug == &entry.slug);
        let slug_toggle = entry.slug.clone();
        let slug_remove = entry.slug.clone();
        let entry_scope = entry.scope;

        let mut card = col()
            .key(format!("memory-item-{idx}"))
            .w_full()
            .min_w(0.0)
            .px(10.0)
            .py(8.0)
            .gap(4.0)
            .radius(radius::SM)
            .fill(p.bg_raised)
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(8.0)
                    .child(
                        row()
                            .key(format!("memory-toggle-{idx}"))
                            .role("button")
                            .label(format!("Toggle memory {}", entry.title))
                            .focusable(true)
                            .grow(1.0)
                            .min_w(0.0)
                            .center_y()
                            .gap(8.0)
                            .cursor(Cursor::Pointer)
                            .on_press(move |s: &mut AppState| {
                                s.toggle_settings_memory_expanded(entry_scope, &slug_toggle);
                            })
                            .child(
                                text(if expanded { "▾" } else { "▸" })
                                    .font(mono)
                                    .color(p.text_dim)
                                    .shrink_by(0.0)
                                    .a11y_hidden(),
                            )
                            .child(
                                text(entry.title.clone())
                                    .font(TextStyle::new(12.0, 600.0))
                                    .color(p.text)
                                    .min_w(0.0)
                                    .truncate()
                                    .a11y_hidden(),
                            )
                            .child(
                                el().px(5.0)
                                    .py(1.0)
                                    .radius(4.0)
                                    .shrink_by(0.0)
                                    .fill(p.bg)
                                    .child(
                                        text(entry.slug.clone())
                                            .font(mono)
                                            .color(p.text_dim)
                                            .a11y_hidden(),
                                    ),
                            ),
                    )
                    .child(
                        el().key(format!("memory-remove-{idx}"))
                            .role("button")
                            .label(format!("Remove memory {}", entry.slug))
                            .focusable(true)
                            .h(20.0)
                            .px(6.0)
                            .shrink_by(0.0)
                            .center()
                            .radius(4.0)
                            .cursor(Cursor::Pointer)
                            .hover(p.bg_hover)
                            .on_press(move |s: &mut AppState| {
                                s.delete_settings_memory(entry_scope, &slug_remove);
                            })
                            .child(text("Remove").font(type_::LABEL).color(p.red).a11y_hidden()),
                    ),
            )
            .child(
                text(entry.summary.clone())
                    .font(TextStyle::new(11.5, 400.0))
                    .color(p.text_dim)
                    .wrap(),
            );
        if expanded {
            card = card.child(
                el().key(format!("memory-body-{idx}"))
                    .w_full()
                    .mt(4.0)
                    .px(10.0)
                    .py(8.0)
                    .radius(4.0)
                    .fill(p.bg)
                    .child(
                        text(entry.content.clone())
                            .font(TextStyle::new(11.0, 400.0).mono())
                            .color(p.text)
                            .wrap(),
                    ),
            );
        }
        box_el = box_el.child(card);
    }

    box_el
}
