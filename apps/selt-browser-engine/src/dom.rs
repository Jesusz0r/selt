//! Lightweight HTML document parser, deterministic layout, and Level 2 DOM action runner.

use std::collections::HashMap;

use selt_computer::{COMPUTER_DELTA_MAX_BYTES, SemanticNode};
use selt_shared::web_preview::{
    PREVIEW_GET_MAX_BYTES, PREVIEW_SNAPSHOT_MAX_BYTES, PREVIEW_SNAPSHOT_MAX_REFS, PickKind,
    PreviewDomAction, PreviewGetProperty, PreviewScrollDirection, PreviewSnapshotRef,
    WebPreviewPickedElement, WebPreviewRect, sanitize_preview_text, truncate_utf8_bytes,
};

#[derive(Clone, Debug)]
pub(crate) struct DomElement {
    pub(crate) tag: String,
    pub(crate) dom_id: Option<String>,
    pub(crate) role: String,
    pub(crate) text: String,
    pub(crate) value: String,
    pub(crate) placeholder: String,
    pub(crate) href: Option<String>,
    pub(crate) input_type: String,
    pub(crate) sensitive: bool,
    pub(crate) options: Vec<(String, String)>,
    pub(crate) hidden: bool,
    pub(crate) disabled: bool,
    pub(crate) onclick: Option<String>,
    pub(crate) classes: Vec<String>,
    pub(crate) attrs: Vec<(String, String)>,
    pub(crate) rect: WebPreviewRect,
}

impl DomElement {
    pub(crate) fn is_interactive(&self) -> bool {
        matches!(
            self.tag.as_str(),
            "a" | "button" | "input" | "textarea" | "select" | "summary"
        ) || matches!(
            self.role.as_str(),
            "button"
                | "link"
                | "textbox"
                | "searchbox"
                | "checkbox"
                | "radio"
                | "combobox"
                | "tab"
                | "menuitem"
                | "switch"
                | "option"
        )
    }

    pub(crate) fn is_password(&self) -> bool {
        self.tag == "input" && self.input_type.eq_ignore_ascii_case("password")
    }

    pub(crate) fn is_secret(&self) -> bool {
        self.is_password()
            || self.sensitive
            || (matches!(self.tag.as_str(), "input" | "textarea")
                && looks_like_secret_value(&self.value))
    }

    pub(crate) fn selector(&self, idx: usize) -> String {
        if let Some(id) = &self.dom_id
            && !id.is_empty()
        {
            format!("#{id}")
        } else {
            format!("{}:nth-of-type({})", self.tag, idx + 1)
        }
    }

    pub(crate) fn display_label(&self) -> String {
        if matches!(self.tag.as_str(), "input" | "textarea") {
            if self.is_secret() {
                if !self.placeholder.is_empty() {
                    return self.placeholder.clone();
                }
                return if !self.value.is_empty() {
                    "[redacted]".to_string()
                } else {
                    String::new()
                };
            }
            if !self.value.is_empty() {
                return self.value.clone();
            }
            if !self.placeholder.is_empty() {
                return self.placeholder.clone();
            }
        }
        if self.tag == "select" {
            if let Some((val, lbl)) = self.options.iter().find(|(v, _)| v == &self.value) {
                return if lbl.is_empty() {
                    val.clone()
                } else {
                    lbl.clone()
                };
            }
            if let Some((val, lbl)) = self.options.first() {
                return if lbl.is_empty() {
                    val.clone()
                } else {
                    lbl.clone()
                };
            }
        }
        self.text.clone()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ParsedScriptLog {
    pub(crate) level: String,
    pub(crate) message: String,
    pub(crate) is_error: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct DomDocument {
    pub(crate) title: String,
    pub(crate) raw_html: String,
    pub(crate) elements: Vec<DomElement>,
    pub(crate) script_logs: Vec<ParsedScriptLog>,
    pub(crate) refs: Vec<(String, usize)>,
    pub(crate) elem_refs: HashMap<usize, String>,
    pub(crate) next_ref_id: usize,
    pub(crate) prev_semantics: Option<HashMap<String, (String, String)>>,
    pub(crate) prev_mode: Option<(bool, bool, bool)>,
    pub(crate) focused_idx: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextMatchKind {
    Contains,
    Exact,
    ExactCaseFirst,
}

#[derive(Clone, Debug)]
struct PlaywrightTextSelector {
    base: String,
    target: String,
    kind: TextMatchKind,
}

fn unquote_selector_arg(arg: &str) -> (&str, bool) {
    let trimmed = arg.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        (&trimmed[1..trimmed.len() - 1], true)
    } else {
        (trimmed, false)
    }
}

/// Parses Playwright-style text selectors: `text=...`, `<base>:has-text(...)`,
/// `<base>:text-is(...)`, and `<base>:text(...)` (base may be empty).
fn parse_playwright_text_selector(sel: &str) -> Option<PlaywrightTextSelector> {
    let s = sel.trim();
    if s.ends_with(')') {
        for (needle, kind) in [
            (":has-text(", TextMatchKind::Contains),
            (":text-is(", TextMatchKind::ExactCaseFirst),
            (":text(", TextMatchKind::Contains),
        ] {
            if let Some(pos) = s.rfind(needle) {
                let arg = &s[pos + needle.len()..s.len() - 1];
                let (target, _quoted) = unquote_selector_arg(arg);
                if target.trim().is_empty() {
                    return None;
                }
                return Some(PlaywrightTextSelector {
                    base: s[..pos].to_string(),
                    target: target.trim().to_string(),
                    kind,
                });
            }
        }
    }
    if s.get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("text"))
    {
        let rest = s[4..].trim_start();
        if let Some(arg) = rest.strip_prefix('=') {
            let (target, quoted) = unquote_selector_arg(arg);
            if target.trim().is_empty() {
                return None;
            }
            return Some(PlaywrightTextSelector {
                base: String::new(),
                target: target.trim().to_string(),
                kind: if quoted {
                    TextMatchKind::Exact
                } else {
                    TextMatchKind::Contains
                },
            });
        }
    }
    None
}

fn element_attr_value<'a>(el: &'a DomElement, name: &str) -> Option<&'a str> {
    let lower = name.to_ascii_lowercase();
    if el.is_secret() && lower == "value" {
        return None;
    }
    if lower == "id"
        && let Some(id) = el.dom_id.as_deref()
    {
        return Some(id);
    }
    el.attrs
        .iter()
        .find(|(n, _)| n == &lower)
        .map(|(_, v)| v.as_str())
}

/// Matches an element against a simple compound base selector (tag / `*` / `#id` /
/// `.class` / `[attr]` / `[attr=value]` / `:nth-of-type(n)`), taking the last compound
/// after any descendant/child combinators.
fn element_matches_base(el: &DomElement, idx: usize, base: &str) -> bool {
    let trimmed = base.trim();
    let mut last_start = 0usize;
    let mut in_bracket = false;
    let mut quote: Option<char> = None;
    for (idx, ch) in trimmed.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' if in_bracket => quote = Some(ch),
            '[' => in_bracket = true,
            ']' => in_bracket = false,
            '>' | '+' | '~' if !in_bracket => last_start = idx + ch.len_utf8(),
            c if c.is_whitespace() && !in_bracket => last_start = idx + ch.len_utf8(),
            _ => {}
        }
    }
    let effective = trimmed[last_start..].trim();
    if effective.is_empty() || effective == "*" {
        return true;
    }
    let bytes = effective.as_bytes();
    let mut i = 0usize;
    if i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'*') {
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'*')
        {
            i += 1;
        }
        let tag = &effective[start..i];
        if tag != "*" && !el.tag.eq_ignore_ascii_case(tag) {
            return false;
        }
    }
    while i < bytes.len() {
        match bytes[i] {
            b'#' | b'.' => {
                let is_id = bytes[i] == b'#';
                i += 1;
                let start = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-' || bytes[i] == b'_')
                {
                    i += 1;
                }
                if start == i {
                    return false;
                }
                let name = &effective[start..i];
                if is_id {
                    if el.dom_id.as_deref() != Some(name) {
                        return false;
                    }
                } else if !el.classes.iter().any(|c| c == name) {
                    return false;
                }
            }
            b'[' => {
                let Some(rel_end) = effective[i..].find(']') else {
                    return false;
                };
                let inside = effective[i + 1..i + rel_end].trim();
                i += rel_end + 1;
                if let Some((name_raw, value_raw)) = inside.split_once('=') {
                    let name = name_raw.trim().to_ascii_lowercase();
                    let (value, _quoted) = unquote_selector_arg(value_raw.trim());
                    if element_attr_value(el, &name) != Some(value) {
                        return false;
                    }
                } else if element_attr_value(el, &inside.to_ascii_lowercase()).is_none() {
                    return false;
                }
            }
            b':' => {
                let rest = &effective[i..];
                if let Some(after) = rest.strip_prefix(":nth-of-type(") {
                    let Some(rel_end) = after.find(')') else {
                        return false;
                    };
                    let Ok(n) = after[..rel_end].trim().parse::<usize>() else {
                        return false;
                    };
                    if idx + 1 != n {
                        return false;
                    }
                    i += ":nth-of-type(".len() + rel_end + 1;
                } else {
                    // Unsupported pseudo-class: match on the compound parsed so far.
                    break;
                }
            }
            _ => return false,
        }
    }
    true
}

