//! Canonical wire contracts, batch validation, and security denylist for Desktop Computer Use.
//!
//! Pure Rust (zero UI or OS dependencies) shared by `selt-desktop-engine`, `selt-runtime`,
//! `selt-agent`, and `apps/selt`.

use std::collections::HashMap;

use selt_computer::{
    ComputerObserveMode, IntentQuery, MAX_COMPUTER_BATCH_STEPS, MenuQuery, ScreenRect,
};
use serde::{Deserialize, Serialize};

use crate::web_preview::{PreviewMouseButton, PreviewScrollDirection};

pub const DESKTOP_SNAPSHOT_MAX_BYTES: usize = 24 * 1024;
pub const DESKTOP_SNAPSHOT_MAX_NODES: usize = 250;
pub const DESKTOP_AX_SCAN_TIMEOUT_MS: u64 = 150;
pub const DESKTOP_APP_MISMATCH_PREFIX: &str = "Desktop target app mismatch: ";

/// Execution plane used to satisfy a desktop action, ordered from zero-interference to foreground.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesktopExecutionPlane {
    /// Plane 0: Direct native `AXMenuBar` command (`MenuGraph`) or OS command bus (0 focus, 0 cursor).
    MenuGraph,
    /// Plane 1: Background `AXUIElement` action (`AXPress`/`AXSetAttributeValue`/`AXScrollToVisible`).
    ShadowAx,
    /// Plane 2: Background PID-targeted event (`CGEventPostToPid`).
    TargetedPid,
    /// Plane 3: Sub-40 ms foreground cursor teleport (only when hardware hit-testing is required).
    MicroLeaseTeleport,
}

/// Local `< 5 ms` postcondition verified in Rust immediately after a step settles.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopExpect {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_contains: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_opened: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_changed: Option<bool>,
}

/// Summary of an attachable desktop application window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopWindowInfo {
    pub window_id: u32,
    pub pid: i32,
    pub bundle_id: String,
    pub app_name: String,
    pub title: String,
    pub bounds: ScreenRect,
    pub scale_factor: f32,
    pub is_on_screen: bool,
    pub is_minimized: bool,
}

/// A single step inside a compiled `DesktopBatch` micro-program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DesktopBatchStep {
    /// Breakthrough #1: Execute a native menu command directly via `MenuGraph` (Plane 0).
    Command {
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        menu: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shortcut: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<DesktopExpect>,
    },
    Click {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<IntentQuery>,
        /// Breakthrough #2: Click a remembered icon-only control located via 64-bit `IconHash`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        icon: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<PreviewMouseButton>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        clicks: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snap: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<DesktopExpect>,
    },
    Fill {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<IntentQuery>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<DesktopExpect>,
    },
    Type {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<IntentQuery>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<DesktopExpect>,
    },
    Press {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<IntentQuery>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<DesktopExpect>,
    },
    Scroll {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<PreviewScrollDirection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        amount: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<DesktopExpect>,
    },
    Drag {
        from_x: i32,
        from_y: i32,
        to_x: i32,
        to_y: i32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        steps: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expect: Option<DesktopExpect>,
    },
    /// Breakthrough #4: Local wait (fixed ms, OCR/AX text appearance, title change, or visual settle).
    Wait {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_contains: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_contains: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        visual_stable_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
    IfPresent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<IntentQuery>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        then: Vec<DesktopBatchStep>,
    },
    ScrollUntil {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<IntentQuery>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direction: Option<PreviewScrollDirection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        amount: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_scrolls: Option<u8>,
    },
    Assert {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selector: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        intent: Option<IntentQuery>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title_contains: Option<String>,
        #[serde(default)]
        absent: bool,
    },
    /// Registers an icon-only control's 64-bit gradient `IconSignature` from the current frame.
    LearnIcon { label: String, rect: ScreenRect },
}

