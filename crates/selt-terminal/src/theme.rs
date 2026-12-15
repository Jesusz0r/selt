//! Canonical xterm-compatible terminal color palettes (`v0.1.80:src/terminal-themes.ts`).

use alacritty_terminal::vte::ansi::{Color as AnsiColor, NamedColor, Rgb};
use rune::Color;
use selt_editor::kit::{SeltPalette, palette};
use selt_shared::preferences::ThemeId;

#[derive(Clone, Copy, Debug)]
pub struct TerminalTheme {
    pub palette: SeltPalette,
    pub theme_id: ThemeId,
    pub is_core_agent: bool,
    pub bg: Color,
    pub fg: Color,
    pub cursor: Color,
    pub cursor_accent: Color,
    pub selection_bg: Color,
    pub black: Color,
    pub red: Color,
    pub green: Color,
    pub yellow: Color,
    pub blue: Color,
    pub magenta: Color,
    pub cyan: Color,
    pub white: Color,
    pub bright_black: Color,
    pub bright_red: Color,
    pub bright_green: Color,
    pub bright_yellow: Color,
    pub bright_blue: Color,
    pub bright_magenta: Color,
    pub bright_cyan: Color,
    pub bright_white: Color,
    pub extended_ansi: Option<[Color; 3]>,
}

fn hex(rgb: u32) -> Color {
    Color::srgb(rgb)
}

pub fn terminal_theme(theme_id: ThemeId, is_core_agent: bool) -> TerminalTheme {
    let p = palette(theme_id);
    let extended_ansi = is_core_agent.then_some(match theme_id {
        ThemeId::Dark => [hex(0x211b12), hex(0x11221b), hex(0x291417)],
        ThemeId::Light => [hex(0xf6ead6), hex(0xdef2e6), hex(0xfbe1e1)],
        ThemeId::HighContrast => [hex(0x003366), hex(0x004422), hex(0x550000)],
        ThemeId::Atom => [hex(0x142136), hex(0x11241c), hex(0x2b1519)],
    });

    match theme_id {
        ThemeId::Dark => {
            let cyan = hex(0x5cc8d4);
            TerminalTheme {
                palette: p,
                theme_id,
                is_core_agent,
                bg: p.bg,
                fg: p.text,
                cursor: p.accent,
                cursor_accent: p.bg,
                selection_bg: p.selection,
                black: p.bg_panel,
                red: p.red,
                green: p.green,
                yellow: p.yellow,
                blue: p.accent,
                magenta: p.purple,
                cyan,
                white: p.text,
                bright_black: p.text_dim,
                bright_red: p.red,
                bright_green: p.green,
                bright_yellow: p.yellow,
                bright_blue: p.accent,
                bright_magenta: p.purple,
                bright_cyan: cyan,
                bright_white: p.text,
                extended_ansi,
            }
        }
        ThemeId::Light => TerminalTheme {
            palette: p,
            theme_id,
            is_core_agent,
            bg: p.bg,
            fg: p.text,
            cursor: p.accent,
            cursor_accent: p.bg,
            selection_bg: p.selection,
            black: hex(0x24292f),
            red: p.red,
            green: p.green,
            yellow: p.yellow,
            blue: p.accent,
            magenta: p.purple,
            cyan: hex(0x09757c),
            white: p.bg,
            bright_black: p.text_dim,
            bright_red: p.red,
            bright_green: p.green,
            bright_yellow: p.yellow,
            bright_blue: p.accent,
            bright_magenta: p.purple,
            bright_cyan: hex(0x0a7b83),
            bright_white: hex(0xffffff),
            extended_ansi,
        },
        ThemeId::HighContrast => {
            let cyan = hex(0x56d4dd);
            TerminalTheme {
                palette: p,
                theme_id,
                is_core_agent,
                bg: p.bg,
                fg: p.text,
                cursor: p.text,
                cursor_accent: p.bg,
                selection_bg: p.selection,
                black: p.bg,
                red: p.red,
                green: p.green,
                yellow: p.yellow,
                blue: p.accent,
                magenta: p.purple,
                cyan,
                white: p.text,
                bright_black: p.text_dim,
                bright_red: p.red,
                bright_green: p.green,
                bright_yellow: p.yellow,
                bright_blue: p.accent,
                bright_magenta: p.purple,
                bright_cyan: cyan,
                bright_white: p.text,
                extended_ansi,
            }
        }
        ThemeId::Atom => {
            let cyan = hex(0x56b6c2);
            TerminalTheme {
                palette: p,
                theme_id,
                is_core_agent,
                bg: p.bg,
                fg: p.text,
                cursor: p.accent,
                cursor_accent: p.bg,
                selection_bg: p.selection,
                black: p.bg_panel,
                red: p.red,
                green: p.green,
                yellow: p.yellow,
                blue: p.accent,
                magenta: p.purple,
                cyan,
                white: p.text,
                bright_black: hex(0x8b92a0),
                bright_red: p.red,
                bright_green: p.green,
                bright_yellow: p.yellow,
                bright_blue: p.accent,
                bright_magenta: p.purple,
                bright_cyan: cyan,
                bright_white: hex(0xffffff),
                extended_ansi,
            }
        }
    }
}

