//! MCP Servers Settings tab (`v0.1.80:src/settings-mcp.ts`) backed by the
//! canonical `selt_agent::mcp::config` store (`~/.selt/agent/mcp.json`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc;

use rune::tok::{TextStyle, radius, type_};
use rune::{Align, El, TextEdit, col, el, row, spacer, text, text_input};
use selt_agent::mcp::client::{McpServerState, McpSession};
use selt_agent::mcp::config::{
    MAX_MCP_SERVERS, MCP_CATALOG, McpAuthPosture, McpConfigEdit, McpInventoryEntry,
    McpTransportKind, allow_loopback_mcp, apply_mcp_config_edit, inspect_mcp_config,
    load_mcp_configs, read_mcp_config_file, write_mcp_config_file,
};

use crate::app::AppState;
use crate::settings::{choice_pill, group_label, section_heading};
use crate::settings_companion::CompanionUiState;
use crate::theme::SeltPalette;

pub(crate) struct McpSettingsUiState {
    pub(crate) servers: Vec<McpInventoryEntry>,
    pub(crate) custom_stdio: bool,
    pub(crate) name_input: TextEdit,
    pub(crate) target_input: TextEdit,
    pub(crate) extra_input: TextEdit,
    pub(crate) status: Option<String>,
    pub(crate) config_override: Option<PathBuf>,
    pub(crate) bg_test_rx: Option<mpsc::Receiver<String>>,
    pub(crate) companion: CompanionUiState,
}

impl Default for McpSettingsUiState {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            custom_stdio: false,
            name_input: TextEdit::new(""),
            target_input: TextEdit::new(""),
            extra_input: TextEdit::new(""),
            status: None,
            config_override: None,
            bg_test_rx: None,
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

    fn mcp_oauth_urls(&self, config_path: &std::path::Path) -> BTreeSet<String> {
        config_path
            .parent()
            .map(|d| d.join("mcp-auth.json"))
            .map(|auth| selt_agent::mcp::oauth::mcp_oauth_resource_urls(&auth))
            .unwrap_or_default()
    }

    pub(crate) fn refresh_mcp_inventory(&mut self) {
        let path = self.mcp_config_path();
        let oauth_urls = self.mcp_oauth_urls(&path);
        match read_mcp_config_file(&path) {
            Ok((val, _)) => {
                self.mcp_ui.servers = inspect_mcp_config(&val, &oauth_urls, allow_loopback_mcp());
            }
            Err(err) => {
                self.mcp_ui.servers.clear();
                self.mcp_ui.status = Some(err);
            }
        }
    }

    pub(crate) fn apply_mcp_edit(&mut self, edit: McpConfigEdit, ok_msg: &str) {
        let path = self.mcp_config_path();
        let (raw, _) = match read_mcp_config_file(&path) {
            Ok(v) => v,
            Err(err) => {
                self.mcp_ui.status = Some(err);
                return;
            }
        };
        let next = match apply_mcp_config_edit(&raw, &edit, allow_loopback_mcp()) {
            Ok(v) => v,
            Err(err) => {
                self.mcp_ui.status = Some(err);
                return;
            }
        };
        if let Err(err) = write_mcp_config_file(&path, &next) {
            self.mcp_ui.status = Some(err);
            return;
        }
        let oauth_urls = self.mcp_oauth_urls(&path);
        self.mcp_ui.servers = inspect_mcp_config(&next, &oauth_urls, allow_loopback_mcp());
        self.mcp_ui.status = Some(ok_msg.to_string());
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
        let extra = self.mcp_ui.extra_input.text.trim().to_string();
        if name.is_empty() || target.is_empty() {
            self.mcp_ui.status = Some("Name and URL/command are required".into());
            return;
        }
        let edit = if self.mcp_ui.custom_stdio {
            let args: Vec<String> = extra.split_whitespace().map(String::from).collect();
            McpConfigEdit::AddStdio {
                name: name.clone(),
                command: target,
                args,
                env: BTreeMap::new(),
                cwd: None,
            }
        } else {
            let mut headers = BTreeMap::new();
            if !extra.is_empty() {
                headers.insert("Authorization".into(), format!("Bearer {extra}"));
            }
            McpConfigEdit::AddHttp {
                name: name.clone(),
                url: target,
                headers,
            }
        };
        self.apply_mcp_edit(edit, &format!("Added MCP server {name}"));
        if self
            .mcp_ui
            .status
            .as_deref()
            .is_some_and(|s| s.starts_with("Added"))
        {
            self.mcp_ui.name_input = TextEdit::new("");
            self.mcp_ui.target_input = TextEdit::new("");
            self.mcp_ui.extra_input = TextEdit::new("");
        }
    }

