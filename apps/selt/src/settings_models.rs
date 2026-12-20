//! Agent model and delegated effort configuration for Settings → Agent & Alerts.

use std::collections::BTreeMap;
use std::sync::mpsc;

use rune::tok::{TextStyle, radius};
use rune::{Align, Cursor, El, ScrollSpec, TextEdit, Tx, col, el, row, text, text_input};
use selt_agent::auth::{AuthStore, default_auth_path};
use selt_agent::catalog::{
    ModelInfo, catalog_effort_levels, load_authenticated_catalogs, provider_has_credential,
};
use selt_agent::models::{ALL_EFFORT_LEVELS, EffortLevel, clamp_effort, supported_effort_levels};
use selt_agent::prefs::parse_qualified_provider_model;
use selt_agent::providers::{ProviderId, SUPPORTED_PROVIDERS, provider_protocol};
use selt_editor::kit::SeltPalette;

use crate::app::AppState;
use crate::settings::{choice_pill, group_label, grouped_list};

const MAX_VISIBLE_MODELS: usize = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelPickerTarget {
    Summary,
    Delegated,
}

pub(crate) struct AuthenticatedCatalogLoad {
    pub(crate) authenticated_providers: Vec<ProviderId>,
    pub(crate) catalogs: BTreeMap<ProviderId, Vec<ModelInfo>>,
    pub(crate) errors: Vec<String>,
}

#[derive(Default)]
pub(crate) struct AgentModelsSettingsUi {
    pub(crate) expanded_picker: Option<ModelPickerTarget>,
    pub(crate) search_input: TextEdit,
    pub(crate) provider_filter: Option<ProviderId>,
    pub(crate) authenticated_providers: Vec<ProviderId>,
    pub(crate) catalogs: BTreeMap<ProviderId, Vec<ModelInfo>>,
    pub(crate) loading: bool,
    pub(crate) loaded: bool,
    pub(crate) errors: Vec<String>,
    pub(crate) bg_rx: Option<mpsc::Receiver<AuthenticatedCatalogLoad>>,
}

impl AppState {
    pub(crate) fn refresh_authenticated_model_catalogs(&mut self, force: bool) {
        if !force && (self.agent_models_ui.loaded || self.agent_models_ui.loading) {
            return;
        }
        let Some(wake) = self.bg_wake.clone() else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        self.agent_models_ui.loading = true;
        self.agent_models_ui.bg_rx = Some(rx);
        std::thread::Builder::new()
            .name("selt-settings-models".to_string())
            .spawn(move || {
                let env_lookup = |k: &str| std::env::var(k).ok();
                let (authenticated_providers, catalogs, errors) =
                    if let Some(auth_path) = default_auth_path() {
                        let store = AuthStore::new(auth_path);
                        let authed: Vec<ProviderId> = SUPPORTED_PROVIDERS
                            .into_iter()
                            .filter(|&id| provider_has_credential(&store, id, &env_lookup))
                            .collect();
                        let (cats, errs) =
                            load_authenticated_catalogs(&store, env_lookup, &BTreeMap::new(), true);
                        (authed, cats, errs)
                    } else {
                        (Vec::new(), BTreeMap::new(), Vec::new())
                    };
                let _ = tx.send(AuthenticatedCatalogLoad {
                    authenticated_providers,
                    catalogs,
                    errors,
                });
                wake();
            })
            .ok();
    }

    pub(crate) fn poll_agent_model_catalog(&mut self) -> bool {
        let Some(rx) = self.agent_models_ui.bg_rx.as_ref() else {
            return false;
        };
        match rx.try_recv() {
            Ok(payload) => {
                self.agent_models_ui.bg_rx = None;
                self.agent_models_ui.loading = false;
                self.agent_models_ui.loaded = true;
                self.agent_models_ui.authenticated_providers = payload.authenticated_providers;
                self.agent_models_ui.catalogs = payload.catalogs;
                self.agent_models_ui.errors = payload.errors;
                if let Some(filter) = self.agent_models_ui.provider_filter
                    && !self
                        .agent_models_ui
                        .authenticated_providers
                        .contains(&filter)
                {
                    self.agent_models_ui.provider_filter = None;
                }
                true
            }
            Err(mpsc::TryRecvError::Empty) => false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.agent_models_ui.bg_rx = None;
                self.agent_models_ui.loading = false;
                self.agent_models_ui.loaded = true;
                true
            }
        }
    }

    fn apply_selected_model(
        &mut self,
        target: ModelPickerTarget,
        prov: ProviderId,
        model_id: &str,
    ) {
        let qualified = format!("{}/{}", prov.as_str(), model_id);
        match target {
            ModelPickerTarget::Summary => {
                self.update_prefs(|prefs| {
                    prefs.summary_model = Some(qualified);
                });
            }
            ModelPickerTarget::Delegated => {
                let supported =
                    supported_efforts_for_model(prov, model_id, &self.agent_models_ui.catalogs);
                self.update_prefs(|prefs| {
                    prefs.subagent_model = Some(qualified);
                    if let Some(existing) = prefs.subagent_effort.as_deref()
                        && let Some(parsed) = EffortLevel::parse(existing)
                    {
                        let (clamped, _) = clamp_effort(parsed, &supported);
                        if clamped != parsed {
                            prefs.subagent_effort = Some(clamped.as_str().to_string());
                        }
                    }
                });
            }
        }
        self.agent_models_ui.expanded_picker = None;
        self.agent_models_ui.search_input.focused = false;
    }
}

