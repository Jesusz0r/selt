//! No Quiet Wins critical class, `pause_turn` continuation cap, and one-ticket-one-run guard.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

pub const NO_QUIET_WINS_CLASS: &str = "no-quiet-wins";
pub const MAX_PAUSE_TURN_CONTINUATIONS: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutcomeRecord {
    pub tool_name: String,
    pub is_error: bool,
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuietWinsSettle {
    pub status: String,
    pub critical_class: Option<String>,
}

fn is_success_claim(status: &str) -> bool {
    status.eq_ignore_ascii_case("success")
}

/// True when at least one `bash` tool outcome on the run succeeded without error.
pub fn has_observed_check(outcomes: &[ToolOutcomeRecord]) -> bool {
    outcomes
        .iter()
        .any(|o| o.tool_name == "bash" && !o.is_error && matches!(o.exit_code, None | Some(0)))
}

fn is_file_edit(o: &ToolOutcomeRecord) -> bool {
    !o.is_error
        && matches!(
            o.tool_name.as_str(),
            "edit"
                | "edit_file"
                | "write_file"
                | "patch"
                | "delete_file"
                | "rename_file"
                | "delegated_edit"
        )
}

/// True when any executed tool outcome on the run modified or wrote files.
pub fn has_file_edits(outcomes: &[ToolOutcomeRecord]) -> bool {
    outcomes.iter().any(is_file_edit)
}

/// Fail closed when a success claim follows file edits with no observed check after the last edit,
/// or when `outcomes` is `None` (unreadable/missing trace facts).
pub fn apply_no_quiet_wins(
    status: &str,
    outcomes: Option<&[ToolOutcomeRecord]>,
) -> QuietWinsSettle {
    if !is_success_claim(status) {
        return QuietWinsSettle {
            status: status.to_string(),
            critical_class: None,
        };
    }
    let Some(list) = outcomes else {
        return QuietWinsSettle {
            status: "failure".to_string(),
            critical_class: Some(NO_QUIET_WINS_CLASS.to_string()),
        };
    };
    let Some(last_edit) = list.iter().rposition(is_file_edit) else {
        return QuietWinsSettle {
            status: status.to_string(),
            critical_class: None,
        };
    };
    if has_observed_check(&list[last_edit + 1..]) {
        QuietWinsSettle {
            status: status.to_string(),
            critical_class: None,
        }
    } else {
        QuietWinsSettle {
            status: "failure".to_string(),
            critical_class: Some(NO_QUIET_WINS_CLASS.to_string()),
        }
    }
}

/// Caps consecutive server-tool `pause_turn` continuations at 5; a client tool turn resets the streak.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PauseTurnTracker {
    consecutive: usize,
}

impl PauseTurnTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn consecutive(&self) -> usize {
        self.consecutive
    }

    /// Record a `pause_turn` response. Returns `true` while continuation is still admitted (`<= 5`).
    pub fn record_pause_turn(&mut self) -> bool {
        self.consecutive += 1;
        self.consecutive <= MAX_PAUSE_TURN_CONTINUATIONS
    }

    pub fn record_client_tool_turn(&mut self) {
        self.consecutive = 0;
    }
}

/// Enforces one-ticket-one-run: each finding ticket maps to at most one Verify run.
#[derive(Debug, Default, Clone)]
pub struct TicketRunGuard {
    claimed_tickets: BTreeSet<String>,
}

impl TicketRunGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn claim_verify_run(&mut self, ticket_id: &str) -> Result<(), String> {
        let clean = ticket_id.trim();
        if clean.is_empty() {
            return Err("ticket id cannot be empty".to_string());
        }
        if !self.claimed_tickets.insert(clean.to_string()) {
            return Err(format!(
                "one-ticket-one-run violation: ticket '{clean}' already ran verification"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegated_edit_requires_post_edit_bash_check() {
        let delegated = ToolOutcomeRecord {
            tool_name: "delegated_edit".to_string(),
            is_error: false,
            exit_code: None,
        };
        let failing_bash = ToolOutcomeRecord {
            tool_name: "bash".to_string(),
            is_error: true,
            exit_code: Some(1),
        };
        let passing_bash = ToolOutcomeRecord {
            tool_name: "bash".to_string(),
            is_error: false,
            exit_code: Some(0),
        };

        let unverified = apply_no_quiet_wins("success", Some(std::slice::from_ref(&delegated)));
        assert_eq!(unverified.status, "failure");
        assert_eq!(
            unverified.critical_class.as_deref(),
            Some(NO_QUIET_WINS_CLASS)
        );

        let failed_check = apply_no_quiet_wins("success", Some(&[delegated.clone(), failing_bash]));
        assert_eq!(failed_check.status, "failure");
        assert_eq!(
            failed_check.critical_class.as_deref(),
            Some(NO_QUIET_WINS_CLASS)
        );

        let verified = apply_no_quiet_wins("success", Some(&[delegated, passing_bash]));
        assert_eq!(verified.status, "success");
        assert!(verified.critical_class.is_none());
    }
}
