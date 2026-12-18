//! `/mcp` slash command parser, mention scanner, and status/preset formatters
//! (`v0.1.80:agent-core/mcp/command.ts`).

use std::collections::{BTreeMap, BTreeSet};

use crate::mcp::client::{McpServerReport, McpServerState};
use crate::mcp::config::{
    MCP_CATALOG, McpAuthPosture, McpConfigEdit, McpInventoryEntry, McpPresetAuth,
    McpPresetCategory, McpTransportKind, find_mcp_preset,
};

pub fn mcp_slash_usage() -> String {
    [
        "/mcp                                 list servers".to_string(),
        "/mcp presets                         list built-in dev MCP presets".to_string(),
        format!(
            "/mcp add <preset> [--token <tok>]   add built-in preset ({} available; /mcp presets)",
            MCP_CATALOG.len()
        ),
        "/mcp add http <name> <url> [--token <tok>]".to_string(),
        "/mcp add stdio <name> [--env K=V]... -- <command> [args...]".to_string(),
        "/mcp auth <name>                     sign in via OAuth 2.1 in browser".to_string(),
        "/mcp logout <name>                   clear stored OAuth token".to_string(),
        "/mcp remove|disable|enable <name>".to_string(),
        "/mcp reconnect                       reconnect all".to_string(),
        "Tip: use Settings -> MCP for 1-click setup, OAuth sign-in, and connection tests."
            .to_string(),
    ]
    .join("\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpSlash {
    List,
    Presets,
    Reconnect,
    AddPreset {
        preset_id: String,
        token: Option<String>,
    },
    Auth {
        name: String,
    },
    Logout {
        name: String,
    },
    Edit(McpConfigEdit),
}

pub fn split_tail(tail: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = tail.chars().collect();
    let mut args = Vec::new();
    let mut idx = 0usize;
    while idx < chars.len() {
        while idx < chars.len() && chars[idx].is_whitespace() {
            idx += 1;
        }
        if idx >= chars.len() {
            break;
        }
        let quote = (chars[idx] == '"' || chars[idx] == '\'').then_some(chars[idx]);
        let mut cur = String::new();
        if let Some(q) = quote {
            idx += 1;
            while idx < chars.len() && chars[idx] != q {
                if chars[idx] == '\\' {
                    idx += 1;
                    if idx >= chars.len() {
                        return None;
                    }
                }
                cur.push(chars[idx]);
                idx += 1;
            }
            if idx >= chars.len() {
                return None;
            }
            idx += 1;
        } else {
            while idx < chars.len() && !chars[idx].is_whitespace() {
                cur.push(chars[idx]);
                idx += 1;
            }
        }
        args.push(cur);
        if args.len() > 64 {
            return None;
        }
    }
    Some(args)
}

fn parse_optional_token_flag(flags: &[String]) -> Result<Option<String>, ()> {
    match flags {
        [] => Ok(None),
        [one] if one.starts_with("--token=") => {
            let t = one["--token=".len()..].trim();
            if t.is_empty() {
                Err(())
            } else {
                Ok(Some(t.to_string()))
            }
        }
        [flag, val] if flag == "--token" || flag == "-t" => {
            let t = val.trim();
            if t.is_empty() {
                Err(())
            } else {
                Ok(Some(t.to_string()))
            }
        }
        _ => Err(()),
    }
}

fn parse_env_flags(flags: &[String]) -> Result<BTreeMap<String, String>, ()> {
    let mut env = BTreeMap::new();
    let mut i = 0usize;
    while i < flags.len() {
        let item = &flags[i];
        let pair = if item == "--env" || item == "-e" {
            if i + 1 >= flags.len() {
                return Err(());
            }
            let p = flags[i + 1].as_str();
            i += 2;
            p
        } else if let Some(rest) = item.strip_prefix("--env=") {
            i += 1;
            rest
        } else {
            return Err(());
        };
        let Some((k_raw, val)) = pair.split_once('=') else {
            return Err(());
        };
        let key = k_raw.trim();
        if key.is_empty()
            || key.chars().any(|c| c.is_whitespace() || c == '\0')
            || val.contains('\0')
        {
            return Err(());
        }
        env.insert(key.to_string(), val.to_string());
    }
    Ok(env)
}

pub fn parse_mcp_slash(line: &str) -> Result<McpSlash, String> {
    let trimmed = line.trim();
    let rest = trimmed.strip_prefix("/mcp").unwrap_or(trimmed).trim();
    if rest.is_empty() {
        return Ok(McpSlash::List);
    }
    if rest == "presets" || rest == "catalog" {
        return Ok(McpSlash::Presets);
    }
    if rest == "reconnect" {
        return Ok(McpSlash::Reconnect);
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() == 2 {
        let target = parts[1].to_string();
        match parts[0] {
            "auth" => return Ok(McpSlash::Auth { name: target }),
            "logout" => return Ok(McpSlash::Logout { name: target }),
            "remove" => return Ok(McpSlash::Edit(McpConfigEdit::Remove { name: target })),
            "disable" => return Ok(McpSlash::Edit(McpConfigEdit::Disable { name: target })),
            "enable" => return Ok(McpSlash::Edit(McpConfigEdit::Enable { name: target })),
            _ => {}
        }
    }
    if let Some(after) = rest.strip_prefix("add http ") {
        let tokens = split_tail(after).ok_or_else(mcp_slash_usage)?;
        if tokens.len() < 2 {
            return Err(mcp_slash_usage());
        }
        let name = tokens[0].clone();
        let url = tokens[1].clone();
        let tok = parse_optional_token_flag(&tokens[2..]).map_err(|_| mcp_slash_usage())?;
        let mut headers = BTreeMap::new();
        if let Some(t) = tok {
            headers.insert("Authorization".into(), format!("Bearer {t}"));
        }
        return Ok(McpSlash::Edit(McpConfigEdit::AddHttp {
            name,
            url,
            headers,
        }));
    }
    if let Some(after) = rest.strip_prefix("add stdio ") {
        let Some((left_raw, right_raw)) = after.split_once(" -- ") else {
            return Err(mcp_slash_usage());
        };
        let left = split_tail(left_raw).ok_or_else(mcp_slash_usage)?;
        let right = split_tail(right_raw).ok_or_else(mcp_slash_usage)?;
        if left.is_empty() || right.is_empty() || left[0].is_empty() || right[0].is_empty() {
            return Err(mcp_slash_usage());
        }
        let env = parse_env_flags(&left[1..]).map_err(|_| mcp_slash_usage())?;
        return Ok(McpSlash::Edit(McpConfigEdit::AddStdio {
            name: left[0].clone(),
            command: right[0].clone(),
            args: right[1..].to_vec(),
            env,
            cwd: None,
        }));
    }
    if let Some(after) = rest.strip_prefix("add ") {
        let tokens = split_tail(after).ok_or_else(mcp_slash_usage)?;
        if tokens.is_empty() || tokens[0].is_empty() || tokens[0] == "http" || tokens[0] == "stdio"
        {
            return Err(mcp_slash_usage());
        }
        let target = &tokens[0];
        let Some(preset) = find_mcp_preset(target) else {
            let ids: Vec<&str> = MCP_CATALOG.iter().map(|p| p.id).collect();
            return Err(format!(
                "Unknown MCP preset \"{target}\". Available presets: {}\n{}",
                ids.join(", "),
                mcp_slash_usage()
            ));
        };
        let token = parse_optional_token_flag(&tokens[1..]).map_err(|_| mcp_slash_usage())?;
        return Ok(McpSlash::AddPreset {
            preset_id: preset.id.to_string(),
            token,
        });
    }
    Err(mcp_slash_usage())
}

pub fn format_mcp_presets(entries: &[McpInventoryEntry]) -> String {
    let by_name: BTreeMap<String, &McpInventoryEntry> = entries
        .iter()
        .map(|e| (e.name.to_ascii_lowercase(), e))
        .collect();
    let mut lines = vec![
        "Built-in MCP presets".to_string(),
        "Install with: /mcp add <preset> [--token <token>] (or Settings -> MCP)".to_string(),
    ];
    for category in McpPresetCategory::ALL {
        lines.push(format!("\n{}", category.label()));
        for preset in MCP_CATALOG.iter().filter(|p| p.category == *category) {
            let status = match by_name.get(preset.id) {
                Some(e) if e.disabled => "disabled".to_string(),
                Some(e) => {
                    let auth_s = match e.auth {
                        McpAuthPosture::Oauth => "oauth",
                        McpAuthPosture::Header => "header",
                        McpAuthPosture::Env => "env",
                        McpAuthPosture::None => "none",
                    };
                    format!("added ({auth_s})")
                }
                None => "available".to_string(),
            };
            let auth_label = match preset.auth {
                McpPresetAuth::Oauth => "OAuth 2.1",
                McpPresetAuth::Bearer => "Token (--token)",
                McpPresetAuth::None => "No auth",
                McpPresetAuth::OauthOrBearer => "OAuth 2.1 or --token",
            };
            lines.push(format!(
                "  {:<11} {:<11} [{status}]  {auth_label}  {}\n    {}",
                preset.id, preset.label, preset.url, preset.description
            ));
        }
    }
    lines.join("\n")
}

pub fn format_mcp_status(
    entries: &[McpInventoryEntry],
    servers: Option<&[McpServerReport]>,
) -> String {
    let header = "MCP (~/.selt/agent/mcp.json)\nA prompt that names a server connects it. /mcp reconnect connects all. /mcp presets lists quick installs.";
    if entries.is_empty() {
        return format!("{header}\n(no MCP servers — try /mcp presets or Settings -> MCP)");
    }
    let live: BTreeMap<&str, &McpServerReport> = servers
        .unwrap_or(&[])
        .iter()
        .map(|r| (r.name.as_str(), r))
        .collect();
    let mut lines = vec![header.to_string()];
    for entry in entries {
        let auth = match entry.auth {
            McpAuthPosture::None => "auth none",
            McpAuthPosture::Oauth => "auth oauth",
            McpAuthPosture::Header => "auth header",
            McpAuthPosture::Env => "auth env",
        };
        let kind = match entry.transport {
            McpTransportKind::Stdio => "stdio",
            McpTransportKind::Http => "http",
            McpTransportKind::Invalid => "invalid",
        };
        let where_str = if entry.target.is_empty() {
            format!("  {kind}")
        } else {
            format!("  {kind} {}", entry.target)
        };
        if entry.transport == McpTransportKind::Invalid {
            let prob = entry.problem.as_deref().unwrap_or("invalid");
            lines.push(format!(
                "  {}  invalid{where_str}  {prob}  {auth}",
                entry.name
            ));
            continue;
        }
        if entry.disabled {
            lines.push(format!("  {}  disabled{where_str}  {auth}", entry.name));
            continue;
        }
        let Some(rep) = live.get(entry.name.as_str()) else {
            lines.push(format!(
                "  {}  not connected{where_str}  {auth}",
                entry.name
            ));
            continue;
        };
        match rep.state {
            McpServerState::NeedsAuthentication => lines.push(format!(
                "  {}  needs authentication (run /mcp auth {}){where_str}  {auth}",
                entry.name, entry.name
            )),
            McpServerState::Failed => {
                lines.push(format!("  {}  failed{where_str}  {auth}", entry.name))
            }
            McpServerState::Connected => lines.push(format!(
                "  {}  connected{where_str}  {} tools  {auth}",
                entry.name, rep.tools
            )),
        }
    }
    lines.join("\n")
}

pub fn mcp_servers_named_in(text: &str, names: &[String]) -> Vec<String> {
    let mut eligible: Vec<String> = names
        .iter()
        .filter(|n| n.len() >= 3)
        .map(|n| n.to_ascii_lowercase())
        .collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    eligible.sort_by_key(|a| std::cmp::Reverse(a.len()));
    let lower = text.to_ascii_lowercase();
    let mut found = BTreeSet::new();
    for tok in lower.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let stripped = tok
            .trim_start_matches(|c| "\"'`([{<¿¡".contains(c))
            .trim_end_matches(|c| "\"'`])}>.!?:".contains(c));
        for name in &eligible {
            if stripped == name {
                found.insert(name.clone());
            }
        }
    }
    names
        .iter()
        .filter(|n| n.len() >= 3 && found.contains(&n.to_ascii_lowercase()))
        .cloned()
        .collect()
}