impl DomDocument {
    pub(crate) fn empty(title: &str) -> Self {
        Self {
            title: title.to_string(),
            raw_html: String::new(),
            elements: Vec::new(),
            script_logs: Vec::new(),
            refs: Vec::new(),
            elem_refs: HashMap::new(),
            next_ref_id: 1,
            prev_semantics: None,
            prev_mode: None,
            focused_idx: None,
        }
    }

    pub(crate) fn from_html(html: &str, viewport_width: u32) -> Self {
        let mut title = extract_tag_text(html, "title").unwrap_or_default();
        let script_logs = extract_script_logs(html);
        let mut elements = Vec::new();
        let mut pos = 0usize;
        let bytes = html.as_bytes();

        while pos < bytes.len() {
            let Some(rel_start) = html[pos..].find('<') else {
                break;
            };
            let tag_start = pos + rel_start;
            let Some(rel_end) = html[tag_start..].find('>') else {
                break;
            };
            let tag_end = tag_start + rel_end;
            let inside = html[tag_start + 1..tag_end].trim();
            pos = tag_end + 1;

            if inside.is_empty() || inside.starts_with('!') || inside.starts_with('?') {
                continue;
            }
            if inside.starts_with('/') {
                continue;
            }

            let self_closing = inside.ends_with('/');
            let header = inside.trim_end_matches('/').trim();
            let mut parts = header.splitn(2, char::is_whitespace);
            let tag_name = parts.next().unwrap_or("").to_ascii_lowercase();
            let attrs_raw = parts.next().unwrap_or("");

            if matches!(
                tag_name.as_str(),
                "script" | "style" | "head" | "meta" | "link" | "noscript"
            ) {
                if !self_closing {
                    let close_pat = format!("</{tag_name}");
                    if let Some(close_rel) = html[pos..].to_ascii_lowercase().find(&close_pat)
                        && let Some(gt) = html[pos + close_rel..].find('>')
                    {
                        pos = pos + close_rel + gt + 1;
                    }
                }
                continue;
            }

            if !matches!(
                tag_name.as_str(),
                "h1" | "h2"
                    | "h3"
                    | "p"
                    | "a"
                    | "button"
                    | "input"
                    | "textarea"
                    | "select"
                    | "label"
                    | "li"
                    | "div"
                    | "span"
            ) {
                continue;
            }

            let hidden = has_flag_attr(attrs_raw, "hidden")
                || extract_attr(attrs_raw, "aria-hidden")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"))
                || extract_attr(attrs_raw, "style")
                    .is_some_and(|s| s.contains("display:none") || s.contains("display: none"));
            let mut options = Vec::new();
            let mut selected_option_value = None;
            let inner_text = if self_closing || matches!(tag_name.as_str(), "input") {
                String::new()
            } else {
                let close_pat = format!("</{tag_name}>");
                if let Some(close_rel) = html[pos..].to_ascii_lowercase().find(&close_pat) {
                    let raw_inner = &html[pos..pos + close_rel];
                    // Peek (do not consume) for wrapper containers so nested elements
                    // like `<div><button>Save</button></div>` parse as their own
                    // elements and text selectors can prefer the interactive descendant.
                    // Leaf/select/textarea content stays consumed as before.
                    if !matches!(tag_name.as_str(), "div" | "span") || hidden {
                        pos += close_rel + close_pat.len();
                    }
                    if tag_name == "select" {
                        let (opts, selected) = extract_select_options(raw_inner);
                        options = opts;
                        selected_option_value = selected;
                    }
                    if matches!(tag_name.as_str(), "div" | "span") {
                        strip_inner_tags(&strip_textarea_bodies(raw_inner))
                    } else {
                        strip_inner_tags(raw_inner)
                    }
                } else {
                    String::new()
                }
            };

            let dom_id = extract_attr(attrs_raw, "id");
            let role = extract_attr(attrs_raw, "role")
                .map(|r| r.to_ascii_lowercase())
                .unwrap_or_else(|| default_role(&tag_name).to_string());
            let value = if tag_name == "select" {
                selected_option_value
                    .or_else(|| options.first().map(|(v, _)| v.clone()))
                    .unwrap_or_default()
            } else if tag_name == "textarea" {
                inner_text.clone()
            } else {
                extract_attr(attrs_raw, "value").unwrap_or_default()
            };
            let placeholder = extract_attr(attrs_raw, "placeholder").unwrap_or_default();
            let href = extract_attr(attrs_raw, "href");
            let input_type = extract_attr(attrs_raw, "type").unwrap_or_default();
            let sensitive = is_secret_element_attrs(&tag_name, attrs_raw);
            let disabled = has_flag_attr(attrs_raw, "disabled")
                || extract_attr(attrs_raw, "aria-disabled")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
            let onclick = extract_attr(attrs_raw, "onclick");
            let text = if inner_text.is_empty() || tag_name == "textarea" {
                extract_attr(attrs_raw, "aria-label").unwrap_or_default()
            } else {
                sanitize_preview_text(&inner_text, 200)
            };

            if matches!(tag_name.as_str(), "div" | "span")
                && dom_id.is_none()
                && text.is_empty()
                && role.is_empty()
            {
                continue;
            }

            elements.push(DomElement {
                tag: tag_name,
                dom_id,
                role,
                text,
                value,
                placeholder,
                href,
                input_type,
                sensitive,
                options,
                hidden,
                disabled,
                onclick,
                classes: extract_attr(attrs_raw, "class")
                    .map(|c| c.split_whitespace().map(str::to_string).collect())
                    .unwrap_or_default(),
                attrs: parse_attr_spans(attrs_raw)
                    .into_iter()
                    .map(|span| {
                        let name = attrs_raw[span.name_start..span.name_end].to_ascii_lowercase();
                        let value = span
                            .value_span
                            .map(|(a, b)| attrs_raw[a..b].to_string())
                            .unwrap_or_default();
                        (name, value)
                    })
                    .collect(),
                rect: WebPreviewRect::default(),
            });
        }

        if title.is_empty() {
            title = elements
                .iter()
                .find(|el| el.tag == "h1" && !el.text.is_empty())
                .map(|el| el.text.clone())
                .unwrap_or_default();
        }

        let mut doc = Self {
            title: sanitize_preview_text(&title, 160),
            raw_html: html.to_string(),
            elements,
            script_logs,
            refs: Vec::new(),
            elem_refs: HashMap::new(),
            next_ref_id: 1,
            prev_semantics: None,
            prev_mode: None,
            focused_idx: None,
        };
        doc.relayout(viewport_width);
        doc
    }

    pub(crate) fn semantic_nodes(&mut self) -> Vec<SemanticNode> {
        let mut nodes = Vec::new();
        for (idx, el) in self.elements.iter().enumerate() {
            if el.hidden {
                continue;
            }
            let ref_id = self
                .elem_refs
                .entry(idx)
                .or_insert_with(|| {
                    let id = format!("@e{}", self.next_ref_id);
                    self.next_ref_id += 1;
                    id
                })
                .clone();
            if !self.refs.iter().any(|(r, _)| r == &ref_id) {
                self.refs.push((ref_id.clone(), idx));
            }
            let role = if el.role.is_empty() {
                el.tag.clone()
            } else {
                el.role.clone()
            };
            let label = el.display_label();
            nodes.push(SemanticNode {
                ref_id: ref_id.clone(),
                role,
                tag: el.tag.clone(),
                name: label,
                text: el.text.clone(),
                selector: el.selector(idx),
                rect: el.rect,
                interactive: el.is_interactive(),
                disabled: el.disabled,
                ancestor_text: String::new(),
            });
        }
        nodes
    }

