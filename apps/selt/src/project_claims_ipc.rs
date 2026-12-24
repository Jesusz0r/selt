//! Desktop IPC handlers, FIFO ordered snapshot persistence, and UI release actions
//! for project-wide file claims (#486).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
use selt_runtime::project_claims::AcquireClaimError;
use selt_shared::now_ms;
use selt_shared::project_claims::{
    MAX_CLAIM_REASON_CHARS, ProjectPathClaim, normalize_claim_path, reap_stale_project_claims,
    remove_project_claims_file, write_project_claims_file,
};
use selt_shared::project_keys::canonicalize_project_key;
use serde_json::{Value, json};

use crate::app::AppState;

pub(crate) enum BgProjectClaimsOp {
    ReapStale {
        events_dir: PathBuf,
        active_keys: BTreeSet<String>,
    },
    Write {
        events_dir: PathBuf,
        project_key: String,
        claims: Vec<ProjectPathClaim>,
        reply: Option<(mpsc::Sender<CliControlResponse>, CliControlResponse)>,
    },
    Remove {
        events_dir: PathBuf,
        project_key: String,
    },
}

fn non_empty_trimmed(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Fail-closed check ensuring every existing path component (including dangling symlinks)
/// resolves inside `root`.
pub(crate) fn stays_under_root(root: &Path, rel: &str) -> Result<(), String> {
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut cur = root.to_path_buf();
    for part in rel.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        cur.push(part);
        match fs::symlink_metadata(&cur) {
            Ok(_) => {
                let canon_cur = fs::canonicalize(&cur)
                    .map_err(|e| format!("cannot verify claim path '{rel}': {e}"))?;
                if !canon_cur.starts_with(&canon_root) {
                    return Err(format!(
                        "claim path '{rel}' escapes project root via symlink"
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(format!("cannot verify claim path '{rel}': {e}")),
        }
    }
    Ok(())
}

impl AppState {
    fn ensure_claims_writer(&mut self) -> mpsc::Sender<BgProjectClaimsOp> {
        if let Some(ref tx) = self.plan_board_ui.bg_claims_writer_tx {
            return tx.clone();
        }
        let (tx, rx) = mpsc::channel::<BgProjectClaimsOp>();
        let _ = std::thread::Builder::new()
            .name("selt-project-claims-io".to_string())
            .spawn(move || {
                while let Ok(op) = rx.recv() {
                    match op {
                        BgProjectClaimsOp::ReapStale {
                            events_dir,
                            active_keys,
                        } => {
                            let _ = reap_stale_project_claims(&events_dir, &active_keys);
                        }
                        BgProjectClaimsOp::Write {
                            events_dir,
                            project_key,
                            claims,
                            reply,
                        } => {
                            let res = write_project_claims_file(&events_dir, &project_key, &claims);
                            if let Some((reply_tx, ok_resp)) = reply {
                                let resp = match res {
                                    Ok(()) => ok_resp,
                                    Err(err) => CliControlResponse::err(err),
                                };
                                let _ = reply_tx.send(resp);
                            }
                        }
                        BgProjectClaimsOp::Remove {
                            events_dir,
                            project_key,
                        } => {
                            remove_project_claims_file(&events_dir, &project_key);
                        }
                    }
                }
            });
        self.plan_board_ui.bg_claims_writer_tx = Some(tx.clone());
        tx
    }

    pub(crate) fn reap_stale_project_claims_ordered(&mut self) {
        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return;
        };
        let active_keys = self.plan_board_ui.project_claims.active_project_keys();
        if self.bg_wake.is_some() {
            let tx = self.ensure_claims_writer();
            let _ = tx.send(BgProjectClaimsOp::ReapStale {
                events_dir,
                active_keys,
            });
        } else {
            let _ = reap_stale_project_claims(&events_dir, &active_keys);
        }
    }

    pub(crate) fn persist_project_claims(&mut self, project_key: &str) {
        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return;
        };
        let claims = self
            .plan_board_ui
            .project_claims
            .list_for_project(project_key);
        let pk = canonicalize_project_key(project_key);
        if self.bg_wake.is_some() {
            let tx = self.ensure_claims_writer();
            let _ = tx.send(BgProjectClaimsOp::Write {
                events_dir,
                project_key: pk,
                claims,
                reply: None,
            });
        } else {
            let _ = write_project_claims_file(&events_dir, &pk, &claims);
        }
    }

    pub(crate) fn persist_project_claims_with_reply(
        &mut self,
        project_key: &str,
        reply_tx: mpsc::Sender<CliControlResponse>,
        ok_resp: CliControlResponse,
    ) {
        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            let _ = reply_tx.send(ok_resp);
            return;
        };
        let claims = self
            .plan_board_ui
            .project_claims
            .list_for_project(project_key);
        let pk = canonicalize_project_key(project_key);
        if self.bg_wake.is_some() {
            let tx = self.ensure_claims_writer();
            let _ = tx.send(BgProjectClaimsOp::Write {
                events_dir,
                project_key: pk,
                claims,
                reply: Some((reply_tx, ok_resp)),
            });
        } else {
            let resp = match write_project_claims_file(&events_dir, &pk, &claims) {
                Ok(()) => ok_resp,
                Err(err) => CliControlResponse::err(err),
            };
            let _ = reply_tx.send(resp);
        }
    }

    pub(crate) fn remove_project_claims_snapshot(&mut self, project_key: &str) {
        let Some(events_dir) = self.terminals.events_dir().cloned() else {
            return;
        };
        let pk = canonicalize_project_key(project_key);
        if self.bg_wake.is_some() {
            let tx = self.ensure_claims_writer();
            let _ = tx.send(BgProjectClaimsOp::Remove {
                events_dir,
                project_key: pk,
            });
        } else {
            remove_project_claims_file(&events_dir, &pk);
        }
    }

    pub(crate) fn release_project_claim_from_ui(
        &mut self,
        project_key: &str,
        owner_tid: &str,
        owner_run_id: Option<&str>,
    ) {
        let released =
            self.plan_board_ui
                .project_claims
                .release(project_key, owner_tid, owner_run_id, None);
        if released > 0 {
            self.persist_project_claims(project_key);
        }
    }

    pub(crate) fn sync_subagent_project_claims(&mut self, parent_tid: &str, project_key: &str) {
        let title = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == parent_tid)
            .map(|t| t.title.clone())
            .unwrap_or_else(|| parent_tid.to_string());
        let runs = self
            .plan_board_ui
            .subagent_host
            .claims_for_owner(parent_tid);
        if self.plan_board_ui.project_claims.replace_subagent_claims(
            project_key,
            parent_tid,
            &title,
            &runs,
            now_ms(),
        ) {
            self.persist_project_claims(project_key);
        }
    }

    fn resolve_claims_project(
        &self,
        cmd: &Value,
    ) -> Result<(Option<String>, String, String), String> {
        let source_tid = ["sourceTerminalId", "source_terminal_id", "terminalId"]
            .into_iter()
            .find_map(|k| non_empty_trimmed(cmd.get(k)))
            .map(ToString::to_string);
        let explicit_project = ["projectKey", "project_key"]
            .into_iter()
            .find_map(|k| non_empty_trimmed(cmd.get(k)))
            .map(canonicalize_project_key);

        let source_tab = source_tid
            .as_deref()
            .and_then(|stid| self.terminals.tabs.iter().find(|t| t.id == stid));
        if source_tid.is_some() && source_tab.is_none() && explicit_project.is_none() {
            return Err("Source terminal not found".to_string());
        }
        let source_title = source_tab
            .map(|t| t.title.clone())
            .or_else(|| source_tid.clone())
            .unwrap_or_else(|| "Agent".to_string());
        let source_project = source_tab
            .map(|t| t.project_key.clone())
            .or(explicit_project)
            .unwrap_or_else(|| self.active_project_key());
        Ok((source_tid, source_project, source_title))
    }

    pub(crate) fn validate_claim_paths_under_project(
        &self,
        project_key: &str,
        terminal_id: &str,
        raw_paths: &[String],
    ) -> Result<(), AcquireClaimError> {
        let project_root = self
            .workspace
            .projects()
            .iter()
            .find(|p| p.storage_key == project_key)
            .map(|p| p.root.clone())
            .or_else(|| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == terminal_id && !t.cwd.as_os_str().is_empty())
                    .map(|t| t.cwd.clone())
            });
        if let Some(ref root) = project_root {
            for raw in raw_paths {
                let rel = normalize_claim_path(raw).map_err(AcquireClaimError::Invalid)?;
                stays_under_root(root, &rel).map_err(AcquireClaimError::Invalid)?;
            }
        }
        Ok(())
    }

    pub(crate) fn acquire_project_claims_for_terminal(
        &mut self,
        project_key: &str,
        owner_tid: &str,
        owner_title: &str,
        raw_paths: &[String],
        reason: Option<String>,
    ) -> Result<ProjectPathClaim, AcquireClaimError> {
        self.validate_claim_paths_under_project(project_key, owner_tid, raw_paths)?;
        self.plan_board_ui.project_claims.acquire_explicit(
            project_key,
            owner_tid,
            None,
            owner_title,
            raw_paths,
            reason,
            now_ms(),
        )
    }

    pub(crate) fn acquire_project_claims_for_handoff(
        &mut self,
        project_key: &str,
        delegator_tid: Option<&str>,
        child_tid: &str,
        child_title: &str,
        raw_paths: &[String],
        reason: Option<String>,
    ) -> Result<(ProjectPathClaim, Vec<String>), AcquireClaimError> {
        self.validate_claim_paths_under_project(project_key, child_tid, raw_paths)?;
        self.plan_board_ui.project_claims.acquire_for_handoff(
            project_key,
            delegator_tid,
            child_tid,
            child_title,
            raw_paths,
            reason,
            now_ms(),
        )
    }

    pub(crate) fn release_project_claims_for_terminal(
        &mut self,
        project_key: &str,
        owner_tid: &str,
        paths: Option<&[String]>,
    ) -> usize {
        let norm_paths: Option<Vec<String>> = paths.map(|list| {
            list.iter()
                .filter_map(|p| normalize_claim_path(p).ok())
                .collect()
        });
        let released = self.plan_board_ui.project_claims.release(
            project_key,
            owner_tid,
            None,
            norm_paths.as_deref(),
        );
        if released > 0 {
            self.persist_project_claims(project_key);
        }
        released
    }

    pub(crate) fn handle_cli_claims_acquire(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_project, source_title) = match self.resolve_claims_project(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let Some(owner_tid) = source_tid else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "claims_acquire requires terminalId",
            ));
            return;
        };
        let Some(owner_tab) = self.terminals.tabs.iter().find(|t| t.id == owner_tid) else {
            let _ = pending
                .reply_tx
                .send(CliControlResponse::err("Source terminal not found"));
            return;
        };
        if owner_tab.exited_code.is_some() {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Source terminal has already exited",
            ));
            return;
        }
        if self.worldlines.is_candidate_terminal(&owner_tid) {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "claims_acquire is disabled in worldline candidates",
            ));
            return;
        }
        let Some(arr) = cmd.get("paths").and_then(Value::as_array) else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "claims_acquire requires non-empty paths array",
            ));
            return;
        };
        let mut raw_paths = Vec::new();
        for item in arr {
            let Some(raw) = item.as_str() else {
                let _ = pending.reply_tx.send(CliControlResponse::err(
                    "claims_acquire paths must be strings",
                ));
                return;
            };
            raw_paths.push(raw.to_string());
        }

        let reason = match non_empty_trimmed(cmd.get("reason")) {
            Some(r) => {
                if r.contains('\0') {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "claims_acquire reason must not contain NUL bytes",
                    ));
                    return;
                }
                if r.chars().count() > MAX_CLAIM_REASON_CHARS {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "claims_acquire reason exceeds {MAX_CLAIM_REASON_CHARS} characters"
                    )));
                    return;
                }
                Some(r.to_string())
            }
            None => None,
        };

        match self.acquire_project_claims_for_terminal(
            &source_project,
            &owner_tid,
            &source_title,
            &raw_paths,
            reason,
        ) {
            Ok(claim) => {
                let ok_resp = CliControlResponse::ok_msg(
                    format!("Acquired {} file claim(s)", claim.paths.len()),
                    Some(json!({ "claim": claim })),
                );
                self.persist_project_claims_with_reply(&source_project, pending.reply_tx, ok_resp);
            }
            Err(AcquireClaimError::Invalid(err)) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
            }
            Err(AcquireClaimError::Conflict(c)) => {
                let suggestion = format!(
                    "Message {} via sessions(action=\"send\") or fork a Worldline for isolated parallel edits.",
                    c.held_by_terminal_id
                );
                let _ = pending.reply_tx.send(CliControlResponse {
                    ok: false,
                    exit_code: 1,
                    message: None,
                    error: Some(format!(
                        "Claim conflict on '{}' held by '{}' ({})",
                        c.path, c.held_by_title, c.held_by_terminal_id
                    )),
                    data: Some(json!({
                        "conflict": true,
                        "path": c.path,
                        "heldByTerminalId": c.held_by_terminal_id,
                        "heldByRunId": c.held_by_run_id,
                        "heldByTitle": c.held_by_title,
                        "autoAcquired": c.auto_acquired,
                        "suggestion": suggestion,
                    })),
                });
            }
        }
    }

    pub(crate) fn handle_cli_claims_release(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_project, _) = match self.resolve_claims_project(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let Some(owner_tid) = source_tid else {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "claims_release requires terminalId",
            ));
            return;
        };
        if self.worldlines.is_candidate_terminal(&owner_tid) {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "claims_release is disabled in worldline candidates",
            ));
            return;
        }
        let raw_paths: Option<Vec<String>> = match cmd.get("paths") {
            None | Some(Value::Null) => None,
            Some(val) => {
                let Some(arr) = val.as_array() else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(
                        "claims_release paths must be an array",
                    ));
                    return;
                };
                let mut list = Vec::new();
                for item in arr {
                    let Some(raw) = item.as_str() else {
                        let _ = pending.reply_tx.send(CliControlResponse::err(
                            "claims_release paths must be strings",
                        ));
                        return;
                    };
                    match normalize_claim_path(raw) {
                        Ok(norm) => list.push(norm),
                        Err(err) => {
                            let _ = pending.reply_tx.send(CliControlResponse::err(err));
                            return;
                        }
                    }
                }
                Some(list)
            }
        };
        let released = self.plan_board_ui.project_claims.release(
            &source_project,
            &owner_tid,
            None,
            raw_paths.as_deref(),
        );
        let ok_resp = CliControlResponse::ok_msg(
            format!("Released {released} file claim(s)"),
            Some(json!({ "released": released })),
        );
        if released > 0 {
            self.persist_project_claims_with_reply(&source_project, pending.reply_tx, ok_resp);
        } else {
            let _ = pending.reply_tx.send(ok_resp);
        }
    }

    pub(crate) fn handle_cli_claims_list(&mut self, pending: PendingCliCommand) {
        let (_, source_project, _) = match self.resolve_claims_project(&pending.command) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let claims = self
            .plan_board_ui
            .project_claims
            .list_for_project(&source_project);
        let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
            "Project file claims",
            Some(json!({
                "projectKey": source_project,
                "claims": claims,
            })),
        ));
    }
}
