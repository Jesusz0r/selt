//! Renderer-side JS bridge scripts and input/pixel helpers for the `cef` backend.

#![cfg(feature = "cef")]

use selt_shared::web_preview::{
    PREVIEW_GET_MAX_BYTES, PREVIEW_PASTE_CHORD_ERROR, PREVIEW_SNAPSHOT_MAX_BYTES,
    PREVIEW_SNAPSHOT_MAX_REFS, PreviewDomAction, PreviewGetProperty, PreviewScrollDirection,
    is_preview_paste_chord,
};

pub(crate) const DOM_MSG_NAME: &str = "selt.dom";
pub(crate) const DOM_RESULT_MSG_NAME: &str = "selt.dom.result";
pub(crate) const PICK_MSG_NAME: &str = "selt.pick";
pub(crate) const PICK_RESULT_MSG_NAME: &str = "selt.pick.result";

/// Common JS preamble resolved inside the page's V8 context via CEF process messages.
/// Ref state (`@e1`..`@eN`) is attached via a non-enumerable `Symbol` on `document`
/// so `window` / `document` enumerable properties stay clean.
const JS_HELPERS: &str = r#"
const REF_SYM = Symbol.for('selt.preview.refs');
function getRefMap() {
  const store = document[REF_SYM];
  if (store && store.url === location.href && store.map instanceof Map) {
    return store.map;
  }
  return null;
}
function setRefMap(map) {
  document[REF_SYM] = { url: location.href, map };
}
function normText(s, maxLen) {
  const cleaned = String(s || '').replace(/\s+/g, ' ').trim();
  if (!maxLen || cleaned.length <= maxLen) return cleaned;
  return cleaned.slice(0, maxLen);
}
function isVisible(el) {
  if (!el || el.nodeType !== 1) return false;
  if (el.hasAttribute('hidden') || el.getAttribute('aria-hidden') === 'true') return false;
  const st = getComputedStyle(el);
  if (st.display === 'none' || st.visibility === 'hidden') return false;
  const r = el.getBoundingClientRect();
  return r.width > 0 || r.height > 0 || el.getClientRects().length > 0;
}
function isInteractive(el) {
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'button' || tag === 'select' || tag === 'textarea' || tag === 'summary') return true;
  if (tag === 'a' && el.hasAttribute('href')) return true;
  if (tag === 'input' && (el.type || '').toLowerCase() !== 'hidden') return true;
  const role = (el.getAttribute('role') || '').toLowerCase();
  if (['button','link','textbox','checkbox','radio','combobox','switch','tab','menuitem','option'].includes(role)) return true;
  const ti = el.getAttribute('tabindex');
  return ti !== null && ti !== '-1';
}
function isDisabled(el) {
  return Boolean(el.disabled || el.getAttribute('aria-disabled') === 'true');
}
function defaultRole(el) {
  const explicit = (el.getAttribute('role') || '').trim().toLowerCase();
  if (explicit) return explicit;
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'a') return 'link';
  if (tag === 'button') return 'button';
  if (tag === 'input') {
    const t = (el.type || 'text').toLowerCase();
    if (t === 'checkbox') return 'checkbox';
    if (t === 'radio') return 'radio';
    if (t === 'submit' || t === 'button' || t === 'reset') return 'button';
    return 'textbox';
  }
  if (tag === 'textarea') return 'textbox';
  if (tag === 'select') return 'combobox';
  if (/^h[1-6]$/.test(tag)) return 'heading';
  return tag;
}
function elementLabel(el) {
  const aria = el.getAttribute('aria-label');
  if (aria) return normText(aria, 200);
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'input' || tag === 'textarea') {
    const t = (el.type || '').toLowerCase();
    if (t !== 'password' && el.value) return normText(el.value, 200);
    if (el.placeholder) return normText(el.placeholder, 200);
  }
  return normText(el.innerText || el.textContent || el.title || '', 200);
}
function collectRoots(root, out) {
  if (!root) return;
  out.push(root);
  const els = root.querySelectorAll ? root.querySelectorAll('*') : [];
  for (const el of els) {
    if (el.shadowRoot) collectRoots(el.shadowRoot, out);
    if ((el.tagName || '').toLowerCase() === 'iframe') {
      try {
        if (el.contentDocument) collectRoots(el.contentDocument, out);
      } catch (_) {}
    }
  }
}
function deepQueryAll(root, selector) {
  const roots = [];
  collectRoots(root || document, roots);
  const found = [];
  for (const r of roots) {
    try {
      for (const el of r.querySelectorAll(selector)) found.push(el);
    } catch (_) {}
  }
  return found;
}
function deepElementFromPoint(x, y) {
  let doc = document;
  let px = x;
  let py = y;
  let el = doc.elementFromPoint(px, py);
  for (let depth = 0; depth < 8 && el; depth++) {
    if (el.shadowRoot) {
      const inner = el.shadowRoot.elementFromPoint(px, py);
      if (inner && inner !== el) { el = inner; continue; }
    }
    if ((el.tagName || '').toLowerCase() === 'iframe') {
      try {
        if (el.contentDocument) {
          const r = el.getBoundingClientRect();
          px -= r.left;
          py -= r.top;
          const inner = el.contentDocument.elementFromPoint(px, py);
          if (inner) { el = inner; continue; }
        }
      } catch (_) {}
    }
    break;
  }
  return el;
}
function redactedOuterHtml(el) {
  if (!el || !el.cloneNode) return '';
  const clone = el.cloneNode(true);
  const scrub = (n) => {
    if ((n.tagName || '').toLowerCase() === 'input' && (n.type || '').toLowerCase() === 'password') {
      n.setAttribute('value', '[redacted]');
      n.value = '[redacted]';
    }
  };
  scrub(clone);
  if (clone.querySelectorAll) {
    for (const inp of clone.querySelectorAll('input[type="password"]')) scrub(inp);
  }
  return clone.outerHTML || '';
}
function resolveElement(sel) {
  const s = String(sel || '').trim();
  if (!s) return null;
  if (s.startsWith('@')) {
    const map = getRefMap();
    const el = map ? map.get(s) : null;
    return el && el.isConnected ? el : null;
  }
  const q = deepQueryAll(document, s);
  if (q.length > 0) return q[0];
  const lower = s.toLowerCase();
  const all = deepQueryAll(document, '*');
  for (const el of all) {
    const tag = (el.tagName || '').toLowerCase();
    const txt = normText(el.innerText || el.textContent || '', 200).toLowerCase();
    const ph = normText(el.getAttribute('placeholder') || '', 200).toLowerCase();
    if (tag === lower || (txt && txt === lower) || (ph && ph === lower)) {
      return el;
    }
  }
  return null;
}
function rectObj(el) {
  const r = el.getBoundingClientRect();
  return {
    x: Math.round(r.left),
    y: Math.round(r.top),
    width: Math.max(0, Math.round(r.width)),
    height: Math.max(0, Math.round(r.height))
  };
}
function setNativeValue(el, val) {
  const proto = el.tagName === 'TEXTAREA'
    ? HTMLTextAreaElement.prototype
    : (el.tagName === 'SELECT' ? HTMLSelectElement.prototype : HTMLInputElement.prototype);
  const desc = Object.getOwnPropertyDescriptor(proto, 'value');
  if (desc && typeof desc.set === 'function') {
    desc.set.call(el, val);
  } else {
    el.value = val;
  }
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
}
function cssSelectorFor(el) {
  if (!el || el.nodeType !== 1) return 'body';
  if (el.id) {
    try {
      if (document.querySelectorAll('#' + CSS.escape(el.id)).length === 1) {
        return '#' + CSS.escape(el.id);
      }
    } catch (_) {}
  }
  const parts = [];
  let cur = el;
  while (cur && cur.nodeType === 1 && cur !== document.documentElement) {
    const tag = cur.tagName.toLowerCase();
    if (cur.id) {
      parts.unshift('#' + CSS.escape(cur.id));
      break;
    }
    let nth = 1;
    let sib = cur.previousElementSibling;
    while (sib) {
      if (sib.tagName === cur.tagName) nth++;
      sib = sib.previousElementSibling;
    }
    parts.unshift(nth > 1 ? `${tag}:nth-of-type(${nth})` : tag);
    if (cur === document.body) break;
    cur = cur.parentElement;
  }
  return parts.join(' > ') || 'body';
}
"#;