    pub(crate) fn has_match(&self, selector: Option<&str>, text: Option<&str>) -> bool {
        if let Some(sel) = selector.map(str::trim).filter(|s| !s.is_empty()) {
            return self
                .resolve_selector(sel)
                .is_some_and(|idx| !self.elements[idx].hidden);
        }
        if let Some(needle) = text.map(str::trim).filter(|s| !s.is_empty()) {
            let lower = needle.to_ascii_lowercase();
            return self.elements.iter().any(|el| {
                !el.hidden
                    && (el.text.to_ascii_lowercase().contains(&lower)
                        || el.display_label().to_ascii_lowercase().contains(&lower))
            });
        }
        false
    }

    pub(crate) fn relayout(&mut self, viewport_width: u32) {
        let content_w = viewport_width.saturating_sub(48).max(160);
        let mut y = 56i32;
        for el in &mut self.elements {
            if el.hidden {
                el.rect = WebPreviewRect::default();
                continue;
            }
            let (ew, eh) = match el.tag.as_str() {
                "h1" => (content_w, 42),
                "h2" | "h3" => (content_w, 36),
                "button" => ((el.text.len() as u32 * 10 + 36).clamp(110, content_w), 34),
                "input" | "textarea" | "select" => (content_w.min(360), 34),
                "a" => ((el.text.len() as u32 * 9 + 28).clamp(90, content_w), 30),
                _ => (content_w, 32),
            };
            el.rect = WebPreviewRect {
                x: 24,
                y,
                width: ew,
                height: eh,
            };
            y += eh as i32 + 12;
        }
    }

    pub(crate) fn pick_at(
        &self,
        url: &str,
        x: i32,
        y: i32,
        scroll_y: i32,
        viewport_width: u32,
        viewport_height: u32,
    ) -> WebPreviewPickedElement {
        let doc_y = y + scroll_y;
        for (idx, el) in self.elements.iter().enumerate().rev() {
            if el.hidden {
                continue;
            }
            let r = el.rect;
            if x >= r.x && doc_y >= r.y && x < r.x + r.width as i32 && doc_y < r.y + r.height as i32
            {
                return WebPreviewPickedElement {
                    kind: PickKind::Element,
                    selector: el.selector(idx),
                    tag: el.tag.clone(),
                    text: if el.text.is_empty() {
                        el.display_label()
                    } else {
                        el.text.clone()
                    },
                    rect: r,
                    url: url.to_string(),
                };
            }
        }
        WebPreviewPickedElement {
            kind: PickKind::Element,
            selector: "body".to_string(),
            tag: "body".to_string(),
            text: self.title.clone(),
            rect: WebPreviewRect {
                x: 0,
                y: 0,
                width: viewport_width,
                height: viewport_height,
            },
            url: url.to_string(),
        }
    }

    fn resolve_playwright_text_selector(&self, parsed: &PlaywrightTextSelector) -> Option<usize> {
        let target_trim = parsed.target.trim();
        let target_lower = target_trim.to_ascii_lowercase();
        let mut best: Option<(u8, u8, u64, usize)> = None;
        for (idx, el) in self.elements.iter().enumerate() {
            if el.hidden || !element_matches_base(el, idx, &parsed.base) {
                continue;
            }
            // `display_label` redacts secret inputs, so password values never match.
            let sources: Vec<String> = [el.text.clone(), el.display_label()]
                .iter()
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect();
            let rank = match parsed.kind {
                TextMatchKind::Contains => sources
                    .iter()
                    .any(|t| t.to_ascii_lowercase().contains(&target_lower))
                    .then_some(0u8),
                TextMatchKind::Exact => sources
                    .iter()
                    .any(|t| t.to_ascii_lowercase() == target_lower)
                    .then_some(0u8),
                TextMatchKind::ExactCaseFirst => {
                    if sources.iter().any(|t| t == target_trim) {
                        Some(0u8)
                    } else if sources
                        .iter()
                        .any(|t| t.to_ascii_lowercase() == target_lower)
                    {
                        Some(1u8)
                    } else {
                        None
                    }
                }
            };
            let Some(rank) = rank else { continue };
            let area = el.rect.area();
            let key = (
                rank,
                u8::from(!el.is_interactive()),
                if area == 0 { u64::MAX } else { area },
                idx,
            );
            if best.is_none_or(|current| key < current) {
                best = Some(key);
            }
        }
        best.map(|(_, _, _, idx)| idx)
    }

    pub(crate) fn resolve_selector(&self, selector: &str) -> Option<usize> {
        let sel = selector.trim();
        if sel.starts_with('@') {
            return self
                .refs
                .iter()
                .find(|(ref_id, _)| ref_id == sel)
                .map(|(_, idx)| *idx)
                .filter(|&idx| idx < self.elements.len());
        }
        if let Some(parsed) = parse_playwright_text_selector(sel) {
            return self.resolve_playwright_text_selector(&parsed);
        }
        if let Some(id) = sel.strip_prefix('#') {
            return self
                .elements
                .iter()
                .position(|el| el.dom_id.as_deref() == Some(id));
        }
        let lower = sel.to_ascii_lowercase();
        self.elements.iter().position(|el| {
            el.tag == lower
                || el.text.eq_ignore_ascii_case(sel)
                || el.placeholder.eq_ignore_ascii_case(sel)
        })
    }

