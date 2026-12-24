//! External CLI hook observation, config installation, and session resume.
//!
//! 1:1 port of `v0.1.80:electron/external-cli/*`.

pub mod activity;
pub mod config;
pub mod server;
pub mod session;
pub mod transcript;

/// External coding agent CLIs supported by Selt's hook server and resume adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExternalCli {
    Codex,
    Claude,
    Grok,
    Gemini,
    Muse,
}

impl ExternalCli {
    pub const ALL: &'static [ExternalCli] = &[
        ExternalCli::Codex,
        ExternalCli::Claude,
        ExternalCli::Grok,
        ExternalCli::Gemini,
        ExternalCli::Muse,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Grok => "grok",
            Self::Gemini => "gemini",
            Self::Muse => "muse",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Grok => "Grok",
            Self::Gemini => "Gemini",
            Self::Muse => "Muse",
        }
    }

    pub fn binary(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Grok => "grok",
            Self::Gemini => "agy",
            Self::Muse => "muse",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "grok" => Some(Self::Grok),
            "gemini" | "agy" => Some(Self::Gemini),
            "muse" => Some(Self::Muse),
            _ => None,
        }
    }

    /// Returns `true` for external CLIs with verified hook coverage for
    /// bidirectional inbox delivery (mid-turn hooks, Stop continuation, and
    /// idle-gated PTY injection guarded by `BRACKETED_PASTE` + user typing checks).
    pub fn supports_idle_pty_injection(self) -> bool {
        match self {
            Self::Claude | Self::Codex | Self::Grok | Self::Gemini | Self::Muse => true,
        }
    }
}
