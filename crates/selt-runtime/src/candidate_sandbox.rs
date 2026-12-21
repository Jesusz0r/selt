//! Candidate Seatbelt sandbox + macOS `taskpolicy` resource bounding
//! (`v0.1.80:electron/sandbox.ts`).
//!
//! Isolates Worldline candidate processes so they can read the system toolchain
//! and write only inside their isolated candidate directory + `/tmp`, preventing
//! any write back into the user's primary workspace.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::terminal::sanitize_child_env;

#[cfg(target_os = "macos")]
const SANDBOX_EXEC_BIN: &str = "/usr/bin/sandbox-exec";
#[cfg(target_os = "macos")]
const TASKPOLICY_BIN: &str = "/usr/sbin/taskpolicy";

fn escape_seatbelt_string(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Build a macOS Seatbelt profile that restricts filesystem writes to `candidate_root`
/// (and `/tmp` / `/private/tmp` / `/dev/null`), denies reads of sensitive sibling/primary paths,
/// and optionally denies all network access.
pub fn build_candidate_seatbelt_profile(candidate_root: &Path, allow_network: bool) -> String {
    build_candidate_seatbelt_profile_with_denies(candidate_root, &[], allow_network)
}

fn push_deny_read_root(lines: &mut Vec<String>, protected_canon: &Path, candidate_canon: &Path) {
    if protected_canon == candidate_canon {
        return;
    }
    let esc = escape_seatbelt_string(&protected_canon.to_string_lossy());
    lines.push(format!("(deny file-read* (subpath \"{esc}\"))"));
    if candidate_canon.starts_with(protected_canon) {
        // Allow stat/lstat traversal (`file-read-metadata`) on exact ancestor dirs between
        // `protected_canon` and `candidate_canon` so `getcwd`/`realpath` work without exposing
        // directory listings (`file-read-data`) or sibling files inside `protected_canon`.
        let mut ancestors = Vec::new();
        let mut cur = candidate_canon.parent();
        while let Some(dir) = cur {
            ancestors.push(dir.to_path_buf());
            if dir == protected_canon {
                break;
            }
            cur = dir.parent();
        }
        for anc in ancestors.into_iter().rev() {
            let anc_esc = escape_seatbelt_string(&anc.to_string_lossy());
            lines.push(format!(
                "(allow file-read-metadata (literal \"{anc_esc}\"))"
            ));
        }
    }
}

pub fn build_candidate_seatbelt_profile_with_denies(
    candidate_root: &Path,
    denied_read_roots: &[PathBuf],
    allow_network: bool,
) -> String {
    let canon = fs::canonicalize(candidate_root).unwrap_or_else(|_| candidate_root.to_path_buf());
    let root_esc = escape_seatbelt_string(&canon.to_string_lossy());
    let mut lines = vec![
        "(version 1)".to_string(),
        "(allow default)".to_string(),
        "(deny file-write*)".to_string(),
        format!("(allow file-write* (subpath \"{root_esc}\"))"),
        "(allow file-write* (subpath \"/tmp\"))".to_string(),
        "(allow file-write* (subpath \"/private/tmp\"))".to_string(),
        "(allow file-write* (literal \"/dev/null\"))".to_string(),
        "(allow file-write* (literal \"/dev/tty\"))".to_string(),
        "(allow file-write* (regex #\"^/dev/ttys[0-9]+$\"))".to_string(),
    ];
    for denied in denied_read_roots {
        let d_canon = fs::canonicalize(denied).unwrap_or_else(|_| denied.clone());
        if d_canon != canon && !canon.starts_with(&d_canon) {
            let esc = escape_seatbelt_string(&d_canon.to_string_lossy());
            lines.push(format!("(deny file-read* (subpath \"{esc}\"))"));
        }
    }
    let mut protected_state_roots = BTreeSet::new();
    if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
        let selt_home = PathBuf::from(home).join(".selt");
        protected_state_roots.insert(fs::canonicalize(&selt_home).unwrap_or(selt_home));
    }
    for var in ["SELT_DATA_DIR", "SELT_AGENT_DIR"] {
        if let Some(val) = std::env::var_os(var).filter(|v| !v.is_empty()) {
            let dir = PathBuf::from(val);
            protected_state_roots.insert(fs::canonicalize(&dir).unwrap_or(dir));
        }
    }
    for sh_canon in protected_state_roots {
        push_deny_read_root(&mut lines, &sh_canon, &canon);
    }
    lines.push(format!("(allow file-read* (subpath \"{root_esc}\"))"));
    if !allow_network {
        lines.push("(deny network*)".to_string());
    }
    lines.join("\n")
}

