//! Theme palettes, `rune-kit-core::Kit` mapping, language detection, and
//! media classification.

use std::cell::RefCell;

use rune::Color;
use rune::tok::Family;
use rune_kit_core::{Kit, PaletteFocus, PaletteSeed};
use selt_shared::preferences::{CODE_FONT_FAMILIES, ThemeId};

pub fn code_font_family(name: &str) -> Family {
    if !name.is_empty()
        && let Some(matched) = CODE_FONT_FAMILIES.iter().copied().find(|f| *f == name)
    {
        Family::Named(matched)
    } else {
        Family::Mono
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SeltPalette {
    pub chassis: Color,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Text,
    Image,
    Pdf,
}

pub fn palette(theme: ThemeId) -> SeltPalette {
    match theme {
        // Mineral Precision: obsidian base, amber signal, mineral telemetry.
        ThemeId::Dark => SeltPalette {
            chassis: Color::srgb(0x07080b),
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
            chassis: Color::srgb(0xe8ecf2),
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
            chassis: Color::srgb(0x000000),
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
            chassis: Color::srgb(0x05070a),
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

fn theme_cache_index(theme: ThemeId) -> usize {
    match theme {
        ThemeId::Dark => 0,
        ThemeId::Light => 1,
        ThemeId::HighContrast => 2,
        ThemeId::Atom => 3,
    }
}

fn build_selt_kit(theme: ThemeId) -> Kit {
    let p = palette(theme);
    let mut kit = Kit::from_palette_focus(
        PaletteSeed {
            bg: p.bg,
            fg: p.text,
            accent: p.accent,
        },
        PaletteFocus::Accent,
    );
    kit.c.page = p.bg;
    kit.c.bg_base = p.bg;
    kit.c.bg_deep = p.bg_panel;
    kit.c.layer_01 = p.bg_panel;
    kit.c.layer_02 = p.bg_raised;
    kit.c.layer_03 = p.bg_hover;
    kit.c.surface_base = p.bg;
    kit.c.surface_raised = p.bg_raised;
    kit.c.surface_hover = p.bg_hover;
    kit.c.text_base = p.text;
    kit.c.text_muted = p.text_dim;
    kit.c.text_accent = p.accent;
    kit.c.border_base = p.border;
    kit.c.border_muted = p.border;
    kit.c.border_focus = p.accent;
    kit
}

thread_local! {
    static SELT_KIT_CACHE: RefCell<[Option<Kit>; 4]> = const { RefCell::new([None, None, None, None]) };
}

/// Borrow a cached `Kit` for `theme` without rebuilding palette tokens on every frame.
pub fn with_selt_kit<R>(theme: ThemeId, f: impl FnOnce(&Kit) -> R) -> R {
    let idx = theme_cache_index(theme);
    SELT_KIT_CACHE.with(|cache| {
        let mut slots = cache.borrow_mut();
        let kit = slots[idx].get_or_insert_with(|| build_selt_kit(theme));
        f(kit)
    })
}

pub fn selt_kit(theme: ThemeId) -> Kit {
    build_selt_kit(theme)
}

pub fn classify_media(rel_path: &str) -> MediaKind {
    let ext = rel_path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" | "bmp" | "ico" => MediaKind::Image,
        "pdf" => MediaKind::Pdf,
        _ => MediaKind::Text,
    }
}

pub fn language_for_path(rel_path: &str) -> &'static str {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if file_name.eq_ignore_ascii_case("Dockerfile") {
        return "dockerfile";
    }
    if file_name.eq_ignore_ascii_case("Makefile") {
        return "makefile";
    }
    let ext = file_name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "py" => "python",
        "json" => "json",
        "toml" => "toml",
        "css" => "css",
        "scss" => "scss",
        "html" | "htm" => "html",
        "md" | "markdown" => "markdown",
        "sh" | "bash" | "zsh" => "bash",
        "yml" | "yaml" => "yaml",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "sql" => "sql",
        "xml" | "svg" => "xml",
        _ => "text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_media_and_languages() {
        assert_eq!(classify_media("assets/logo.png"), MediaKind::Image);
        assert_eq!(classify_media("docs/spec.PDF"), MediaKind::Pdf);
        assert_eq!(classify_media("src/main.rs"), MediaKind::Text);
        assert_eq!(language_for_path("src/main.rs"), "rust");
        assert_eq!(language_for_path("app/index.tsx"), "tsx");
        assert_eq!(language_for_path("Dockerfile"), "dockerfile");
        assert_eq!(language_for_path("notes.txt"), "text");
    }
}
