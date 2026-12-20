//! Sound alerts configuration section for Settings → Agent & Alerts.

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, Tx, col, el, row, text};
use selt_editor::kit::SeltPalette;
use selt_shared::preferences::{AlertSound, SoundEvent};

use crate::app::AppState;
use crate::settings::{choice_pill, group_label, grouped_list, switch_row};

pub(crate) fn sound_alerts_section(state: &AppState, p: SeltPalette) -> El {
    let cfg = &state.prefs.sound_alerts;
    let mut section = col()
        .key("settings-sound-section")
        .w_full()
        .gap(8.0)
        .child(group_label("SOUND ALERTS", p))
        .child(grouped_list(
            "settings-sound-toggles",
            vec![
                switch_row(
                    "settings-toggle-sound-enabled",
                    "Sound alerts",
                    "Play audio cues for blocked agents, finished turns, verify runs, schedules, and terminal bells",
                    cfg.enabled,
                    p,
                    |s, _| {
                        s.update_prefs(|prefs| {
                            prefs.sound_alerts.enabled = !prefs.sound_alerts.enabled;
                        });
                        if !s.prefs.sound_alerts.enabled {
                            s.expanded_sound_event = None;
                        }
                    },
                ),
                switch_row(
                    "settings-toggle-sound-unfocused",
                    "Only play sounds when unfocused",
                    "Mute alert sounds while Selt is the active window",
                    cfg.only_when_unfocused,
                    p,
                    |s, _| {
                        s.update_prefs(|prefs| {
                            prefs.sound_alerts.only_when_unfocused =
                                !prefs.sound_alerts.only_when_unfocused;
                        });
                    },
                ),
            ],
            p,
        ));

    if !cfg.enabled {
        return section.child(
            el().key("settings-sound-muted-note")
                .w_full()
                .px(12.0)
                .py(10.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55))
                .child(
                    text("Sound alerts are muted. Enable Sound alerts above to pick sounds per event.")
                        .font(TextStyle::new(11.5, 400.0))
                        .color(p.text_dim),
                ),
        );
    }

    let mut card = col()
        .key("settings-sound-events")
        .w_full()
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55));

    for (idx, ev) in SoundEvent::ALL.into_iter().enumerate() {
        if idx > 0 {
            card = card.child(
                el().key(format!("settings-sound-div-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            );
        }
        let current = cfg.sound_for(ev);
        let expanded = state.expanded_sound_event == Some(ev);
        let can_preview = current != AlertSound::Off;

        let mut preview_btn = el()
            .key(format!("settings-sound-preview-{}", ev.slug()))
            .role("button")
            .label(format!("Preview {} sound", ev.label()))
            .focusable(can_preview)
            .h(24.0)
            .px(8.0)
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .fill(p.bg_raised)
            .child(
                text("▶")
                    .font(TextStyle::new(9.5, 600.0))
                    .color(if can_preview {
                        p.text
                    } else {
                        p.text_dim.alpha(0.55)
                    })
                    .a11y_hidden(),
            );
        if can_preview {
            preview_btn = preview_btn
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(move |s: &mut AppState, _tx: &mut Tx| {
                    s.preview_alert_sound(current);
                });
        }

        let selector_btn = el()
            .key(format!("settings-sound-event-{}", ev.slug()))
            .role("button")
            .label(format!("Choose sound for {}", ev.label()))
            .focusable(true)
            .h(24.0)
            .px(9.0)
            .shrink_by(0.0)
            .center()
            .radius(radius::SM)
            .cursor(Cursor::Pointer)
            .fill(if expanded {
                p.accent.alpha(0.14)
            } else {
                p.bg_raised
            })
            .hover(if expanded {
                p.accent.alpha(0.22)
            } else {
                p.bg_hover
            })
            .on_press(move |s: &mut AppState, tx: &mut Tx| {
                tx.instant();
                s.expanded_sound_event = if s.expanded_sound_event == Some(ev) {
                    None
                } else {
                    Some(ev)
                };
            })
            .child(
                text(format!(
                    "{} {}",
                    current.label(),
                    if expanded { "▴" } else { "▾" }
                ))
                .font(TextStyle::new(11.0, 500.0))
                .color(if expanded { p.accent } else { p.text })
                .a11y_hidden(),
            );

        let event_row = row()
            .w_full()
            .px(12.0)
            .py(9.0)
            .center_y()
            .justify_between()
            .gap(10.0)
            .fill(if expanded {
                p.accent.alpha(0.05)
            } else {
                Color::TRANSPARENT
            })
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(1.0)
                    .child(
                        text(ev.label())
                            .font(TextStyle::new(12.0, 500.0))
                            .color(p.text),
                    )
                    .child(
                        text(ev.description())
                            .w_full()
                            .min_w(0.0)
                            .wrap_anywhere()
                            .font(TextStyle::new(10.5, 400.0))
                            .color(p.text_dim),
                    ),
            )
            .child(
                row()
                    .shrink_by(0.0)
                    .center_y()
                    .gap(6.0)
                    .child(preview_btn)
                    .child(selector_btn),
            );

        let mut item = col()
            .key(format!("settings-sound-item-{}", ev.slug()))
            .w_full()
            .gap(4.0)
            .child(event_row);

        if expanded {
            let picker = AlertSound::ALL.into_iter().fold(
                row()
                    .key(format!("settings-sound-picker-{}", ev.slug()))
                    .w_full()
                    .px(8.0)
                    .pb(6.0)
                    .gap(6.0)
                    .flex_wrap(),
                |r, sound| {
                    r.child(choice_pill(
                        format!("settings-sound-pick-{}-{}", ev.slug(), sound.as_str()),
                        sound.label(),
                        TextStyle::new(11.0, 500.0),
                        current == sound,
                        p,
                        move |s, _| {
                            s.update_prefs(|prefs| prefs.sound_alerts.set_sound(ev, sound));
                            s.preview_alert_sound(sound);
                        },
                    ))
                },
            );
            item = item.child(picker);
        }

        card = card.child(item);
    }

    section = section.child(card);
    section
}