pub fn resolve_named_color(named: NamedColor, theme: &TerminalTheme) -> Color {
    match named {
        NamedColor::Foreground | NamedColor::BrightForeground => theme.fg,
        NamedColor::DimForeground => theme.bright_black,
        NamedColor::Background | NamedColor::DimBlack => theme.bg,
        NamedColor::Cursor => theme.cursor,
        NamedColor::Black => theme.black,
        NamedColor::Red | NamedColor::DimRed => theme.red,
        NamedColor::Green | NamedColor::DimGreen => theme.green,
        NamedColor::Yellow | NamedColor::DimYellow => theme.yellow,
        NamedColor::Blue | NamedColor::DimBlue => theme.blue,
        NamedColor::Magenta | NamedColor::DimMagenta => theme.magenta,
        NamedColor::Cyan | NamedColor::DimCyan => theme.cyan,
        NamedColor::White | NamedColor::DimWhite => theme.white,
        NamedColor::BrightBlack => theme.bright_black,
        NamedColor::BrightRed => theme.bright_red,
        NamedColor::BrightGreen => theme.bright_green,
        NamedColor::BrightYellow => theme.bright_yellow,
        NamedColor::BrightBlue => theme.bright_blue,
        NamedColor::BrightMagenta => theme.bright_magenta,
        NamedColor::BrightCyan => theme.bright_cyan,
        NamedColor::BrightWhite => theme.bright_white,
    }
}

pub fn resolve_indexed_color(idx: u8, theme: &TerminalTheme) -> Color {
    match idx {
        0 => theme.black,
        1 => theme.red,
        2 => theme.green,
        3 => theme.yellow,
        4 => theme.blue,
        5 => theme.magenta,
        6 => theme.cyan,
        7 => theme.white,
        8 => theme.bright_black,
        9 => theme.bright_red,
        10 => theme.bright_green,
        11 => theme.bright_yellow,
        12 => theme.bright_blue,
        13 => theme.bright_magenta,
        14 => theme.bright_cyan,
        15 => theme.bright_white,
        16..=18 if theme.extended_ansi.is_some() => {
            theme.extended_ansi.unwrap()[usize::from(idx - 16)]
        }
        16..=231 => {
            const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let c = idx - 16;
            let r = CUBE[usize::from(c / 36)];
            let g = CUBE[usize::from((c % 36) / 6)];
            let b = CUBE[usize::from(c % 6)];
            Color::srgb_u8(r, g, b)
        }
        232..=255 => {
            let level = 8 + (idx - 232) * 10;
            Color::srgb_u8(level, level, level)
        }
    }
}

pub fn resolve_color(color: AnsiColor, theme: &TerminalTheme) -> Color {
    match color {
        AnsiColor::Named(named) => resolve_named_color(named, theme),
        AnsiColor::Indexed(idx) => resolve_indexed_color(idx, theme),
        AnsiColor::Spec(Rgb { r, g, b }) => Color::srgb_u8(r, g, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn themes_map_agent_blue_to_accent_and_core_extended_slots() {
        for tid in [
            ThemeId::Dark,
            ThemeId::Light,
            ThemeId::HighContrast,
            ThemeId::Atom,
        ] {
            let shell_theme = terminal_theme(tid, false);
            assert_eq!(shell_theme.blue, shell_theme.palette.accent);
            assert_eq!(shell_theme.yellow, shell_theme.palette.yellow);
            assert_eq!(shell_theme.magenta, shell_theme.palette.purple);
            assert!(shell_theme.extended_ansi.is_none());

            let core_theme = terminal_theme(tid, true);
            assert!(core_theme.extended_ansi.is_some());
            assert_eq!(
                resolve_indexed_color(16, &core_theme),
                core_theme.extended_ansi.unwrap()[0]
            );
            assert_ne!(
                resolve_indexed_color(16, &core_theme),
                resolve_indexed_color(16, &shell_theme)
            );
        }

        let hc = terminal_theme(ThemeId::HighContrast, false);
        assert_eq!(hc.cursor, hc.fg);
        assert_eq!(hc.black, hc.bg);
    }
}