pub(crate) fn build_dom_action_js(action: &PreviewDomAction) -> Result<String, String> {
    let body = match action {
        PreviewDomAction::Snapshot {
            interactive,
            compact,
            urls,
            selector,
        } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const rootSel = {sel_json};
const root = rootSel ? resolveElement(rootSel) : (document.body || document.documentElement);
if (rootSel && !root) return {{ ok: false, error: 'Target selector not found' }};
if (!root) return {{ ok: true, data: {{ snapshot: '', refs: [] }} }};
const interactiveOnly = {interactive};
const compact = {compact};
const includeUrls = {urls};
const maxRefs = {PREVIEW_SNAPSHOT_MAX_REFS};
const maxBytes = {PREVIEW_SNAPSHOT_MAX_BYTES};
const map = new Map();
const lines = [];
const refs = [];
const enc = typeof TextEncoder === 'function' ? new TextEncoder() : null;
const byteLen = (s) => enc ? enc.encode(s).length : s.length;
let usedBytes = 0;
const candidateSel = interactiveOnly
  ? 'a[href], button, input:not([type="hidden"]), select, textarea, summary, [role="button"], [role="link"], [role="textbox"], [role="checkbox"], [role="radio"], [role="combobox"], [role="switch"], [role="tab"], [tabindex]:not([tabindex="-1"])'
  : 'h1, h2, h3, h4, h5, h6, p, a, button, input:not([type="hidden"]), select, textarea, label, li, summary, [role], [tabindex]';
const nodes = [];
if (rootSel) nodes.push(root);
for (const n of deepQueryAll(root, candidateSel)) nodes.push(n);
for (const el of nodes) {{
  if (el.id === '__selt_inspect_overlay__') continue;
  if (!isVisible(el)) continue;
  const inter = isInteractive(el);
  if (interactiveOnly && !inter) continue;
  const label = elementLabel(el);
  if (compact && !label && !inter) continue;
  if (!inter && !label) continue;
  if (refs.length >= maxRefs) break;
  const refId = '@e' + (refs.length + 1);
  const role = defaultRole(el);
  const tag = (el.tagName || '').toLowerCase();
  const href = includeUrls && el.getAttribute('href') ? ` (${{el.getAttribute('href')}})` : '';
  const line = `[${{refId}}] ${{role}} "${{label}}"${{href}}`;
  const lineBytes = byteLen(line) + 1;
  if (usedBytes + lineBytes > maxBytes) break;
  usedBytes += lineBytes;
  map.set(refId, el);
  lines.push(line);
  refs.push({{ ref: refId, label, tag, role, text: label, rect: rectObj(el) }});
}}
setRefMap(map);
return {{ ok: true, data: {{ snapshot: lines.join('\n'), refs }} }};
"#
            )
        }
        PreviewDomAction::Click { selector } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const el = resolveElement(sel);
