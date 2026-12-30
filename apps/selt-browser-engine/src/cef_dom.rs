//! Renderer-side JS bridge scripts and pixel conversion helpers for the `cef` backend.

#![cfg(feature = "cef")]

use selt_computer::{COMPUTER_DELTA_MAX_BYTES, PREVIEW_ORIGIN_MISMATCH_PREFIX};
use selt_shared::web_preview::{
    PREVIEW_GET_MAX_BYTES, PREVIEW_SNAPSHOT_MAX_BYTES, PREVIEW_SNAPSHOT_MAX_REFS, PreviewDomAction,
    PreviewGetProperty, PreviewScrollDirection, preview_url_origin,
};

pub(crate) const DOM_MSG_NAME: &str = "selt.dom";
pub(crate) const DOM_RESULT_MSG_NAME: &str = "selt.dom.result";
pub(crate) const PICK_MSG_NAME: &str = "selt.pick";
pub(crate) const PICK_RESULT_MSG_NAME: &str = "selt.pick.result";

/// Compiled once per main-frame V8 context inside `cef_app::create_ref_store` so per-action
/// IPC payloads never resend or recompile the ~14 KiB helper library.
/// Ref state (`@e1`..`@eN`), captured intrinsics, and helpers live strictly in the renderer
/// process's Rust thread-local table (never attached to `window`, `document`, or `Symbol.for`).
pub(crate) const REF_STORE_INIT_JS: &str = r#"(function(){
const _store = Object.assign(Object.create(null), {
  entry: null,
  Map,
  WeakMap,
  defineProperty: Object.defineProperty,
  getOwnPropDesc: Object.getOwnPropertyDescriptor,
});
const _Map = _store.Map;
const _WeakMap = _store.WeakMap;
const _defineProperty = _store.defineProperty;
const _getOwnPropDesc = _store.getOwnPropDesc;
const _SECRET_RE = /(?:password|passwd|pwd|secret|token|api[_-]?key|auth[_-]?key|private[_-]?key|cvv|cvc|ssn)/i;
const _SECRET_VAL_RE = /^(?:sk-[A-Za-z0-9_-]{16,}|sk_(?:live|test)_[A-Za-z0-9_-]{10,}|rk_(?:live|test)_[A-Za-z0-9_-]{10,}|whsec_[A-Za-z0-9_-]{10,}|github_pat_[A-Za-z0-9_]{16,}|gh[pousr]_[A-Za-z0-9]{16,}|AKIA[0-9A-Z]{16}|xox[baprs]-[A-Za-z0-9-]{10,}|AIza[0-9A-Za-z_-]{20,}|Bearer\s+[A-Za-z0-9._-]{16,})/;
function getRefEntry() {
  try {
    return _store.entry || null;
  } catch (_) {
    return null;
  }
}
function getOrInitRefState() {
  const cur = getRefEntry();
  if (cur && cur.url === location.href && cur.map instanceof _Map && cur.elToRef instanceof _WeakMap) {
    return cur;
  }
  const fresh = {
    url: location.href,
    origin: location.origin,
    map: new _Map(),
    elToRef: new _WeakMap(),
    nextId: 1,
    prevSemantics: null,
    prevMode: null,
  };
  _store.entry = fresh;
  return fresh;
}
function redactedElementValue(el) {
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'input' || tag === 'textarea') {
    if (isSecretInput(el)) return el.value ? '[redacted]' : '';
    return normText(el.value || '', 120);
  }
  if (tag === 'select') {
    const opt = el.options && el.selectedIndex >= 0 ? el.options[el.selectedIndex] : null;
    return opt ? normText(opt.value || opt.textContent || '', 120) : '';
  }
  return '';
}
function normText(s, maxLen) {
  const cleaned = String(s || '').replace(/\s+/g, ' ').trim();
  if (!maxLen || cleaned.length <= maxLen) return cleaned;
  return cleaned.slice(0, maxLen);
}
function isEditable(el) {
  if (!el || el.nodeType !== 1) return false;
  if (el.isContentEditable) return true;
  const ce = el.getAttribute('contenteditable');
  return ce === '' || (ce && ce.toLowerCase() === 'true');
}
function isSecretInput(el) {
  const tag = (el.tagName || '').toLowerCase();
  if (tag !== 'input' && tag !== 'textarea') return false;
  const t = (el.type || '').toLowerCase();
  if (t === 'password') return true;
  const hint = (el.getAttribute('name') || '') + ' ' + (el.id || '') + ' ' + (el.getAttribute('autocomplete') || '');
  if (_SECRET_RE.test(hint)) return true;
  if (typeof el.value === 'string' && _SECRET_VAL_RE.test(el.value.trim())) return true;
  return false;
}
function isVisible(el) {
  if (!el || el.nodeType !== 1) return false;
  if (el.hasAttribute('hidden') || el.getAttribute('aria-hidden') === 'true') return false;
  if (el.closest && el.closest('[inert],[aria-hidden="true"]')) return false;
  const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
  const st = win.getComputedStyle(el);
  if (st.display === 'none' || st.visibility === 'hidden' || parseFloat(st.opacity) === 0) return false;
  const r = el.getBoundingClientRect();
  return r.width > 0 || r.height > 0 || el.getClientRects().length > 0;
}
function isInteractive(el) {
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'button' || tag === 'select' || tag === 'textarea' || tag === 'summary') return true;
  if (tag === 'a' && el.hasAttribute('href')) return true;
  if (tag === 'input' && (el.type || '').toLowerCase() !== 'hidden') return true;
  if (isEditable(el)) return true;
  const role = (el.getAttribute('role') || '').toLowerCase();
  if (['button','link','textbox','searchbox','checkbox','radio','combobox','switch','tab','menuitem','option','slider','spinbutton','treeitem'].includes(role)) return true;
  const ti = el.getAttribute('tabindex');
  return ti !== null && ti !== '-1';
}
function isDisabled(el) {
  return Boolean(el.disabled || el.getAttribute('aria-disabled') === 'true');
}
function defaultRole(el) {
  const explicit = (el.getAttribute('role') || '').trim().toLowerCase();
  if (explicit) return explicit;
  if (isEditable(el)) return 'textbox';
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'a') return 'link';
  if (tag === 'button') return 'button';
  if (tag === 'input') {
    const t = (el.type || 'text').toLowerCase();
    if (t === 'checkbox') return 'checkbox';
    if (t === 'radio') return 'radio';
    if (t === 'search') return 'searchbox';
    if (t === 'range') return 'slider';
    if (t === 'number') return 'spinbutton';
    if (t === 'submit' || t === 'button' || t === 'reset') return 'button';
    return 'textbox';
  }
  if (tag === 'textarea') return 'textbox';
  if (tag === 'select') return 'combobox';
  if (tag === 'option') return 'option';
  if (/^h[1-6]$/.test(tag)) return 'heading';
  if (tag === 'img') return 'img';
  return tag;
}
function ariaStates(el) {
  const out = [];
  const tag = (el.tagName || '').toLowerCase();
  const type = (el.type || '').toLowerCase();
  if (isDisabled(el)) out.push('disabled');
  if (el.readOnly || el.getAttribute('aria-readonly') === 'true') out.push('readonly');
  if (el.required || el.getAttribute('aria-required') === 'true') out.push('required');
  const checked = el.getAttribute('aria-checked');
  if (checked === 'true' || ((tag === 'input') && (type === 'checkbox' || type === 'radio') && el.checked)) out.push('checked');
  else if (checked === 'false' || ((tag === 'input') && (type === 'checkbox' || type === 'radio') && !el.checked)) out.push('unchecked');
  else if (checked === 'mixed') out.push('mixed');
  const sel = el.getAttribute('aria-selected');
  if (sel === 'true' || (tag === 'option' && el.selected)) out.push('selected');
  const exp = el.getAttribute('aria-expanded');
  if (exp === 'true') out.push('expanded');
  else if (exp === 'false') out.push('collapsed');
  const pressed = el.getAttribute('aria-pressed');
  if (pressed === 'true') out.push('pressed');
  return out;
}
function elementLabel(el) {
  const aria = el.getAttribute('aria-label');
  if (aria) return normText(aria, 200);
  const doc = el.ownerDocument || document;
  const labelledBy = el.getAttribute('aria-labelledby');
  if (labelledBy) {
    const parts = labelledBy.trim().split(/\s+/).map(id => {
      const ref = doc.getElementById(id);
      return ref ? normText(redactedText(ref) || '', 120) : '';
    }).filter(Boolean);
    if (parts.length > 0) return normText(parts.join(' '), 200);
  }
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'img') {
    const alt = el.getAttribute('alt');
    if (alt) return normText(alt, 200);
  }
  if (tag === 'input' || tag === 'textarea' || tag === 'select') {
    const inpType = tag === 'input' ? (el.type || 'text').toLowerCase() : '';
    const isCheckable = inpType === 'checkbox' || inpType === 'radio';
    if (el.id) {
      try {
        const lbl = doc.querySelector('label[for="' + CSS.escape(el.id) + '"]');
        if (lbl) {
          const lt = normText(redactedText(lbl) || '', 200);
          if (lt && (tag === 'select' || isCheckable || isSecretInput(el) || !el.value)) return lt;
        }
      } catch (_) {}
    }
    const wrap = el.closest ? el.closest('label') : null;
    if (wrap && (tag === 'select' || isCheckable || isSecretInput(el) || !el.value)) {
      const wt = normText(redactedText(wrap) || '', 200);
      if (wt) return wt;
    }
    if (isCheckable) return '';
  }
  if (tag === 'input' || tag === 'textarea') {
    if (isSecretInput(el)) {
      if (el.placeholder) return normText(el.placeholder, 200);
      return el.value ? '[redacted]' : '';
    }
    if (el.value) return normText(el.value, 200);
    if (el.placeholder) return normText(el.placeholder, 200);
  }
  if (tag === 'select') {
    const opt = el.options && el.selectedIndex >= 0 ? el.options[el.selectedIndex] : null;
    if (opt) return normText(opt.textContent || opt.value || '', 200);
  }
  const direct = normText(redactedText(el) || el.title || '', 200);
  if (direct) return direct;
  const img = el.querySelector ? el.querySelector('img[alt]') : null;
  if (img) return normText(img.getAttribute('alt') || '', 200);
  return '';
}
function ancestorLabel(el) {
  let cur = el.parentElement || (el.getRootNode && el.getRootNode().host) || null;
  for (let d = 0; d < 6 && cur && cur.nodeType === 1; d++) {
    const tag = (cur.tagName || '').toLowerCase();
    const role = (cur.getAttribute('role') || '').toLowerCase();
    if (role === 'dialog' || role === 'alertdialog' || tag === 'dialog' || tag === 'tr' || role === 'row' || tag === 'section' || tag === 'article' || tag === 'form' || tag === 'fieldset') {
      const aria = cur.getAttribute('aria-label');
      if (aria) return normText(aria, 80);
      const h = cur.querySelector ? cur.querySelector('h1,h2,h3,h4,legend,th,td') : null;
      if (h) {
        const ht = normText(h.innerText || h.textContent || '', 80);
        if (ht) return ht;
      }
      const txt = normText(cur.innerText || cur.textContent || '', 80);
      if (txt) return txt;
    }
    cur = cur.parentElement || (cur.getRootNode && cur.getRootNode().host) || null;
  }
  return '';
}
function collectRoots(root, out, xorigin) {
  if (!root) return;
  out.push(root);
  if (root.shadowRoot) collectRoots(root.shadowRoot, out, xorigin);
  if ((root.tagName || '').toLowerCase() === 'iframe') {
    try {
      if (root.contentDocument) collectRoots(root.contentDocument, out, xorigin);
      else if (xorigin) xorigin.push(root.getAttribute('src') || 'about:blank');
    } catch (_) {
      if (xorigin) xorigin.push(root.getAttribute('src') || 'cross-origin');
    }
  }
  const els = root.querySelectorAll ? root.querySelectorAll('*') : [];
  for (const el of els) {
    if (el.shadowRoot) collectRoots(el.shadowRoot, out, xorigin);
    if ((el.tagName || '').toLowerCase() === 'iframe') {
      try {
        if (el.contentDocument) collectRoots(el.contentDocument, out, xorigin);
        else if (xorigin) xorigin.push(el.getAttribute('src') || 'about:blank');
      } catch (_) {
        if (xorigin) xorigin.push(el.getAttribute('src') || 'cross-origin');
      }
    }
  }
}
function deepQueryAll(root, selector) {
  const roots = [];
  collectRoots(root || document, roots, null);
  const found = [];
  for (const r of roots) {
    try {
      for (const el of r.querySelectorAll(selector)) found.push(el);
    } catch (_) {}
  }
  return found;
}
function deepQueryFirst(selector) {
  try {
    const fast = document.querySelector(selector);
    if (fast) return fast;
  } catch (_) {}
  const q = deepQueryAll(document, selector);
  return q.length > 0 ? q[0] : null;
}
function frameContentOffset(fe) {
  const fr = fe.getBoundingClientRect();
  const fwin = (fe.ownerDocument && fe.ownerDocument.defaultView) || window;
  const cs = fwin.getComputedStyle(fe);
  const bl = parseFloat(cs.borderLeftWidth) || 0;
  const bt = parseFloat(cs.borderTopWidth) || 0;
  const pl = parseFloat(cs.paddingLeft) || 0;
  const pt = parseFloat(cs.paddingTop) || 0;
  return { left: fr.left + bl + pl, top: fr.top + bt + pt };
}
function isDeepConnected(el) {
  if (!el || !el.isConnected) return false;
  let win = el.ownerDocument && el.ownerDocument.defaultView;
  for (let d = 0; d < 8 && win && win !== window; d++) {
    try {
      const fe = win.frameElement;
      if (!fe || !fe.isConnected) return false;
      win = win.parent;
    } catch (_) {
      return false;
    }
  }
  return true;
}
function scrollIntoViewDeep(el) {
  const frames = [];
  let win = el && el.ownerDocument && el.ownerDocument.defaultView;
  for (let d = 0; d < 8 && win && win !== window; d++) {
    try {
      const fe = win.frameElement;
      if (!fe) break;
      frames.push(fe);
      win = win.parent;
    } catch (_) {
      break;
    }
  }
  for (let i = frames.length - 1; i >= 0; i--) {
    if (typeof frames[i].scrollIntoView === 'function') {
      frames[i].scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
    }
  }
  if (el && typeof el.scrollIntoView === 'function') {
    el.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' });
  }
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
          const off = frameContentOffset(el);
          px -= off.left;
          py -= off.top;
          const inner = el.contentDocument.elementFromPoint(px, py);
          if (inner) { el = inner; continue; }
        }
      } catch (_) {}
    }
    break;
  }
  return el;
}
function isHitTarget(el, hit) {
  if (!hit || !el) return false;
  if (hit === el || (el.contains && el.contains(hit))) return true;
  let cur = hit;
  while (cur) {
    if (cur === el) return true;
    cur = cur.parentNode || cur.host || null;
  }
  return false;
}
function deepRectObj(el) {
  const r = el.getBoundingClientRect();
  let ox = 0, oy = 0;
  let win = el.ownerDocument && el.ownerDocument.defaultView;
  for (let d = 0; d < 8 && win && win !== window; d++) {
    try {
      const fe = win.frameElement;
      if (!fe) break;
      const off = frameContentOffset(fe);
      ox += off.left;
      oy += off.top;
      win = win.parent;
    } catch (_) {
      break;
    }
  }
  return {
    x: Math.round(r.left + ox),
    y: Math.round(r.top + oy),
    width: Math.max(0, Math.round(r.width)),
    height: Math.max(0, Math.round(r.height))
  };
}
function cloneWithRedactedSecrets(el) {
  const clone = el.cloneNode(true);
  const scrub = (orig, n) => {
    if (n.nodeType === 1 && isSecretInput(orig || n)) {
      n.setAttribute('value', '[redacted]');
      n.value = '[redacted]';
      if ((n.tagName || '').toLowerCase() === 'textarea') {
        n.textContent = '[redacted]';
      }
    }
  };
  scrub(el, clone);
  if (clone.querySelectorAll) {
    const origInputs = el.querySelectorAll ? Array.from(el.querySelectorAll('input,textarea')) : [];
    const cloneInputs = Array.from(clone.querySelectorAll('input,textarea'));
    for (let i = 0; i < cloneInputs.length; i++) {
      scrub(origInputs[i], cloneInputs[i]);
    }
  }
  return clone;
}
function redactedOuterHtml(el) {
  if (!el || !el.cloneNode) return '';
  return cloneWithRedactedSecrets(el).outerHTML || '';
}
function redactedText(el) {
  if (!el) return '';
  if (el.nodeType === 1 && isSecretInput(el)) return '[redacted]';
  const inputs = el.querySelectorAll ? Array.from(el.querySelectorAll('input,textarea')) : [];
  const hasSecret = inputs.some(isSecretInput);
  if (!hasSecret) {
    return (el.innerText || el.textContent || '').trim();
  }
  const clone = cloneWithRedactedSecrets(el);
  for (const s of clone.querySelectorAll('script,style,noscript')) s.remove();
  return (clone.textContent || '').trim();
}
function resolveElementWithError(sel) {
  const s = String(sel || '').trim();
  if (!s) return { el: null, error: 'Empty selector' };
  if (s.startsWith('@')) {
    const entry = getRefEntry();
    if (!entry || !(entry.map instanceof _Map)) {
      return { el: null, error: 'Stale ref: ' + s + ' (no snapshot yet — run snapshot first)' };
    }
    const urlChanged = entry.url !== location.href;
    if (urlChanged && entry.origin !== location.origin) {
      return { el: null, error: 'Stale ref: ' + s + ' (page navigated — run snapshot again)' };
    }
    const el = entry.map.get(s);
    if (!el) {
      return {
        el: null,
        error: urlChanged
          ? 'Stale ref: ' + s + ' (page navigated — run snapshot again)'
          : 'Unknown ref: ' + s,
      };
    }
    if (!isDeepConnected(el) || (urlChanged && !isVisible(el))) {
      return {
        el: null,
        error: 'Stale ref: ' + s + (urlChanged ? ' (page navigated — run snapshot again)' : ' (element detached — run snapshot again)'),
      };
    }
    return { el, error: null };
  }
  const pwPseudos = [[':has-text(', 'contains'], [':text-is(', 'exactFirst'], [':text(', 'contains']];
  let pw = null;
  for (const [needle, kind] of pwPseudos) {
    const idx = s.lastIndexOf(needle);
    if (idx >= 0 && s.endsWith(')')) {
      let arg = s.slice(idx + needle.length, s.length - 1).trim();
      if (arg.length >= 2 && ((arg.charAt(0) === '"' && arg.charAt(arg.length - 1) === '"') || (arg.charAt(0) === "'" && arg.charAt(arg.length - 1) === "'"))) {
        arg = arg.slice(1, -1);
      }
      if (arg.trim()) pw = { base: s.slice(0, idx), text: arg, kind };
      break;
    }
  }
  if (!pw && /^text\s*=/i.test(s)) {
    let arg = s.replace(/^text\s*=/i, '').trim();
    let kind = 'contains';
    if (arg.length >= 2 && ((arg.charAt(0) === '"' && arg.charAt(arg.length - 1) === '"') || (arg.charAt(0) === "'" && arg.charAt(arg.length - 1) === "'"))) {
      arg = arg.slice(1, -1);
      kind = 'exact';
    }
    if (arg.trim()) pw = { base: '', text: arg, kind };
  }
  if (pw) {
    const baseSel = pw.base && pw.base.trim() ? pw.base.trim() : '*';
    let cands = [];
    try { cands = deepQueryAll(document, baseSel); } catch (_) { cands = []; }
    const targetTrim = pw.text.trim();
    const targetLower = targetTrim.toLowerCase();
    const sourcesOf = (el) => {
      if (isSecretInput(el)) return [normText(elementLabel(el) || '', 500)];
      return [normText(redactedText(el) || '', 500), normText(elementLabel(el) || '', 500)];
    };
    const matchRank = (el) => {
      const srcs = sourcesOf(el);
      if (pw.kind === 'contains') return srcs.some(t => t.toLowerCase().includes(targetLower)) ? 0 : -1;
      if (pw.kind === 'exact') return srcs.some(t => t.toLowerCase() === targetLower) ? 0 : -1;
      if (srcs.some(t => t === targetTrim)) return 0;
      return srcs.some(t => t.toLowerCase() === targetLower) ? 1 : -1;
    };
    let best = null;
    let bestRank = 0;
    let bestInter = 0;
    let bestArea = 0;
    for (const el of cands) {
      if (!isVisible(el)) continue;
      const rank = matchRank(el);
      if (rank < 0) continue;
      const inter = isInteractive(el) ? 0 : 1;
      const r = el.getBoundingClientRect();
      const area = (r.width <= 0 || r.height <= 0) ? Number.MAX_SAFE_INTEGER : Math.max(0, r.width) * Math.max(0, r.height);
      if (!best || rank < bestRank || (rank === bestRank && (inter < bestInter || (inter === bestInter && area < bestArea)))) {
        best = el; bestRank = rank; bestInter = inter; bestArea = area;
      }
    }
    if (best) return { el: best, error: null };
    return { el: null, error: 'Element not found: ' + s };
  }
  const fast = deepQueryFirst(s);
  if (fast) return { el: fast, error: null };
  const lower = s.toLowerCase();
  const all = deepQueryAll(document, '*');
  for (const el of all) {
    const tag = (el.tagName || '').toLowerCase();
    const txt = normText(el.innerText || el.textContent || '', 200).toLowerCase();
    const ph = normText(el.getAttribute('placeholder') || '', 200).toLowerCase();
    if (tag === lower || (txt && txt === lower) || (ph && ph === lower)) {
      return { el, error: null };
    }
  }
  return { el: null, error: 'Element not found: ' + s };
}
function setNativeValue(el, val) {
  const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
  if (isEditable(el)) {
    el.textContent = String(val);
    const IE = win.InputEvent || InputEvent;
    el.dispatchEvent(new IE('input', { bubbles: true, composed: true, data: String(val), inputType: 'insertText' }));
    return;
  }
  if (el.tagName === 'SELECT') {
    const s = String(val);
    let matched = false;
    for (const opt of el.options) {
      if (opt.value === s || (opt.textContent || '').trim() === s) {
        opt.selected = true;
        matched = true;
        break;
      }
    }
    if (!matched) el.value = s;
  } else {
    const proto = el.tagName === 'TEXTAREA'
      ? win.HTMLTextAreaElement.prototype
      : win.HTMLInputElement.prototype;
    const desc = _getOwnPropDesc(proto, 'value');
    if (desc && typeof desc.set === 'function') {
      desc.set.call(el, val);
    } else {
      el.value = val;
    }
  }
  const IE = win.InputEvent || InputEvent;
  const Ev = win.Event || Event;
  try {
    el.dispatchEvent(new IE('input', { bubbles: true, composed: true, data: String(val), inputType: 'insertText' }));
  } catch (_) {
    el.dispatchEvent(new Ev('input', { bubbles: true, composed: true }));
  }
  el.dispatchEvent(new Ev('change', { bubbles: true, composed: true }));
}
function scrollGeometry(scroller) {
  if (scroller) {
    return {
      scrollX: Math.round(scroller.scrollLeft || 0),
      scrollY: Math.round(scroller.scrollTop || 0),
      scrollWidth: Math.round(scroller.scrollWidth || 0),
      scrollHeight: Math.round(scroller.scrollHeight || 0),
      clientWidth: Math.round(scroller.clientWidth || 0),
      clientHeight: Math.round(scroller.clientHeight || 0)
    };
  }
  const de = document.documentElement || {};
  return {
    scrollX: Math.round(window.scrollX || 0),
    scrollY: Math.round(window.scrollY || 0),
    scrollWidth: Math.round(de.scrollWidth || 0),
    scrollHeight: Math.round(de.scrollHeight || 0),
    clientWidth: Math.round(window.innerWidth || de.clientWidth || 0),
    clientHeight: Math.round(window.innerHeight || de.clientHeight || 0)
  };
}
function isElementScrollable(el, isHoriz) {
  if (!el || el.nodeType !== 1) return false;
  const tag = (el.tagName || '').toLowerCase();
  if (tag === 'html' || tag === 'body') return false;
  if (!isVisible(el)) return false;
  const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
  const st = win.getComputedStyle(el);
  if (!st) return false;
  const ov = isHoriz ? st.overflowX : st.overflowY;
  if (ov !== 'auto' && ov !== 'scroll' && ov !== 'overlay') return false;
  return isHoriz
    ? (el.scrollWidth > el.clientWidth + 4 && el.clientWidth >= 60)
    : (el.scrollHeight > el.clientHeight + 4 && el.clientHeight >= 60);
}
function findPrimaryScroller(isHoriz) {
  const cx = Math.round((window.innerWidth || 0) / 2);
  const cy = Math.round((window.innerHeight || 0) / 2);
  if (cx > 0 && cy > 0) {
    let cur = deepElementFromPoint(cx, cy);
    while (cur) {
      if (isElementScrollable(cur, isHoriz)) return cur;
      cur = cur.parentNode || cur.host || null;
    }
  }
  let best = null;
  let bestArea = 0;
  const all = deepQueryAll(document, '*');
  for (const el of all) {
    if (!isElementScrollable(el, isHoriz)) continue;
    const r = el.getBoundingClientRect();
    const area = Math.max(0, r.width) * Math.max(0, r.height);
    if (area > bestArea) {
      bestArea = area;
      best = el;
    }
  }
  return best;
}
function cssSelectorFor(el) {
  if (!el || el.nodeType !== 1) return 'body';
  if (el.id) {
    try {
      if ((el.ownerDocument || document).querySelectorAll('#' + CSS.escape(el.id)).length === 1) {
        return '#' + CSS.escape(el.id);
      }
    } catch (_) {}
  }
  const parts = [];
  let cur = el;
  const doc = el.ownerDocument || document;
  while (cur && cur.nodeType === 1 && cur !== doc.documentElement) {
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
    if (cur === doc.body) break;
    cur = cur.parentElement;
  }
  return parts.join(' > ') || 'body';
}
_store.H = {
  _Map, _WeakMap, _defineProperty, _getOwnPropDesc,
  getRefEntry, getOrInitRefState, redactedElementValue, normText,
  isEditable, isSecretInput, isVisible, isInteractive, isDisabled,
  defaultRole, ariaStates, elementLabel, ancestorLabel, collectRoots,
  deepQueryAll, deepQueryFirst, frameContentOffset, isDeepConnected,
  scrollIntoViewDeep, deepElementFromPoint, isHitTarget, deepRectObj,
  cloneWithRedactedSecrets, redactedOuterHtml, redactedText,
  resolveElementWithError, setNativeValue, scrollGeometry, findPrimaryScroller, cssSelectorFor,
};
return _store;
})()"#;

