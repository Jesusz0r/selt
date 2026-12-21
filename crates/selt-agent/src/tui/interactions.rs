//! TUI interaction helpers: `Ctrl+R` reverse-i-search, `Ctrl+P` model cycling,
//! entry-specific OSC 8 fold toggling, and attached image management.

use crate::host_images::{AttachedImage, MAX_ATTACHED_IMAGES};
use crate::tui::state::{TranscriptEntry, TuiAction, TuiApp};
use crate::tui::term::TuiKey;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReverseSearchState {
    pub query: String,
    pub match_offset: usize,
    pub saved_composer: String,
    pub saved_cursor: usize,
}

impl TuiApp {
    pub(crate) fn alloc_entry_id(&mut self) -> u64 {
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        id
    }

    pub fn collapse_streaming_thinking(&mut self) {
        let mut collapsed = false;
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            if let TranscriptEntry::Thinking {
                expanded,
                manual_override,
                streaming,
                ..
            } = entry
                && *streaming
            {
                *streaming = false;
                if !*manual_override && *expanded {
                    *expanded = false;
                    self.render_cache.borrow_mut().invalidate_entry(idx);
                    collapsed = true;
                }
            }
        }
        if collapsed {
            self.render_cache.borrow_mut().invalidate_entry(target_idx);
            self.transcript_selection = None;
            if !self.follow.get() {
                let mut vp = self.transcript_viewport.get();
                if vp.width > 0 {
                    vp.total = self.render_cache.borrow_mut().sync(
                        &self.entries,
                        vp.width,
                        self.thinking_visible,
                    );
                    let max_top = vp.max_scroll();
                    let cur = self.scroll_top.get();
                    if cur >= max_top {
                        self.follow.set(true);
                        self.scroll_top.set(max_top);
                        vp.start = max_top;
                    } else {
                        vp.start = cur;
                    }
                    self.transcript_viewport.set(vp);
                }
            }
        }
    }

    fn toggle_fold_at_index(&mut self, target_idx: usize) -> bool {
        let mut vp = self.transcript_viewport.get();
        let was_following = self.follow.get();
        let (old_start, old_header_line) = if vp.width > 0 && vp.height > 0 {
            let mut cache = self.render_cache.borrow_mut();
            let old_total = cache.sync(&self.entries, vp.width, self.thinking_visible);
            let start = if was_following {
                old_total.saturating_sub(vp.height)
            } else {
                vp.start
            };
            (start, cache.entry_line_span(target_idx).map(|(_, h, _)| h))
        } else {
            (vp.start, None)
        };

        let now_expanded = match self.entries.get_mut(target_idx) {
            Some(TranscriptEntry::Thinking {
                expanded,
                manual_override,
                ..
            }) => {
                *expanded = !*expanded;
                *manual_override = true;
                *expanded
            }
            Some(TranscriptEntry::Tool { expanded, .. })
            | Some(TranscriptEntry::SessionMessage { expanded, .. }) => {
                *expanded = !*expanded;
                *expanded
            }
            _ => return false,
        };
        self.render_cache.borrow_mut().invalidate_entry(target_idx);
        self.transcript_selection = None;

        if vp.width > 0 && vp.height > 0 {
            let (new_total, new_span) = {
                let mut cache = self.render_cache.borrow_mut();
                let total = cache.sync(&self.entries, vp.width, self.thinking_visible);
                (total, cache.entry_line_span(target_idx))
            };
            let new_max_top = new_total.saturating_sub(vp.height);
            if now_expanded {
                if let Some((_, header_line, end_line)) = new_span {
                    if was_following && header_line >= new_max_top {
                        self.follow.set(true);
                        self.scroll_top.set(new_max_top);
                        vp.start = new_max_top;
                    } else {
                        let rel_row = old_header_line.and_then(|h| h.checked_sub(old_start));
                        let base_start = if was_following {
                            header_line.saturating_sub(rel_row.unwrap_or(0))
                        } else {
                            old_start
                        };
                        let want_end = end_line.min(header_line.saturating_add(vp.height));
                        let min_start_for_body = want_end.saturating_sub(vp.height);
                        let desired = base_start
                            .max(min_start_for_body)
                            .min(header_line)
                            .min(new_max_top);
                        self.follow.set(desired >= new_max_top);
                        self.scroll_top.set(desired);
                        vp.start = desired;
                    }
                }
            } else if was_following {
                self.scroll_top.set(new_max_top);
                vp.start = new_max_top;
            } else {
                let desired = old_start.min(new_max_top);
                self.follow.set(desired >= new_max_top);
                self.scroll_top.set(desired);
                vp.start = desired;
            }
            vp.total = new_total;
            self.transcript_viewport.set(vp);
        }
        true
    }

    /// Fold/unfold the most recent thinking or tool entry in the transcript.
    pub fn toggle_latest_foldable(&mut self) -> bool {
        let target_idx = self.entries.iter().rposition(|entry| match entry {
            TranscriptEntry::Thinking { text, .. } => self.thinking_visible && !text.is_empty(),
            TranscriptEntry::Tool { .. } | TranscriptEntry::SessionMessage { .. } => true,
            _ => false,
        });
        target_idx.is_some_and(|idx| self.toggle_fold_at_index(idx))
    }

    /// Toggle the exact foldable thinking/tool entry identified by an OSC 8
    /// `selt-transcript://<id>` link, falling back to the latest foldable entry
    /// only when no numeric entry ID is provided.
    pub fn toggle_fold_by_id(&mut self, raw_id: &str) -> bool {
        let cleaned = raw_id
            .trim()
            .strip_prefix("selt-transcript://")
            .unwrap_or(raw_id.trim());
        if let Ok(target_id) = cleaned.parse::<u64>() {
            let target_idx = self.entries.iter().rposition(|entry| match entry {
                TranscriptEntry::Thinking { entry_id, .. }
                | TranscriptEntry::Tool { entry_id, .. }
                | TranscriptEntry::SessionMessage { entry_id, .. } => *entry_id == target_id,
                _ => false,
            });
            return target_idx.is_some_and(|idx| self.toggle_fold_at_index(idx));
        }
        self.toggle_latest_foldable()
    }

    pub fn attach_images(&mut self, images: Vec<AttachedImage>) -> usize {
        let mut added = 0usize;
        for img in images {
            if self.attached_images.len() >= MAX_ATTACHED_IMAGES {
                break;
            }
            self.attached_images.push(img);
            added += 1;
        }
        added
    }

    pub fn take_attached_images(&mut self) -> Vec<AttachedImage> {
        std::mem::take(&mut self.attached_images)
    }

    pub fn pop_last_attached_image(&mut self) -> Option<AttachedImage> {
        self.attached_images.pop()
    }

    /// Cycle directly to the next authenticated model (`Ctrl+P` parity).
    pub fn cycle_next_model(&mut self) -> TuiAction {
        if self.secret_prompt_for.is_some() || self.choice.is_some() {
            return TuiAction::None;
        }
        let rows = self.model_picker_rows();
        if rows.is_empty() {
            return TuiAction::RunSlash("/models".to_string());
        }
        let current_name = self
            .provider
            .map(|p| format!("{}/{}", p.as_str(), self.model));
        let pos = current_name
            .as_deref()
            .and_then(|cur| rows.iter().position(|r| r.name == cur))
            .map(|i| (i + 1) % rows.len())
            .unwrap_or(0);
        TuiAction::RunSlash(rows[pos].submit.clone())
    }

    /// Return all matching history entries (newest first) for the active reverse search query.
    pub fn reverse_search_matches(&self) -> Vec<&str> {
        let Some(ref rs) = self.reverse_search else {
            return Vec::new();
        };
        let needle = rs.query.to_ascii_lowercase();
        self.history
            .iter()
            .rev()
            .filter(|item| needle.is_empty() || item.to_ascii_lowercase().contains(&needle))
            .map(String::as_str)
            .collect()
    }

    pub fn current_reverse_match(&self) -> Option<&str> {
        let rs = self.reverse_search.as_ref()?;
        let matches = self.reverse_search_matches();
        if matches.is_empty() {
            return None;
        }
        Some(matches[rs.match_offset % matches.len()])
    }

    pub(crate) fn start_or_advance_reverse_search(&mut self) {
        if self.secret_prompt_for.is_some() || self.choice.is_some() {
            return;
        }
        if let Some(ref mut rs) = self.reverse_search {
            rs.match_offset = rs.match_offset.saturating_add(1);
        } else {
            self.reverse_search = Some(ReverseSearchState {
                query: String::new(),
                match_offset: 0,
                saved_composer: self.composer.clone(),
                saved_cursor: self.cursor_chars,
            });
        }
    }

    pub(crate) fn handle_reverse_search_key(&mut self, key: TuiKey) -> TuiAction {
        match key {
            TuiKey::CtrlR | TuiKey::Up => {
                if let Some(ref mut rs) = self.reverse_search {
                    rs.match_offset = rs.match_offset.saturating_add(1);
                }
                TuiAction::None
            }
            TuiKey::Down => {
                if let Some(ref mut rs) = self.reverse_search {
                    rs.match_offset = rs.match_offset.saturating_sub(1);
                }
                TuiAction::None
            }
            TuiKey::Esc | TuiKey::CtrlC => {
                if let Some(rs) = self.reverse_search.take() {
                    self.composer = rs.saved_composer;
                    self.cursor_chars = rs.saved_cursor.min(self.composer.chars().count());
                }
                TuiAction::None
            }
            TuiKey::Backspace => {
                if let Some(ref mut rs) = self.reverse_search {
                    rs.query.pop();
                    rs.match_offset = 0;
                }
                TuiAction::None
            }
            TuiKey::Char(ch) => {
                if let Some(ref mut rs) = self.reverse_search {
                    rs.query.push(ch);
                    rs.match_offset = 0;
                }
                TuiAction::None
            }
            TuiKey::Enter | TuiKey::Tab | TuiKey::Right => {
                let chosen = self.current_reverse_match().map(ToString::to_string);
                let saved = self.reverse_search.take();
                if let Some(line) = chosen {
                    self.composer = line;
                    self.cursor_chars = self.composer.chars().count();
                } else if let Some(rs) = saved {
                    self.composer = rs.saved_composer;
                    self.cursor_chars = rs.saved_cursor.min(self.composer.chars().count());
                }
                TuiAction::None
            }
            other => {
                // Accept current match (if any) and process key normally.
                if let Some(line) = self.current_reverse_match().map(ToString::to_string) {
                    self.composer = line;
                    self.cursor_chars = self.composer.chars().count();
                }
                self.reverse_search = None;
                self.handle_key(other)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_matter::{FrontMatterDiagnostics, InstructionLoad};
    use crate::models::EffortLevel;
    use crate::tui::selection::{TranscriptPos, TranscriptSelection, TranscriptSelectionMode};
    use crate::tui::state::TuiSessionConfig;
    use selt_shared::permissions::AgentPermissionMode;
    use std::path::PathBuf;

    fn test_app() -> TuiApp {
        TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: PathBuf::from("."),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        })
    }

    #[test]
    fn toggle_latest_foldable_clears_transcript_selection_only_when_toggled() {
        let mut app = test_app();
        let sel = TranscriptSelection {
            anchor: TranscriptPos { line: 0, col: 0 },
            focus: TranscriptPos { line: 0, col: 4 },
            mode: TranscriptSelectionMode::Char,
            width: 80,
        };
        app.push_user("hello");
        app.transcript_selection = Some(sel);
        assert!(!app.toggle_latest_foldable());
        assert!(app.transcript_selection.is_some());

        let eid = app.alloc_entry_id();
        app.entries.push(TranscriptEntry::Tool {
            entry_id: eid,
            call_id: None,
            name: "read_file".into(),
            path: Some("README.md".into()),
            output: "ok".into(),
            ok: true,
            expanded: false,
        });
        app.transcript_selection = Some(sel);
        assert!(app.toggle_latest_foldable());
        assert!(app.transcript_selection.is_none());
    }
}