    pub(crate) fn run_action(
        &mut self,
        current_url: &str,
        scroll_y: &mut i32,
        action: PreviewDomAction,
    ) -> DomActionOutcome {
        match action {
            PreviewDomAction::Snapshot {
                interactive,
                compact,
                urls,
                selector,
                delta_since_last,
            } => self.snapshot(
                interactive,
                compact,
                urls,
                selector.as_deref(),
                delta_since_last,
            ),
            PreviewDomAction::Click {
                selector,
                button,
                clicks,
            } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                if self.elements[idx].hidden || self.elements[idx].disabled {
                    return DomActionOutcome::err(format!(
                        "Element is not interactive: {selector}"
                    ));
                }
                self.focused_idx = Some(idx);
                let href = self.elements[idx].href.clone();
                let onclick = self.elements[idx].onclick.clone();
                let tag = self.elements[idx].tag.clone();
                let mut logs = Vec::new();
                if let Some(code) = onclick {
                    logs.extend(extract_script_logs(&format!("<script>{code}</script>")));
                }
                let nav_target = href.map(|h| resolve_href(current_url, &h));
                DomActionOutcome {
                    ok: true,
                    data: Some(serde_json::json!({
                        "clicked": selector,
                        "tag": tag,
                        "button": button,
                        "clicks": clicks.clamp(1, 3),
                    })),
                    error: None,
                    navigate_to: nav_target,
                    emitted_logs: logs,
                    dirty_frame: true,
                }
            }
            PreviewDomAction::ClickAt {
                x,
                y,
                button,
                clicks,
            } => {
                let doc_y = y + *scroll_y;
                let hit_idx = self.elements.iter().enumerate().rev().find_map(|(i, el)| {
                    if el.hidden || el.disabled {
                        return None;
                    }
                    let r = el.rect;
                    (x >= r.x
                        && doc_y >= r.y
                        && x < r.x + r.width as i32
                        && doc_y < r.y + r.height as i32)
                        .then_some(i)
                });
                let mut logs = Vec::new();
                let mut nav_target = None;
                if let Some(idx) = hit_idx {
                    self.focused_idx = Some(idx);
                    if let Some(code) = self.elements[idx].onclick.clone() {
                        logs.extend(extract_script_logs(&format!("<script>{code}</script>")));
                    }
                    if let Some(href) = self.elements[idx].href.clone() {
                        nav_target = Some(resolve_href(current_url, &href));
                    }
                }
                DomActionOutcome {
                    ok: true,
                    data: Some(serde_json::json!({
                        "clickedAt": { "x": x, "y": y },
                        "button": button,
                        "clicks": clicks.clamp(1, 3),
                    })),
                    error: None,
                    navigate_to: nav_target,
                    emitted_logs: logs,
                    dirty_frame: true,
                }
            }
            PreviewDomAction::HoverAt { x, y } => DomActionOutcome::ok(
                serde_json::json!({ "hoveredAt": { "x": x, "y": y } }),
                false,
            ),
            PreviewDomAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                steps,
            } => DomActionOutcome::ok(
                serde_json::json!({
                    "dragged": {
                        "from": { "x": from_x, "y": from_y },
                        "to": { "x": to_x, "y": to_y },
                        "steps": steps.unwrap_or(10).clamp(2, 30),
                    }
                }),
                true,
            ),
            PreviewDomAction::Batch { .. } => {
                DomActionOutcome::err("Batch must be executed by LocalHttpBackend".to_string())
            }
            PreviewDomAction::Fill { selector, text } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                if self.elements[idx].disabled {
                    return DomActionOutcome::err(format!("Element is disabled: {selector}"));
                }
                self.focused_idx = Some(idx);
                self.elements[idx].value = text;
                DomActionOutcome::ok(serde_json::json!({ "filled": selector }), true)
            }
            PreviewDomAction::Type { selector, text } => {
                let (idx, target_label) = match selector {
                    Some(sel) => {
                        let Some(idx) = self.resolve_selector(&sel) else {
                            return DomActionOutcome::err(format!("Element not found: {sel}"));
                        };
                        if self.elements[idx].disabled {
                            return DomActionOutcome::err(format!("Element is disabled: {sel}"));
                        }
                        (idx, sel)
                    }
                    None => {
                        let Some(idx) = self.focused_idx.filter(|&i| i < self.elements.len())
                        else {
                            return DomActionOutcome::err(
                                "No focused element to type into (provide selector/intent or focus an input first)"
                                    .to_string(),
                            );
                        };
                        if self.elements[idx].disabled {
                            return DomActionOutcome::err(
                                "Focused element is disabled".to_string(),
                            );
                        }
                        (idx, "<focused>".to_string())
                    }
                };
                self.focused_idx = Some(idx);
                self.elements[idx].value.push_str(&text);
                DomActionOutcome::ok(serde_json::json!({ "typed": target_label }), true)
            }
            PreviewDomAction::Press { key, selector } => {
                if let Some(sel) = &selector {
                    let Some(idx) = self.resolve_selector(sel) else {
                        return DomActionOutcome::err(format!("Element not found: {sel}"));
                    };
                    self.focused_idx = Some(idx);
                }
                DomActionOutcome::ok(serde_json::json!({ "pressed": key }), false)
            }
            PreviewDomAction::Wait {
                ms,
                selector,
                text,
                timeout_ms,
                state,
                url_contains,
            } => {
                let has_condition = selector.is_some()
                    || text.is_some()
                    || state.is_some()
                    || url_contains.is_some();
                if !has_condition {
                    if let Some(delay) = ms.or(timeout_ms) {
                        std::thread::sleep(std::time::Duration::from_millis(delay.min(20_000)));
                        return DomActionOutcome::ok(
                            serde_json::json!({ "waitedMs": delay }),
                            false,
                        );
                    }
                    return DomActionOutcome::ok(serde_json::json!({ "waited": true }), false);
                }
                if let Some(ref sub) = url_contains
                    && !current_url.contains(sub.as_str())
                {
                    return DomActionOutcome::err(format!(
                        "Timed out waiting for URL containing: {sub}"
                    ));
                }
                if let Some(ref sel) = selector {
                    let found_idx = self.resolve_selector(sel);
                    let want = state.as_deref().unwrap_or("visible");
                    let ok = match want {
                        "detached" => found_idx.is_none(),
                        "hidden" => found_idx.is_none_or(|i| self.elements[i].hidden),
                        "attached" => found_idx.is_some(),
                        _ => found_idx.is_some_and(|i| !self.elements[i].hidden),
                    };
                    if !ok {
                        return DomActionOutcome::err(format!(
                            "Timed out waiting for {sel} ({want})"
                        ));
                    }
                }
                if let Some(ref needle) = text {
                    let found = self.elements.iter().any(|el| {
                        !el.hidden
                            && (el.text.contains(needle.as_str())
                                || (!el.is_secret() && el.value.contains(needle.as_str())))
                    }) || self.title.contains(needle.as_str());
                    if !found {
                        return DomActionOutcome::err(format!(
                            "Timed out waiting for text: {needle}"
                        ));
                    }
                }
                DomActionOutcome::ok(serde_json::json!({ "waited": true }), false)
            }
            PreviewDomAction::Get { property, selector } => {
                let value = match property {
                    PreviewGetProperty::Url => current_url.to_string(),
                    PreviewGetProperty::Title => self.title.clone(),
                    PreviewGetProperty::Html => match selector {
                        Some(sel) => match self.resolve_selector(&sel) {
                            Some(idx) => {
                                let el = &self.elements[idx];
                                if el.is_secret() {
                                    if el.tag == "textarea" {
                                        "<textarea>[redacted]</textarea>".to_string()
                                    } else {
                                        let kind = if el.input_type.is_empty() {
                                            "password"
                                        } else {
                                            el.input_type.as_str()
                                        };
                                        format!("<input type=\"{kind}\" value=\"[redacted]\"/>")
                                    }
                                } else {
                                    format!("<{}>{}</{}>", el.tag, el.text, el.tag)
                                }
                            }
                            None => {
                                return DomActionOutcome::err(format!("Element not found: {sel}"));
                            }
                        },
                        None => redact_password_values_in_html(&self.raw_html),
                    },
                    PreviewGetProperty::Text => match selector {
                        Some(sel) => match self.resolve_selector(&sel) {
                            Some(idx) => self.elements[idx].text.clone(),
                            None => {
                                return DomActionOutcome::err(format!("Element not found: {sel}"));
                            }
                        },
                        None => self
                            .elements
                            .iter()
                            .filter(|el| !el.hidden && !el.text.is_empty())
                            .map(|el| el.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    },
                    PreviewGetProperty::Value => {
                        let Some(sel) = selector else {
                            return DomActionOutcome::err(
                                "selector is required for get value".to_string(),
                            );
                        };
                        let Some(idx) = self.resolve_selector(&sel) else {
                            return DomActionOutcome::err(format!("Element not found: {sel}"));
                        };
                        let el = &self.elements[idx];
                        if el.is_secret() {
                            return DomActionOutcome::ok(
                                serde_json::json!({ "value": "[redacted]", "masked": true }),
                                false,
                            );
                        }
                        el.value.clone()
                    }
                };
                let total_bytes = value.len();
                let was_truncated = total_bytes > PREVIEW_GET_MAX_BYTES;
                let clamped = truncate_utf8_bytes(&value, PREVIEW_GET_MAX_BYTES);
                let mut payload = serde_json::json!({ "value": clamped });
                if was_truncated {
                    payload["truncated"] = serde_json::Value::Bool(true);
                    payload["totalBytes"] = serde_json::json!(total_bytes);
                }
                DomActionOutcome::ok(payload, false)
            }
            PreviewDomAction::Scroll {
                direction,
                amount,
                selector,
            } => {
                let target_idx = if let Some(sel) = &selector {
                    let Some(idx) = self.resolve_selector(sel) else {
                        return DomActionOutcome::err(format!("Element not found: {sel}"));
                    };
                    Some(idx)
                } else {
                    None
                };
                if let (None, Some(idx)) = (direction, target_idx) {
                    let rect = self.elements[idx].rect;
                    *scroll_y = (rect.y - 200).max(0);
                    return DomActionOutcome::ok(
                        serde_json::json!({ "scrollY": *scroll_y, "intoView": true }),
                        true,
                    );
                }
                let amt = amount.unwrap_or(240).clamp(0, 10_000);
                match direction.unwrap_or(PreviewScrollDirection::Down) {
                    PreviewScrollDirection::Down => *scroll_y = (*scroll_y + amt).max(0),
                    PreviewScrollDirection::Up => *scroll_y = (*scroll_y - amt).max(0),
                    PreviewScrollDirection::Top => *scroll_y = 0,
                    PreviewScrollDirection::Bottom => {
                        let max_y = self
                            .elements
                            .iter()
                            .map(|e| e.rect.y + e.rect.height as i32)
                            .max()
                            .unwrap_or(0);
                        *scroll_y = max_y.saturating_sub(200).max(0);
                    }
                    PreviewScrollDirection::Left | PreviewScrollDirection::Right => {}
                }
                DomActionOutcome::ok(serde_json::json!({ "scrollY": *scroll_y }), true)
            }
            PreviewDomAction::Hover { selector } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                let rect = self.elements[idx].rect;
                DomActionOutcome::ok(
                    serde_json::json!({ "hovered": selector, "rect": rect }),
                    false,
                )
            }
            PreviewDomAction::Rect { selector } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                let rect = self.elements[idx].rect;
                DomActionOutcome::ok(serde_json::json!({ "rect": rect }), false)
            }
            PreviewDomAction::SelectOption {
                selector,
                value,
                label,
            } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                if self.elements[idx].disabled {
                    return DomActionOutcome::err(format!("Element is disabled: {selector}"));
                }
                if self.elements[idx].tag != "select" {
                    return DomActionOutcome::err(format!("Element is not a <select>: {selector}"));
                }
                let matched = self.elements[idx]
                    .options
                    .iter()
                    .find(|(opt_val, opt_lbl)| {
                        value.as_deref().is_some_and(|v| opt_val == v)
                            || label.as_deref().is_some_and(|l| opt_lbl == l)
                    })
                    .cloned();
                let Some((chosen_val, chosen_lbl)) = matched else {
                    return DomActionOutcome::err(format!("Option not found in {selector}"));
                };
                self.elements[idx].value = chosen_val.clone();
                DomActionOutcome::ok(
                    serde_json::json!({ "selected": selector, "value": chosen_val, "label": chosen_lbl }),
                    true,
                )
            }
        }
    }

    fn snapshot(
        &mut self,
        interactive: bool,
        compact: bool,
        urls: bool,
        selector: Option<&str>,
        delta_since_last: bool,
    ) -> DomActionOutcome {
        let root_idx = selector.and_then(|s| self.resolve_selector(s));
        if selector.is_some() && root_idx.is_none() {
            return DomActionOutcome::err("Target selector not found".to_string());
        }

        if root_idx.is_none() {
            self.refs.clear();
        }
        let mut lines = Vec::new();
        let mut ref_items = Vec::new();
        let mut cur_semantics: HashMap<String, (String, String)> = HashMap::new();
        let mut used_bytes = 0usize;

        for (idx, el) in self.elements.iter().enumerate() {
            if let Some(target) = root_idx
                && idx != target
            {
                continue;
            }
            if el.hidden {
                continue;
            }
            if interactive && !el.is_interactive() {
                continue;
            }
            if compact && el.text.is_empty() && !el.is_interactive() {
                continue;
            }
            if ref_items.len() >= PREVIEW_SNAPSHOT_MAX_REFS {
                break;
            }
            let ref_id = self
                .elem_refs
                .entry(idx)
                .or_insert_with(|| {
                    let id = format!("@e{}", self.next_ref_id);
                    self.next_ref_id += 1;
                    id
                })
                .clone();
            let label = el.display_label();
            let href_suffix = if urls {
                el.href
                    .as_deref()
                    .map(|h| format!(" ({h})"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            let role = if el.role.is_empty() {
                el.tag.as_str()
            } else {
                el.role.as_str()
            };
            let line = format!("[{ref_id}] {role} \"{}\"{href_suffix}", label);
            if used_bytes + line.len() + 1 > PREVIEW_SNAPSHOT_MAX_BYTES {
                break;
            }
            used_bytes += line.len() + 1;
            let redacted_val = if el.is_secret() {
                if el.value.is_empty() {
                    ""
                } else {
                    "[redacted]"
                }
            } else {
                el.value.as_str()
            };
            let sig = format!("{role}\0{label}\0{}\0{redacted_val}", el.disabled);
            cur_semantics.insert(ref_id.clone(), (sig, line.clone()));
            if let Some(existing) = self.refs.iter_mut().find(|(r, _)| r == &ref_id) {
                existing.1 = idx;
            } else {
                self.refs.push((ref_id.clone(), idx));
            }
            lines.push(line);
            ref_items.push(PreviewSnapshotRef {
                ref_id,
                label: if label.is_empty() {
                    el.tag.clone()
                } else {
                    label
                },
                tag: el.tag.clone(),
                role: role.to_string(),
                text: el.text.clone(),
                rect: el.rect,
            });
        }

        let cur_mode = (interactive, compact, urls);
        let prev_mode = self.prev_mode;
        let prev = if root_idx.is_none() {
            self.prev_mode = Some(cur_mode);
            self.prev_semantics.replace(cur_semantics.clone())
        } else {
            None
        };
        if delta_since_last
            && root_idx.is_none()
            && prev_mode == Some(cur_mode)
            && let Some(prev_map) = prev
            && !prev_map.is_empty()
        {
            let mut added = Vec::new();
            let mut changed = Vec::new();
            let mut removed = Vec::new();
            for (id, (sig, line)) in &cur_semantics {
                match prev_map.get(id) {
                    None => added.push(format!("+ {line}")),
                    Some((psig, _)) if psig != sig => changed.push(format!("~ {line}")),
                    _ => {}
                }
            }
            for id in prev_map.keys() {
                if !cur_semantics.contains_key(id) {
                    removed.push(format!("- [{id}]"));
                }
            }
            let denom = prev_map.len().max(cur_semantics.len()).max(1);
            let total_changes = added.len() + changed.len() + removed.len();
            if total_changes * 100 <= denom * 40 {
                let mut delta_lines = Vec::new();
                let mut delta_bytes = 0usize;
                for dl in added.iter().chain(changed.iter()).chain(removed.iter()) {
                    if delta_bytes + dl.len() + 1 > COMPUTER_DELTA_MAX_BYTES {
                        break;
                    }
                    delta_bytes += dl.len() + 1;
                    delta_lines.push(dl.as_str());
                }
                let delta_text = if delta_lines.is_empty() {
                    "(no semantic changes)".to_string()
                } else {
                    delta_lines.join("\n")
                };
                return DomActionOutcome::ok(
                    serde_json::json!({
                        "mode": "delta",
                        "delta": delta_text,
                        "addedCount": added.len(),
                        "removedCount": removed.len(),
                        "changedCount": changed.len(),
                        "total": cur_semantics.len(),
                    }),
                    false,
                );
            }
            return DomActionOutcome::ok(
                serde_json::json!({
                    "mode": "snapshot",
                    "deltaFallback": "high_churn",
                    "snapshot": lines.join("\n"),
                    "refs": ref_items,
                }),
                false,
            );
        }

        DomActionOutcome::ok(
            serde_json::json!({
                "mode": "snapshot",
                "snapshot": lines.join("\n"),
                "refs": ref_items,
            }),
            false,
        )
    }
}

pub(crate) struct DomActionOutcome {
    pub(crate) ok: bool,
    pub(crate) data: Option<serde_json::Value>,
    pub(crate) error: Option<String>,
    pub(crate) navigate_to: Option<String>,
    pub(crate) emitted_logs: Vec<ParsedScriptLog>,
    pub(crate) dirty_frame: bool,
}

impl DomActionOutcome {
    fn ok(data: serde_json::Value, dirty_frame: bool) -> Self {
        Self {
            ok: true,
            data: Some(data),
            error: None,
            navigate_to: None,
            emitted_logs: Vec::new(),
            dirty_frame,
        }
    }

    fn err(error: String) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(error),
            navigate_to: None,
            emitted_logs: Vec::new(),
            dirty_frame: false,
        }
    }
}