/// Tiny ~500-byte binding header injected into per-action scripts instead of recompiling helpers.
const JS_HELPERS_BIND: &str = "const { _Map, _WeakMap, _defineProperty, _getOwnPropDesc, getRefEntry, getOrInitRefState, redactedElementValue, normText, isEditable, isSecretInput, isVisible, isInteractive, isDisabled, defaultRole, ariaStates, elementLabel, ancestorLabel, collectRoots, deepQueryAll, deepQueryFirst, frameContentOffset, isDeepConnected, scrollIntoViewDeep, deepElementFromPoint, isHitTarget, deepRectObj, cloneWithRedactedSecrets, redactedOuterHtml, redactedText, resolveElementWithError, setNativeValue, scrollGeometry, findPrimaryScroller, cssSelectorFor } = __SELT_REF_STORE__.H;";

/// Builds the `expected_origin` guard JS. Exact match always passes; a `.localhost`
/// root host (e.g. `docklyx.localhost`) additionally passes same-scheme/same-port
/// subdomains at an exact dot boundary with valid DNS-label prefixes — mirroring
/// `selt_computer::is_same_localhost_subdomain_origin`. Bare `localhost` and public
/// domains stay exact-only.
pub(crate) fn build_origin_guard_js(expected_origin: Option<&str>) -> Result<String, String> {
    let Some(origin) = expected_origin else {
        return Ok(String::new());
    };
    let normalized =
        preview_url_origin(origin).ok_or_else(|| format!("Invalid expected_origin: {origin}"))?;
    let orig_json = serde_json::to_string(&normalized).map_err(|e| e.to_string())?;
    let prefix_json =
        serde_json::to_string(PREVIEW_ORIGIN_MISMATCH_PREFIX).map_err(|e| e.to_string())?;
    let exact = format!(
        "if (location.origin !== {orig_json}) return {{ ok: false, error: {prefix_json} + 'expected ' + {orig_json} + ', got ' + location.origin }};\n"
    );
    let Some((scheme, host, port_opt)) = selt_computer::parse_localhost_root_origin(&normalized)
    else {
        return Ok(exact);
    };
    let port = port_opt.map(|p| p.to_string()).unwrap_or_default();
    let proto_json = serde_json::to_string(&format!("{scheme}:")).map_err(|e| e.to_string())?;
    let port_json = serde_json::to_string(&port).map_err(|e| e.to_string())?;
    let dot_host = format!(".{host}");
    let dot_host_json = serde_json::to_string(&dot_host).map_err(|e| e.to_string())?;
    let dot_host_len = dot_host.len();
    Ok(format!(
        "if (!(location.origin === {orig_json} || (location.origin !== 'null' && location.hostname.length <= 253 && location.protocol === {proto_json} && location.port === {port_json} && location.hostname.length > {dot_host_len} && location.hostname.endsWith({dot_host_json}) && /^[a-z0-9](?:[a-z0-9-]{{0,61}}[a-z0-9])?(?:\\.[a-z0-9](?:[a-z0-9-]{{0,61}}[a-z0-9])?)*$/i.test(location.hostname.slice(0, location.hostname.length - {dot_host_len}))))) return {{ ok: false, error: {prefix_json} + 'expected ' + {orig_json} + ', got ' + location.origin }};\n"
    ))
}

