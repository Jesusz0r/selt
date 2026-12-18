//! State, config mutations, OAuth sign-in, token editing, and background connection
//! tests for the Settings -> MCP Servers tab.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;

use rune::{SecretInput, TextEdit};
use selt_agent::mcp::client::{McpServerState, McpSession};
use selt_agent::mcp::config::{
    MAX_MCP_SERVERS, MCP_CATALOG, McpConfigEdit, McpInventoryEntry, McpPresetCategory,
    allow_loopback_mcp, apply_mcp_config_edit, find_mcp_preset, format_bearer_header_value,
    inspect_mcp_config, load_mcp_configs, read_mcp_config_file, write_mcp_config_file,
};

use crate::app::AppState;
use crate::settings_companion::CompanionUiState;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum McpSubTab {
    #[default]
    Catalog,
    Installed,
    Custom,
}

pub(crate) struct McpSettingsUiState {
    pub(crate) servers: Vec<McpInventoryEntry>,
    pub(crate) sub_tab: McpSubTab,
    pub(crate) sub_tab_initialized: bool,
    pub(crate) catalog_search: TextEdit,
    pub(crate) catalog_category: Option<McpPresetCategory>,
    pub(crate) installed_search: TextEdit,
    pub(crate) custom_stdio: bool,
    pub(crate) name_input: TextEdit,
    pub(crate) target_input: TextEdit,
    pub(crate) custom_args_input: TextEdit,
    pub(crate) custom_token_input: SecretInput,
    pub(crate) editing_token_for: Option<String>,
    pub(crate) token_input: SecretInput,
    pub(crate) status: Option<String>,
    pub(crate) status_is_load_error: bool,
    pub(crate) config_override: Option<PathBuf>,
    pub(crate) bg_test_for: Option<String>,
    pub(crate) bg_test_rx: Option<mpsc::Receiver<String>>,
    pub(crate) bg_oauth_for: Option<String>,
    pub(crate) bg_oauth_cancel: Option<Arc<AtomicBool>>,
    pub(crate) bg_oauth_rx: Option<mpsc::Receiver<(String, Result<(), String>)>>,
    pub(crate) companion: CompanionUiState,
}

impl Default for McpSettingsUiState {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            sub_tab: McpSubTab::Catalog,
            sub_tab_initialized: false,
            catalog_search: TextEdit::new(""),
            catalog_category: None,
            installed_search: TextEdit::new(""),
            custom_stdio: false,
            name_input: TextEdit::new(""),
            target_input: TextEdit::new(""),
            custom_args_input: TextEdit::new(""),
            custom_token_input: SecretInput::empty(),
            editing_token_for: None,
            token_input: SecretInput::empty(),
            status: None,
            status_is_load_error: false,
            config_override: None,
            bg_test_for: None,
            bg_test_rx: None,
            bg_oauth_for: None,
            bg_oauth_cancel: None,
            bg_oauth_rx: None,
            companion: CompanionUiState::default(),
        }
    }
}