if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
if (!isVisible(el) || isDisabled(el)) return {{ ok: false, error: 'Element is not interactive: ' + sel }};
el.scrollIntoView({{ block: 'nearest', inline: 'nearest' }});
if (typeof el.focus === 'function') el.focus({{ preventScroll: true }});
el.click();
return {{ ok: true, data: {{ clicked: sel, tag: (el.tagName || '').toLowerCase() }} }};
"#
            )
        }
        PreviewDomAction::Fill { selector, text } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let text_json = serde_json::to_string(text).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const val = {text_json};
const el = resolveElement(sel);
if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
if (isDisabled(el)) return {{ ok: false, error: 'Element is disabled: ' + sel }};
if (typeof el.focus === 'function') el.focus({{ preventScroll: true }});
setNativeValue(el, val);
return {{ ok: true, data: {{ filled: sel }} }};
"#
            )
        }
        PreviewDomAction::Type { selector, text } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let text_json = serde_json::to_string(text).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const val = {text_json};
const el = resolveElement(sel);
if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
if (isDisabled(el)) return {{ ok: false, error: 'Element is disabled: ' + sel }};
if (typeof el.focus === 'function') el.focus({{ preventScroll: true }});
const cur = typeof el.value === 'string' ? el.value : '';
setNativeValue(el, cur + val);
return {{ ok: true, data: {{ typed: sel }} }};
"#
            )
        }
        PreviewDomAction::Press { key, selector } => {
            if is_preview_paste_chord(key) {
                return Err(PREVIEW_PASTE_CHORD_ERROR.to_string());
            }
            let key_json = serde_json::to_string(key).map_err(|e| e.to_string())?;
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const key = {key_json};
const sel = {sel_json};
let target = document.activeElement || document.body;
if (sel) {{
  target = resolveElement(sel);
  if (!target) return {{ ok: false, error: 'Element not found: ' + sel }};
  if (typeof target.focus === 'function') target.focus({{ preventScroll: true }});
}}
if (target) {{
  target.dispatchEvent(new KeyboardEvent('keydown', {{ key, bubbles: true, cancelable: true }}));
  target.dispatchEvent(new KeyboardEvent('keyup', {{ key, bubbles: true, cancelable: true }}));
}}
return {{ ok: true, data: {{ pressed: key }} }};
"#
            )
        }
        PreviewDomAction::Wait { selector, text, .. } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let text_json = serde_json::to_string(text).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const needle = {text_json};