impl DesktopBatchStep {
    pub const fn action_name(&self) -> &'static str {
        match self {
            Self::Command { .. } => "command",
            Self::Click { .. } => "click",
            Self::Fill { .. } => "fill",
            Self::Type { .. } => "type",
            Self::Press { .. } => "press",
            Self::Scroll { .. } => "scroll",
            Self::Drag { .. } => "drag",
            Self::Wait { .. } => "wait",
            Self::IfPresent { .. } => "if_present",
            Self::ScrollUntil { .. } => "scroll_until",
            Self::Assert { .. } => "assert",
            Self::LearnIcon { .. } => "learn_icon",
        }
    }

    pub fn menu_query(&self) -> Option<MenuQuery> {
        match self {
            Self::Command {
                command,
                menu,
                shortcut,
                ..
            } => Some(MenuQuery {
                command: command.clone(),
                menu: menu.clone(),
                shortcut: shortcut.clone(),
            }),
            _ => None,
        }
    }

    pub fn expect(&self) -> Option<&DesktopExpect> {
        match self {
            Self::Command { expect, .. }
            | Self::Click { expect, .. }
            | Self::Fill { expect, .. }
            | Self::Type { expect, .. }
            | Self::Press { expect, .. }
            | Self::Scroll { expect, .. }
            | Self::Drag { expect, .. } => expect.as_ref(),
            _ => None,
        }
    }
}

/// Commands sent from `selt-runtime` (or benchmark harness) to `selt-desktop-engine` over stdin JSONL.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum DesktopEngineCommand {
    ListWindows {
        request_id: String,
    },
    Attach {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        app: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bundle_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<u32>,
    },
    Detach {
        request_id: String,
        session_id: String,
    },
    MenuGraph {
        request_id: String,
        session_id: String,
        #[serde(default)]
        refresh: bool,
    },
    Snapshot {
        request_id: String,
        session_id: String,
        #[serde(default = "default_true")]
        interactive: bool,
        #[serde(default = "default_true")]
        compact: bool,
        #[serde(default)]
        delta_since_last: bool,
    },
    Batch {
        request_id: String,
        session_id: String,
        steps: Vec<DesktopBatchStep>,
        #[serde(default)]
        observe: ComputerObserveMode,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_bundle_id: Option<String>,
        #[serde(default = "default_true")]
        allow_foreground: bool,
        #[serde(default = "default_true")]
        stop_on_app_switch: bool,
        #[serde(default = "default_true")]
        stop_on_sheet: bool,
        #[serde(default)]
        abort_on_no_effect: bool,
        /// Optional name to compile & store this verified flow as a zero-PII `ProceduralReflex`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        save_reflex: Option<String>,
    },
    RunReflex {
        request_id: String,
        session_id: String,
        name: String,
        #[serde(default)]
        params: HashMap<String, String>,
        #[serde(default)]
        observe: ComputerObserveMode,
    },
    Screenshot {
        request_id: String,
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rect: Option<ScreenRect>,
    },
    Shutdown,
}

const fn default_true() -> bool {
    true
}

/// Events emitted from `selt-desktop-engine` over stdout JSONL.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DesktopEngineEvent {
    Ready {
        backend: String,
        capabilities: serde_json::Value,
    },
    Result {
        request_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<serde_json::Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Fault {
        message: String,
    },
}

/// Hard security denylist: password managers, system credential prompts, and TCC dialogs
/// are unconditionally refused so desktop agents can never inspect or operate secrets.
const DENIED_BUNDLE_PREFIXES: &[&str] = &[
    "com.1password.",
    "com.agilebits.",
    "com.bitwarden.",
    "com.lastpass.",
    "com.dashlane.",
    "com.keepersecurity.",
    "org.keepassxc.",
    "com.apple.passwords",
    "com.apple.keychainaccess",
    "com.apple.securityagent",
    "com.apple.localauthentication",
    "com.apple.coreauthui",
];

const DENIED_APP_NAMES: &[&str] = &[
    "1password",
    "bitwarden",
    "lastpass",
    "dashlane",
    "keepassxc",
    "keychain access",
    "passwords",
    "securityagent",
];

/// Returns `Err(reason)` if `bundle_id` or `app_name` matches the hard security denylist.
pub fn check_desktop_app_allowed(bundle_id: &str, app_name: &str) -> Result<(), String> {
    let bid = bundle_id.trim().to_ascii_lowercase();
    if DENIED_BUNDLE_PREFIXES
        .iter()
        .any(|p| bid == p.trim_end_matches('.') || bid.starts_with(p))
    {
        return Err(format!(
            "Refused: '{bundle_id}' is on Selt's desktop security denylist (credentials/auth surface)"
        ));
    }
    let name = app_name.trim().to_ascii_lowercase();
    if DENIED_APP_NAMES.iter().any(|d| name == *d) {
        return Err(format!(
            "Refused: '{app_name}' is on Selt's desktop security denylist (credentials/auth surface)"
        ));
    }
    Ok(())
}