impl AppState {
    pub(crate) fn mcp_config_path(&self) -> PathBuf {
        if let Some(p) = &self.mcp_ui.config_override {
            return p.clone();
        }
        let default_app_dir = std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join(".selt").join("app"))
            .unwrap_or_else(std::env::temp_dir);
        if self.workspace.data_dir() != default_app_dir {
            return self.workspace.data_dir().join("mcp.json");
        }
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|h| {
                PathBuf::from(h)
                    .join(".selt")
                    .join("agent")
                    .join("mcp.json")
            })
            .unwrap_or_else(|| self.workspace.data_dir().join("mcp.json"))
    }

    pub(crate) fn mcp_auth_path(&self, config_path: &std::path::Path) -> PathBuf {
        config_path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("mcp-auth.json")
    }

    fn mcp_oauth_urls(&self, config_path: &std::path::Path) -> BTreeSet<String> {
        let auth = self.mcp_auth_path(config_path);
        selt_agent::mcp::oauth::mcp_oauth_resource_urls(&auth)
    }

    pub(crate) fn set_mcp_sub_tab(&mut self, next: McpSubTab) {
        self.blur_settings_inputs();
        if self.mcp_ui.sub_tab != next && next != McpSubTab::Installed {
            self.mcp_ui.editing_token_for = None;
            self.mcp_ui.token_input.clear_and_hide();
        }
        self.mcp_ui.sub_tab = next;
        self.mcp_ui.sub_tab_initialized = true;
    }

    pub(crate) fn refresh_mcp_inventory(&mut self) {
        let path = self.mcp_config_path();
        let oauth_urls = self.mcp_oauth_urls(&path);
        match read_mcp_config_file(&path) {
            Ok((val, _)) => {
                self.mcp_ui.servers = inspect_mcp_config(&val, &oauth_urls, allow_loopback_mcp());
                if self.mcp_ui.status_is_load_error {
                    self.mcp_ui.status = None;
                    self.mcp_ui.status_is_load_error = false;
                }
            }
            Err(err) => {
                self.mcp_ui.servers.clear();
                self.mcp_ui.status = Some(err);
                self.mcp_ui.status_is_load_error = true;
            }
        }
        if self.settings_tab == crate::settings::SettingsTab::Mcp
            && !self.mcp_ui.sub_tab_initialized
        {
            self.mcp_ui.sub_tab = if self.mcp_ui.servers.is_empty() {
                McpSubTab::Catalog
            } else {
                McpSubTab::Installed
            };
            self.mcp_ui.sub_tab_initialized = true;
        }
    }

    pub(crate) fn apply_mcp_edit(&mut self, edit: McpConfigEdit, ok_msg: &str) -> bool {
        let path = self.mcp_config_path();
        let (raw, _) = match read_mcp_config_file(&path) {
            Ok(v) => v,
            Err(err) => {
                self.mcp_ui.status = Some(err);
                self.mcp_ui.status_is_load_error = true;
                return false;
            }
        };
        let next = match apply_mcp_config_edit(&raw, &edit, allow_loopback_mcp()) {
            Ok(v) => v,
            Err(err) => {
                self.mcp_ui.status = Some(err);
                self.mcp_ui.status_is_load_error = false;
                return false;
            }
        };
        if let Err(err) = write_mcp_config_file(&path, &next) {
            self.mcp_ui.status = Some(err);
            self.mcp_ui.status_is_load_error = false;
            return false;
        }
        match &edit {
            McpConfigEdit::Remove { name } => {
                if self.mcp_ui.editing_token_for.as_deref() == Some(name.as_str()) {
                    self.mcp_ui.editing_token_for = None;
                    self.mcp_ui.token_input.clear_and_hide();
                }
                if self.mcp_ui.bg_oauth_for.as_deref() == Some(name.as_str()) {
                    self.cancel_mcp_oauth_silent();
                }
                if self.mcp_ui.bg_test_for.as_deref() == Some(name.as_str()) {
                    self.mcp_ui.bg_test_for = None;
                    self.mcp_ui.bg_test_rx = None;
                }
            }
            McpConfigEdit::Disable { name } => {
                if self.mcp_ui.bg_oauth_for.as_deref() == Some(name.as_str()) {
                    self.cancel_mcp_oauth_silent();
                }
                if self.mcp_ui.bg_test_for.as_deref() == Some(name.as_str()) {
                    self.mcp_ui.bg_test_for = None;
                    self.mcp_ui.bg_test_rx = None;
                }
            }
            _ => {}
        }
        let oauth_urls = self.mcp_oauth_urls(&path);
        self.mcp_ui.servers = inspect_mcp_config(&next, &oauth_urls, allow_loopback_mcp());
        self.mcp_ui.status = Some(ok_msg.to_string());
        self.mcp_ui.status_is_load_error = false;
        true
    }

    pub(crate) fn add_mcp_preset(&mut self, preset_id: &str) {
        let Some(preset) = MCP_CATALOG.iter().find(|p| p.id == preset_id) else {
            return;
        };
        self.apply_mcp_edit(
            McpConfigEdit::AddHttp {
                name: preset.id.to_string(),
                url: preset.url.to_string(),
                headers: BTreeMap::new(),
            },
            &format!("Added {} MCP server", preset.label),
        );
    }

    pub(crate) fn add_custom_mcp_server(&mut self) {
        let name = self.mcp_ui.name_input.text.trim().to_string();
        let target = self.mcp_ui.target_input.text.trim().to_string();
        if name.is_empty() || target.is_empty() {
            self.mcp_ui.status = Some("Name and URL/command are required".into());
            self.mcp_ui.status_is_load_error = false;
            return;
        }
        let edit = if self.mcp_ui.custom_stdio {
            let args: Vec<String> = self
                .mcp_ui
                .custom_args_input
                .text
                .split_whitespace()
                .map(String::from)
                .collect();
            McpConfigEdit::AddStdio {
                name: name.clone(),
                command: target,
                args,
                env: BTreeMap::new(),
                cwd: None,
            }
        } else {
            let mut headers = BTreeMap::new();
            let raw_tok = self
                .mcp_ui
                .custom_token_input
                .expose_secret(|s| s.to_string());
            if !raw_tok.trim().is_empty() {
                match format_bearer_header_value(&raw_tok) {
                    Ok(val) => {
                        headers.insert("Authorization".into(), val);
                    }
                    Err(err) => {
                        self.mcp_ui.status = Some(err);
                        self.mcp_ui.status_is_load_error = false;
                        return;
                    }
                }
            }
            McpConfigEdit::AddHttp {
                name: name.clone(),
                url: target,
                headers,
            }
        };
        if self.apply_mcp_edit(edit, &format!("Added MCP server {name}")) {
            self.mcp_ui.name_input = TextEdit::new("");
            self.mcp_ui.target_input = TextEdit::new("");
            self.mcp_ui.custom_args_input = TextEdit::new("");
            self.mcp_ui.custom_token_input.clear_and_hide();
            self.set_mcp_sub_tab(McpSubTab::Installed);
        }
    }

    pub(crate) fn begin_edit_mcp_token(&mut self, server_name: &str) {
        if self.mcp_ui.editing_token_for.as_deref() == Some(server_name) {
            self.mcp_ui.editing_token_for = None;
            self.mcp_ui.token_input.clear_and_hide();
        } else {
            self.mcp_ui.editing_token_for = Some(server_name.to_string());
            self.mcp_ui.token_input.clear_and_hide();
        }
    }

    pub(crate) fn save_mcp_token(&mut self) {
        let Some(name) = self.mcp_ui.editing_token_for.clone() else {
            return;
        };
        let token = self.mcp_ui.token_input.expose_secret(|s| s.to_string());
        if token.trim().is_empty() {
            self.mcp_ui.status = Some("Enter a Bearer token or click Clear".into());
            self.mcp_ui.status_is_load_error = false;
            return;
        }
        if self.apply_mcp_edit(
            McpConfigEdit::SetBearerToken {
                name: name.clone(),
                token: Some(token),
            },
            &format!("Saved token for '{name}'"),
        ) {
            self.mcp_ui.editing_token_for = None;
            self.mcp_ui.token_input.clear_and_hide();
        }
    }

    pub(crate) fn clear_mcp_token(&mut self, server_name: &str) {
        if self.apply_mcp_edit(
            McpConfigEdit::SetBearerToken {
                name: server_name.to_string(),
                token: None,
            },
            &format!("Cleared token for '{server_name}'"),
        ) {
            self.mcp_ui.editing_token_for = None;
            self.mcp_ui.token_input.clear_and_hide();
        }
    }

    pub(crate) fn cancel_mcp_oauth_silent(&mut self) {
        if let Some(cancel) = self.mcp_ui.bg_oauth_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.mcp_ui.bg_oauth_for = None;
        self.mcp_ui.bg_oauth_rx = None;
    }

    pub(crate) fn cancel_mcp_oauth(&mut self) {
        let was_active = self.mcp_ui.bg_oauth_for.is_some();
        self.cancel_mcp_oauth_silent();
        if was_active {
            self.mcp_ui.status = Some("Cancelled MCP sign-in".into());
        }
    }

    pub(crate) fn start_mcp_oauth(&mut self, server_name: &str) {
        self.cancel_mcp_oauth_silent();
        let Some(url) = self
            .mcp_ui
            .servers
            .iter()
            .find(|s| s.name == server_name)
            .and_then(|s| s.url.clone())
        else {
            self.mcp_ui.status = Some(format!(
                "Cannot sign in to '{server_name}': missing valid HTTP URL"
            ));
            return;
        };
        let path = self.mcp_config_path();
        let auth_path = self.mcp_auth_path(&path);
        let allow_loop = allow_loopback_mcp();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let (tx, rx) = mpsc::channel();
        let wake = self.bg_wake.clone();
        let name = server_name.to_string();
        let name_bg = name.clone();
        self.mcp_ui.bg_oauth_for = Some(name.clone());
        self.mcp_ui.bg_oauth_cancel = Some(cancel);
        self.mcp_ui.bg_oauth_rx = Some(rx);
        self.mcp_ui.status = Some(format!(
            "Opening browser to sign in to MCP '{name}'… (waiting for callback)"
        ));
        std::thread::spawn(move || {
            let res = selt_agent::mcp::oauth::authenticate_mcp_server(
                &auth_path,
                &url,
                allow_loop,
                |auth_url| {
                    selt_agent::tui::auth_flow::spawn_browser(auth_url);
                    Ok(())
                },
                &cancel_bg,
                None,
            )
            .map(|_| ());
            let _ = tx.send((name_bg, res));
            if let Some(w) = wake {
                w();
            }
        });
    }

    pub(crate) fn logout_mcp_oauth(&mut self, server_name: &str) {
        let Some(url) = self
            .mcp_ui
            .servers
            .iter()
            .find(|s| s.name == server_name)
            .and_then(|s| s.url.clone())
        else {
            return;
        };
        let path = self.mcp_config_path();
        let auth_path = self.mcp_auth_path(&path);
        match selt_agent::mcp::oauth::remove_mcp_oauth_token_with_loopback(
            &auth_path,
            &url,
            allow_loopback_mcp(),
        ) {
            Ok(_) => {
                self.refresh_mcp_inventory();
                self.mcp_ui.status = Some(format!("Signed out of MCP '{server_name}'"));
            }
            Err(err) => {
                self.mcp_ui.status = Some(format!("Sign-out failed for '{server_name}': {err}"));
            }
        }
    }

    pub(crate) fn test_mcp_server(&mut self, server_name: &str) {
        if self.mcp_ui.bg_test_for.is_some() {
            return;
        }
        let path = self.mcp_config_path();
        let auth_path = self.mcp_auth_path(&path);
        let cwd = self.default_terminal_cwd();
        let allow_loop = allow_loopback_mcp();
        let configs: Vec<_> = load_mcp_configs(&path, allow_loop)
            .into_iter()
            .filter(|c| c.name == server_name)
            .collect();
        if configs.is_empty() {
            let over_cap = self
                .mcp_ui
                .servers
                .iter()
                .any(|s| s.name == server_name && !s.disabled && s.problem.is_none());
            self.mcp_ui.status = Some(if over_cap {
                format!(
                    "Cannot test '{server_name}': exceeds the {MAX_MCP_SERVERS}-server active limit"
                )
            } else {
                format!("Cannot test '{server_name}': disabled or invalid config")
            });
            self.mcp_ui.status_is_load_error = false;
            return;
        }
        self.mcp_ui.status = Some(format!("Testing MCP '{server_name}'…"));
        self.mcp_ui.status_is_load_error = false;
        let (tx, rx) = mpsc::channel();
        self.mcp_ui.bg_test_for = Some(server_name.to_string());
        self.mcp_ui.bg_test_rx = Some(rx);
        let wake = self.bg_wake.clone();
        let name = server_name.to_string();
        std::thread::spawn(move || {
            let mut session = McpSession::new();
            session.connect_with_auth(&configs, &cwd, allow_loop, Some(&auth_path));
            let msg = match session.servers.first() {
                Some(rep) if rep.state == McpServerState::Connected => {
                    format!("MCP '{name}': connected ({} tool(s))", rep.tools)
                }
                Some(rep) if rep.state == McpServerState::NeedsAuthentication => {
                    format!("MCP '{name}': authentication required — click Sign in or Token")
                }
                Some(rep) => format!(
                    "MCP '{name}': {}",
                    rep.error_code
                        .as_deref()
                        .or_else(|| session.notes.first().map(String::as_str))
                        .unwrap_or("connection failed")
                ),
                None => format!("MCP '{name}': no response"),
            };
            session.shutdown();
            let _ = tx.send(msg);
            if let Some(w) = wake {
                w();
            }
        });
    }

    pub(crate) fn poll_mcp_test(&mut self) -> bool {
        let mut changed = false;
        if let Some(rx) = &self.mcp_ui.bg_test_rx {
            match rx.try_recv() {
                Ok(msg) => {
                    self.mcp_ui.bg_test_rx = None;
                    self.mcp_ui.bg_test_for = None;
                    self.mcp_ui.status = Some(msg);
                    self.mcp_ui.status_is_load_error = false;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.mcp_ui.bg_test_rx = None;
                    self.mcp_ui.bg_test_for = None;
                    self.mcp_ui.status = Some("MCP connection test ended unexpectedly".into());
                    self.mcp_ui.status_is_load_error = false;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.mcp_ui.bg_oauth_rx {
            match rx.try_recv() {
                Ok((name, res)) => {
                    self.mcp_ui.bg_oauth_rx = None;
                    self.mcp_ui.bg_oauth_for = None;
                    self.mcp_ui.bg_oauth_cancel = None;
                    match res {
                        Ok(()) => {
                            self.refresh_mcp_inventory();
                            let has_header = self
                                .mcp_ui
                                .servers
                                .iter()
                                .any(|s| s.name == name && s.has_header_auth);
                            if has_header {
                                self.apply_mcp_edit(
                                    McpConfigEdit::SetBearerToken {
                                        name: name.clone(),
                                        token: None,
                                    },
                                    &format!(
                                        "Signed in to MCP '{name}' (switched from static token to OAuth)"
                                    ),
                                );
                            } else {
                                self.mcp_ui.status = Some(format!("Signed in to MCP '{name}'"));
                                self.mcp_ui.status_is_load_error = false;
                            }
                        }
                        Err(err) => {
                            self.mcp_ui.status =
                                Some(format!("MCP OAuth failed for '{name}': {err}"));
                            self.mcp_ui.status_is_load_error = false;
                        }
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.mcp_ui.bg_oauth_rx = None;
                    self.mcp_ui.bg_oauth_for = None;
                    self.mcp_ui.bg_oauth_cancel = None;
                    self.mcp_ui.status = Some("MCP sign-in ended unexpectedly".into());
                    self.mcp_ui.status_is_load_error = false;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        changed
    }
}

pub(crate) fn preset_token_hint(server_name: &str) -> &'static str {
    find_mcp_preset(server_name)
        .and_then(|p| p.token_label)
        .unwrap_or("Bearer token")
}