if (sel) {{
  const el = resolveElement(sel);
  if (el && isVisible(el)) return {{ ok: true, data: {{ matched: sel }} }};
  return {{ ok: false, error: 'Timed out waiting for ' + sel }};
}}
if (needle) {{
  const bodyText = (document.body && document.body.innerText) || '';
  if (bodyText.includes(needle) || (document.title || '').includes(needle)) {{
    return {{ ok: true, data: {{ matchedText: needle }} }};
  }}
  return {{ ok: false, error: 'Timed out waiting for text: ' + needle }};
}}
return {{ ok: true, data: {{ waited: true }} }};
"#
            )
        }
        PreviewDomAction::Get { property, selector } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let prop_str = match property {
                PreviewGetProperty::Url => "url",
                PreviewGetProperty::Title => "title",
                PreviewGetProperty::Html => "html",
                PreviewGetProperty::Text => "text",
                PreviewGetProperty::Value => "value",
            };
            format!(
                r#"
const prop = '{prop_str}';
const sel = {sel_json};
if (prop === 'url') return {{ ok: true, data: {{ value: location.href }} }};
if (prop === 'title') return {{ ok: true, data: {{ value: document.title || '' }} }};
if (prop === 'html') {{
  if (sel) {{
    const el = resolveElement(sel);
    if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
    return {{ ok: true, data: {{ value: redactedOuterHtml(el) }} }};
  }}
  return {{ ok: true, data: {{ value: document.documentElement ? redactedOuterHtml(document.documentElement) : '' }} }};
}}
if (prop === 'text') {{
  if (sel) {{
    const el = resolveElement(sel);
    if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
    return {{ ok: true, data: {{ value: (el.innerText || el.textContent || '').trim() }} }};
  }}
  return {{ ok: true, data: {{ value: (document.body && (document.body.innerText || document.body.textContent) || '').trim() }} }};
}}
if (!sel) return {{ ok: false, error: 'selector is required for get value' }};
const el = resolveElement(sel);
if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
if ((el.tagName || '').toLowerCase() === 'input' && (el.type || '').toLowerCase() === 'password') {{
  return {{ ok: true, data: {{ value: '[redacted]', masked: true }} }};
}}
return {{ ok: true, data: {{ value: el.value !== undefined ? String(el.value) : '' }} }};
"#
            )
        }
        PreviewDomAction::Scroll {
            direction,
            amount,
            selector,
        } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let dir = match direction.unwrap_or(PreviewScrollDirection::Down) {
                PreviewScrollDirection::Up => "up",
                PreviewScrollDirection::Down => "down",
                PreviewScrollDirection::Left => "left",
                PreviewScrollDirection::Right => "right",
                PreviewScrollDirection::Top => "top",
                PreviewScrollDirection::Bottom => "bottom",
            };
            let amt = amount.unwrap_or(240).clamp(0, 10_000);
            format!(
                r#"
const sel = {sel_json};
const dir = '{dir}';
const amt = {amt};
let scroller = null;
if (sel) {{
  scroller = resolveElement(sel);
  if (!scroller) return {{ ok: false, error: 'Element not found: ' + sel }};
}}
const t = scroller || window;
if (dir === 'up') t.scrollBy(0, -amt);
else if (dir === 'down') t.scrollBy(0, amt);
else if (dir === 'left') t.scrollBy(-amt, 0);
else if (dir === 'right') t.scrollBy(amt, 0);
else if (dir === 'top') t.scrollTo(0, 0);
else if (dir === 'bottom') t.scrollTo(0, (scroller ? scroller.scrollHeight : document.documentElement.scrollHeight));
const y = scroller ? Math.round(scroller.scrollTop) : Math.round(window.scrollY);
return {{ ok: true, data: {{ scrollY: y }} }};
"#
            )
        }
        PreviewDomAction::Hover { selector } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const el = resolveElement(sel);