fn default_role(tag: &str) -> &'static str {
    match tag {
        "a" => "link",
        "button" => "button",
        "input" | "textarea" => "textbox",
        "select" => "combobox",
        "h1" | "h2" | "h3" => "heading",
        _ => "",
    }
}

fn extract_select_options(raw_inner: &str) -> (Vec<(String, String)>, Option<String>) {
    let mut out = Vec::new();
    let mut selected = None;
    let lower = raw_inner.to_ascii_lowercase();
    let mut pos = 0usize;
    while let Some(rel) = lower[pos..].find("<option") {
        let start = pos + rel;
        let after_name = start + "<option".len();
        if let Some(next_b) = raw_inner.as_bytes().get(after_name).copied()
            && !next_b.is_ascii_whitespace()
            && !matches!(next_b, b'>' | b'/')
        {
            pos = after_name;
            continue;
        }
        let Some(gt) = raw_inner[start..].find('>') else {
            break;
        };
        let attrs = &raw_inner[after_name..start + gt];
        let body_start = start + gt + 1;
        let body_end = lower[body_start..]
            .find("</option>")
            .map(|r| body_start + r)
            .unwrap_or(raw_inner.len());
        let label = sanitize_preview_text(&strip_inner_tags(&raw_inner[body_start..body_end]), 200);
        let value = extract_attr(attrs, "value").unwrap_or_else(|| label.clone());
        if has_flag_attr(attrs, "selected") {
            selected = Some(value.clone());
        }
        out.push((value, label));
        pos = (body_end + "</option>".len()).min(raw_inner.len());
    }
    (out, selected)
}

const SECRET_HINT_TOKENS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "api_key",
    "api-key",
    "apikey",
    "auth_key",
    "auth-key",
    "authkey",
    "private_key",
    "private-key",
    "privatekey",
    "cvv",
    "cvc",
    "ssn",
];

fn is_secret_hint(hint: &str) -> bool {
    let lower = hint.to_ascii_lowercase();
    SECRET_HINT_TOKENS.iter().any(|tok| lower.contains(tok))
}

fn is_secret_element_attrs(tag: &str, attrs: &str) -> bool {
    if !matches!(tag, "input" | "textarea") {
        return false;
    }
    let spans = parse_attr_spans(attrs);
    for span in spans {
        let name = &attrs[span.name_start..span.name_end];
        let Some((vs, ve)) = span.value_span else {
            continue;
        };
        let val = &attrs[vs..ve];
        if name.eq_ignore_ascii_case("type") && val.eq_ignore_ascii_case("password") {
            return true;
        }
        if (name.eq_ignore_ascii_case("name")
            || name.eq_ignore_ascii_case("id")
            || name.eq_ignore_ascii_case("autocomplete"))
            && is_secret_hint(val)
        {
            return true;
        }
    }
    false
}