pub(crate) fn build_dom_action_js(
    action: &PreviewDomAction,
    expected_origin: Option<&str>,
) -> Result<String, String> {
    let origin_guard = build_origin_guard_js(expected_origin)?;

    let body = match action {
        PreviewDomAction::Snapshot {
            interactive,
            compact,
            urls,
            selector,
            delta_since_last,
        } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const rootSel = {sel_json};
let root = document.body || document.documentElement;
if (rootSel) {{
  const res = resolveElementWithError(rootSel);
  if (!res.el) return {{ ok: false, error: res.error }};
  root = res.el;
}}
if (!root) return {{ ok: true, data: {{ mode: 'snapshot', snapshot: '(empty snapshot: no document root, readyState=' + (document.readyState || 'unknown') + ', url=' + normText(location.href || '', 160) + ' — retry with wait or screenshot)', refs: [], truncated: false, total: 0 }} }};
const interactiveOnly = {interactive};
const compact = {compact};
const includeUrls = {urls};
const wantDelta = {delta_since_last};
const maxRefs = {PREVIEW_SNAPSHOT_MAX_REFS};
const maxBytes = {PREVIEW_SNAPSHOT_MAX_BYTES};
const maxDeltaBytes = {COMPUTER_DELTA_MAX_BYTES};
const refState = getOrInitRefState();
const prevSemantics = refState.prevSemantics;
const prevMode = refState.prevMode;
const snapMode = interactiveOnly + ':' + compact + ':' + includeUrls;
const map = new _Map();
const curSemantics = new _Map();
const lines = [];
const keptEls = [];
const xorigin = [];
const enc = typeof TextEncoder === 'function' ? new TextEncoder() : null;
const byteLen = (s) => enc ? enc.encode(s).length : s.length;
let usedBytes = 0;
let truncated = false;
let total = 0;
const candidateSel = interactiveOnly
  ? 'a[href], button, input:not([type="hidden"]), select, textarea, summary, [contenteditable="true"], [contenteditable=""], [role="button"], [role="link"], [role="textbox"], [role="searchbox"], [role="checkbox"], [role="radio"], [role="combobox"], [role="switch"], [role="tab"], [role="menuitem"], [role="option"], [role="slider"], [role="spinbutton"], [role="treeitem"], [tabindex]:not([tabindex="-1"])'
  : 'h1, h2, h3, h4, h5, h6, p, a, button, input:not([type="hidden"]), select, textarea, label, li, summary, img[alt], [contenteditable="true"], [contenteditable=""], [role], [tabindex]';
const roots = [];
collectRoots(root, roots, xorigin);
const nodes = [];
if (rootSel) nodes.push(root);
for (const r of roots) {{
  try {{
    for (const n of r.querySelectorAll(candidateSel)) nodes.push(n);
  }} catch (_) {{}}
}}
const seenText = compact ? new Set() : null;
for (const el of nodes) {{
  if (el.id === '__selt_inspect_overlay__' || el.id === '__selt_inspect_label__') continue;
  if (!isVisible(el)) continue;
  const inter = isInteractive(el);
  if (interactiveOnly && !inter) continue;
  const label = elementLabel(el);
  if (!inter && !label) continue;
  if (compact && !inter) {{
    const key = label.toLowerCase();
    if (seenText.has(key)) continue;
    seenText.add(key);
  }}
  total++;
  if (keptEls.length >= maxRefs) {{ truncated = true; continue; }}
  let refId = refState.elToRef.get(el);
  if (!refId) {{
    refId = '@e' + (refState.nextId++);
    refState.elToRef.set(el, refId);
  }}
  const role = defaultRole(el);
  const states = ariaStates(el);
  const stateSuffix = states.length > 0 ? ' [' + states.join(', ') + ']' : '';
  const href = includeUrls && el.getAttribute('href') ? ` (${{el.getAttribute('href')}})` : '';
  const line = `[${{refId}}] ${{role}} "${{label}}"${{stateSuffix}}${{href}}`;
  const lineBytes = byteLen(line) + 1;
  if (usedBytes + lineBytes > maxBytes) {{ truncated = true; continue; }}
  usedBytes += lineBytes;
  map.set(refId, el);
  const sig = role + '\0' + label + '\0' + states.join(',') + '\0' + redactedElementValue(el);
  curSemantics.set(refId, {{ sig, line }});
  lines.push(line);
  keptEls.push([el, refId, label, role, inter]);
}}
for (const src of xorigin) {{
  const line = `[iframe (cross-origin) src="${{normText(src, 120)}}"]`;
  if (usedBytes + byteLen(line) + 1 <= maxBytes) {{
    usedBytes += byteLen(line) + 1;
    lines.push(line);
  }} else {{
    truncated = true;
  }}
}}
if (rootSel) {{
  for (const [k, v] of map.entries()) refState.map.set(k, v);
}} else {{
  refState.map = map;
  refState.prevSemantics = curSemantics;
  refState.prevMode = snapMode;
}}

const buildRefs = () => keptEls.map(([el, refId, label, role, inter]) => ({{
  ref: refId,
  label,
  name: label,
  tag: (el.tagName || '').toLowerCase(),
  role,
  text: label,
  selector: cssSelectorFor(el),
  rect: deepRectObj(el),
  interactive: inter,
  disabled: isDisabled(el),
  ancestorText: ancestorLabel(el)
}}));

const snapText = lines.length > 0
  ? lines.join('\n')
  : '(empty snapshot: total=0, interactive=' + interactiveOnly + ', readyState=' + (document.readyState || 'unknown') + ', url=' + normText(location.href || '', 160) + (interactiveOnly ? ' — retry with interactive:false, wait, or screenshot' : ' — page may still be loading or canvas-rendered; try wait or screenshot') + ')';
if (wantDelta && prevSemantics instanceof _Map && prevSemantics.size > 0 && prevMode === snapMode && !rootSel) {{
  const added = [];
  const removed = [];
  const changed = [];
  for (const [id, cur] of curSemantics.entries()) {{
    const prev = prevSemantics.get(id);
    if (!prev) added.push('+ ' + cur.line);
    else if (prev.sig !== cur.sig) changed.push('~ ' + cur.line);
  }}
  for (const id of prevSemantics.keys()) {{
    if (!curSemantics.has(id)) removed.push('- [' + id + ']');
  }}
  const denom = Math.max(prevSemantics.size, curSemantics.size, 1);
  const churn = (added.length + removed.length + changed.length) / denom;
  if (churn <= 0.40) {{
    const deltaLines = [];
    let deltaBytes = 0;
    let deltaTruncated = false;
    for (const dl of added.concat(changed, removed)) {{
      const b = byteLen(dl) + 1;
      if (deltaBytes + b > maxDeltaBytes) {{ deltaTruncated = true; break; }}
      deltaBytes += b;
      deltaLines.push(dl);
    }}
    return {{
      ok: true,
      data: {{
        mode: 'delta',
        delta: deltaLines.length > 0 ? deltaLines.join('\n') : '(no semantic changes)',
        addedCount: added.length,
        removedCount: removed.length,
        changedCount: changed.length,
        total,
        truncated: truncated || deltaTruncated
      }}
    }};
  }}
  return {{
    ok: true,
    data: {{
      mode: 'snapshot',
      deltaFallback: 'high_churn',
      snapshot: snapText,
      refs: buildRefs(),
      truncated,
      total
    }}
  }};
}}
return {{ ok: true, data: {{ mode: 'snapshot', snapshot: snapText, refs: buildRefs(), truncated, total }} }};
"#
            )
        }
        PreviewDomAction::Click {
            selector,
            button,
            clicks,
        } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let btn_str = match button {
                selt_shared::web_preview::PreviewMouseButton::Left => "left",
                selt_shared::web_preview::PreviewMouseButton::Middle => "middle",
                selt_shared::web_preview::PreviewMouseButton::Right => "right",
            };
            let click_count = (*clicks).clamp(1, 3);
            format!(
                r#"
const sel = {sel_json};
const res = resolveElementWithError(sel);
if (!res.el) return {{ ok: false, error: res.error }};
const el = res.el;
if (!isVisible(el) || isDisabled(el)) return {{ ok: false, error: 'Element is not interactive: ' + sel }};
scrollIntoViewDeep(el);
const r = deepRectObj(el);
const cx = Math.round(r.x + r.width / 2);
const cy = Math.round(r.y + r.height / 2);
const inView = r.width > 0 && r.height > 0 && cx >= 0 && cy >= 0 && cx < window.innerWidth && cy < window.innerHeight;
const hit = inView ? deepElementFromPoint(cx, cy) : null;
if (inView && isHitTarget(el, hit)) {{
  return {{ ok: true, data: {{ clicked: sel, tag: (el.tagName || '').toLowerCase(), native: true, x: cx, y: cy, button: '{btn_str}', clicks: {click_count} }} }};
}}
if (typeof el.focus === 'function') el.focus({{ preventScroll: true }});
el.click();
return {{ ok: true, data: {{ clicked: sel, tag: (el.tagName || '').toLowerCase(), native: false, fallback: true }} }};
"#
            )
        }
        PreviewDomAction::ClickAt { .. }
        | PreviewDomAction::HoverAt { .. }
        | PreviewDomAction::Drag { .. }
        | PreviewDomAction::Batch { .. } => {
            return Err("Browser-process action does not compile to a renderer DOM script".into());
        }
        PreviewDomAction::Fill { selector, text } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let text_json = serde_json::to_string(text).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const val = {text_json};
