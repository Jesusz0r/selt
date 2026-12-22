//! Shared copy-to-clipboard button helpers for error banners, modals, and toasts.

use rune::tok::{TextStyle, radius};
use rune::{Cursor, El, Icon, Tx, el, icon, row, text};

use crate::theme::SeltPalette;

pub(crate) static COPY_ICON: Icon = Icon {
    name: "copy-clipboard",
    view: 24.0,
    body: r#"<rect x="9" y="9" width="11" height="11" rx="2" fill="none" stroke="currentColor" stroke-width="1.9"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"/>"#,
};

/// Compact 22×22 icon-only copy button for toasts, banners, and popover rows.
pub(crate) fn copy_icon_button<S: 'static>(
    key: impl Into<String>,
    a11y_label: &'static str,
    text_to_copy: String,
    p: SeltPalette,
) -> El {
    el().key(key.into())
        .role("button")
        .label(a11y_label)
        .help(a11y_label)
        .focusable(true)
        .preserve_focus_on_press(true)
        .size(22.0, 22.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .hover(p.bg_hover)
        .on_press(move |_s: &mut S, tx: &mut Tx| {
            tx.copy(text_to_copy.clone());
        })
        .child(
            icon(&COPY_ICON, 12.0)
                .color(p.text_dim.alpha(0.75))
                .a11y_hidden(),
        )
}

/// Labeled secondary copy button for overlay cards and error dialogs.
pub(crate) fn copy_text_button<S: 'static>(
    key: impl Into<String>,
    label: &'static str,
    a11y_label: &'static str,
    text_to_copy: String,
    p: SeltPalette,
) -> El {
    row()
        .key(key.into())
        .role("button")
        .label(a11y_label)
        .focusable(true)
        .preserve_focus_on_press(true)
        .h(28.0)
        .px(10.0)
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(radius::SM)
        .cursor(Cursor::Pointer)
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(move |_s: &mut S, tx: &mut Tx| {
            tx.copy(text_to_copy.clone());
        })
        .child(icon(&COPY_ICON, 12.0).color(p.text_dim).a11y_hidden())
        .child(
            text(label)
                .font(TextStyle::new(11.5, 500.0))
                .color(p.text)
                .a11y_hidden(),
        )
}