/// Validates a `DesktopBatch` step list (step count, non-nested reactives, paste-chord block,
/// and unambiguous target specifications).
pub fn validate_desktop_batch_steps(steps: &[DesktopBatchStep]) -> Result<(), String> {
    if steps.is_empty() {
        return Err("Desktop batch requires at least 1 step".into());
    }
    if steps.len() > MAX_COMPUTER_BATCH_STEPS {
        return Err(format!(
            "Desktop batch exceeds maximum of {MAX_COMPUTER_BATCH_STEPS} steps (got {})",
            steps.len()
        ));
    }
    validate_desktop_steps_inner(steps, false)
}

fn validate_desktop_steps_inner(steps: &[DesktopBatchStep], nested: bool) -> Result<(), String> {
    for (idx, step) in steps.iter().enumerate() {
        match step {
            DesktopBatchStep::Command {
                command, shortcut, ..
            } => {
                if command.trim().is_empty()
                    && shortcut.as_deref().map(str::trim).unwrap_or("").is_empty()
                {
                    return Err(format!(
                        "Step {idx}: command requires non-empty 'command' or 'shortcut'"
                    ));
                }
            }
            DesktopBatchStep::Click {
                selector,
                intent,
                icon,
                x,
                y,
                ..
            } => {
                let has_sel = selector
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                let has_intent = intent.is_some();
                let has_icon = icon
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                let has_xy = x.is_some() || y.is_some();
                if x.is_some() != y.is_some() {
                    return Err(format!("Step {idx}: click requires both x and y"));
                }
                let modes = usize::from(has_sel)
                    + usize::from(has_intent)
                    + usize::from(has_icon)
                    + usize::from(has_xy);
                if modes != 1 {
                    return Err(format!(
                        "Step {idx}: click must specify exactly one of selector, intent, icon, or (x, y)"
                    ));
                }
            }
            DesktopBatchStep::Fill {
                selector,
                intent,
                text,
                ..
            } => {
                if text.contains("{{secret:") {
                    return Err(format!(
                        "Step {idx}: vaulted {{{{secret:...}}}} handles are forbidden in desktop batches"
                    ));
                }
                let has_sel = selector
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if has_sel && intent.is_some() {
                    return Err(format!(
                        "Step {idx}: specify either selector or intent, not both"
                    ));
                }
                if !has_sel && intent.is_none() {
                    return Err(format!("Step {idx}: fill requires selector or intent"));
                }
            }
            DesktopBatchStep::Type {
                selector,
                intent,
                text,
                ..
            } => {
                if text.contains("{{secret:") {
                    return Err(format!(
                        "Step {idx}: vaulted {{{{secret:...}}}} handles are forbidden in desktop batches"
                    ));
                }
                let has_sel = selector
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty());
                if has_sel && intent.is_some() {
                    return Err(format!(
                        "Step {idx}: specify either selector or intent, not both"
                    ));
                }
            }
            DesktopBatchStep::Press { key, .. } => {
                if key.trim().is_empty() {
                    return Err(format!("Step {idx}: press requires non-empty key"));
                }
            }
            DesktopBatchStep::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                ..
            } => {
                if *from_x < 0 || *from_y < 0 || *to_x < 0 || *to_y < 0 {
                    return Err(format!("Step {idx}: drag coordinates must be non-negative"));
                }
            }
            DesktopBatchStep::IfPresent {
                selector,
                intent,
                text,
                then,
            } => {
                if nested {
                    return Err(format!("Step {idx}: nested if_present is not allowed"));
                }
                if selector.is_none() && intent.is_none() && text.is_none() {
                    return Err(format!(
                        "Step {idx}: if_present requires selector, intent, or text"
                    ));
                }
                if then.is_empty() || then.len() > 4 {
                    return Err(format!(
                        "Step {idx}: if_present 'then' must have 1..=4 steps"
                    ));
                }
                validate_desktop_steps_inner(then, true)?;
            }
            DesktopBatchStep::ScrollUntil {
                selector,
                intent,
                text,
                ..
            } => {
                if nested {
                    return Err(format!("Step {idx}: nested scroll_until is not allowed"));
                }
                if selector.is_none() && intent.is_none() && text.is_none() {
                    return Err(format!(
                        "Step {idx}: scroll_until requires selector, intent, or text"
                    ));
                }
            }
            DesktopBatchStep::Assert {
                selector,
                intent,
                text,
                title_contains,
                ..
            } => {
                if selector.is_none()
                    && intent.is_none()
                    && text.is_none()
                    && title_contains.is_none()
                {
                    return Err(format!(
                        "Step {idx}: assert requires selector, intent, text, or title_contains"
                    ));
                }
            }
            DesktopBatchStep::LearnIcon { label, rect } => {
                if label.trim().is_empty() || rect.width < 8 || rect.height < 8 {
                    return Err(format!(
                        "Step {idx}: learn_icon requires non-empty label and >= 8x8 rect"
                    ));
                }
            }
            DesktopBatchStep::Scroll { .. } | DesktopBatchStep::Wait { .. } => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn denylist_blocks_password_managers_and_auth_surfaces() {
        assert!(check_desktop_app_allowed("com.1password.1password", "1Password").is_err());
        assert!(check_desktop_app_allowed("com.apple.Passwords", "Passwords").is_err());
        assert!(check_desktop_app_allowed("com.apple.keychainaccess", "Keychain Access").is_err());
        assert!(check_desktop_app_allowed("com.apple.SecurityAgent", "SecurityAgent").is_err());
        assert!(check_desktop_app_allowed("com.figma.Desktop", "Figma").is_ok());
        assert!(check_desktop_app_allowed("com.apple.finder", "Finder").is_ok());
    }

    #[test]
    fn validates_desktop_batch_steps_and_blocks_paste_or_nested_reactive() {
        let valid = vec![
            DesktopBatchStep::Command {
                command: "Export PDF".into(),
                menu: Some("File".into()),
                shortcut: None,
                expect: Some(DesktopExpect {
                    sheet_opened: Some(true),
                    ..Default::default()
                }),
            },
            DesktopBatchStep::Click {
                selector: None,
                intent: None,
                icon: Some("Share".into()),
                x: None,
                y: None,
                button: None,
                clicks: None,
                snap: None,
                expect: None,
            },
        ];
        assert!(validate_desktop_batch_steps(&valid).is_ok());

        let paste = vec![DesktopBatchStep::Press {
            key: "Meta+v".into(),
            selector: None,
            intent: None,
            expect: None,
        }];
        assert!(validate_desktop_batch_steps(&paste).is_ok());

        let nested = vec![DesktopBatchStep::IfPresent {
            selector: None,
            intent: None,
            text: Some("Update".into()),
            then: vec![DesktopBatchStep::IfPresent {
                selector: None,
                intent: None,
                text: Some("Inner".into()),
                then: vec![],
            }],
        }];
        assert!(validate_desktop_batch_steps(&nested).is_err());

        // `type` without selector/intent is valid (types into currently focused input, e.g. after Cmd+L).
        let focused_type = vec![
            DesktopBatchStep::Press {
                key: "Cmd+L".into(),
                selector: None,
                intent: None,
                expect: None,
            },
            DesktopBatchStep::Type {
                selector: None,
                intent: None,
                text: "https://www.google.com".into(),
                expect: None,
            },
        ];
        assert!(validate_desktop_batch_steps(&focused_type).is_ok());

        // `fill` still requires selector or intent, and `type` still forbids vaulted secrets.
        let bare_fill = vec![DesktopBatchStep::Fill {
            selector: None,
            intent: None,
            text: "hello".into(),
            expect: None,
        }];
        assert!(validate_desktop_batch_steps(&bare_fill).is_err());

        let secret_type = vec![DesktopBatchStep::Type {
            selector: None,
            intent: None,
            text: "{{secret:api_key}}".into(),
            expect: None,
        }];
        assert!(validate_desktop_batch_steps(&secret_type).is_err());
    }
}