const res = resolveElementWithError(sel);
if (!res.el) return {{ ok: false, error: res.error }};
const el = res.el;
if (isDisabled(el)) return {{ ok: false, error: 'Element is disabled: ' + sel }};
scrollIntoViewDeep(el);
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
let el = null;
let targetLabel = '<focused>';
if (sel) {{
  const res = resolveElementWithError(sel);
  if (!res.el) return {{ ok: false, error: res.error }};
  el = res.el;
  targetLabel = sel;
  if (isDisabled(el)) return {{ ok: false, error: 'Element is disabled: ' + sel }};
  scrollIntoViewDeep(el);
  if (typeof el.focus === 'function') el.focus({{ preventScroll: true }});
}} else {{
  el = document.activeElement;
  while (el && el.shadowRoot && el.shadowRoot.activeElement) {{
    el = el.shadowRoot.activeElement;
  }}
  if (!el || el === document.body || el === document.documentElement) {{
    return {{ ok: false, error: 'No focused element to type into (provide selector/intent or focus an input first)' }};
  }}
  if (isDisabled(el)) return {{ ok: false, error: 'Focused element is disabled' }};
}}
if (el.tagName === 'SELECT') {{
  setNativeValue(el, val);
  return {{ ok: true, data: {{ typed: targetLabel, native: false }} }};
}}
return {{ ok: true, data: {{ typed: targetLabel, native: true }} }};
"#
            )
        }
        PreviewDomAction::SelectOption {
            selector,
            value,
            label,
        } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let val_json = serde_json::to_string(value).map_err(|e| e.to_string())?;
            let lbl_json = serde_json::to_string(label).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const wantVal = {val_json};