fn looks_like_secret_value(val: &str) -> bool {
    let bytes = val.as_bytes();
    let len = bytes.len();
    for i in 0..len {
        if i > 0 {
            let prev = bytes[i - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                continue;
            }
        }
        let rest = &bytes[i..];
        let prefixed = |prefix: &[u8], min_tail: usize, pred: fn(u8) -> bool| -> bool {
            if !rest.starts_with(prefix) {
                return false;
            }
            rest[prefix.len()..]
                .iter()
                .take_while(|&&b| pred(b))
                .count()
                >= min_tail
        };
        let is_tok: fn(u8) -> bool = |b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';
        let is_alnum: fn(u8) -> bool = |b| b.is_ascii_alphanumeric();
        let is_upper_num: fn(u8) -> bool = |b| b.is_ascii_uppercase() || b.is_ascii_digit();
        let is_slack: fn(u8) -> bool = |b| b.is_ascii_alphanumeric() || b == b'-';
        let is_bearer_tok: fn(u8) -> bool =
            |b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-');

        if prefixed(b"sk_live_", 1, is_tok)
            || prefixed(b"sk_test_", 1, is_tok)
            || prefixed(b"rk_live_", 1, is_tok)
            || prefixed(b"rk_test_", 1, is_tok)
            || prefixed(b"whsec_", 1, is_tok)
            || prefixed(b"github_pat_", 1, is_tok)
            || prefixed(b"ghp_", 1, is_alnum)
            || prefixed(b"gho_", 1, is_alnum)
            || prefixed(b"ghu_", 1, is_alnum)
            || prefixed(b"ghs_", 1, is_alnum)
            || prefixed(b"ghr_", 1, is_alnum)
            || prefixed(b"xoxb-", 1, is_slack)
            || prefixed(b"xoxa-", 1, is_slack)
            || prefixed(b"xoxp-", 1, is_slack)
            || prefixed(b"xoxr-", 1, is_slack)
            || prefixed(b"xoxs-", 1, is_slack)
            || prefixed(b"sk-", 16, is_tok)
            || prefixed(b"AIza", 20, is_tok)
            || (rest.starts_with(b"AKIA")
                && rest.len() >= 20
                && rest[4..20].iter().all(|&b| is_upper_num(b)))
        {
            return true;
        }
        if rest.starts_with(b"Bearer") && rest.len() > 7 && rest[6].is_ascii_whitespace() {
            let mut j = 6;
            while j < rest.len() && rest[j].is_ascii_whitespace() {
                j += 1;
            }
            if rest[j..].iter().take_while(|&&b| is_bearer_tok(b)).count() >= 16 {
                return true;
            }
        }
    }
    false
}

fn find_tag_end(html: &str, start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_ascii_case_insensitive(haystack: &str, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

fn redact_value_attrs_in_tag(tag: &str, attrs_offset: usize, attrs_raw: &str) -> String {
    let mut scrubbed = tag.to_string();
    let spans = parse_attr_spans(attrs_raw);
    for span in spans.into_iter().rev() {
        if attrs_raw[span.name_start..span.name_end].eq_ignore_ascii_case("value")
            && let Some((rs, re)) = span.raw_value_span
        {
            scrubbed.replace_range(attrs_offset + rs..attrs_offset + re, "\"[redacted]\"");
        }
    }
    scrubbed
}

fn redact_password_values_in_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut pos = 0usize;
    let bytes = html.as_bytes();
    while pos < bytes.len() {
        let Some(rel) = html[pos..].find('<') else {
            out.push_str(&html[pos..]);
            break;
        };
        let start = pos + rel;
        out.push_str(&html[pos..start]);
        let after_lt = start + 1;
        let mut name_end = after_lt;
        while name_end < bytes.len()
            && !bytes[name_end].is_ascii_whitespace()
            && !matches!(bytes[name_end], b'>' | b'/')
        {
            name_end += 1;
        }
        let tag_name = &html[after_lt..name_end];
        let is_input = tag_name.eq_ignore_ascii_case("input");
        let is_textarea = tag_name.eq_ignore_ascii_case("textarea");
        if !is_input && !is_textarea {
            out.push('<');
            pos = after_lt;
            continue;
        }
        let Some(gt) = find_tag_end(html, name_end) else {
            out.push_str(&html[start..]);
            break;
        };
        let open_tag = &html[start..=gt];
        let attrs_raw = html[name_end..gt].trim_end_matches('/');
        let attrs_offset = name_end - start;

        if is_input {
            let is_secret = is_secret_element_attrs("input", attrs_raw)
                || extract_attr(attrs_raw, "value").is_some_and(|v| looks_like_secret_value(&v));
            if is_secret {
                out.push_str(&redact_value_attrs_in_tag(
                    open_tag,
                    attrs_offset,
                    attrs_raw,
                ));
            } else {
                out.push_str(open_tag);
            }
            pos = gt + 1;
        } else {
            let body_start = gt + 1;
            let close_rel = find_ascii_case_insensitive(&html[body_start..], b"</textarea>");
            let (body_end, next_pos) = match close_rel {
                Some(r) => (body_start + r, body_start + r + "</textarea>".len()),
                None => (html.len(), html.len()),
            };
            let body = &html[body_start..body_end];
            let is_secret = is_secret_element_attrs("textarea", attrs_raw)
                || looks_like_secret_value(body)
                || extract_attr(attrs_raw, "value").is_some_and(|v| looks_like_secret_value(&v));
            if is_secret {
                out.push_str(&redact_value_attrs_in_tag(
                    open_tag,
                    attrs_offset,
                    attrs_raw,
                ));
                if !body.is_empty() {
                    out.push_str("[redacted]");
                }
                if close_rel.is_some() {
                    out.push_str(&html[body_end..next_pos]);
                }
            } else {
                out.push_str(&html[start..next_pos]);
            }
            pos = next_pos;
        }
    }
    out
}

/// Removes every `<textarea ...>...</textarea>` element (including its body) so a
/// wrapper `div`/`span` peek never copies secret textarea contents into its text.
fn strip_textarea_bodies(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pos = 0usize;
    while let Some(rel) = find_ascii_case_insensitive(&raw[pos..], b"<textarea") {
        let start = pos + rel;
        out.push_str(&raw[pos..start]);
        let Some(gt_rel) = raw[start..].find('>') else {
            pos = raw.len();
            break;
        };
        let body_start = start + gt_rel + 1;
        match find_ascii_case_insensitive(&raw[body_start..], b"</textarea>") {
            Some(close_rel) => pos = body_start + close_rel + "</textarea>".len(),
            None => {
                pos = raw.len();
                break;
            }
        }
    }
    if pos < raw.len() {
        out.push_str(&raw[pos..]);
    }
    out
}

fn strip_inner_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn extract_tag_text(html: &str, tag: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = lower.find(&open)?;
    let after_open = html[start..].find('>')? + start + 1;
    let end = lower[after_open..].find(&close)? + after_open;
    Some(sanitize_preview_text(&html[after_open..end], 240))
}

#[derive(Clone, Copy, Debug)]
struct AttrSpan {
    name_start: usize,
    name_end: usize,
    value_span: Option<(usize, usize)>,
    raw_value_span: Option<(usize, usize)>,
}

fn parse_attr_spans(attrs: &str) -> Vec<AttrSpan> {
    let bytes = attrs.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= len {
            break;
        }
        let name_start = i;
        while i < len && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        let name_end = i;
        if name_end == name_start {
            i += 1;
            continue;
        }
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let (value_span, raw_value_span) = if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && matches!(bytes[i], b'"' | b'\'') {
                let quote = bytes[i];
                let raw_start = i;
                i += 1;
                let val_start = i;
                while i < len && bytes[i] != quote {
                    i += 1;
                }
                let val_end = i;
                if i < len && bytes[i] == quote {
                    i += 1;
                }
                (Some((val_start, val_end)), Some((raw_start, i)))
            } else {
                let val_start = i;
                while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                (Some((val_start, i)), Some((val_start, i)))
            }
        } else {
            (None, None)
        };
        out.push(AttrSpan {
            name_start,
            name_end,
            value_span,
            raw_value_span,
        });
    }
    out
}

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    parse_attr_spans(attrs)
        .into_iter()
        .find(|s| attrs[s.name_start..s.name_end].eq_ignore_ascii_case(name))
        .and_then(|s| s.value_span)
        .map(|(a, b)| attrs[a..b].to_string())
}