    pub(crate) fn test_mcp_server(&mut self, server_name: &str) {
        let path = self.mcp_config_path();
        let auth_path = path.parent().map(|d| d.join("mcp-auth.json"));
        let cwd = self.default_terminal_cwd();
        let allow_loop = allow_loopback_mcp();
        let configs: Vec<_> = load_mcp_configs(&path, allow_loop)
            .into_iter()
            .filter(|c| c.name == server_name)
            .collect();
        if configs.is_empty() {
            self.mcp_ui.status = Some(format!(
                "Cannot test '{server_name}': disabled or invalid config"
            ));
            return;
        }
        self.mcp_ui.status = Some(format!("Testing MCP '{server_name}'…"));
        let (tx, rx) = mpsc::channel();
        self.mcp_ui.bg_test_rx = Some(rx);
        let wake = self.bg_wake.clone();
        let name = server_name.to_string();
        std::thread::spawn(move || {
            let mut session = McpSession::new();
            session.connect_with_auth(&configs, &cwd, allow_loop, auth_path.as_deref());
            let msg = match session.servers.first() {
                Some(rep) if rep.state == McpServerState::Connected => {
                    format!("MCP '{name}': connected ({} tool(s))", rep.tools)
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
        if let Some(rx) = &self.mcp_ui.bg_test_rx
            && let Ok(msg) = rx.try_recv()
        {
            self.mcp_ui.bg_test_rx = None;
            self.mcp_ui.status = Some(msg);
            return true;
        }
        false
    }
}

pub(crate) fn mcp_tab(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let enabled = state.mcp_ui.servers.iter().filter(|s| !s.disabled).count();

    let mut root = col().w_full().gap(14.0).child(
        row()
            .w_full()
            .center_y()
            .justify_between()
            .child(section_heading(
                "MCP Servers",
                "Connect Model Context Protocol tools (~/.selt/agent/mcp.json).",
                p,
            ))
            .child(
                el().px(8.0)
                    .h(22.0)
                    .center()
                    .radius(999.0)
                    .fill(p.bg_raised)
                    .border(1.0, p.border)
                    .child(
                        text(format!("{enabled} / {MAX_MCP_SERVERS} enabled"))
                            .font(mono)
                            .color(p.accent),
                    ),
            ),
    );

    if let Some(status) = &state.mcp_ui.status {
        root = root.child(
            el().key("mcp-status-banner")
                .w_full()
                .px(10.0)
                .py(6.0)
                .radius(8.0)
                .continuous_corners()
                .fill(p.accent.alpha(0.08))
                .border(1.0, p.accent.alpha(0.28))
                .child(
                    text(status.clone())
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .font(mono)
                        .color(p.accent),
                ),
        );
    }

    // Configured servers list.
    let mut configured = col()
        .w_full()
        .gap(6.0)
        .child(group_label("CONFIGURED SERVERS", p));
    if state.mcp_ui.servers.is_empty() {
        configured = configured.child(
            text("No MCP servers configured yet. Add a preset or custom server below.")
                .font(type_::BODY)
                .color(p.text_dim),
        );
    } else {
        for srv in &state.mcp_ui.servers {
            let name_t = srv.name.clone();
            let name_r = srv.name.clone();
            let disabled = srv.disabled;
            let transport = match srv.transport {
                McpTransportKind::Http => "HTTP",
                McpTransportKind::Stdio => "STDIO",
                McpTransportKind::Invalid => "INVALID",
            };
            let auth = match srv.auth {
                McpAuthPosture::Oauth => "OAuth",
                McpAuthPosture::Header => "Token",
                McpAuthPosture::Env => "Env",
                McpAuthPosture::None => "No auth",
            };
            configured = configured.child(
                row()
                    .key(format!("mcp-server-{}", srv.name))
                    .w_full()
                    .px(10.0)
                    .py(8.0)
                    .center_y()
                    .gap(8.0)
                    .radius(radius::MD)
                    .fill(p.bg)
                    .border(1.0, p.border)
                    .child(
                        col()
                            .grow(1.0)
                            .min_w(0.0)
                            .gap(2.0)
                            .child(
                                text(format!("{} · {transport} · {auth}", srv.name))
                                    .font(TextStyle::new(12.0, 500.0))
                                    .color(if disabled { p.text_dim } else { p.text }),
                            )
                            .child(
                                text(srv.problem.clone().unwrap_or_else(|| srv.target.clone()))
                                    .font(mono)
                                    .color(if srv.problem.is_some() {
                                        p.red
                                    } else {
                                        p.text_dim
                                    })
                                    .truncate(),
                            ),
                    )
                    .child(
                        el().key(format!("mcp-test-{}", srv.name))
                            .role("button")
                            .label(format!("Test {}", srv.name))
                            .focusable(!disabled)
                            .h(24.0)
                            .px(8.0)
                            .center()
                            .radius(radius::SM)
                            .fill(p.bg_raised)
                            .border(1.0, p.border)
                            .on_press({
                                let name_test = srv.name.clone();
                                move |s: &mut AppState| {
                                    if !disabled {
                                        s.test_mcp_server(&name_test);
                                    }
                                }
                            })
                            .child(
                                text("Test")
                                    .font(type_::LABEL)
                                    .color(if disabled { p.text_dim } else { p.accent })
                                    .a11y_hidden(),
                            ),
                    )
                    .child(
                        el().key(format!("mcp-toggle-{}", srv.name))
                            .role("button")
                            .label(if disabled { "Enable" } else { "Disable" })
                            .focusable(true)
                            .h(24.0)
                            .px(8.0)
                            .center()
                            .radius(radius::SM)
                            .fill(p.bg_raised)
                            .border(1.0, p.border)
                            .on_press(move |s: &mut AppState| {
                                let edit = if disabled {
                                    McpConfigEdit::Enable {
                                        name: name_t.clone(),
                                    }
                                } else {
                                    McpConfigEdit::Disable {
                                        name: name_t.clone(),
                                    }
                                };
                                let verb = if disabled { "Enabled" } else { "Disabled" };
                                s.apply_mcp_edit(edit, &format!("{verb} {name_t}"));
                            })
                            .child(
                                text(if disabled { "Enable" } else { "Disable" })
                                    .font(type_::LABEL)
                                    .color(p.text)
                                    .a11y_hidden(),
                            ),
                    )
                    .child(
                        el().key(format!("mcp-remove-{}", srv.name))
                            .role("button")
                            .label(format!("Remove {}", srv.name))
                            .focusable(true)
                            .h(24.0)
                            .px(8.0)
                            .center()
                            .radius(radius::SM)
                            .fill(p.red.alpha(0.12))
                            .border(1.0, p.red)
                            .on_press(move |s: &mut AppState| {
                                s.apply_mcp_edit(
                                    McpConfigEdit::Remove {
                                        name: name_r.clone(),
                                    },
                                    &format!("Removed {name_r}"),
                                );
                            })
                            .child(text("Remove").font(type_::LABEL).color(p.red).a11y_hidden()),
                    ),
            );
        }
    }
    root = root.child(configured);

    // Popular Dev MCPs presets.
    let mut presets = col()
        .w_full()
        .gap(6.0)
        .child(group_label("POPULAR DEV MCPS", p));
    for preset in MCP_CATALOG {
        let already = state.mcp_ui.servers.iter().any(|s| s.name == preset.id);
        let pid = preset.id;
        presets = presets.child(
            row()
                .w_full()
                .px(10.0)
                .py(7.0)
                .center_y()
                .justify_between()
                .gap(8.0)
                .radius(radius::SM)
                .fill(p.bg)
                .border(1.0, p.border)
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            text(preset.label)
                                .font(TextStyle::new(12.0, 500.0))
                                .color(p.text),
                        )
                        .child(
                            text(preset.description)
                                .font(TextStyle::new(10.5, 400.0))
                                .color(p.text_dim)
                                .truncate(),
                        ),
                )
                .child(
                    el().key(format!("mcp-preset-{pid}"))
                        .role("button")
                        .label(format!("Add {} MCP", preset.label))
                        .focusable(!already)
                        .h(24.0)
                        .px(9.0)
                        .center()
                        .radius(radius::SM)
                        .fill(if already {
                            p.bg_raised
                        } else {
                            p.accent.alpha(0.14)
                        })
                        .border(1.0, if already { p.border } else { p.accent })
                        .on_press(move |s: &mut AppState| {
                            if !already {
                                s.add_mcp_preset(pid);
                            }
                        })
                        .child(
                            text(if already { "Added" } else { "+ Add" })
                                .font(type_::LABEL)
                                .color(if already { p.text_dim } else { p.accent })
                                .a11y_hidden(),
                        ),
                ),
        );
    }
    root = root.child(presets);

    // Custom server form.
    let mode_row = row()
        .w_full()
        .gap(6.0)
        .child(choice_pill(
            "mcp-mode-http".into(),
            "Remote HTTP",
            TextStyle::new(11.5, 500.0),
            !state.mcp_ui.custom_stdio,
            p,
            |s, _| s.mcp_ui.custom_stdio = false,
        ))
        .child(choice_pill(
            "mcp-mode-stdio".into(),
            "Local stdio",
            TextStyle::new(11.5, 500.0),
            state.mcp_ui.custom_stdio,
            p,
            |s, _| s.mcp_ui.custom_stdio = true,
        ));
    let target_ph = if state.mcp_ui.custom_stdio {
        "Command (e.g. npx)"
    } else {
        "https://mcp.example.com/mcp"
    };
    let extra_ph = if state.mcp_ui.custom_stdio {
        "Arguments (space-separated)"
    } else {
        "Optional Bearer token"
    };
    let form = col()
        .w_full()
        .gap(6.0)
        .padding(10.0)
        .radius(radius::MD)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(group_label("CUSTOM SERVER", p))
        .child(mode_row)
        .child(
            text_input(&state.mcp_ui.name_input, mono)
                .key("mcp-custom-name")
                .label("Server name")
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(26.0)
                .px(8.0)
                .radius(5.0)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("Server name (e.g. linear)", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.mcp_ui.name_input)
                .on_submit(|s: &mut AppState, _| s.add_custom_mcp_server()),
        )
        .child(
            text_input(&state.mcp_ui.target_input, mono)
                .key("mcp-custom-target")
                .label(target_ph)
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(26.0)
                .px(8.0)
                .radius(5.0)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder(target_ph, p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.mcp_ui.target_input)
                .on_submit(|s: &mut AppState, _| s.add_custom_mcp_server()),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(6.0)
                .child(
                    text_input(&state.mcp_ui.extra_input, mono)
                        .key("mcp-custom-extra")
                        .label(extra_ph)
                        .single_line()
                        .align_y(Align::Center)
                        .grow(1.0)
                        .min_w(120.0)
                        .h(26.0)
                        .px(8.0)
                        .radius(5.0)
                        .fill(p.bg_raised)
                        .border(1.0, p.border)
                        .color(p.text)
                        .placeholder(extra_ph, p.text_dim)
                        .on_edit(|s: &mut AppState| &mut s.mcp_ui.extra_input)
                        .on_submit(|s: &mut AppState, _| s.add_custom_mcp_server()),
                )
                .child(spacer())
                .child(
                    el().key("mcp-custom-add")
                        .role("button")
                        .label("Add custom MCP server")
                        .focusable(true)
                        .h(26.0)
                        .px(10.0)
                        .center()
                        .radius(radius::SM)
                        .fill(p.accent.alpha(0.16))
                        .border(1.0, p.accent)
                        .on_press(|s: &mut AppState| s.add_custom_mcp_server())
                        .child(
                            text("Add server")
                                .font(type_::LABEL)
                                .color(p.accent)
                                .a11y_hidden(),
                        ),
                ),
        );
    root.child(form)
}