const wantLbl = {lbl_json};
const res = resolveElementWithError(sel);
if (!res.el) return {{ ok: false, error: res.error }};
const el = res.el;
if (isDisabled(el)) return {{ ok: false, error: 'Element is disabled: ' + sel }};
if (el.tagName !== 'SELECT') return {{ ok: false, error: 'Element is not a <select>: ' + sel }};
let chosen = null;
for (const opt of el.options) {{
  if (wantVal !== null && opt.value === wantVal) {{ chosen = opt; break; }}
  if (wantLbl !== null && normText(opt.textContent || '', 400) === wantLbl) {{ chosen = opt; break; }}
}}
if (!chosen) return {{ ok: false, error: 'Option not found in ' + sel }};
chosen.selected = true;
const win = (el.ownerDocument && el.ownerDocument.defaultView) || window;
const Ev = win.Event || Event;
el.dispatchEvent(new Ev('input', {{ bubbles: true, composed: true }}));
el.dispatchEvent(new Ev('change', {{ bubbles: true, composed: true }}));
return {{ ok: true, data: {{ selected: sel, value: chosen.value, label: normText(chosen.textContent || '', 200) }} }};
"#
            )
        }
        PreviewDomAction::Press { key, selector } => {
            let key_json = serde_json::to_string(key).map_err(|e| e.to_string())?;
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const key = {key_json};
const sel = {sel_json};
if (sel) {{
  const res = resolveElementWithError(sel);
  if (!res.el) return {{ ok: false, error: res.error }};
  if (typeof res.el.focus === 'function') res.el.focus({{ preventScroll: true }});
}}
return {{ ok: true, data: {{ pressed: key, native: true }} }};
"#
            )
        }
        PreviewDomAction::Wait {
            selector,
            text,
            state,
            url_contains,
            ..
        } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let text_json = serde_json::to_string(text).map_err(|e| e.to_string())?;
            let state_json = serde_json::to_string(state.as_deref().unwrap_or("visible"))
                .map_err(|e| e.to_string())?;
            let url_json = serde_json::to_string(url_contains).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const needle = {text_json};