if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
el.scrollIntoView({{ block: 'nearest', inline: 'nearest' }});
el.dispatchEvent(new MouseEvent('mouseover', {{ bubbles: true }}));
el.dispatchEvent(new MouseEvent('mouseenter', {{ bubbles: false }}));
return {{ ok: true, data: {{ hovered: sel, rect: rectObj(el) }} }};
"#
            )
        }
        PreviewDomAction::Rect { selector } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const el = resolveElement(sel);
if (!el) return {{ ok: false, error: 'Element not found: ' + sel }};
return {{ ok: true, data: {{ rect: rectObj(el) }} }};
"#
            )
        }
    };

    Ok(format!(
        "JSON.stringify((function(){{\n{JS_HELPERS}\n{body}\n}})())"
    ))
}

pub(crate) fn build_pick_at_js(x: i32, y: i32) -> String {
    format!(
        r#"JSON.stringify((function(){{
{JS_HELPERS}
let ov = document.getElementById('__selt_inspect_overlay__');
const lbl = document.getElementById('__selt_inspect_label__');
if (ov) ov.style.display = 'none';
if (lbl) lbl.style.display = 'none';
const el = deepElementFromPoint({x}, {y}) || document.body || document.documentElement;
if (ov) ov.style.display = 'block';
if (lbl) lbl.style.display = 'block';
if (!el) return {{ ok: false, error: 'No element at point' }};
const rect = rectObj(el);
if (!ov) {{
  ov = document.createElement('div');
  ov.id = '__selt_inspect_overlay__';
  ov.style.position = 'fixed';
  ov.style.pointerEvents = 'none';
  ov.style.zIndex = '2147483647';
  ov.style.border = '2px solid #e8a849';
  ov.style.background = 'rgba(232, 168, 73, 0.16)';
  ov.style.borderRadius = '2px';
  ov.style.boxSizing = 'border-box';
  (document.documentElement || document.body).appendChild(ov);
}}
ov.style.left = rect.x + 'px';
ov.style.top = rect.y + 'px';
ov.style.width = rect.width + 'px';
ov.style.height = rect.height + 'px';
return {{
  ok: true,
  element: {{
    kind: 'element',
    selector: cssSelectorFor(el),
    tag: (el.tagName || 'body').toLowerCase(),
    text: elementLabel(el),
    rect,
    url: location.href
  }}
}};
}})())"#
    )
}