fn supported_efforts_for_model(
    provider: ProviderId,
    model: &str,
    catalogs: &BTreeMap<ProviderId, Vec<ModelInfo>>,
) -> Vec<EffortLevel> {
    if let Some(levels) = catalog_effort_levels(provider, model, catalogs) {
        return levels;
    }
    let proto = provider_protocol(provider, model, None);
    supported_effort_levels(provider, model, proto, None)
}

fn available_delegated_efforts(state: &AppState) -> Vec<EffortLevel> {
    let Some((prov, model)) = state
        .prefs
        .subagent_model
        .as_deref()
        .and_then(parse_qualified_provider_model)
    else {
        return ALL_EFFORT_LEVELS.to_vec();
    };
    let levels = supported_efforts_for_model(prov, &model, &state.agent_models_ui.catalogs);
    if levels.is_empty() {
        ALL_EFFORT_LEVELS.to_vec()
    } else {
        levels
    }
}

fn effort_label(level: EffortLevel) -> &'static str {
    match level {
        EffortLevel::Off => "Off",
        EffortLevel::Minimal => "Minimal",
        EffortLevel::Low => "Low",
        EffortLevel::Medium => "Medium",
        EffortLevel::High => "High",
        EffortLevel::XHigh => "XHigh",
        EffortLevel::Max => "Max",
    }
}

fn collect_filtered_models(state: &AppState) -> Vec<(ProviderId, String, Option<String>)> {
    let ui = &state.agent_models_ui;
    let query = ui.search_input.text.trim().to_ascii_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let matches_query = |prov: ProviderId, id: &str, name: Option<&str>| {
        if words.is_empty() {
            return true;
        }
        let hay = format!("{} {} {}", prov.as_str(), id, name.unwrap_or("")).to_ascii_lowercase();
        words.iter().all(|w| hay.contains(w))
    };

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if words.is_empty() {
        for recent in &state.prefs.recent_models {
            let Some(prov) = ProviderId::from_id(&recent.provider) else {
                continue;
            };
            if !ui.authenticated_providers.contains(&prov) {
                continue;
            }
            if ui.provider_filter.is_some_and(|f| f != prov) {
                continue;
            }
            let key = format!("{}/{}", prov.as_str(), recent.model);
            if seen.insert(key) {
                out.push((prov, recent.model.clone(), Some("Recent".to_string())));
                if out.len() >= MAX_VISIBLE_MODELS {
                    return out;
                }
            }
        }
    }

    for &prov in &ui.authenticated_providers {
        if ui.provider_filter.is_some_and(|f| f != prov) {
            continue;
        }
        if let Some(list) = ui.catalogs.get(&prov) {
            for info in list {
                if !matches_query(prov, &info.id, info.name.as_deref()) {
                    continue;
                }
                let key = format!("{}/{}", prov.as_str(), info.id);
                if seen.insert(key) {
                    out.push((prov, info.id.clone(), info.name.clone()));
                    if out.len() >= MAX_VISIBLE_MODELS {
                        return out;
                    }
                }
            }
        }
    }

    out
}

struct ModelPickerSpec {
    target: ModelPickerTarget,
    toggle_key: &'static str,
    title: &'static str,
    subtitle: &'static str,
    default_label: &'static str,
    reset_key: &'static str,
    reset_label: &'static str,
}