const wantState = {state_json};
const urlSub = {url_json};
if (urlSub && !location.href.includes(urlSub)) {{
  return {{ ok: false, error: 'Timed out waiting for URL containing: ' + urlSub }};
}}
if (sel) {{
  const el = sel.startsWith('@') ? resolveElementWithError(sel).el : (deepQueryFirst(sel) || resolveElementWithError(sel).el);
  let ok = false;
  if (wantState === 'detached') ok = !el || !isDeepConnected(el);
  else if (wantState === 'hidden') ok = !el || !isDeepConnected(el) || !isVisible(el);
  else if (wantState === 'attached') ok = Boolean(el && isDeepConnected(el));
  else ok = Boolean(el && isDeepConnected(el) && isVisible(el));
  if (!ok) return {{ ok: false, error: 'Timed out waiting for ' + sel + ' (' + wantState + ')' }};
}}
if (needle) {{
  let found = (document.title || '').includes(needle);
  if (!found) {{
    const roots = [];
    collectRoots(document, roots, null);
    for (const r of roots) {{
      const txt = (r.body && r.body.innerText) || r.innerText || r.textContent || '';
      if (txt.includes(needle)) {{ found = true; break; }}
    }}
  }}
  if (!found) return {{ ok: false, error: 'Timed out waiting for text: ' + needle }};
}}
return {{ ok: true, data: {{ waited: true, url: location.href }} }};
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
    const res = resolveElementWithError(sel);
    if (!res.el) return {{ ok: false, error: res.error }};
    return {{ ok: true, data: {{ value: redactedOuterHtml(res.el) }} }};
  }}
  return {{ ok: true, data: {{ value: document.documentElement ? redactedOuterHtml(document.documentElement) : '' }} }};
}}
if (prop === 'text') {{
  if (sel) {{
    const res = resolveElementWithError(sel);
    if (!res.el) return {{ ok: false, error: res.error }};
    return {{ ok: true, data: {{ value: redactedText(res.el) }} }};
  }}
  return {{ ok: true, data: {{ value: document.body ? redactedText(document.body) : '' }} }};
}}
if (!sel) return {{ ok: false, error: 'selector is required for get value' }};
const res = resolveElementWithError(sel);
if (!res.el) return {{ ok: false, error: res.error }};
const el = res.el;
if (isSecretInput(el)) {{
  return {{ ok: true, data: {{ value: '[redacted]', masked: true }} }};
}}
return {{ ok: true, data: {{ value: el.value !== undefined ? String(el.value) : (isEditable(el) ? (el.textContent || '') : '') }} }};
"#
            )
        }
        PreviewDomAction::Scroll {
            direction,
            amount,
            selector,
        } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            let dir_json = serde_json::to_string(&direction.map(|d| match d {
                PreviewScrollDirection::Up => "up",
                PreviewScrollDirection::Down => "down",
                PreviewScrollDirection::Left => "left",
                PreviewScrollDirection::Right => "right",
                PreviewScrollDirection::Top => "top",
                PreviewScrollDirection::Bottom => "bottom",
            }))
            .map_err(|e| e.to_string())?;
            let amt = amount.unwrap_or(240).clamp(0, 10_000);
            format!(
                r#"
const sel = {sel_json};
const dir = {dir_json};
const amt = {amt};
let scroller = null;
let autoScrolled = false;
if (sel) {{
  const res = resolveElementWithError(sel);
  if (!res.el) return {{ ok: false, error: res.error }};
  scroller = res.el;
}}
if (!dir && scroller) {{
  scrollIntoViewDeep(scroller);
  const geom = scrollGeometry(null);
  geom.intoView = true;
  return {{ ok: true, data: geom }};
}}
const d = dir || 'down';
const isHoriz = d === 'left' || d === 'right';
if (!scroller) {{
  const docEl = document.scrollingElement || document.documentElement || document.body;
  const docCanScroll = docEl && (isHoriz
    ? (docEl.scrollWidth > docEl.clientWidth + 2)
    : (docEl.scrollHeight > docEl.clientHeight + 2));
  if (!docCanScroll) {{
    const inner = findPrimaryScroller(isHoriz);
    if (inner) {{
      scroller = inner;
      autoScrolled = true;
    }}
  }}
}}
const t = scroller || window;
if (d === 'up') t.scrollBy({{ left: 0, top: -amt, behavior: 'instant' }});
else if (d === 'down') t.scrollBy({{ left: 0, top: amt, behavior: 'instant' }});
else if (d === 'left') t.scrollBy({{ left: -amt, top: 0, behavior: 'instant' }});
else if (d === 'right') t.scrollBy({{ left: amt, top: 0, behavior: 'instant' }});
else if (d === 'top') t.scrollTo({{ left: 0, top: 0, behavior: 'instant' }});
else if (d === 'bottom') t.scrollTo({{ left: 0, top: (scroller ? scroller.scrollHeight : document.documentElement.scrollHeight), behavior: 'instant' }});
const out = scrollGeometry(scroller);
if (autoScrolled) out.autoScroller = cssSelectorFor(scroller);
return {{ ok: true, data: out }};
"#
            )
        }
        PreviewDomAction::Hover { selector } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const res = resolveElementWithError(sel);
