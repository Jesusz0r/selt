//! Explorer keyboard navigation, roving selection, and type-ahead name search.
//!
//! 1:1 port of `v0.1.80:src/components/explorer-keyboard.ts` and the navigation
//! helpers in `v0.1.80:src/explorer-file.ts`.

use std::time::{Duration, Instant};

use rune::{Key, KeyEvent, Tx};
use selt_runtime::workspace::TreeNode;

use crate::app::{ActivePane, AppState};

const TYPE_AHEAD_RESET: Duration = Duration::from_millis(700);

#[derive(Clone, Debug, Default)]
pub(crate) struct ExplorerKbdState {
    pub(crate) selected_rel: Option<String>,
    type_buffer: String,
    type_updated_at: Option<Instant>,
}

impl ExplorerKbdState {
    pub(crate) fn reset(&mut self) {
        self.selected_rel = None;
        self.reset_type_ahead();
    }

    pub(crate) fn select(&mut self, rel: String) {
        self.selected_rel = Some(rel);
    }

    pub(crate) fn reset_type_ahead(&mut self) {
        self.type_buffer.clear();
        self.type_updated_at = None;
    }

    fn expire_type_ahead_if_stale(&mut self, now: Instant) {
        if let Some(prev) = self.type_updated_at
            && now.duration_since(prev) >= TYPE_AHEAD_RESET
        {
            self.reset_type_ahead();
        }
    }
}

/// Parent directory relative path of `rel_path` (`None` for top-level entries).
pub(crate) fn parent_row_rel(rel_path: &str) -> Option<&str> {
    let trimmed = rel_path.trim_end_matches('/');
    trimmed
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .filter(|p| !p.is_empty())
}

/// Next index matching `buffer` (case-insensitive prefix) wrapping after `from`.
/// Falls back to the first character when a multi-character buffer matches nothing.
pub(crate) fn find_type_ahead_index(names: &[&str], from: usize, buffer: &str) -> Option<usize> {
    let query = buffer.to_lowercase();
    if query.is_empty() || names.is_empty() {
        return None;
    }
    let search = |needle: &str| -> Option<usize> {
        for step in 1..=names.len() {
            let index = (from + step) % names.len();
            if names[index].to_lowercase().starts_with(needle) {
                return Some(index);
            }
        }
        None
    };
    if let Some(hit) = search(&query) {
        return Some(hit);
    }
    let mut chars = query.chars();
    let first = chars.next()?;
    if chars.next().is_some() {
        let mut buf = [0u8; 4];
        search(first.encode_utf8(&mut buf))
    } else {
        None
    }
}

pub(crate) fn is_type_ahead_char(text: &str) -> bool {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => ch != ' ' && !ch.is_control(),
        _ => false,
    }
}

pub(crate) fn row_key_for(node: &TreeNode) -> String {
    if node.is_dir {
        format!("tree-dir-{}", node.rel_path)
    } else {
        format!("tree-file-{}", node.rel_path)
    }
}

fn focus_tree_index(state: &mut AppState, index: usize, tx: &mut Tx) {
    if let Some(node) = state.cached_tree.get(index) {
        let rel = node.rel_path.clone();
        let key = row_key_for(node);
        state.explorer_kbd.select(rel);
        let pitch = crate::explorer::EXPLORER_ROW_PITCH;
        let row_top = index as f32 * pitch;
        let row_bot = row_top + pitch;
        let vp_h = if state.explorer_viewport_h <= 0.0 {
            240.0
        } else {
            state.explorer_viewport_h
        };
        if row_top < state.explorer_scroll_y {
            state.explorer_scroll_y = row_top;
        } else if row_bot > state.explorer_scroll_y + vp_h {
            state.explorer_scroll_y = (row_bot - vp_h).max(0.0);
        }
        tx.focus_when_shown(key, true);
    }
}

fn apply_type_ahead(state: &mut AppState, from: usize, tx: &mut Tx) -> bool {
    let names: Vec<&str> = state.cached_tree.iter().map(|n| n.name.as_str()).collect();
    if let Some(hit) = find_type_ahead_index(&names, from, &state.explorer_kbd.type_buffer) {
        focus_tree_index(state, hit, tx);
        return true;
    }
    false
}