fn model_picker_row(
    state: &AppState,
    spec: &ModelPickerSpec,
    current_value: Option<&str>,
    p: SeltPalette,
) -> El {
    let target = spec.target;
    let expanded = state.agent_models_ui.expanded_picker == Some(target);
    let badge_label = match current_value {
        Some(v) => format!("{v} {}", if expanded { "▴" } else { "▾" }),
        None => format!(
            "{} {}",
            spec.default_label,
            if expanded { "▴" } else { "▾" }
        ),
    };

    let header = row()
        .w_full()
        .px(14.0)
        .py(10.0)
        .center_y()
        .justify_between()
        .gap(12.0)
        .child(
            col()
                .grow(1.0)
                .shrink_by(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(spec.title)
                        .font(TextStyle::new(12.5, 500.0))
                        .color(p.text),
                )
                .child(
                    text(spec.subtitle)
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .font(TextStyle::new(11.0, 400.0))
                        .color(p.text_dim),
                ),
        )
        .child(
            el().key(spec.toggle_key)
                .role("button")
                .label(format!("Configure {}", spec.title))
                .focusable(true)
                .h(26.0)
                .px(10.0)
                .shrink_by(0.0)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(if expanded {
                    p.accent.alpha(0.16)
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
                    if s.agent_models_ui.expanded_picker == Some(target) {
                        s.agent_models_ui.expanded_picker = None;
                        s.agent_models_ui.search_input.focused = false;
                    } else {
                        s.agent_models_ui.expanded_picker = Some(target);
                        s.agent_models_ui.search_input.replace_text(String::new());
                        s.agent_models_ui.provider_filter = None;
                        s.refresh_authenticated_model_catalogs(false);
                    }
                })
                .child(
                    text(badge_label)
                        .font(TextStyle::new(11.0, 500.0))
                        .color(if current_value.is_some() || expanded {
                            p.accent
                        } else {
                            p.text
                        })
                        .truncate()
                        .a11y_hidden(),
                ),
        );

    if !expanded {
        return header;
    }

    let ui = &state.agent_models_ui;
    let mono = TextStyle::new(11.0, 500.0).mono();
    let mut provider_pills = row().w_full().gap(6.0).flex_wrap().child(choice_pill(
        "settings-model-provider-all".to_string(),
        "All",
        TextStyle::new(11.0, 500.0),
        ui.provider_filter.is_none(),
        p,
        |s, tx| {
            tx.instant();
            s.agent_models_ui.provider_filter = None;
        },
    ));
    for &prov in &ui.authenticated_providers {
        let active = ui.provider_filter == Some(prov);
        provider_pills = provider_pills.child(choice_pill(
            format!("settings-model-provider-{}", prov.as_str()),
            prov.as_str(),
            TextStyle::new(11.0, 500.0),
            active,
            p,
            move |s, tx| {
                tx.instant();
                s.agent_models_ui.provider_filter = Some(prov);
            },
        ));
    }

    let controls = row()
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text_input(&ui.search_input, mono)
                .key("settings-model-search")
                .label("Filter authenticated models")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(120.0)
                .h(28.0)
                .px(10.0)
                .radius(radius::SM)
                .fill(p.bg)
                .border(1.0, p.border.alpha(0.55))
                .color(p.text)
                .placeholder("Search provider/model...", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.agent_models_ui.search_input),
        )
        .child(choice_pill(
            "settings-model-refresh".to_string(),
            if ui.loading { "Loading…" } else { "Refresh" },
            TextStyle::new(11.0, 500.0),
            false,
            p,
            |s, tx| {
                tx.instant();
                s.refresh_authenticated_model_catalogs(true);
            },
        ))
        .child(choice_pill(
            spec.reset_key.to_string(),
            spec.reset_label,
            TextStyle::new(11.0, 500.0),
            current_value.is_none(),
            p,
            move |s, tx| {
                tx.instant();
                match target {
                    ModelPickerTarget::Summary => {
                        s.update_prefs(|prefs| prefs.summary_model = None);
                    }
                    ModelPickerTarget::Delegated => {
                        s.update_prefs(|prefs| prefs.subagent_model = None);
                    }
                }
                s.agent_models_ui.expanded_picker = None;
                s.agent_models_ui.search_input.focused = false;
            },
        ));

    let items = collect_filtered_models(state);
    let mut list_col = col().w_full().gap(2.0);
    if ui.loading && items.is_empty() {
        list_col = list_col.child(
            text("Loading models from authenticated providers…")
                .font(TextStyle::new(11.0, 400.0))
                .color(p.text_dim),
        );
    } else if ui.authenticated_providers.is_empty() {
        list_col = list_col.child(
            text("No authenticated providers found. Sign in to a provider to pick a model.")
                .font(TextStyle::new(11.0, 400.0))
                .color(p.text_dim),
        );
    } else if items.is_empty() {
        list_col = list_col.child(
            text("No matching models.")
                .font(TextStyle::new(11.0, 400.0))
                .color(p.text_dim),
        );
    } else {
        for (idx, (prov, model_id, display_name)) in items.into_iter().enumerate() {
            let qualified = format!("{}/{}", prov.as_str(), model_id);
            let is_selected = current_value == Some(qualified.as_str());
            let selected_id = model_id.clone();
            let sub = display_name.filter(|n| n != &model_id);
            let mut item_row = row()
                .key(format!("settings-model-option-{idx}"))
                .role("button")
                .label(format!("Select {qualified}"))
                .focusable(true)
                .w_full()
                .px(8.0)
                .py(6.0)
                .center_y()
                .justify_between()
                .gap(8.0)
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(if is_selected {
                    p.accent.alpha(0.14)
                } else {
                    p.bg.alpha(0.0)
                })
                .hover(if is_selected {
                    p.accent.alpha(0.20)
                } else {
                    p.bg_hover
                })
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    tx.instant();
                    s.apply_selected_model(target, prov, &selected_id);
                })
                .child(
                    text(qualified)
                        .font(mono)
                        .color(if is_selected { p.accent } else { p.text })
                        .truncate()
                        .a11y_hidden(),
                );
            if let Some(sub_label) = sub {
                item_row = item_row.child(
                    text(sub_label)
                        .font(TextStyle::new(10.5, 400.0))
                        .color(p.text_dim)
                        .shrink_by(0.0)
                        .a11y_hidden(),
                );
            }
            list_col = list_col.child(item_row);
        }
    }

    let mut drawer = col()
        .w_full()
        .px(14.0)
        .pb(12.0)
        .pt(4.0)
        .gap(8.0)
        .child(provider_pills)
        .child(controls);

    if !ui.errors.is_empty() {
        drawer = drawer.child(
            text(ui.errors.join(" · "))
                .w_full()
                .min_w(0.0)
                .wrap_anywhere()
                .font(TextStyle::new(10.5, 400.0))
                .color(p.yellow),
        );
    }

    let scroll_list = el()
        .w_full()
        .max_h(190.0)
        .padding(6.0)
        .radius(radius::SM)
        .fill(p.bg)
        .border(1.0, p.border.alpha(0.45))
        .scroll(ScrollSpec::default())
        .child(list_col);

    drawer = drawer.child(scroll_list);

    col().w_full().child(header).child(drawer)
}