if (!res.el) return {{ ok: false, error: res.error }};
const el = res.el;
scrollIntoViewDeep(el);
const r = deepRectObj(el);
const cx = Math.round(r.x + r.width / 2);
const cy = Math.round(r.y + r.height / 2);
const inView = r.width > 0 && r.height > 0 && cx >= 0 && cy >= 0 && cx < window.innerWidth && cy < window.innerHeight;
if (inView) {{
  return {{ ok: true, data: {{ hovered: sel, rect: r, native: true, x: cx, y: cy }} }};
}}
el.dispatchEvent(new MouseEvent('mouseover', {{ bubbles: true }}));
el.dispatchEvent(new MouseEvent('mouseenter', {{ bubbles: false }}));
return {{ ok: true, data: {{ hovered: sel, rect: r, native: false }} }};
"#
            )
        }
        PreviewDomAction::Rect { selector } => {
            let sel_json = serde_json::to_string(selector).map_err(|e| e.to_string())?;
            format!(
                r#"
const sel = {sel_json};
const res = resolveElementWithError(sel);
if (!res.el) return {{ ok: false, error: res.error }};
scrollIntoViewDeep(res.el);
return {{ ok: true, data: {{ rect: deepRectObj(res.el) }} }};
"#
            )
        }
    };

    Ok(format!(
        "(function(__SELT_REF_STORE__){{ return JSON.stringify((function(){{\n{origin_guard}{JS_HELPERS_BIND}\n{body}\n}})()); }})"
    ))
}

pub(crate) fn build_pick_at_js(x: i32, y: i32) -> String {
    format!(
        r#"(function(__SELT_REF_STORE__){{ return JSON.stringify((function(){{
{JS_HELPERS_BIND}
let ov = document.getElementById('__selt_inspect_overlay__');
const lbl = document.getElementById('__selt_inspect_label__');
if (ov) ov.style.display = 'none';
if (lbl) lbl.style.display = 'none';
const el = deepElementFromPoint({x}, {y}) || document.body || document.documentElement;
if (ov) ov.style.display = 'block';
if (lbl) lbl.style.display = 'block';
if (!el) return {{ ok: false, error: 'No element at point' }};
const rect = deepRectObj(el);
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
}})()); }})"#,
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
          const fwin = (el.ownerDocument && el.ownerDocument.defaultView) || window;
          const cs = fwin.getComputedStyle(el);
          const il = ir.left + (parseFloat(cs.borderLeftWidth) || 0) + (parseFloat(cs.paddingLeft) || 0);
          const it = ir.top + (parseFloat(cs.borderTopWidth) || 0) + (parseFloat(cs.paddingTop) || 0);
          const inner = el.contentDocument.elementFromPoint(x - ox - il, y - oy - it);
          if (inner) { ox += il; oy += it; el = inner; continue; }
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

/// Builds an ephemeral semantic probe script for batch `ResolvingStep` (`IntentQuery`,
/// `MagneticSnap`, `IfPresent`, `ScrollUntil`, `Assert`).
///
/// Key invariants:
/// - NEVER overwrites `refState.prevSemantics` or `refState.prevMode` so post-batch
///   `observe: "delta"` / `"foveated"` keeps the true pre-batch baseline.
/// - Merges newly assigned `@eN` refs into `refState.map` so resolved refs execute cleanly.
/// - Includes `<canvas>` bounds so `magnetic_snap` never hijacks canvas clicks.
/// - Evaluates optional `probe_selector` directly via `resolveElementWithError` + `isVisible`
///   so arbitrary CSS selectors (`.cookie-banner`, `[data-testid=...]`, non-interactive nodes) match.
pub(crate) fn build_semantic_probe_js(
    interactive_only: bool,
    skip_refs: bool,
    probe_selector: Option<&str>,
    probe_text: Option<&str>,
    expected_origin: Option<&str>,
) -> Result<String, String> {
    let origin_guard = build_origin_guard_js(expected_origin)?;
    let probe_sel_json = serde_json::to_string(&probe_selector).map_err(|e| e.to_string())?;
    let probe_text_json = serde_json::to_string(&probe_text).map_err(|e| e.to_string())?;
    let body = format!(
        r#"
const root = document.body || document.documentElement;
if (!root) return {{ ok: true, data: {{ refs: [], selectorMatched: false, textMatched: false }} }};
const probeSel = {probe_sel_json};
const probeText = {probe_text_json};
let selectorMatched = false;
if (probeSel) {{
  const r = resolveElementWithError(probeSel);
  selectorMatched = Boolean(r.el && isVisible(r.el));
}}
const roots = [];
collectRoots(root, roots, null);
let textMatched = false;
if (probeText) {{
  const needle = String(probeText).toLowerCase();
  if ((document.title || '').toLowerCase().includes(needle)) {{
    textMatched = true;
  }} else {{
    for (const r of roots) {{
      let txt = '';
      if (r.nodeType === 11) {{
        for (const ch of r.childNodes || []) {{
          if (ch.nodeType === 1) txt += ' ' + redactedText(ch);
          else if (ch.nodeType === 3) txt += ' ' + (ch.nodeValue || '');
        }}
      }} else {{
        txt = redactedText(r.body || r);
      }}
      if (normText(txt, 200000).toLowerCase().includes(needle)) {{
        textMatched = true;
        break;
      }}
    }}
  }}
}}
const interactiveOnly = {interactive_only};
const skipRefs = {skip_refs};
const maxRefs = {PREVIEW_SNAPSHOT_MAX_REFS};
const refState = getOrInitRefState();
const shouldSeedBaseline = !(refState.prevSemantics instanceof _Map) || refState.prevSemantics.size === 0;
if (skipRefs && !shouldSeedBaseline) {{
  return {{ ok: true, data: {{ refs: [], selectorMatched, textMatched }} }};
}}
const seedSemantics = shouldSeedBaseline ? new _Map() : null;
const refs = [];
const scanInteractiveOnly = skipRefs ? true : interactiveOnly;
const candidateSel = scanInteractiveOnly
  ? 'canvas, a[href], button, input:not([type="hidden"]), select, textarea, summary, [contenteditable="true"], [contenteditable=""], [role="button"], [role="link"], [role="textbox"], [role="searchbox"], [role="checkbox"], [role="radio"], [role="combobox"], [role="switch"], [role="tab"], [role="menuitem"], [role="option"], [role="slider"], [role="spinbutton"], [role="treeitem"], [tabindex]:not([tabindex="-1"])'
  : 'canvas, h1, h2, h3, h4, h5, h6, p, a, button, input:not([type="hidden"]), select, textarea, label, li, summary, img[alt], [contenteditable="true"], [contenteditable=""], [role], [tabindex]';
let scanned = 0;
for (const r of roots) {{
  let found = [];
  try {{ found = r.querySelectorAll(candidateSel); }} catch (_) {{}}
  for (const el of found) {{
    if (scanned >= maxRefs) break;
    if (el.id === '__selt_inspect_overlay__' || el.id === '__selt_inspect_label__') continue;
    if (!isVisible(el)) continue;
    const tag = (el.tagName || '').toLowerCase();
    const isCanvas = tag === 'canvas';
    const inter = isInteractive(el);
    if (scanInteractiveOnly && !inter && !isCanvas) continue;
    const label = elementLabel(el);
    if (!inter && !isCanvas && !label) continue;
    scanned++;
    let refId = refState.elToRef.get(el);
    if (!refId) {{
      refId = '@e' + (refState.nextId++);
      refState.elToRef.set(el, refId);
    }}
    refState.map.set(refId, el);
    const role = defaultRole(el);
    if (seedSemantics && inter) {{
      const states = ariaStates(el);
      const stateSuffix = states.length > 0 ? ' [' + states.join(', ') + ']' : '';
      const line = `[${{refId}}] ${{role}} "${{label}}"${{stateSuffix}}`;
      const sig = role + '\0' + label + '\0' + states.join(',') + '\0' + redactedElementValue(el);
      seedSemantics.set(refId, {{ sig, line }});
    }}
    if (!skipRefs) {{
      refs.push({{
        ref: refId,
        label,
        name: label,
        tag,
        role,
        text: label,
        selector: cssSelectorFor(el),
        rect: deepRectObj(el),
        interactive: inter,
        disabled: isDisabled(el),
        ancestorText: ancestorLabel(el)
      }});
    }}
  }}
  if (scanned >= maxRefs) break;
}}
if (seedSemantics && seedSemantics.size > 0) {{
  refState.prevSemantics = seedSemantics;
  refState.prevMode = 'true:true:false';
}}
return {{ ok: true, data: {{ refs, selectorMatched, textMatched }} }};
"#
    );
    Ok(format!(
        "(function(__SELT_REF_STORE__){{ return JSON.stringify((function(){{\n{origin_guard}{JS_HELPERS_BIND}\ntry {{\n{body}\n}} catch (err) {{\n  return {{ ok: false, error: String(err && err.message ? err.message : err) }};\n}}\n}})()); }})"
    ))
}