pub(crate) fn handle_tree_key(state: &mut AppState, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if state.rename_target.is_some()
        || state.new_entry_kind.is_some()
        || state.pending_delete.is_some()
    {
        return false;
    }
    if ev.mods.ctrl || ev.mods.cmd || ev.mods.alt || ev.mods.logo {
        return false;
    }
    if state.cached_tree.is_empty() {
        return false;
    }

    let now = Instant::now();
    state.explorer_kbd.expire_type_ahead_if_stale(now);

    let len = state.cached_tree.len();
    let index = state
        .explorer_kbd
        .selected_rel
        .as_deref()
        .and_then(|sel| state.cached_tree.iter().position(|n| n.rel_path == sel))
        .unwrap_or(0);
    let node = state.cached_tree[index].clone();

    match &ev.key {
        Key::Down => {
            state.explorer_kbd.reset_type_ahead();
            let next = (index + 1).min(len - 1);
            focus_tree_index(state, next, tx);
            true
        }
        Key::Up => {
            state.explorer_kbd.reset_type_ahead();
            let prev = index.saturating_sub(1);
            focus_tree_index(state, prev, tx);
            true
        }
        Key::Home => {
            state.explorer_kbd.reset_type_ahead();
            focus_tree_index(state, 0, tx);
            true
        }
        Key::End => {
            state.explorer_kbd.reset_type_ahead();
            focus_tree_index(state, len - 1, tx);
            true
        }
        Key::Right => {
            state.explorer_kbd.reset_type_ahead();
            if node.is_dir {
                if !state.expanded_dirs.contains(&node.rel_path) {
                    state.expanded_dirs.insert(node.rel_path.clone());
                    state.refresh_tree();
                    if let Some(pos) = state
                        .cached_tree
                        .iter()
                        .position(|n| n.rel_path == node.rel_path)
                    {
                        focus_tree_index(state, pos, tx);
                    }
                } else if index + 1 < len && state.cached_tree[index + 1].depth > node.depth {
                    focus_tree_index(state, index + 1, tx);
                }
            }
            true
        }
        Key::Left => {
            state.explorer_kbd.reset_type_ahead();
            if node.is_dir && state.expanded_dirs.contains(&node.rel_path) {
                state.expanded_dirs.remove(&node.rel_path);
                state.refresh_tree();
                if let Some(pos) = state
                    .cached_tree
                    .iter()
                    .position(|n| n.rel_path == node.rel_path)
                {
                    focus_tree_index(state, pos, tx);
                }
                return true;
            }
            if let Some(parent_rel) = parent_row_rel(&node.rel_path)
                && let Some(parent_idx) = state
                    .cached_tree
                    .iter()
                    .position(|n| n.rel_path == parent_rel)
            {
                focus_tree_index(state, parent_idx, tx);
            }
            true
        }
        Key::Enter => {
            state.explorer_kbd.reset_type_ahead();
            if node.is_dir {
                if !state.expanded_dirs.remove(&node.rel_path) {
                    state.expanded_dirs.insert(node.rel_path.clone());
                }
                state.refresh_tree();
                if let Some(pos) = state
                    .cached_tree
                    .iter()
                    .position(|n| n.rel_path == node.rel_path)
                {
                    focus_tree_index(state, pos, tx);
                }
            } else {
                state.active_pane = ActivePane::Editor;
                state.open_file(&node.rel_path, false);
                state.explorer_kbd.select(node.rel_path);
            }
            true
        }
        Key::Function(2) => {
            state.explorer_kbd.reset_type_ahead();
            state.explorer_kbd.select(node.rel_path.clone());
            state.start_rename_entry(&node.rel_path, node.is_dir, tx);
            true
        }
        Key::Delete => {
            state.explorer_kbd.reset_type_ahead();
            if !node.rel_path.is_empty() {
                state.explorer_kbd.select(node.rel_path.clone());
                state.request_delete_entry(&node.rel_path, node.is_dir, tx);
            }
            true
        }
        Key::Backspace => {
            // While a type-ahead search is active, Backspace edits the search
            // instead of arming a delete.
            if !state.explorer_kbd.type_buffer.is_empty() {
                state.explorer_kbd.type_buffer.pop();
                state.explorer_kbd.type_updated_at = Some(now);
                if !state.explorer_kbd.type_buffer.is_empty() {
                    apply_type_ahead(state, index, tx);
                }
                return true;
            }
            if !node.rel_path.is_empty() {
                state.explorer_kbd.select(node.rel_path.clone());
                state.request_delete_entry(&node.rel_path, node.is_dir, tx);
            }
            true
        }
        Key::Text(s) if is_type_ahead_char(s) => {
            state.explorer_kbd.type_buffer.push_str(s);
            state.explorer_kbd.type_updated_at = Some(now);
            let _ = apply_type_ahead(state, index, tx);
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_row_rel_extracts_parent_or_none() {
        assert_eq!(parent_row_rel("a/b/c.rs"), Some("a/b"));
        assert_eq!(parent_row_rel("src/main.rs"), Some("src"));
        assert_eq!(parent_row_rel("Cargo.toml"), None);
        assert_eq!(parent_row_rel(""), None);
    }

    #[test]
    fn find_type_ahead_wraps_and_falls_back_to_first_char() {
        let names = ["Cargo.toml", "src", "server.rs", "settings.rs", "README.md"];
        assert_eq!(find_type_ahead_index(&names, 0, "se"), Some(2));
        assert_eq!(find_type_ahead_index(&names, 2, "ss"), Some(3));
        assert_eq!(find_type_ahead_index(&names, 3, "c"), Some(0));
        assert_eq!(find_type_ahead_index(&names, 0, "zzz"), None);
    }

    #[test]
    fn type_ahead_char_excludes_space_and_control() {
        assert!(is_type_ahead_char("r"));
        assert!(!is_type_ahead_char(" "));
        assert!(!is_type_ahead_char(""));
        assert!(!is_type_ahead_char("ab"));
        assert!(!is_type_ahead_char("\n"));
    }
}
