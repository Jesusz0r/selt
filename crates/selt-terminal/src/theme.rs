//! Canonical xterm-compatible terminal color palettes (`v0.1.80:src/terminal-themes.ts`).

use alacritty_terminal::term::color::Colors as TermColors;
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
                bright_red: hex(0xff8e8e),
                bright_green: hex(0x69f0ae),
                bright_yellow: hex(0xffd27a),
                bright_blue: hex(0xffc773),
                bright_magenta: hex(0xc9b3ff),
                bright_cyan: hex(0x88e5ef),
                bright_white: hex(0xffffff),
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
            bright_red: hex(0xe04f4f),
            bright_green: hex(0x1da362),
            bright_yellow: hex(0xb37400),
            bright_blue: hex(0xc2700a),
            bright_magenta: hex(0x8b6dff),
            bright_cyan: hex(0x0d9aa3),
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
                bright_red: hex(0xff9999),
                bright_green: hex(0xa8f5ae),
                bright_yellow: hex(0xffe38f),
                bright_blue: hex(0xa8d8ff),
                bright_magenta: hex(0xe6ccff),
                bright_cyan: hex(0x8cecf3),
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
                bright_red: hex(0xff9191),
                bright_green: hex(0x6df0b0),
                bright_yellow: hex(0xffd27d),
                bright_blue: hex(0x94c2ff),
                bright_magenta: hex(0xd1b8ff),
                bright_cyan: hex(0x82dae6),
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

/// Resolves an ANSI color applying any dynamic OSC 4 / 10 / 11 / 12 palette overrides first.
pub fn resolve_color_with_overrides(
    color: AnsiColor,
    theme: &TerminalTheme,
    overrides: &TermColors,
) -> Color {
    match color {
        AnsiColor::Named(named) => {
            if let Some(Rgb { r, g, b }) = overrides[named] {
                return Color::srgb_u8(r, g, b);
            }
            resolve_named_color(named, theme)
        }
        AnsiColor::Indexed(idx) => {
            if let Some(Rgb { r, g, b }) = overrides[usize::from(idx)] {
                return Color::srgb_u8(r, g, b);
            }
            resolve_indexed_color(idx, theme)
        }
        AnsiColor::Spec(Rgb { r, g, b }) => Color::srgb_u8(r, g, b),
    }
}

#[inline]
fn linear_to_srgb_u8(c: f32) -> u8 {
    let c = c.clamp(0.0, 1.0);
    let s = if c <= 0.003_130_8 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Converts a linear Rune [`Color`] back to sRGB [`Rgb`] for OSC 4/10/11/12 query replies.
pub fn color_to_rgb(c: Color) -> Rgb {
    Rgb {
        r: linear_to_srgb_u8(c.r),
        g: linear_to_srgb_u8(c.g),
        b: linear_to_srgb_u8(c.b),
    }
}

/// Resolves an `alacritty_terminal` color slot index (0..256 indexed, 256 fg, 257 bg, 258 cursor)
/// into an sRGB [`Rgb`], preferring active OSC overrides over the base theme palette.
pub fn resolve_slot_rgb(index: usize, theme: &TerminalTheme, overrides: &TermColors) -> Rgb {
    if let Some(rgb) = overrides[index] {
        return rgb;
    }
    let color = if index < 256 {
        resolve_indexed_color(index as u8, theme)
    } else if index == NamedColor::Foreground as usize {
        theme.fg
    } else if index == NamedColor::Background as usize {
        theme.bg
    } else if index == NamedColor::Cursor as usize {
        theme.cursor
    } else {
        theme.fg
    };
    color_to_rgb(color)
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

            // Bright ANSI 91-96 must be visually distinct from normal 31-36 in every theme.
            assert_ne!(shell_theme.bright_red, shell_theme.red, "{tid:?} red");
            assert_ne!(shell_theme.bright_green, shell_theme.green, "{tid:?} green");
            assert_ne!(
                shell_theme.bright_yellow, shell_theme.yellow,
                "{tid:?} yellow"
            );
            assert_ne!(shell_theme.bright_blue, shell_theme.blue, "{tid:?} blue");
            assert_ne!(
                shell_theme.bright_magenta, shell_theme.magenta,
                "{tid:?} magenta"
            );
            assert_ne!(shell_theme.bright_cyan, shell_theme.cyan, "{tid:?} cyan");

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

    #[test]
    fn color_to_rgb_roundtrips_srgb_channels_and_respects_osc_overrides() {
        for v in [0u8, 1, 16, 64, 128, 200, 254, 255] {
            let c = Color::srgb_u8(v, 255 - v, v / 2);
            let rgb = color_to_rgb(c);
            assert_eq!(
                rgb,
                Rgb {
                    r: v,
                    g: 255 - v,
                    b: v / 2,
                }
            );
        }

        let theme = terminal_theme(ThemeId::Dark, false);
        let mut overrides = TermColors::default();
        overrides[1usize] = Some(Rgb {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        });
        assert_eq!(
            resolve_color_with_overrides(AnsiColor::Indexed(1), &theme, &overrides),
            Color::srgb_u8(0x12, 0x34, 0x56)
        );
        assert_eq!(
            resolve_slot_rgb(1, &theme, &overrides),
            Rgb {
                r: 0x12,
                g: 0x34,
                b: 0x56,
            }
        );
    }
}