/// Truncates `Get` response payload on UTF-8 boundaries when oversized and marks truncation.
pub(crate) fn clamp_get_value_json(data: &mut serde_json::Value) {
    let Some(val) = data.get("value").and_then(serde_json::Value::as_str) else {
        return;
    };
    let total_bytes = val.len();
    if total_bytes <= PREVIEW_GET_MAX_BYTES {
        return;
    }
    let mut end = PREVIEW_GET_MAX_BYTES;
    while !val.is_char_boundary(end) {
        end -= 1;
    }
    let clamped = val[..end].to_string();
    data["value"] = serde_json::Value::String(clamped);
    data["truncated"] = serde_json::Value::Bool(true);
    data["totalBytes"] = serde_json::json!(total_bytes);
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
        assert_eq!(val["truncated"], true);
        assert_eq!(val["totalBytes"], long.len());
    }

    #[test]
    fn snapshot_js_counts_utf8_bytes_with_text_encoder() {
        let js = build_dom_action_js(
            &PreviewDomAction::Snapshot {
                interactive: false,
                compact: false,
                urls: false,
                selector: None,
                delta_since_last: true,
            },
            Some("http://localhost:3000/some/path?x=1"),
        )
        .unwrap();
        assert!(js.contains("new TextEncoder()"));
        assert!(js.contains("byteLen(line)"));
        assert!(js.contains("location.origin !== \"http://localhost:3000\""));
        assert!(js.contains("__SELT_REF_STORE__.H"));
        assert!(
            js.len() < 8_000,
            "per-action JS should bind precompiled helpers, got {} B",
            js.len()
        );
        assert!(js.contains("refState.elToRef"));
        assert!(js.contains("mode: 'delta'"));
        assert!(!js.contains("Symbol.for"));
        assert!(REF_STORE_INIT_JS.contains("sk_(?:live|test)_"));
        assert!(REF_STORE_INIT_JS.contains("cur.parentNode || cur.host || null"));
        assert!(!REF_STORE_INIT_JS.contains("Symbol.for"));
    }

    #[test]
    fn semantic_probe_js_matches_renderer_bridge_and_preserves_delta_baseline() {
        let js = build_semantic_probe_js(
            true,
            false,
            Some(".cookie-banner"),
            Some("Accept"),
            Some("http://localhost:3000/app"),
        )
        .unwrap();
        assert!(js.starts_with("(function(__SELT_REF_STORE__){ return JSON.stringify("));
        assert!(js.contains("__SELT_REF_STORE__.H"));
        assert!(js.contains("location.origin !== \"http://localhost:3000\""));
        assert!(js.contains("cssSelectorFor(el)"));
        assert!(js.contains("selectorMatched"));
        assert!(js.contains("textMatched"));
        assert!(js.contains("shouldSeedBaseline"));
        assert!(js.contains("const skipRefs = false;"));
    }

    #[test]
    fn origin_guard_loosens_only_same_root_localhost_subdomains() {
        let guard = build_origin_guard_js(Some("http://docklyx.localhost:3000")).unwrap();
        assert!(guard.contains("location.origin === \"http://docklyx.localhost:3000\""));
        assert!(guard.contains("location.protocol === \"http:\""));
        assert!(guard.contains("location.port === \"3000\""));
        assert!(guard.contains("location.hostname.endsWith(\".docklyx.localhost\")"));
        assert!(guard.contains("location.origin !== 'null'"));
        assert!(guard.contains("location.hostname.length <= 253"));
        assert!(guard.contains("{0,61}"));
        assert!(!guard.contains("location.origin !== \"http://docklyx.localhost:3000\""));

        // Bare localhost and public domains stay exact-only.
        for origin in ["http://localhost:3000", "https://example.com"] {
            let guard = build_origin_guard_js(Some(origin)).unwrap();
            assert!(
                guard.contains(&format!("location.origin !== \"{origin}\"")),
                "{origin}: {guard}"
            );
            assert!(!guard.contains("endsWith"), "{origin}: {guard}");
        }
        assert!(build_origin_guard_js(None).unwrap().is_empty());
    }

    #[test]
    fn ref_store_resolves_playwright_text_selectors() {
        assert!(REF_STORE_INIT_JS.contains(":has-text("));
        assert!(REF_STORE_INIT_JS.contains(":text-is("));
        assert!(REF_STORE_INIT_JS.contains("exactFirst"));
        assert!(REF_STORE_INIT_JS.contains("/^text\\s*=/i"));
        // Secret inputs only ever match against their redacted label.
        assert!(
            REF_STORE_INIT_JS.contains("if (isSecretInput(el)) return [normText(elementLabel(el)")
        );
    }

    #[test]
    fn type_js_supports_focused_element_when_selector_omitted() {
        let js = build_dom_action_js(
            &PreviewDomAction::Type {
                selector: None,
                text: "Changelog".into(),
            },
            None,
        )
        .unwrap();
        assert!(js.contains("const sel = null;"));
        assert!(js.contains("document.activeElement"));
        assert!(js.contains("No focused element to type into"));
    }

    #[test]
    fn spa_scroll_refs_and_empty_snapshot_diagnostics() {
        // 1. Scroll falls back to primary inner scrollable container when document cannot scroll.
        let scroll_js = build_dom_action_js(
            &PreviewDomAction::Scroll {
                direction: Some(PreviewScrollDirection::Down),
                amount: Some(700),
                selector: None,
            },
            None,
        )
        .unwrap();
        assert!(scroll_js.contains("findPrimaryScroller(isHoriz)"));
        assert!(scroll_js.contains("out.autoScroller"));
        assert!(REF_STORE_INIT_JS.contains("function findPrimaryScroller(isHoriz)"));

        // 2. Same-origin SPA URL changes preserve connected, visible `@eN` refs while rejecting
        //    cross-origin, detached, or hidden refs.
        assert!(REF_STORE_INIT_JS.contains("const urlChanged = entry.url !== location.href;"));
        assert!(REF_STORE_INIT_JS.contains("entry.origin !== location.origin"));
        assert!(
            REF_STORE_INIT_JS.contains("!isDeepConnected(el) || (urlChanged && !isVisible(el))")
        );

        // 3. Empty snapshots emit diagnostic hints instead of a blank string.
        let snap_js = build_dom_action_js(
            &PreviewDomAction::Snapshot {
                interactive: true,
                compact: true,
                urls: false,
                selector: None,
                delta_since_last: false,
            },
            None,
        )
        .unwrap();
        assert!(snap_js.contains("(empty snapshot:"));
        assert!(snap_js.contains("document.readyState"));
        assert!(
            snap_js.len() < 8_000,
            "snapshot JS must stay compact, got {} B",
            snap_js.len()
        );
    }
}