fn has_flag_attr(attrs: &str, name: &str) -> bool {
    parse_attr_spans(attrs)
        .into_iter()
        .any(|s| attrs[s.name_start..s.name_end].eq_ignore_ascii_case(name))
}

fn extract_script_logs(html: &str) -> Vec<ParsedScriptLog> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("<script") {
        let s_start = cursor + rel;
        let Some(gt_rel) = html[s_start..].find('>') else {
            break;
        };
        let body_start = s_start + gt_rel + 1;
        let Some(end_rel) = lower[body_start..].find("</script>") else {
            break;
        };
        let body = &html[body_start..body_start + end_rel];
        cursor = body_start + end_rel + "</script>".len();

        for line in body.split([';', '\n']) {
            let trimmed = line.trim();
            for (prefix, level, is_error) in [
                ("console.error(", "error", true),
                ("console.warn(", "warn", false),
                ("console.log(", "log", false),
                ("console.info(", "info", false),
                ("throw new Error(", "error", true),
            ] {
                if let Some(rest) = trimmed.strip_prefix(prefix) {
                    let arg = rest.trim_end_matches(')').trim();
                    let unquoted = arg.trim_matches(|c| c == '"' || c == '\'');
                    if !unquoted.is_empty() {
                        out.push(ParsedScriptLog {
                            level: level.to_string(),
                            message: unquoted.to_string(),
                            is_error,
                        });
                    }
                }
            }
        }
    }
    out
}

