//! Drag-and-drop file path normalization and quoting for terminal PTYs.
//!
//! 1:1 port of `v0.1.80:electron/terminal-drop.ts` and `quoteShellArg` from
//! `v0.1.80:shared/terminal-control.ts`.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

pub const MAX_DROP_PATHS: usize = 16;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_PATH_TOTAL_BYTES: usize = 64 * 1024;

/// Quote one argument for POSIX shell execution.
pub fn quote_posix_arg(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    out.pop();
                }
            }
            c => out.push(c.as_os_str()),
        }
    }
    out
}

/// Validate, lexically normalize, and deduplicate dropped OS file paths.
pub fn normalize_dropped_paths(raw: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    if raw.is_empty() {
        return Err("no files".to_string());
    }
    if raw.len() > MAX_DROP_PATHS {
        return Err("too many files".to_string());
    }
    let mut total = 0usize;
    for item in raw {
        let Some(s) = item.to_str() else {
            return Err("invalid dropped file".to_string());
        };
        if s.is_empty() {
            return Err("invalid dropped file".to_string());
        }
        let bytes = s.len();
        if bytes > MAX_PATH_BYTES {
            return Err("path is too long".to_string());
        }
        total += bytes;
        if total > MAX_PATH_TOTAL_BYTES {
            return Err("paths are too large".to_string());
        }
        if s.contains(['\0', '\r', '\n']) || !item.is_absolute() {
            return Err("invalid dropped file".to_string());
        }
    }
    let mut paths = Vec::with_capacity(raw.len());
    let mut seen = HashSet::with_capacity(raw.len());
    for item in raw {
        let normalized = normalize_lexical(item);
        if normalized.as_os_str().is_empty() || !seen.insert(normalized.clone()) {
            continue;
        }
        paths.push(normalized);
    }
    if paths.is_empty() {
        return Err("no files".to_string());
    }
    Ok(paths)
}

/// Quote normalized paths for POSIX shell insertion.
pub fn quote_posix_paths(paths: &[PathBuf]) -> Result<String, String> {
    if paths.is_empty() {
        return Err("no files".to_string());
    }
    let parts: Vec<String> = paths
        .iter()
        .map(|p| quote_posix_arg(&p.to_string_lossy()))
        .collect();
    Ok(parts.join(" "))
}

fn resolve_drop_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = normalize_lexical(path);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut joined = canon_parent;
            for part in missing.iter().rev() {
                joined.push(part);
            }
            return joined;
        }
        cur = parent;
    }
    abs
}

/// `@` tags for in-project files (composer + prompt attach); POSIX-quoted paths otherwise.
pub fn format_agent_drop_text(paths: &[PathBuf], cwd: &Path) -> Result<String, String> {
    if paths.is_empty() {
        return Err("no files".to_string());
    }
    let root = resolve_drop_path(cwd);
    let mut parts = Vec::with_capacity(paths.len());
    for abs in paths {
        let resolved = resolve_drop_path(abs);
        let rel = resolved
            .strip_prefix(&root)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"));
        if let Some(rel) = rel
            && !rel.is_empty()
            && rel != "."
            && !rel.contains("://")
        {
            if rel
                .chars()
                .any(|c| c.is_whitespace() || matches!(c, '@' | '\''))
            {
                parts.push(format!("@{}", quote_posix_arg(&rel)));
            } else {
                parts.push(format!("@{rel}"));
            }
        } else {
            parts.push(quote_posix_arg(&abs.to_string_lossy()));
        }
    }
    // Trailing space closes an `@` mention so the picker does not reopen.
    Ok(format!("{} ", parts.join(" ")))
}

/// Normalize dropped paths and format text for insertion into the active terminal.
pub fn format_terminal_drop(raw: &[PathBuf], cwd: &Path, is_agent: bool) -> Result<String, String> {
    let paths = normalize_dropped_paths(raw)?;
    if is_agent {
        format_agent_drop_text(&paths, cwd)
    } else {
        let quoted = quote_posix_paths(&paths)?;
        Ok(format!("{quoted} "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_posix_arg_escapes_spaces_and_single_quotes() {
        assert_eq!(quote_posix_arg("/tmp/a b.txt"), "'/tmp/a b.txt'");
        assert_eq!(quote_posix_arg("/tmp/it's.txt"), "'/tmp/it'\\''s.txt'");
    }

    #[test]
    fn normalize_dropped_paths_validates_and_dedupes() {
        assert_eq!(normalize_dropped_paths(&[]).unwrap_err(), "no files");
        let rel = vec![PathBuf::from("src/main.rs")];
        assert_eq!(
            normalize_dropped_paths(&rel).unwrap_err(),
            "invalid dropped file"
        );
        let with_nul = vec![PathBuf::from("/tmp/a\0b")];
        assert_eq!(
            normalize_dropped_paths(&with_nul).unwrap_err(),
            "invalid dropped file"
        );
        let too_many: Vec<PathBuf> = (0..17)
            .map(|i| PathBuf::from(format!("/tmp/{i}")))
            .collect();
        assert_eq!(
            normalize_dropped_paths(&too_many).unwrap_err(),
            "too many files"
        );
        let dupes = vec![
            PathBuf::from("/tmp/a/../b.rs"),
            PathBuf::from("/tmp/b.rs"),
            PathBuf::from("/tmp/c.rs"),
        ];
        assert_eq!(
            normalize_dropped_paths(&dupes).unwrap(),
            vec![PathBuf::from("/tmp/b.rs"), PathBuf::from("/tmp/c.rs")]
        );
    }

    #[test]
    fn format_terminal_drop_distinguishes_agent_and_shell_targets() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("selt-term-drop-{nanos}"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let in_proj = root.join("src/main.rs");
        std::fs::write(&in_proj, "fn main() {}\n").unwrap();
        let with_space = root.join("my note.md");
        std::fs::write(&with_space, "hi\n").unwrap();
        let with_at = root.join("foo@bar.txt");
        std::fs::write(&with_at, "at\n").unwrap();
        let missing = root.join("src/future.rs");

        let agent_text = format_terminal_drop(
            &[
                in_proj.clone(),
                with_space.clone(),
                with_at.clone(),
                missing,
                PathBuf::from("/etc/hosts"),
            ],
            &root,
            true,
        )
        .unwrap();
        let expected_space = quote_posix_arg(&with_space.to_string_lossy());
        assert_eq!(
            agent_text,
            "@src/main.rs @'my note.md' @'foo@bar.txt' @src/future.rs '/etc/hosts' "
        );

        let shell_text =
            format_terminal_drop(&[in_proj.clone(), with_space], &root, false).unwrap();
        let expected_in_proj = quote_posix_arg(&in_proj.to_string_lossy());
        assert_eq!(shell_text, format!("{expected_in_proj} {expected_space} "));

        let _ = std::fs::remove_dir_all(&root);
    }
}
