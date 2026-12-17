//! Candidate Seatbelt sandbox + macOS `taskpolicy` resource bounding
//! (`v0.1.80:electron/sandbox.ts`).
//!
//! Isolates Worldline candidate processes so they can read the system toolchain
//! and write only inside their isolated candidate directory + `/tmp`, preventing
//! any write back into the user's primary workspace.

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
    if let Some(home) = std::env::var_os("HOME") {
        let selt_home = PathBuf::from(home).join(".selt");
        let sh_canon = fs::canonicalize(&selt_home).unwrap_or(selt_home);
        if !canon.starts_with(&sh_canon) {
            let esc = escape_seatbelt_string(&sh_canon.to_string_lossy());
            lines.push(format!("(deny file-read* (subpath \"{esc}\"))"));
        }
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
}
