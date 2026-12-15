//! Lightweight HTML document parser, deterministic layout, and Level 2 DOM action runner.

use selt_shared::web_preview::{
    PREVIEW_GET_MAX_BYTES, PREVIEW_PASTE_CHORD_ERROR, PREVIEW_SNAPSHOT_MAX_BYTES,
    PREVIEW_SNAPSHOT_MAX_REFS, PickKind, PreviewDomAction, PreviewGetProperty,
    PreviewScrollDirection, PreviewSnapshotRef, WebPreviewPickedElement, WebPreviewRect,
    is_preview_paste_chord, sanitize_preview_text, truncate_utf8_bytes,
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
    pub(crate) hidden: bool,
    pub(crate) disabled: bool,
    pub(crate) onclick: Option<String>,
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
            if !self.value.is_empty() {
                return if self.is_password() {
                    "*".repeat(self.value.chars().count().min(16))
                } else {
                    self.value.clone()
                };
            }
            if !self.placeholder.is_empty() {
                return self.placeholder.clone();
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
}

impl DomDocument {
    pub(crate) fn empty(title: &str) -> Self {
        Self {
            title: title.to_string(),
            raw_html: String::new(),
            elements: Vec::new(),
            script_logs: Vec::new(),
            refs: Vec::new(),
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

            let inner_text = if self_closing || matches!(tag_name.as_str(), "input") {
                String::new()
            } else {
                let close_pat = format!("</{tag_name}>");
                if let Some(close_rel) = html[pos..].to_ascii_lowercase().find(&close_pat) {
                    let raw_inner = &html[pos..pos + close_rel];
                    pos += close_rel + close_pat.len();
                    strip_inner_tags(raw_inner)
                } else {
                    String::new()
                }
            };

            let dom_id = extract_attr(attrs_raw, "id");
            let role = extract_attr(attrs_raw, "role")
                .map(|r| r.to_ascii_lowercase())
                .unwrap_or_else(|| default_role(&tag_name).to_string());
            let value = extract_attr(attrs_raw, "value").unwrap_or_default();
            let placeholder = extract_attr(attrs_raw, "placeholder").unwrap_or_default();
            let href = extract_attr(attrs_raw, "href");
            let input_type = extract_attr(attrs_raw, "type").unwrap_or_default();
            let hidden = has_flag_attr(attrs_raw, "hidden")
                || extract_attr(attrs_raw, "aria-hidden")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"))
                || extract_attr(attrs_raw, "style")
                    .is_some_and(|s| s.contains("display:none") || s.contains("display: none"));
            let disabled = has_flag_attr(attrs_raw, "disabled")
                || extract_attr(attrs_raw, "aria-disabled")
                    .is_some_and(|v| v.eq_ignore_ascii_case("true"));
            let onclick = extract_attr(attrs_raw, "onclick");
            let text = if inner_text.is_empty() {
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
                hidden,
                disabled,
                onclick,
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
        };
        doc.relayout(viewport_width);
        doc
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
            } => self.snapshot(interactive, compact, urls, selector.as_deref()),
            PreviewDomAction::Click { selector } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                if self.elements[idx].hidden || self.elements[idx].disabled {
                    return DomActionOutcome::err(format!(
                        "Element is not interactive: {selector}"
                    ));
                }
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
                    })),
                    error: None,
                    navigate_to: nav_target,
                    emitted_logs: logs,
                    dirty_frame: true,
                }
            }
            PreviewDomAction::Fill { selector, text } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                if self.elements[idx].disabled {
                    return DomActionOutcome::err(format!("Element is disabled: {selector}"));
                }
                self.elements[idx].value = text;
                DomActionOutcome::ok(serde_json::json!({ "filled": selector }), true)
            }
            PreviewDomAction::Type { selector, text } => {
                let Some(idx) = self.resolve_selector(&selector) else {
                    return DomActionOutcome::err(format!("Element not found: {selector}"));
                };
                if self.elements[idx].disabled {
                    return DomActionOutcome::err(format!("Element is disabled: {selector}"));
                }
                self.elements[idx].value.push_str(&text);
                DomActionOutcome::ok(serde_json::json!({ "typed": selector }), true)
            }
            PreviewDomAction::Press { key, selector } => {
                if is_preview_paste_chord(&key) {
                    return DomActionOutcome::err(PREVIEW_PASTE_CHORD_ERROR.to_string());
                }
                if let Some(sel) = &selector
                    && self.resolve_selector(sel).is_none()
                {
                    return DomActionOutcome::err(format!("Element not found: {sel}"));
                }
                DomActionOutcome::ok(serde_json::json!({ "pressed": key }), false)
            }
            PreviewDomAction::Wait { ms, selector, text } => {
                if let Some(delay) = ms {
                    std::thread::sleep(std::time::Duration::from_millis(delay.min(20_000)));
                    return DomActionOutcome::ok(serde_json::json!({ "waitedMs": delay }), false);
                }
                if let Some(sel) = selector {
                    if self.resolve_selector(&sel).is_some() {
                        return DomActionOutcome::ok(serde_json::json!({ "matched": sel }), false);
                    }
                    return DomActionOutcome::err(format!("Timed out waiting for {sel}"));
                }
                if let Some(needle) = text {
                    let found = self.elements.iter().any(|el| {
                        !el.hidden && (el.text.contains(&needle) || el.value.contains(&needle))
                    }) || self.title.contains(&needle);
                    if found {
                        return DomActionOutcome::ok(
                            serde_json::json!({ "matchedText": needle }),
                            false,
                        );
                    }
                    return DomActionOutcome::err(format!("Timed out waiting for text: {needle}"));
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
                                format!("<{}>{}</{}>", el.tag, el.text, el.tag)
                            }
                            None => {
                                return DomActionOutcome::err(format!("Element not found: {sel}"));
                            }
                        },
                        None => self.raw_html.clone(),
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
                        if el.is_password() {
                            return DomActionOutcome::err(
                                "cannot read password field value".to_string(),
                            );
                        }
                        el.value.clone()
                    }
                };
                let truncated = truncate_utf8_bytes(&value, PREVIEW_GET_MAX_BYTES);
                DomActionOutcome::ok(serde_json::json!({ "value": truncated }), false)
            }
            PreviewDomAction::Scroll {
                direction,
                amount,
                selector,
            } => {
                if let Some(sel) = &selector
                    && self.resolve_selector(sel).is_none()
                {
                    return DomActionOutcome::err(format!("Element not found: {sel}"));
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
                        *scroll_y = max_y.saturating_sub(200);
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
        }
    }

    fn snapshot(
        &mut self,
        interactive: bool,
        compact: bool,
        urls: bool,
        selector: Option<&str>,
    ) -> DomActionOutcome {
        let root_idx = selector.and_then(|s| self.resolve_selector(s));
        if selector.is_some() && root_idx.is_none() {
            return DomActionOutcome::err("Target selector not found".to_string());
        }

        self.refs.clear();
        let mut lines = Vec::new();
        let mut ref_items = Vec::new();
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
            let ref_id = format!("@e{}", ref_items.len() + 1);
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
            self.refs.push((ref_id.clone(), idx));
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

        DomActionOutcome::ok(
            serde_json::json!({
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

fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    for quote in ['"', '\''] {
        let needle = format!("{name}={quote}");
        if let Some(pos) = lower.find(&needle) {
            let val_start = pos + needle.len();
            if let Some(end) = attrs[val_start..].find(quote) {
                return Some(attrs[val_start..val_start + end].to_string());
            }
        }
    }
    None
}

fn has_flag_attr(attrs: &str, name: &str) -> bool {
    attrs.split_whitespace().any(|tok| {
        tok.eq_ignore_ascii_case(name) || tok.to_ascii_lowercase().starts_with(&format!("{name}="))
    })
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