pub(crate) fn agent_models_section(state: &AppState, p: SeltPalette) -> El {
    let effort_options = available_delegated_efforts(state);
    let current_effort = state.prefs.subagent_effort.as_deref();
    let mut effort_pills = row().w_full().gap(6.0).flex_wrap().child(choice_pill(
        "settings-subagent-effort-inherit".to_string(),
        "Same as parent",
        TextStyle::new(11.0, 500.0),
        current_effort.is_none(),
        p,
        |s, tx| {
            tx.instant();
            s.update_prefs(|prefs| prefs.subagent_effort = None);
        },
    ));
    for level in effort_options {
        let slug = level.as_str();
        let active = current_effort == Some(slug);
        effort_pills = effort_pills.child(choice_pill(
            format!("settings-subagent-effort-{slug}"),
            effort_label(level),
            TextStyle::new(11.0, 500.0),
            active,
            p,
            move |s, tx| {
                tx.instant();
                s.update_prefs(|prefs| {
                    prefs.subagent_effort = Some(slug.to_string());
                });
            },
        ));
    }

    let effort_row = col()
        .key("settings-subagent-effort-section")
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(8.0)
        .child(
            col()
                .w_full()
                .gap(2.0)
                .child(
                    text("Subagents & spawned sessions effort")
                        .font(TextStyle::new(12.5, 500.0))
                        .color(p.text),
                )
                .child(
                    text("Default reasoning effort for delegated subagents and spawned sessions. Clamped to target model capabilities.")
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .font(TextStyle::new(11.0, 400.0))
                        .color(p.text_dim),
                ),
        )
        .child(effort_pills);

    let summary_row = model_picker_row(
        state,
        &ModelPickerSpec {
            target: ModelPickerTarget::Summary,
            toggle_key: "settings-model-summary-toggle",
            title: "Compaction & summary model",
            subtitle: "Used for automatic context compaction, /compact, and short completions.",
            default_label: "Same as session",
            reset_key: "settings-model-summary-reset",
            reset_label: "Same as session (default)",
        },
        state.prefs.summary_model.as_deref(),
        p,
    );
    let delegated_row = model_picker_row(
        state,
        &ModelPickerSpec {
            target: ModelPickerTarget::Delegated,
            toggle_key: "settings-model-subagent-toggle",
            title: "Subagents & spawned sessions",
            subtitle: "Default model for subagents, handoffs, and Plan Board workers. Explicit overrides always win; manual New Agent is unchanged.",
            default_label: "Same as parent",
            reset_key: "settings-model-subagent-reset",
            reset_label: "Same as parent (default)",
        },
        state.prefs.subagent_model.as_deref(),
        p,
    );
    let card = grouped_list(
        "settings-agent-models-card",
        vec![summary_row, delegated_row, effort_row],
        p,
    );

    col()
        .key("settings-agent-models-section")
        .w_full()
        .gap(8.0)
        .child(group_label("AGENT MODELS", p))
        .child(card)
}
