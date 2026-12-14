//! Selt's 4 built-in color palettes mapped from `src/styles.css` (v0.1.80)
//! into Rune linear-sRGB `Color` values.

use rune::Color;
use selt_shared::preferences::ThemeId;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub struct SeltPalette {
    pub bg: Color,
    pub bg_panel: Color,
    pub bg_raised: Color,
    pub bg_hover: Color,
    pub border: Color,
    pub text: Color,
    pub text_dim: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub green: Color,
    pub yellow: Color,
    pub red: Color,
    pub orange: Color,
    pub purple: Color,
    pub selection: Color,
}

pub fn palette(theme: ThemeId) -> SeltPalette {
    match theme {
        // Mineral Precision: obsidian base, amber signal, mineral telemetry.
        ThemeId::Dark => SeltPalette {
            bg: Color::srgb(0x0b0d11),
            bg_panel: Color::srgb(0x11141a),
            bg_raised: Color::srgb(0x171b23),
            bg_hover: Color::srgb(0x1e2430),
            border: Color::srgb(0x252b36),
            text: Color::srgb(0xedf1f7),
            text_dim: Color::srgb(0x9aa4b6),
            accent: Color::srgb(0xe8a849),
            on_accent: Color::srgb(0x140f05),
            green: Color::srgb(0x3dd68c),
            yellow: Color::srgb(0xf0b44c),
            red: Color::srgb(0xf26d6d),
            orange: Color::srgb(0xe09152),
            purple: Color::srgb(0xa78bfa),
            selection: Color::srgb(0x2a3344),
        },
        ThemeId::Light => SeltPalette {
            bg: Color::srgb(0xffffff),
            bg_panel: Color::srgb(0xf5f7fa),
            bg_raised: Color::srgb(0xffffff),
            bg_hover: Color::srgb(0xeaeef4),
            border: Color::srgb(0xd5dce6),
            text: Color::srgb(0x111827),
            text_dim: Color::srgb(0x4b5563),
            accent: Color::srgb(0x945300),
            on_accent: Color::srgb(0xffffff),
            green: Color::srgb(0x12804a),
            yellow: Color::srgb(0x855200),
            red: Color::srgb(0xc93737),
            orange: Color::srgb(0xb45309),
            purple: Color::srgb(0x6d4aff),
            selection: Color::srgb(0xf3d9a4),
        },
        ThemeId::HighContrast => SeltPalette {
            bg: Color::srgb(0x000000),
            bg_panel: Color::srgb(0x080808),
            bg_raised: Color::srgb(0x161616),
            bg_hover: Color::srgb(0x242424),
            border: Color::srgb(0x707070),
            text: Color::srgb(0xffffff),
            text_dim: Color::srgb(0xc7c7c7),
            accent: Color::srgb(0x79c0ff),
            on_accent: Color::srgb(0x000000),
            green: Color::srgb(0x7ee787),
            yellow: Color::srgb(0xf2cc60),
            red: Color::srgb(0xff6b6b),
            orange: Color::srgb(0xffa657),
            purple: Color::srgb(0xd2a8ff),
            selection: Color::srgb(0x264f78),
        },
        ThemeId::Atom => SeltPalette {
            bg: Color::srgb(0x080b10),
            bg_panel: Color::srgb(0x10141c),
            bg_raised: Color::srgb(0x161c28),
            bg_hover: Color::srgb(0x1d2536),
            border: Color::srgb(0x242d3e),
            text: Color::srgb(0xeef3fb),
            text_dim: Color::srgb(0x9aa7bd),
            accent: Color::srgb(0x68a5ff),
            on_accent: Color::srgb(0x080b10),
            green: Color::srgb(0x3dd68c),
            yellow: Color::srgb(0xf0b44c),
            red: Color::srgb(0xf26d6d),
            orange: Color::srgb(0xe09152),
            purple: Color::srgb(0xb692ff),
            selection: Color::srgb(0x24324a),
        },
    }
}