pub(crate) const INSTALL_INSPECT_HOVER_JS: &str = r#"(function(){
if (window.__seltHoverHighlight) return;
let lastEl = null, lastKey = '';
window.__seltHoverHighlight = function(x, y) {
  let ov = document.getElementById('__selt_inspect_overlay__');
  let lbl = document.getElementById('__selt_inspect_label__');
  if (ov) ov.style.display = 'none';
  if (lbl) lbl.style.display = 'none';
  let el = document.elementFromPoint(x, y);
  let ox = 0, oy = 0;
  for (let d = 0; d < 8 && el; d++) {
    if (el.shadowRoot) {
      const inner = el.shadowRoot.elementFromPoint(x - ox, y - oy);
      if (inner && inner !== el) { el = inner; continue; }
    }
    if ((el.tagName || '').toLowerCase() === 'iframe') {
      try {
        if (el.contentDocument) {
          const ir = el.getBoundingClientRect();
          const inner = el.contentDocument.elementFromPoint(x - ox - ir.left, y - oy - ir.top);
          if (inner) { ox += ir.left; oy += ir.top; el = inner; continue; }
        }
      } catch (_) {}
    }
    break;
  }
  if (!el || el === document.documentElement) {
    lastEl = null; lastKey = '';
    if (ov) ov.style.display = 'none';
    if (lbl) lbl.style.display = 'none';
    return;
  }
  const r = el.getBoundingClientRect();
  const rx = Math.round(r.left + ox);
  const ry = Math.round(r.top + oy);
  const rw = Math.max(2, Math.round(r.width));
  const rh = Math.max(2, Math.round(r.height));
  const key = rx + ',' + ry + ',' + rw + ',' + rh;
  if (ov && lbl && el === lastEl && key === lastKey) {
    ov.style.display = 'block';
    lbl.style.display = 'block';
    return;
  }
  lastEl = el; lastKey = key;
  const host = document.documentElement || document.body;
  if (!host) return;
  if (!ov) {
    ov = document.createElement('div');
    ov.id = '__selt_inspect_overlay__';
    ov.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483647;border:2px solid #e8a849;background:rgba(232,168,73,0.16);border-radius:2px;box-sizing:border-box;margin:0;padding:0;';
    host.appendChild(ov);
  }
  ov.style.display = 'block';
  ov.style.left = rx + 'px';
  ov.style.top = ry + 'px';
  ov.style.width = rw + 'px';
  ov.style.height = rh + 'px';
  if (!lbl) {
    lbl = document.createElement('div');
    lbl.id = '__selt_inspect_label__';
    lbl.style.cssText = 'position:fixed;pointer-events:none;z-index:2147483647;background:#141720;color:#e8a849;border:1px solid #e8a849;border-radius:4px;padding:2px 6px;font:600 11px/1.3 ui-monospace,SFMono-Regular,Menlo,monospace;white-space:nowrap;max-width:340px;overflow:hidden;text-overflow:ellipsis;box-shadow:0 2px 8px rgba(0,0,0,0.45);margin:0;';
    host.appendChild(lbl);
  }
  const tag = (el.tagName || 'el').toLowerCase();
  const idPart = el.id ? ('#' + el.id) : '';
  const clsList = typeof el.className === 'string'
    ? el.className.trim().split(/\s+/).filter(Boolean).slice(0, 2).map(c => '.' + c).join('')
    : '';
  lbl.textContent = tag + idPart + clsList + ' · ' + rw + '×' + rh;
  lbl.style.display = 'block';
  const topPos = ry >= 26 ? (ry - 24) : Math.min(window.innerHeight - 24, ry + rh + 4);
  const leftPos = Math.max(4, Math.min(rx, Math.max(4, window.innerWidth - 220)));
  lbl.style.left = leftPos + 'px';
  lbl.style.top = Math.max(4, topPos) + 'px';
};
})()"#;

pub(crate) fn build_hover_call_js(x: i32, y: i32) -> String {
    format!("window.__seltHoverHighlight&&window.__seltHoverHighlight({x},{y})")
}

pub(crate) const CLEAR_INSPECT_OVERLAY_JS: &str = "(function(){ const ov = document.getElementById('__selt_inspect_overlay__'); if (ov) ov.remove(); const lbl = document.getElementById('__selt_inspect_label__'); if (lbl) lbl.remove(); })()";

/// Converts a CEF BGRA8 pixel buffer to tightly packed RGBA8 bytes.
pub(crate) fn bgra_to_rgba_into(bgra: &[u8], out: &mut Vec<u8>) {
    let n = bgra.len() & !3;
    out.resize(n, 0);
    for (src, dst) in bgra[..n]
        .as_chunks::<4>()
        .0
        .iter()
        .zip(out[..n].as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[2];
        dst[1] = src[1];
        dst[2] = src[0];
        dst[3] = src[3];
    }
}