/// Fail-closed variant: returns `Err` when OS sandboxing is unavailable instead of running unsandboxed.
pub fn sandboxed_candidate_command_strict(
    candidate_root: &Path,
    denied_read_roots: &[PathBuf],
    program: &str,
    args: &[String],
    allow_network: bool,
) -> Result<Command, String> {
    #[cfg(target_os = "macos")]
    {
        if Path::new(SANDBOX_EXEC_BIN).is_file() {
            let profile = build_candidate_seatbelt_profile_with_denies(
                candidate_root,
                denied_read_roots,
                allow_network,
            );
            let mut cmd = if Path::new(TASKPOLICY_BIN).is_file() {
                let mut c = Command::new(TASKPOLICY_BIN);
                c.args(["-c", "utility", SANDBOX_EXEC_BIN, "-p", &profile, program]);
                c
            } else {
                let mut c = Command::new(SANDBOX_EXEC_BIN);
                c.args(["-p", &profile, program]);
                c
            };
            cmd.args(args).current_dir(candidate_root);
            cmd.env_clear();
            for (k, v) in sanitize_child_env(&[]) {
                cmd.env(k, v);
            }
            return Ok(cmd);
        }
    }
    let _ = (
        candidate_root,
        denied_read_roots,
        program,
        args,
        allow_network,
    );
    Err("Candidate sandbox unavailable on this host (refusing fail-open execution)".to_string())
}

/// Construct a `Command` wrapped with macOS `sandbox-exec` (and `taskpolicy -c utility`
/// when available) targeting `candidate_root`, with sanitized environment.
pub fn sandboxed_candidate_command(
    candidate_root: &Path,
    program: &str,
    args: &[String],
    allow_network: bool,
) -> Command {
    if let Ok(cmd) =
        sandboxed_candidate_command_strict(candidate_root, &[], program, args, allow_network)
    {
        return cmd;
    }
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(candidate_root);
    cmd.env_clear();
    for (k, v) in sanitize_child_env(&[]) {
        cmd.env(k, v);
    }
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_profile_confines_writes_to_candidate_root_and_toggles_network() {
        let root = Path::new("/tmp/selt-cand-a");
        let offline = build_candidate_seatbelt_profile(root, false);
        assert!(offline.contains("(deny file-write*)"));
        assert!(offline.contains("/tmp/selt-cand-a"));
        assert!(offline.contains("(deny network*)"));

        let online = build_candidate_seatbelt_profile(root, true);
        assert!(!online.contains("(deny network*)"));
    }

    #[test]
    fn seatbelt_profile_denies_selt_home_even_for_worldline_candidate_inside_it() {
        let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
            return;
        };
        let selt_home = PathBuf::from(home).join(".selt");
        let selt_canon = fs::canonicalize(&selt_home).unwrap_or(selt_home);
        let worlds_dir = selt_canon.join("worlds");
        let cmp_dir = worlds_dir.join("wl-unit-test");
        let cand_root = cmp_dir.join("A");
        let profile = build_candidate_seatbelt_profile(&cand_root, false);

        let deny_rule = format!(
            "(deny file-read* (subpath \"{}\"))",
            escape_seatbelt_string(&selt_canon.to_string_lossy())
        );
        let allow_rule = format!(
            "(allow file-read* (subpath \"{}\"))",
            escape_seatbelt_string(&cand_root.to_string_lossy())
        );
        let deny_pos = profile.find(&deny_rule).expect("missing .selt deny rule");
        let allow_pos = profile
            .find(&allow_rule)
            .expect("missing candidate allow rule");
        assert!(
            deny_pos < allow_pos,
            "deny rule must precede candidate allow rule"
        );
        for anc in [selt_canon, worlds_dir, cmp_dir] {
            let meta_rule = format!(
                "(allow file-read-metadata (literal \"{}\"))",
                escape_seatbelt_string(&anc.to_string_lossy())
            );
            assert!(
                profile.contains(&meta_rule),
                "missing ancestor metadata rule: {meta_rule}"
            );
        }
    }
}