pub(crate) fn resolve_href(base_url: &str, href: &str) -> String {
    if href.contains("://") {
        return href.to_string();
    }
    let Some((scheme, rest)) = base_url.split_once("://") else {
        return href.to_string();
    };
    let origin_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let origin = format!("{scheme}://{}", &rest[..origin_end]);
    if href.starts_with('/') {
        format!("{origin}{href}")
    } else {
        format!("{origin}/{href}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_bottom_clamps_to_zero_on_short_and_empty_pages() {
        let mut empty = DomDocument::empty("Empty");
        let mut scroll_y = 0;
        let out = empty.run_action(
            "about:blank",
            &mut scroll_y,
            PreviewDomAction::Scroll {
                direction: Some(PreviewScrollDirection::Bottom),
                amount: None,
                selector: None,
            },
        );
        assert!(out.ok);
        assert_eq!(scroll_y, 0);

        let mut short = DomDocument::from_html("<p>Hi</p>", 800);
        let out2 = short.run_action(
            "http://localhost/",
            &mut scroll_y,
            PreviewDomAction::Scroll {
                direction: Some(PreviewScrollDirection::Bottom),
                amount: None,
                selector: None,
            },
        );
        assert!(out2.ok);
        assert_eq!(scroll_y, 0);
    }

    #[test]
    fn select_initial_value_and_display_label() {
        let doc_default = DomDocument::from_html(
            "<select id=\"s1\"><option value=\"a\">Alpha</option><option value=\"b\">Beta</option></select>",
            800,
        );
        let s1 = &doc_default.elements[doc_default.resolve_selector("#s1").unwrap()];
        assert_eq!(s1.value, "a");
        assert_eq!(s1.display_label(), "Alpha");

        let mut doc_sel = DomDocument::from_html(
            "<select id=\"s2\"><option value=\"a\">Alpha</option><option value=\"b\" selected>Beta</option></select>",
            800,
        );
        let idx = doc_sel.resolve_selector("#s2").unwrap();
        assert_eq!(doc_sel.elements[idx].value, "b");
        assert_eq!(doc_sel.elements[idx].display_label(), "Beta");

        let mut scroll_y = 0;
        let res = doc_sel.run_action(
            "http://localhost/",
            &mut scroll_y,
            PreviewDomAction::SelectOption {
                selector: "#s2".into(),
                value: Some("a".into()),
                label: None,
            },
        );
        assert!(res.ok);
        assert_eq!(doc_sel.elements[idx].display_label(), "Alpha");
    }

    #[test]
    fn attribute_boundary_whitespace_and_unquoted_values() {
        let attrs = "data-value=\"ignore\" value = \"real\" type = password";
        assert_eq!(extract_attr(attrs, "value").as_deref(), Some("real"));
        assert_eq!(extract_attr(attrs, "data-value").as_deref(), Some("ignore"));
        assert_eq!(extract_attr(attrs, "type").as_deref(), Some("password"));

        let unquoted = "id=pw1 type=password value=s3cr3t";
        assert_eq!(extract_attr(unquoted, "id").as_deref(), Some("pw1"));
        assert_eq!(extract_attr(unquoted, "type").as_deref(), Some("password"));
        assert_eq!(extract_attr(unquoted, "value").as_deref(), Some("s3cr3t"));

        assert!(!has_flag_attr("data-disabled=\"true\"", "disabled"));
        assert!(has_flag_attr("data-disabled=\"true\" disabled", "disabled"));
        assert!(has_flag_attr("disabled = \"disabled\"", "disabled"));

        let html = "<input type=\"password\" data-value=\"keep\" value = \"drop\" /><input type=password value=plain/>";
        let redacted = redact_password_values_in_html(html);
        assert!(redacted.contains("data-value=\"keep\""));
        assert!(!redacted.contains("drop"));
        assert!(!redacted.contains("plain"));
        assert_eq!(redacted.matches("[redacted]").count(), 2);
    }

    #[test]
    fn secret_name_and_value_redaction_parity() {
        for sample in [
            "sk_live_51abc123",
            "sk_test_51abc123",
            "rk_live_51abc123",
            "rk_test_51abc123",
            "whsec_abcdef123456",
            "github_pat_11ABC_xyz",
            "ghp_1234567890abcdef",
            "gho_1234567890abcdef",
            "ghu_1234567890abcdef",
            "ghs_1234567890abcdef",
            "ghr_1234567890abcdef",
            "AKIAIOSFODNN7EXAMPLE",
            "xoxb-123-456-abc",
            "xoxp-123-456-abc",
        ] {
            assert!(
                looks_like_secret_value(sample),
                "expected {sample} to be detected as secret"
            );
        }
        assert!(!looks_like_secret_value("hello world"));
        assert!(!looks_like_secret_value("AKIA1234"));

        let html = concat!(
            "<input id=\"k1\" name=\"api_key\" value=\"plain-api-key\" />",
            "<input id=\"k2\" name=\"apikey\" value=\"plain-apikey\" />",
            "<input id=\"k3\" name=\"private_key\" value=\"plain-priv\" />",
            "<input id=\"k4\" type=\"text\" value=\"sk_live_999888\" />",
            "<textarea id=\"t1\" name=\"secret_token\">ghp_tok999</textarea>",
            "<textarea id=\"t2\">AKIAIOSFODNN7EXAMPLE</textarea>",
            "<textarea id=\"t3\">public note</textarea>",
        );
        let redacted = redact_password_values_in_html(html);
        for leaked in [
            "plain-api-key",
            "plain-apikey",
            "plain-priv",
            "sk_live_999888",
            "ghp_tok999",
            "AKIAIOSFODNN7EXAMPLE",
        ] {
            assert!(!redacted.contains(leaked), "leaked {leaked} in {redacted}");
        }
        assert!(redacted.contains("public note"));

        let mut doc = DomDocument::from_html(html, 800);
        let mut scroll_y = 0;
        for sel in ["#k1", "#k4", "#t1", "#t2"] {
            let res = doc.run_action(
                "http://localhost/",
                &mut scroll_y,
                PreviewDomAction::Get {
                    property: PreviewGetProperty::Value,
                    selector: Some(sel.into()),
                },
            );
            assert!(res.ok);
            let data = res.data.unwrap();
            assert_eq!(data["value"], "[redacted]", "selector {sel}");
            assert_eq!(data["masked"], true, "selector {sel}");
        }
        let ok_res = doc.run_action(
            "http://localhost/",
            &mut scroll_y,
            PreviewDomAction::Get {
                property: PreviewGetProperty::Value,
                selector: Some("#t3".into()),
            },
        );
        assert_eq!(ok_res.data.unwrap()["value"], "public note");
    }

    #[test]
    fn playwright_text_selectors_resolve_and_prefer_interactive() {
        let html = concat!(
            "<div id=\"wrap\">Save</div>",
            "<button id=\"save-btn\">Save</button>",
            "<button>Sign in now</button>",
            "<a href=\"/settings\">Settings</a>",
            "<span class=\"cta primary\">Continue</span>",
            "<p>Exact match only</p>",
        );
        let doc = DomDocument::from_html(html, 800);
        let tag_of = |sel: &str| {
            doc.resolve_selector(sel)
                .map(|idx| doc.elements[idx].tag.clone())
        };

        // :has-text substring, base tag filter.
        assert_eq!(
            tag_of("button:has-text(\"Sign in\")").as_deref(),
            Some("button")
        );
        assert_eq!(
            tag_of("button:has-text(Sign in)").as_deref(),
            Some("button")
        );
        // :text-is exact (quoted), preferring the interactive <a>.
        assert_eq!(tag_of("a:text-is('Settings')").as_deref(), Some("a"));
        // Bare :text with empty base; interactive <button> beats the <div> wrapper.
        assert_eq!(tag_of(":text(\"Save\")").as_deref(), Some("button"));
        assert_eq!(tag_of("button:has-text('Save')").as_deref(), Some("button"));
        // text= unquoted substring / quoted exact.
        assert_eq!(tag_of("text=Continue").as_deref(), Some("span"));
        assert_eq!(tag_of("text=\"Exact match only\"").as_deref(), Some("p"));
        // Quoted text= is exact: "Exact" must not substring-match <p>.
        assert_eq!(tag_of("text=\"match\""), None);
        assert_eq!(tag_of("text=match").as_deref(), Some("p"));
        // Class / id bases compose with text pseudos.
        assert_eq!(tag_of(".cta:text(\"Continue\")").as_deref(), Some("span"));
        assert_eq!(
            tag_of("#save-btn:has-text(\"Save\")").as_deref(),
            Some("button")
        );
        assert_eq!(
            tag_of("[id=save-btn]:has-text(\"Save\")").as_deref(),
            Some("button")
        );
        // Non-matches resolve to None (tag mismatch, wrong text).
        assert_eq!(tag_of("div:has-text(\"Sign in\")"), None);
        assert_eq!(tag_of("button:has-text(\"Missing\")"), None);
        assert_eq!(tag_of("text=Nope"), None);
    }

    #[test]
    fn nested_wrapper_prefers_interactive_descendant() {
        let doc = DomDocument::from_html("<div><button>Save</button></div>", 800);
        let tag_of = |sel: &str| {
            doc.resolve_selector(sel)
                .map(|idx| doc.elements[idx].tag.clone())
        };
        // The nested <button> is its own element; bare text selectors pick it,
        // not the wrapping <div> that merely contains its text.
        assert_eq!(tag_of(":text(\"Save\")").as_deref(), Some("button"));
        assert_eq!(
            tag_of("button:has-text(\"Save\")").as_deref(),
            Some("button")
        );
        assert_eq!(tag_of("text=Save").as_deref(), Some("button"));
        // An explicit div base still resolves to the wrapper itself.
        assert_eq!(tag_of("div:has-text(\"Save\")").as_deref(), Some("div"));

        // Span wrappers behave the same.
        let doc2 = DomDocument::from_html("<span><a href=\"/go\">Go</a></span>", 800);
        let idx = doc2.resolve_selector(":text(\"Go\")").unwrap();
        assert_eq!(doc2.elements[idx].tag, "a");
    }

    #[test]
    fn playwright_text_selectors_never_match_secret_values() {
        let doc = DomDocument::from_html(
            "<input type=\"password\" id=\"pw\" value=\"hunter2secret\" />\
             <label>Password</label>",
            800,
        );
        // The password value is redacted from every text source.
        assert_eq!(doc.resolve_selector("text=hunter2secret"), None);
        assert_eq!(doc.resolve_selector(":has-text(\"hunter2\")"), None);
    }

    #[test]
    fn nth_of_type_and_quoted_attr_after_pseudo_resolve_without_double_offset() {
        let doc = DomDocument::from_html(
            "<button class=\"primary\">Save</button><button>Other</button>",
            800,
        );
        assert_eq!(
            doc.resolve_selector("button:nth-of-type(1).primary:has-text(\"Save\")")
                .map(|idx| doc.elements[idx].tag.as_str()),
            Some("button")
        );
        // The class after :nth-of-type still gates matching (no overshoot skip).
        assert_eq!(
            doc.resolve_selector("button:nth-of-type(1).missing:has-text(\"Save\")"),
            None
        );

        // Multibyte attribute value after :nth-of-type(1) must not panic or misalign.
        let doc = DomDocument::from_html(
            "<button data-label=\"café ☕\">Save</button><button>Other</button>",
            800,
        );
        assert_eq!(
            doc.resolve_selector(
                "button:nth-of-type(1)[data-label=\"café ☕\"]:has-text(\"Save\")"
            )
            .map(|idx| doc.elements[idx].tag.as_str()),
            Some("button")
        );

        // Combinator splitting must not split inside quoted attribute values.
        let doc = DomDocument::from_html(
            "<button data-label=\"Sign in\">Go</button><button>Go</button>",
            800,
        );
        let idx = doc
            .resolve_selector("button[data-label=\"Sign in\"]:has-text(\"Go\")")
            .unwrap();
        assert_eq!(
            doc.elements[idx]
                .attrs
                .iter()
                .find(|(n, _)| n == "data-label"),
            Some(&("data-label".to_string(), "Sign in".to_string()))
        );
        assert!(
            doc.resolve_selector("div > button[data-label=\"Sign in\"]:has-text(\"Go\")")
                .is_some()
        );
    }

    #[test]
    fn secret_textarea_and_password_value_never_match_text_or_attr_selectors() {
        let doc = DomDocument::from_html(
            "<div><textarea name=\"api_key\">sk-live-secret123</textarea></div>\
             <input type=\"password\" value=\"hunter2\" placeholder=\"Password\" />\
             <input type=\"text\" value=\"hello\" placeholder=\"Name\" />",
            800,
        );
        assert_eq!(doc.resolve_selector("text=sk-live-secret123"), None);
        assert_eq!(
            doc.resolve_selector("div:has-text(\"sk-live-secret123\")"),
            None
        );
        assert_eq!(
            doc.resolve_selector(":has-text(\"sk-live-secret123\")"),
            None
        );
        // Secret `value` attributes are not probeable via [value=...] bases.
        assert_eq!(doc.resolve_selector("input[value=\"hunter2\"]"), None);
        assert_eq!(
            doc.resolve_selector("input[value=\"hunter2\"]:has-text(\"Password\")"),
            None
        );
        // Non-secret value attributes still match (positive control).
        assert!(
            doc.resolve_selector("input[value=\"hello\"]:has-text(\"hello\")")
                .is_some()
        );
    }

    #[test]
    fn hidden_wrapper_hides_children_from_text_selectors() {
        let doc = DomDocument::from_html("<div hidden><button>Save</button></div>", 800);
        assert_eq!(doc.resolve_selector("button:has-text(\"Save\")"), None);
        assert_eq!(doc.resolve_selector("text=Save"), None);
    }

    #[test]
    fn type_without_selector_types_into_focused_input_and_get_marks_truncation() {
        let mut doc = DomDocument::from_html(
            "<input id=\"q\" type=\"text\" value=\"\" /><p>body</p>",
            800,
        );
        let mut scroll_y = 0;

        // Without focus, typing with selector: None fails closed.
        let unfocus = doc.run_action(
            "https://example.com/",
            &mut scroll_y,
            PreviewDomAction::Type {
                selector: None,
                text: "Changelog".into(),
            },
        );
        assert!(!unfocus.ok);

        // Click focuses #q, then selectorless Type appends into it.
        let clicked = doc.run_action(
            "https://example.com/",
            &mut scroll_y,
            PreviewDomAction::Click {
                selector: "#q".into(),
                button: selt_shared::web_preview::PreviewMouseButton::Left,
                clicks: 1,
            },
        );
        assert!(clicked.ok);

        let typed = doc.run_action(
            "https://example.com/",
            &mut scroll_y,
            PreviewDomAction::Type {
                selector: None,
                text: "Changelog".into(),
            },
        );
        assert!(typed.ok);
        let q_idx = doc.resolve_selector("#q").unwrap();
        assert_eq!(doc.elements[q_idx].value, "Changelog");

        // Oversized get(html) marks `truncated: true` + `totalBytes`.
        let big = format!("<div>{}</div>", "x".repeat(PREVIEW_GET_MAX_BYTES + 128));
        let mut big_doc = DomDocument::from_html(&big, 800);
        let got = big_doc.run_action(
            "https://example.com/",
            &mut scroll_y,
            PreviewDomAction::Get {
                property: PreviewGetProperty::Html,
                selector: None,
            },
        );
        assert!(got.ok);
        let data = got.data.unwrap();
        assert_eq!(data["truncated"], true);
        assert!(data["totalBytes"].as_u64().unwrap() > PREVIEW_GET_MAX_BYTES as u64);
    }
}