/// Converts only the listed `[x, y, w, h]` dirty rectangles from BGRA8 to RGBA8 in-place.
pub(crate) fn bgra_to_rgba_rects(
    bgra: &[u8],
    width: u32,
    height: u32,
    rects: &[[u32; 4]],
    out: &mut [u8],
) {
    let row_bytes = (width as usize).saturating_mul(4);
    let total = row_bytes.saturating_mul(height as usize);
    if row_bytes == 0 || bgra.len() < total || out.len() < total {
        return;
    }
    for &[rx, ry, rw, rh] in rects {
        if rw == 0 || rh == 0 || rx >= width || ry >= height {
            continue;
        }
        let x0 = rx as usize;
        let y0 = ry as usize;
        let x1 = rx.saturating_add(rw).min(width) as usize;
        let y1 = ry.saturating_add(rh).min(height) as usize;
        let span = (x1 - x0) * 4;
        if span == 0 {
            continue;
        }
        for y in y0..y1 {
            let off = y * row_bytes + x0 * 4;
            for (src, dst) in bgra[off..off + span]
                .as_chunks::<4>()
                .0
                .iter()
                .zip(out[off..off + span].as_chunks_mut::<4>().0.iter_mut())
            {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
        }
    }
}

/// Truncates `Get` response payload on UTF-8 boundaries when oversized.
pub(crate) fn clamp_get_value_json(data: &mut serde_json::Value) {
    let Some(val) = data.get("value").and_then(serde_json::Value::as_str) else {
        return;
    };
    if val.len() <= PREVIEW_GET_MAX_BYTES {
        return;
    }
    let mut end = PREVIEW_GET_MAX_BYTES;
    while !val.is_char_boundary(end) {
        end -= 1;
    }
    let clamped = val[..end].to_string();
    data["value"] = serde_json::Value::String(clamped);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CefKeySpec {
    pub windows_key_code: i32,
    pub native_key_code: i32,
    pub character: u16,
    pub unmodified_character: u16,
    pub modifiers: u32,
    pub is_char_input: bool,
}

const EVENTFLAG_SHIFT_DOWN: u32 = 1 << 1;
const EVENTFLAG_CONTROL_DOWN: u32 = 1 << 2;
const EVENTFLAG_ALT_DOWN: u32 = 1 << 3;
const EVENTFLAG_COMMAND_DOWN: u32 = 1 << 7;

#[cfg(target_os = "macos")]
fn mac_native_key_code_for_ascii(c: char) -> i32 {
    match c.to_ascii_lowercase() {
        'a' => 0x00,
        's' => 0x01,
        'd' => 0x02,
        'f' => 0x03,
        'h' => 0x04,
        'g' => 0x05,
        'z' => 0x06,
        'x' => 0x07,
        'c' => 0x08,
        'v' => 0x09,
        'b' => 0x0B,
        'q' => 0x0C,
        'w' => 0x0D,
        'e' => 0x0E,
        'r' => 0x0F,
        'y' => 0x10,
        't' => 0x11,
        '1' | '!' => 0x12,
        '2' | '@' => 0x13,
        '3' | '#' => 0x14,
        '4' | '$' => 0x15,
        '6' | '^' => 0x16,
        '5' | '%' => 0x17,
        '=' | '+' => 0x18,
        '9' | '(' => 0x19,
        '7' | '&' => 0x1A,
        '-' | '_' => 0x1B,
        '8' | '*' => 0x1C,
        '0' | ')' => 0x1D,
        ']' | '}' => 0x1E,
        'o' => 0x1F,
        'u' => 0x20,
        '[' | '{' => 0x21,
        'i' => 0x22,
        'p' => 0x23,
        'l' => 0x25,
        'j' => 0x26,
        '\'' | '"' => 0x27,
        'k' => 0x28,
        ';' | ':' => 0x29,
        '\\' | '|' => 0x2A,
        ',' | '<' => 0x2B,
        '/' | '?' => 0x2C,
        'n' => 0x2D,
        'm' => 0x2E,
        '.' | '>' => 0x2F,
        '`' | '~' => 0x32,
        // Avoid 0 (kVK_ANSI_A) for non-ASCII / unmapped characters.
        _ => 0xFF,
    }
}

pub(crate) fn parse_key_spec(key: &str) -> Option<CefKeySpec> {
    if is_preview_paste_chord(key) {
        return None;
    }
    let parts: Vec<&str> = key
        .split('+')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let main = *parts.last()?;
    let mut modifiers = 0u32;
    for part in &parts[..parts.len().saturating_sub(1)] {
        match part.to_ascii_lowercase().as_str() {
            "shift" => modifiers |= EVENTFLAG_SHIFT_DOWN,
            "ctrl" | "control" => modifiers |= EVENTFLAG_CONTROL_DOWN,
            "alt" | "option" => modifiers |= EVENTFLAG_ALT_DOWN,
            "meta" | "cmd" | "command" | "super" => modifiers |= EVENTFLAG_COMMAND_DOWN,
            _ => {}
        }
    }

    let (vk, mac_nk, ch, is_char) = match main.to_ascii_lowercase().as_str() {
        "enter" | "return" => (0x0D, 0x24, b'\r' as u16, true),
        "tab" => (0x09, 0x30, b'\t' as u16, false),
        "backspace" => {
            #[cfg(target_os = "macos")]
            let ch = 0x007F_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0008_u16;
            (0x08, 0x33, ch, false)
        }
        "escape" | "esc" => (0x1B, 0x35, 0x001B, false),
        "space" | " " => (0x20, 0x31, b' ' as u16, true),
        "plus" => (0xBB, 0x18, b'+' as u16, true),
        "delete" | "del" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF728_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x2E, 0x75, ch, false)
        }
        "home" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF729_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x24, 0x73, ch, false)
        }
        "end" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF72B_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x23, 0x77, ch, false)
        }
        "pageup" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF72C_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x21, 0x74, ch, false)
        }
        "pagedown" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF72D_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x22, 0x79, ch, false)
        }
        "arrowleft" | "left" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF702_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x25, 0x7B, ch, false)
        }
        "arrowup" | "up" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF700_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x26, 0x7E, ch, false)
        }
        "arrowright" | "right" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF703_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x27, 0x7C, ch, false)
        }
        "arrowdown" | "down" => {
            #[cfg(target_os = "macos")]
            let ch = 0xF701_u16;
            #[cfg(not(target_os = "macos"))]
            let ch = 0x0000_u16;
            (0x28, 0x7D, ch, false)
        }
        _ => {
            let mut chars = main.chars();
            let c = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            let vk = if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase() as i32
            } else {
                c as i32
            };
            #[cfg(target_os = "macos")]
            let nk = mac_native_key_code_for_ascii(c);
            #[cfg(not(target_os = "macos"))]
            let nk = vk;
            let has_shortcut_mod =
                (modifiers & (EVENTFLAG_CONTROL_DOWN | EVENTFLAG_COMMAND_DOWN)) != 0;
            (vk, nk, c as u16, !has_shortcut_mod)
        }
    };

    #[cfg(target_os = "macos")]
    let native_key_code = mac_nk;
    #[cfg(not(target_os = "macos"))]
    let native_key_code = {
        let _ = mac_nk;
        vk
    };

    Some(CefKeySpec {
        windows_key_code: vk,
        native_key_code,
        character: ch,
        unmodified_character: ch,
        modifiers,
        is_char_input: is_char,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_bgra_to_rgba() {
        let bgra = [10, 20, 30, 255, 1, 2, 3, 128];
        let mut rgba = Vec::new();
        bgra_to_rgba_into(&bgra, &mut rgba);
        assert_eq!(rgba, vec![30, 20, 10, 255, 3, 2, 1, 128]);
    }

    #[test]
    fn clamps_get_value_bytes_at_utf8_boundary() {
        let long = "é".repeat(PREVIEW_GET_MAX_BYTES);
        let mut val = serde_json::json!({ "value": long });
        clamp_get_value_json(&mut val);
        let out = val["value"].as_str().unwrap();
        assert!(out.len() <= PREVIEW_GET_MAX_BYTES);
        assert!(out.len() > PREVIEW_GET_MAX_BYTES - 4);
    }

    #[test]
    fn rejects_paste_chords_and_parses_enter() {
        assert!(parse_key_spec("Cmd+V").is_none());
        assert!(parse_key_spec("Ctrl+V").is_none());
        let enter = parse_key_spec("Enter").unwrap();
        assert_eq!(enter.windows_key_code, 0x0D);
        assert!(enter.is_char_input);
        let plus = parse_key_spec("Plus").unwrap();
        assert_eq!(plus.character, b'+' as u16);
        assert!(plus.is_char_input);
    }

    #[test]
    fn snapshot_js_counts_utf8_bytes_with_text_encoder() {
        let js = build_dom_action_js(&PreviewDomAction::Snapshot {
            interactive: false,
            compact: false,
            urls: false,
            selector: None,
        })
        .unwrap();
        assert!(js.contains("new TextEncoder()"));
        assert!(js.contains("byteLen(line)"));
    }
}
