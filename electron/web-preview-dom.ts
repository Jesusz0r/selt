/**
 * In-page DOM action engine for Level 2 Web Preview automation.
 *
 * Pure DOM + shared sanitization helpers (zero Node or Electron imports) so
 * it bundles into the sandboxed `web-preview-preload.cjs` and can be unit
 * tested directly against lightweight DOM fixtures.
 */
import {
  isPreviewPasteChord,
  PREVIEW_PASTE_CHORD_ERROR,
  sanitizePreviewText,
  truncateUtf8Bytes,
  type PreviewGetProperty,
  type PreviewScrollDirection,
} from "../shared/web-preview.js";

export const PREVIEW_SNAPSHOT_MAX_BYTES = 12 * 1024;
export const PREVIEW_SNAPSHOT_MAX_REFS = 150;
export const PREVIEW_GET_MAX_BYTES = 8 * 1024;
export const PREVIEW_WAIT_POLL_MS = 100;
export const PREVIEW_WAIT_DEFAULT_MS = 10_000;
const PREVIEW_WAIT_MAX_MS = 25_000;
const MAX_IFRAME_DEPTH = 4;
const UTF8_ENCODER = new TextEncoder();

export type PreviewDomActionPayload =
  | { action: "snapshot"; interactive?: boolean; compact?: boolean; urls?: boolean; selector?: string }
  | { action: "click"; selector: string }
  | { action: "fill"; selector: string; text: string }
  | { action: "type"; selector: string; text: string }
  | { action: "press"; key: string; selector?: string }
  | { action: "wait"; ms?: number; selector?: string; text?: string; timeoutMs?: number }
  | { action: "get"; property: PreviewGetProperty; selector?: string }
  | { action: "scroll"; direction?: PreviewScrollDirection; amount?: number; selector?: string }
  | { action: "hover"; selector: string }
  | { action: "rect"; selector: string };

export type PreviewDomActionResult =
  | { ok: true; data: Record<string, unknown> }
  | { ok: false; error: string };

export class PreviewDomRefStore {
  private readonly refs = new Map<string, Element>();

  clear(): void {
    this.refs.clear();
  }

  set(ref: string, el: Element): void {
    this.refs.set(ref, el);
  }

  get(ref: string): Element | null {
    const el = this.refs.get(ref);
    if (!el) return null;
    if ("isConnected" in el && el.isConnected === false) return null;
    return el;
  }
}

const SKIP_TAGS = new Set(["SCRIPT", "STYLE", "NOSCRIPT", "TEMPLATE", "SVG", "HEAD"]);
const INTERACTIVE_TAGS = new Set(["A", "BUTTON", "INPUT", "TEXTAREA", "SELECT", "SUMMARY"]);
const INTERACTIVE_ROLES = new Set([
  "button",
  "link",
  "textbox",
  "searchbox",
  "checkbox",
  "radio",
  "combobox",
  "tab",
  "menuitem",
  "switch",
  "option",
]);
const CONTEXT_TAGS = new Set(["H1", "H2", "H3"]);
const CONTEXT_ROLES = new Set(["alert", "status"]);
const NON_INTERACTIVE_TEXT_TAGS = new Set(["P", "LABEL", "LI", "DT", "DD"]);

function isHiddenElement(el: Element, win: Window): boolean {
  if (el.hasAttribute("hidden") || el.hasAttribute("inert") || el.hasAttribute("data-selt-inspector")) return true;
  if ((el.getAttribute("aria-hidden") || "").toLowerCase() === "true") return true;
  const inlineStyle = (el as { style?: { display?: string; visibility?: string } }).style;
  if (inlineStyle && (inlineStyle.display === "none" || inlineStyle.visibility === "hidden")) return true;
  if (typeof win.getComputedStyle === "function") {
    try {
      const style = win.getComputedStyle(el);
      if (style.display === "none" || style.visibility === "hidden") return true;
    } catch {
      /* minimal DOM mocks may omit computed style */
    }
  }
  return false;
}

function isDisabledElement(el: Element): boolean {
  return el.hasAttribute("disabled") || (el.getAttribute("aria-disabled") || "").toLowerCase() === "true";
}

function isPasswordInput(el: Element): boolean {
  if (el.tagName.toUpperCase() !== "INPUT") return false;
  return (el.getAttribute("type") || "text").toLowerCase() === "password";
}

function isInteractiveElement(el: Element): boolean {
  const tag = el.tagName.toUpperCase();
  if (tag === "INPUT" && (el.getAttribute("type") || "").toLowerCase() === "hidden") return false;
  if (tag === "A" && !el.hasAttribute("href")) return false;
  if (INTERACTIVE_TAGS.has(tag)) return true;
  const ce = (el.getAttribute("contenteditable") || "").toLowerCase();
  if (ce === "" && el.hasAttribute("contenteditable")) return true;
  if (ce === "true" || ce === "plaintext-only") return true;
  const role = (el.getAttribute("role") || "").toLowerCase();
  if (INTERACTIVE_ROLES.has(role)) return true;
  const tabIndex = el.getAttribute("tabindex");
  if (tabIndex !== null && /^-?\d+$/.test(tabIndex.trim()) && Number(tabIndex.trim()) >= 0) return true;
  return false;
}

function elementText(el: Element, max = 160): string {
  const htmlEl = el as { innerText?: unknown; textContent?: string | null };
  const raw = typeof htmlEl.innerText === "string"
    ? htmlEl.innerText
    : el.textContent ?? "";
  return sanitizePreviewText(raw, max);
}

type LabelLookupRoot = {
  getElementById?: (id: string) => Element | null;
  querySelector?: (selector: string) => Element | null;
  querySelectorAll?: (selector: string) => ArrayLike<Element>;
};

function getLabelForMap(
  root: object,
  cache: Map<object, Map<string, Element>>,
): Map<string, Element> | null {
  const cached = cache.get(root);
  if (cached) return cached;
  const qsa = (root as LabelLookupRoot).querySelectorAll;
  if (typeof qsa !== "function") return null;
  const map = new Map<string, Element>();
  try {
    const labels = qsa.call(root, "label[for]");
    for (let i = 0; i < labels.length; i += 1) {
      const lbl = labels[i]!;
      const targetId = lbl.getAttribute("for");
      if (targetId && !map.has(targetId)) map.set(targetId, lbl);
    }
  } catch {
    /* ignore minimal querySelectorAll mocks */
  }
  cache.set(root, map);
  return map;
}

function elementLabel(el: Element, doc: Document, labelCache?: Map<object, Map<string, Element>>): string {
  const aria = sanitizePreviewText(el.getAttribute("aria-label") ?? "", 120);
  if (aria) return aria;

  const rawRoot = typeof el.getRootNode === "function" ? el.getRootNode() : doc;
  const queryRoot = rawRoot as unknown as LabelLookupRoot;
  const findById = (id: string): Element | null => {
    if (typeof queryRoot?.getElementById === "function") return queryRoot.getElementById(id);
    if (typeof queryRoot?.querySelector === "function") {
      try {
        return queryRoot.querySelector(`#${id.replace(/[^a-zA-Z0-9_-]/g, (ch) => `\\${ch}`)}`);
      } catch {
        return null;
      }
    }
    return typeof doc.getElementById === "function" ? doc.getElementById(id) : null;
  };

  const labelledBy = el.getAttribute("aria-labelledby");
  if (labelledBy) {
    const joined = labelledBy
      .split(/\s+/)
      .map((id) => (id ? findById(id) : null))
      .filter((n): n is Element => n !== null)
      .map((n) => elementText(n, 60))
      .filter(Boolean)
      .join(" ");
    const clean = sanitizePreviewText(joined, 120);
    if (clean) return clean;
  }

  const tag = el.tagName.toUpperCase();
  if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT") {
    const id = el.getAttribute("id");
    if (id) {
      const mapRoot = (rawRoot && typeof rawRoot === "object" ? rawRoot : doc) as object;
      const precomputed = labelCache ? getLabelForMap(mapRoot, labelCache) : null;
      if (precomputed) {
        const lbl = precomputed.get(id);
        if (lbl) {
          const text = elementText(lbl, 120);
          if (text) return text;
        }
      } else {
        const selectorFn = typeof queryRoot?.querySelector === "function"
          ? queryRoot.querySelector.bind(queryRoot)
          : typeof doc.querySelector === "function"
            ? doc.querySelector.bind(doc)
            : null;
        if (selectorFn) {
          try {
            const escapedId = id.replace(/\\/g, "\\\\").replace(/"/g, '\\"');
            const lbl = selectorFn(`label[for="${escapedId}"]`);
            if (lbl) {
              const text = elementText(lbl, 120);
              if (text) return text;
            }
          } catch {
            /* ignore invalid selector */
          }
        }
      }
    }
    if (typeof el.closest === "function") {
      const parentLabel = el.closest("label");
      if (parentLabel) {
        const text = elementText(parentLabel, 120);
        if (text) return text;
      }
    }
    const placeholder = sanitizePreviewText(el.getAttribute("placeholder") ?? "", 100);
    if (placeholder) return placeholder;
    const name = sanitizePreviewText(el.getAttribute("name") ?? "", 80);
    if (name) return name;
  }

  const title = sanitizePreviewText(el.getAttribute("title") ?? "", 100);
  const text = elementText(el, 120);
  return text || title;
}

function describeElementTag(el: Element): string {
  const tag = el.tagName.toLowerCase();
  const role = sanitizePreviewText(el.getAttribute("role") ?? "", 30);
  if (tag === "input") {
    const type = sanitizePreviewText((el.getAttribute("type") || "text").toLowerCase(), 24);
    return `input:${type}`;
  }
  return role && role !== tag ? `${tag}[role=${role}]` : tag;
}

function elementWindow(el: Element, fallback: Window): Window {
  return (el.ownerDocument as { defaultView?: Window | null } | null)?.defaultView ?? fallback;
}

function accessibleIframeContext(
  el: Element,
  fallbackWin: Window,
): { doc: Document; win: Window } | null {
  try {
    const frame = el as { contentDocument?: Document | null; contentWindow?: Window | null };
    const doc = frame.contentDocument ?? null;
    if (!doc || (!doc.body && !doc.documentElement)) return null;
    const win = frame.contentWindow ?? (doc as { defaultView?: Window | null }).defaultView ?? fallbackWin;
    return { doc, win };
  } catch {
    return null;
  }
}

function queryAcrossSameOriginIframes(doc: Document, selector: string, depth = 0): Element | null {
  const direct = doc.querySelector(selector);
  if (direct) return direct;
  if (depth >= MAX_IFRAME_DEPTH || typeof doc.querySelectorAll !== "function") return null;
  const frames = Array.from(doc.querySelectorAll("iframe"));
  for (const frame of frames) {
    try {
      const childDoc = (frame as { contentDocument?: Document | null }).contentDocument;
      if (!childDoc || typeof childDoc.querySelector !== "function") continue;
      const hit = queryAcrossSameOriginIframes(childDoc, selector, depth + 1);
      if (hit) return hit;
    } catch {
      /* cross-origin iframe */
    }
  }
  return null;
}

function topViewportRect(el: Element, topWin: Window): { x: number; y: number; width: number; height: number } {
  const fn = (el as { getBoundingClientRect?: () => { left?: number; top?: number; x?: number; y?: number; width: number; height: number } }).getBoundingClientRect;
  const rect = typeof fn === "function" ? fn.call(el) : { x: 0, y: 0, width: 0, height: 0 };
  let x = typeof rect.left === "number" ? rect.left : (rect.x ?? 0);
  let y = typeof rect.top === "number" ? rect.top : (rect.y ?? 0);
  let curWin: Window | null = elementWindow(el, topWin);
  for (let depth = 0; depth < MAX_IFRAME_DEPTH && curWin && curWin !== topWin; depth += 1) {
    try {
      const frameEl: Element | null = (curWin as { frameElement?: Element | null }).frameElement ?? null;
      if (!frameEl) break;
      const frameRectFn = (frameEl as { getBoundingClientRect?: () => { left?: number; top?: number; x?: number; y?: number } }).getBoundingClientRect;
      if (typeof frameRectFn === "function") {
        const frameRect = frameRectFn.call(frameEl);
        x += typeof frameRect.left === "number" ? frameRect.left : (frameRect.x ?? 0);
        y += typeof frameRect.top === "number" ? frameRect.top : (frameRect.y ?? 0);
      }
      curWin = (frameEl.ownerDocument as { defaultView?: Window | null } | null)?.defaultView ?? null;
    } catch {
      break;
    }
  }
  return { x, y, width: rect.width, height: rect.height };
}

function resolveTarget(
  doc: Document,
  refs: PreviewDomRefStore,
  selector: string,
): { ok: true; element: Element } | { ok: false; error: string } {
  const trimmed = selector.trim();
  if (!trimmed) return { ok: false, error: "selector cannot be empty" };
  if (trimmed.startsWith("@")) {
    const el = refs.get(trimmed);
    if (!el) return { ok: false, error: `unknown or stale ref ${trimmed}; take a fresh snapshot first` };
    return { ok: true, element: el };
  }
  try {
    const el = queryAcrossSameOriginIframes(doc, trimmed);
    if (!el) return { ok: false, error: `no element matched selector ${sanitizePreviewText(trimmed, 80)}` };
    return { ok: true, element: el };
  } catch {
    return { ok: false, error: `invalid selector ${sanitizePreviewText(trimmed, 80)}` };
  }
}

function setControlValue(el: Element, value: string, win: Window): void {
  const tag = el.tagName.toUpperCase();
  const proto = tag === "TEXTAREA"
    ? (win as unknown as { HTMLTextAreaElement?: typeof HTMLTextAreaElement }).HTMLTextAreaElement?.prototype
    : tag === "SELECT"
      ? (win as unknown as { HTMLSelectElement?: typeof HTMLSelectElement }).HTMLSelectElement?.prototype
      : (win as unknown as { HTMLInputElement?: typeof HTMLInputElement }).HTMLInputElement?.prototype;
  const setter = proto ? Object.getOwnPropertyDescriptor(proto, "value")?.set : undefined;
  if (setter) setter.call(el, value);
  else (el as HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement).value = value;
}

function dispatchUiEvent(el: Element, win: Window, type: string, data?: string): void {
  if (type === "input") {
    const InputEvt = (win as unknown as { InputEvent?: typeof InputEvent }).InputEvent ?? globalThis.InputEvent;
    if (typeof InputEvt === "function") {
      try {
        el.dispatchEvent(new InputEvt("input", {
          bubbles: true,
          cancelable: false,
          ...(data !== undefined ? { data, inputType: "insertText" } : {}),
        }));
        return;
      } catch {
        /* minimal DOM mocks may reject InputEvent options */
      }
    }
  }
  const Evt = (win as unknown as { Event?: typeof Event }).Event ?? globalThis.Event;
  if (typeof Evt === "function") {
    el.dispatchEvent(new Evt(type, { bubbles: true, cancelable: true }));
  }
}

function keyCodeFor(key: string): string | undefined {
  switch (key) {
    case "Enter":
    case "Escape":
    case "Tab":
    case "Backspace":
    case "Delete":
    case "ArrowUp":
    case "ArrowDown":
    case "ArrowLeft":
    case "ArrowRight":
    case "Home":
    case "End":
    case "PageUp":
    case "PageDown":
      return key;
    case " ":
    case "Space":
      return "Space";
    default:
      if (/^[a-zA-Z]$/.test(key)) return `Key${key.toUpperCase()}`;
      if (/^[0-9]$/.test(key)) return `Digit${key}`;
      return undefined;
  }
}

function dispatchKeyEvent(
  target: EventTarget,
  win: Window,
  type: "keydown" | "keypress" | "keyup",
  init: { key: string; ctrlKey: boolean; metaKey: boolean; altKey: boolean; shiftKey: boolean },
): boolean {
  const Kbd = (win as unknown as { KeyboardEvent?: typeof KeyboardEvent }).KeyboardEvent ?? globalThis.KeyboardEvent;
  if (typeof Kbd !== "function") return true;
  const code = keyCodeFor(init.key);
  const ev = new Kbd(type, {
    key: init.key === "Space" ? " " : init.key,
    ...(code ? { code } : {}),
    ctrlKey: init.ctrlKey,
    metaKey: init.metaKey,
    altKey: init.altKey,
    shiftKey: init.shiftKey,
    bubbles: true,
    cancelable: true,
  });
  return target.dispatchEvent(ev);
}

function scrollIntoViewInstant(el: Element, block: "center" | "nearest"): void {
  const fn = (el as { scrollIntoView?: (opts?: unknown) => void }).scrollIntoView;
  if (typeof fn !== "function") return;
  try {
    fn.call(el, { block, inline: "nearest", behavior: "instant" });
  } catch {
    try {
      fn.call(el, { block, inline: "nearest" });
    } catch {
      /* minimal mocks may ignore options */
    }
  }
}

function focusElement(el: Element): void {
  const htmlEl = el as { focus?: () => void };
  scrollIntoViewInstant(el, "nearest");
  try {
    htmlEl.focus?.();
  } catch {
    /* ignore */
  }
}

function runSnapshot(
  doc: Document,
  win: Window,
  refs: PreviewDomRefStore,
  opts: Extract<PreviewDomActionPayload, { action: "snapshot" }>,
): PreviewDomActionResult {
  const interactiveOnly = opts.interactive !== false;
  const compact = opts.compact !== false;
  const includeUrls = opts.urls === true;

  let root: Element | null = doc.body ?? doc.documentElement;
  if (opts.selector) {
    const resolved = resolveTarget(doc, refs, opts.selector);
    if (!resolved.ok) return resolved;
    root = resolved.element;
  }
  refs.clear();
  if (!root) {
    return { ok: true, data: { snapshot: "(empty document)", count: 0, truncated: false, refs: [] } };
  }

  const lines: string[] = [];
  const exportedRefs: Array<{ ref: string; label: string }> = [];
  const labelCache = new Map<object, Map<string, Element>>();
  let bytes = 0;
  let refNum = 0;
  let truncated = false;

  const pushLine = (line: string): boolean => {
    const nextBytes = bytes + UTF8_ENCODER.encode(line).length + 1;
    if (nextBytes > PREVIEW_SNAPSHOT_MAX_BYTES) {
      truncated = true;
      return false;
    }
    lines.push(line);
    bytes = nextBytes;
    return true;
  };

  const walk = (el: Element, curDoc: Document, curWin: Window, frameDepth: number): void => {
    if (truncated) return;
    const tag = el.tagName.toUpperCase();
    if (SKIP_TAGS.has(tag) || isHiddenElement(el, curWin)) return;

    const interactive = isInteractiveElement(el);
    if (interactive) {
      if (refNum >= PREVIEW_SNAPSHOT_MAX_REFS) {
        truncated = true;
        return;
      }
      const ref = `@e${refNum + 1}`;
      const label = elementLabel(el, curDoc, labelCache);
      const attrs: string[] = [];
      if (tag === "INPUT") {
        const inputType = (el.getAttribute("type") || "text").toLowerCase();
        if (inputType === "checkbox" || inputType === "radio") {
          attrs.push((el as HTMLInputElement).checked ? "checked" : "unchecked");
        } else if (isPasswordInput(el)) {
          const val = (el as HTMLInputElement).value ?? "";
          if (val.length > 0) attrs.push('value="[redacted]"');
        } else {
          const val = sanitizePreviewText((el as HTMLInputElement).value ?? "", 60);
          if (val) attrs.push(`value=${JSON.stringify(val)}`);
        }
      } else if (tag === "TEXTAREA" || tag === "SELECT") {
        const val = sanitizePreviewText((el as HTMLTextAreaElement | HTMLSelectElement).value ?? "", 60);
        if (val) attrs.push(`value=${JSON.stringify(val)}`);
        if (tag === "SELECT") {
          const allOptions = Array.from((el as HTMLSelectElement).options ?? []);
          if (allOptions.length > 0) {
            const preview = allOptions
              .slice(0, 8)
              .map((opt) => sanitizePreviewText((opt.textContent ?? "").trim() || opt.value || "", 32))
              .filter(Boolean);
            const more = allOptions.length > 8 ? `,+${allOptions.length - 8} more` : "";
            if (preview.length > 0) attrs.push(`options=[${preview.map((o) => JSON.stringify(o)).join(",")}${more}]`);
          }
        }
      }
      if (isDisabledElement(el)) {
        attrs.push("disabled");
      }
      if (tag === "A" && (includeUrls || !label)) {
        const href = sanitizePreviewText(el.getAttribute("href") ?? "", 160);
        if (href) attrs.push(`href=${JSON.stringify(href)}`);
      }
      const desc = `${ref} [${describeElementTag(el)}]${label ? ` ${JSON.stringify(label)}` : ""}${attrs.length ? ` (${attrs.join(", ")})` : ""}`;
      if (!pushLine(desc)) return;
      refNum += 1;
      refs.set(ref, el);
      exportedRefs.push({ ref, label: sanitizePreviewText(label || describeElementTag(el), 80) });
    } else {
      const role = (el.getAttribute("role") || "").toLowerCase();
      const isHeadingOrAlert = CONTEXT_TAGS.has(tag) || CONTEXT_ROLES.has(role);
      const isTextLeaf = !interactiveOnly && NON_INTERACTIVE_TEXT_TAGS.has(tag);
      if (isHeadingOrAlert || isTextLeaf || (!compact && el.children.length === 0)) {
        const text = elementText(el, 160);
        if (text) {
          const prefix = isHeadingOrAlert ? `[${role || tag.toLowerCase()}]` : `[${tag.toLowerCase()}]`;
          if (!pushLine(`${prefix} ${text}`)) return;
        }
      }
    }

    if (tag === "IFRAME" && frameDepth < MAX_IFRAME_DEPTH) {
      const childCtx = accessibleIframeContext(el, curWin);
      if (childCtx) {
        const frameTitle = sanitizePreviewText(el.getAttribute("title") ?? el.getAttribute("name") ?? "", 80);
        if (!pushLine(`[iframe]${frameTitle ? ` ${JSON.stringify(frameTitle)}` : ""}`)) return;
        const childRoot = childCtx.doc.body ?? childCtx.doc.documentElement;
        if (childRoot) walk(childRoot, childCtx.doc, childCtx.win, frameDepth + 1);
      }
      return;
    }

    const shadow = (el as { shadowRoot?: ShadowRoot | null }).shadowRoot;
    if (shadow && !el.hasAttribute("data-selt-inspector")) {
      const shadowChildren = shadow.children;
      for (let i = 0; i < shadowChildren.length; i += 1) {
        walk(shadowChildren[i]!, curDoc, curWin, frameDepth);
        if (truncated) return;
      }
    }
    const children = el.children;
    for (let i = 0; i < children.length; i += 1) {
      walk(children[i]!, curDoc, curWin, frameDepth);
      if (truncated) return;
    }
  };

  walk(root, root.ownerDocument ?? doc, elementWindow(root, win), 0);
  const snapshot = lines.length > 0 ? lines.join("\n") : "(no interactive elements found)";
  return {
    ok: true,
    data: {
      snapshot,
      count: exportedRefs.length,
      truncated,
      refs: exportedRefs,
    },
  };
}

function parseKeyChord(rawKey: string): {
  key: string;
  ctrlKey: boolean;
  metaKey: boolean;
  altKey: boolean;
  shiftKey: boolean;
} {
  const parts = rawKey.split("+").map((p) => p.trim()).filter(Boolean);
  let ctrlKey = false;
  let metaKey = false;
  let altKey = false;
  let shiftKey = false;
  let mainKey = rawKey.trim();
  if (parts.length > 1) {
    mainKey = parts[parts.length - 1]!;
    for (const mod of parts.slice(0, -1)) {
      const m = mod.toLowerCase();
      if (m === "control" || m === "ctrl") ctrlKey = true;
      else if (m === "meta" || m === "cmd" || m === "command") metaKey = true;
      else if (m === "alt" || m === "option") altKey = true;
      else if (m === "shift") shiftKey = true;
    }
  }
  return { key: mainKey, ctrlKey, metaKey, altKey, shiftKey };
}

function collectExtraVisibleText(root: Element, frameDepth = 0, includeSelf = false): string {
  const htmlRoot = root as { innerText?: unknown; textContent?: string | null; shadowRoot?: ShadowRoot | null; children: HTMLCollection };
  const chunks: string[] = [];
  if (includeSelf) {
    const base = typeof htmlRoot.innerText === "string" ? htmlRoot.innerText : htmlRoot.textContent ?? "";
    if (base) chunks.push(base);
  }
  const walkNodes = (node: Element, depth: number): void => {
    if (node.tagName.toUpperCase() === "IFRAME" && depth < MAX_IFRAME_DEPTH) {
      try {
        const childDoc = (node as { contentDocument?: Document | null }).contentDocument;
        const childBody = childDoc?.body ?? childDoc?.documentElement;
        if (childBody) chunks.push(collectExtraVisibleText(childBody, depth + 1, true));
      } catch {
        /* cross-origin iframe */
      }
      return;
    }
    const shadow = (node as { shadowRoot?: ShadowRoot | null }).shadowRoot;
    if (shadow && !node.hasAttribute("data-selt-inspector")) {
      const shadowChildren = shadow.children;
      for (let i = 0; i < shadowChildren.length; i += 1) {
        const child = shadowChildren[i]!;
        const childText = elementText(child, 2_000);
        if (childText) chunks.push(childText);
        walkNodes(child, depth);
      }
    }
    const children = node.children;
    for (let i = 0; i < children.length; i += 1) walkNodes(children[i]!, depth);
  };
  walkNodes(root, frameDepth);
  return chunks.join("\n");
}

function typeCharacters(
  el: HTMLInputElement | HTMLTextAreaElement,
  startValue: string,
  text: string,
  win: Window,
): void {
  if (text.length > 64) {
    setControlValue(el, `${startValue}${text}`, win);
    dispatchUiEvent(el, win, "input", text);
    return;
  }
  let current = startValue;
  for (const ch of text) {
    const chord = { key: ch, ctrlKey: false, metaKey: false, altKey: false, shiftKey: false };
    dispatchKeyEvent(el, win, "keydown", chord);
    current += ch;
    setControlValue(el, current, win);
    dispatchUiEvent(el, win, "input", ch);
    dispatchKeyEvent(el, win, "keyup", chord);
  }
}

function blankTargetLink(el: Element): { href: string } | null {
  const anchor = el.tagName.toUpperCase() === "A"
    ? el
    : typeof el.closest === "function"
      ? el.closest("a")
      : null;
  if (!anchor) return null;
  if ((anchor.getAttribute("target") || "").toLowerCase() !== "_blank") return null;
  const href = anchor.getAttribute("href");
  if (!href) return null;
  try {
    return { href: new URL(href, anchor.ownerDocument?.baseURI || "https://localhost").href };
  } catch {
    return { href };
  }
}

function readWindowScrollMetrics(doc: Document, win: Window) {
  const scroller = (doc.scrollingElement ?? doc.documentElement ?? doc.body) as {
    scrollLeft?: number;
    scrollTop?: number;
    scrollWidth?: number;
    scrollHeight?: number;
    clientWidth?: number;
    clientHeight?: number;
  } | null;
  const vw = typeof win.innerWidth === "number" && win.innerWidth > 0 ? win.innerWidth : (scroller?.clientWidth ?? 0);
  const vh = typeof win.innerHeight === "number" && win.innerHeight > 0 ? win.innerHeight : (scroller?.clientHeight ?? 0);
  const sx = typeof win.scrollX === "number" ? win.scrollX : (scroller?.scrollLeft ?? 0);
  const sy = typeof win.scrollY === "number" ? win.scrollY : (scroller?.scrollTop ?? 0);
  const maxX = Math.max(0, (scroller?.scrollWidth ?? vw) - vw);
  const maxY = Math.max(0, (scroller?.scrollHeight ?? vh) - vh);
  return {
    scrollX: Math.round(sx),
    scrollY: Math.round(sy),
    maxScrollX: Math.round(maxX),
    maxScrollY: Math.round(maxY),
    viewportWidth: Math.round(vw),
    viewportHeight: Math.round(vh),
  };
}

function readElementScrollMetrics(el: Element) {
  const htmlEl = el as {
    scrollLeft?: number;
    scrollTop?: number;
    scrollWidth?: number;
    scrollHeight?: number;
    clientWidth?: number;
    clientHeight?: number;
  };
  const cw = htmlEl.clientWidth ?? 0;
  const ch = htmlEl.clientHeight ?? 0;
  const sx = htmlEl.scrollLeft ?? 0;
  const sy = htmlEl.scrollTop ?? 0;
  return {
    scrollX: Math.round(sx),
    scrollY: Math.round(sy),
    maxScrollX: Math.max(0, Math.round((htmlEl.scrollWidth ?? cw) - cw)),
    maxScrollY: Math.max(0, Math.round((htmlEl.scrollHeight ?? ch) - ch)),
    viewportWidth: Math.round(cw),
    viewportHeight: Math.round(ch),
  };
}

function dispatchHoverEvents(el: Element, elWin: Window, x: number, y: number): void {
  const PointerEvt = (elWin as unknown as { PointerEvent?: typeof PointerEvent }).PointerEvent ?? globalThis.PointerEvent;
  if (typeof PointerEvt === "function") {
    for (const [type, bubbles] of [["pointerover", true], ["pointerenter", false]] as const) {
      try {
        el.dispatchEvent(new PointerEvt(type, { bubbles, cancelable: false, clientX: x, clientY: y }));
      } catch {
        /* minimal DOM mocks may ignore PointerEvent options */
      }
    }
  }
  const MouseEvt = (elWin as unknown as { MouseEvent?: typeof MouseEvent }).MouseEvent ?? globalThis.MouseEvent;
  if (typeof MouseEvt === "function") {
    for (const [type, bubbles] of [["mouseover", true], ["mouseenter", false], ["mousemove", true]] as const) {
      try {
        el.dispatchEvent(new MouseEvt(type, { bubbles, cancelable: type !== "mouseenter", clientX: x, clientY: y }));
      } catch {
        /* ignore */
      }
    }
  }
}

export async function runPreviewDomAction(
  doc: Document,
  win: Window,
  refs: PreviewDomRefStore,
  payload: PreviewDomActionPayload,
): Promise<PreviewDomActionResult> {
  switch (payload.action) {
    case "snapshot":
      return runSnapshot(doc, win, refs, payload);

    case "click": {
      const target = resolveTarget(doc, refs, payload.selector);
      if (!target.ok) return target;
      const el = target.element;
      const elWin = elementWindow(el, win);
      if (isDisabledElement(el)) return { ok: false, error: "element is disabled" };
      const blank = blankTargetLink(el);
      focusElement(el);
      const PointerEvt = (elWin as unknown as { PointerEvent?: typeof PointerEvent }).PointerEvent ?? globalThis.PointerEvent;
      if (typeof PointerEvt === "function") {
        try {
          el.dispatchEvent(new PointerEvt("pointerdown", { bubbles: true, cancelable: true }));
        } catch {
          /* ignore */
        }
      }
      const MouseEvt = (elWin as unknown as { MouseEvent?: typeof MouseEvent }).MouseEvent ?? globalThis.MouseEvent;
      if (typeof MouseEvt === "function") {
        el.dispatchEvent(new MouseEvt("mousedown", { bubbles: true, cancelable: true }));
      }
      if (typeof PointerEvt === "function") {
        try {
          el.dispatchEvent(new PointerEvt("pointerup", { bubbles: true, cancelable: true }));
        } catch {
          /* ignore */
        }
      }
      if (typeof MouseEvt === "function") {
        el.dispatchEvent(new MouseEvt("mouseup", { bubbles: true, cancelable: true }));
      }
      if (typeof (el as HTMLElement).click === "function") {
        (el as HTMLElement).click();
      } else if (typeof MouseEvt === "function") {
        el.dispatchEvent(new MouseEvt("click", { bubbles: true, cancelable: true }));
      }
      return {
        ok: true,
        data: {
          tag: el.tagName.toLowerCase(),
          text: elementText(el, 80),
          selector: sanitizePreviewText(payload.selector, 80),
          ...(blank ? { newTabBlocked: true, href: sanitizePreviewText(blank.href, 240) } : {}),
        },
      };
    }

    case "fill":
    case "type": {
      const target = resolveTarget(doc, refs, payload.selector);
      if (!target.ok) return target;
      const el = target.element;
      const elWin = elementWindow(el, win);
      if (isDisabledElement(el)) return { ok: false, error: "element is disabled" };
      const tag = el.tagName.toUpperCase();
      const masked = isPasswordInput(el);
      if (tag === "INPUT" && (el.getAttribute("type") || "text").toLowerCase() === "file") {
        return { ok: false, error: "file inputs cannot be filled automatically; ask the user to choose the file in the preview" };
      }
      focusElement(el);

      if (tag === "SELECT") {
        const select = el as HTMLSelectElement;
        const wanted = payload.text;
        const match = Array.from(select.options ?? []).find(
          (opt) => opt.value === wanted || (opt.textContent ?? "").trim() === wanted.trim(),
        );
        if (!match) return { ok: false, error: `no matching option for ${sanitizePreviewText(payload.selector, 80)}` };
        setControlValue(select, match.value, elWin);
        dispatchUiEvent(select, elWin, "input");
        dispatchUiEvent(select, elWin, "change");
        return { ok: true, data: { tag: "select", selector: sanitizePreviewText(payload.selector, 80), length: match.value.length, masked: false } };
      }

      if (tag === "INPUT") {
        const type = (el.getAttribute("type") || "text").toLowerCase();
        if (type === "checkbox" || type === "radio") {
          const lower = payload.text.trim().toLowerCase();
          if (payload.action === "fill" && (lower === "true" || lower === "false")) {
            (el as HTMLInputElement).checked = lower === "true";
            dispatchUiEvent(el, elWin, "input");
            dispatchUiEvent(el, elWin, "change");
            return { ok: true, data: { tag: `input:${type}`, selector: sanitizePreviewText(payload.selector, 80), checked: lower === "true", masked: false } };
          }
          return { ok: false, error: `use click to toggle input:${type}` };
        }
        if (payload.action === "type") {
          typeCharacters(el as HTMLInputElement, (el as HTMLInputElement).value ?? "", payload.text, elWin);
        } else {
          setControlValue(el, payload.text, elWin);
          dispatchUiEvent(el, elWin, "input", payload.text);
        }
        dispatchUiEvent(el, elWin, "change");
        return {
          ok: true,
          data: { tag: `input:${type}`, selector: sanitizePreviewText(payload.selector, 80), length: payload.text.length, masked },
        };
      }

      if (tag === "TEXTAREA") {
        if (payload.action === "type") {
          typeCharacters(el as HTMLTextAreaElement, (el as HTMLTextAreaElement).value ?? "", payload.text, elWin);
        } else {
          setControlValue(el, payload.text, elWin);
          dispatchUiEvent(el, elWin, "input", payload.text);
        }
        dispatchUiEvent(el, elWin, "change");
        return {
          ok: true,
          data: { tag: "textarea", selector: sanitizePreviewText(payload.selector, 80), length: payload.text.length, masked: false },
        };
      }

      const ce = (el.getAttribute("contenteditable") || "").toLowerCase();
      if (el.hasAttribute("contenteditable") && (ce === "" || ce === "true" || ce === "plaintext-only")) {
        const nextText = payload.action === "type" ? `${el.textContent ?? ""}${payload.text}` : payload.text;
        el.textContent = nextText;
        dispatchUiEvent(el, elWin, "input", payload.text);
        return {
          ok: true,
          data: { tag: tag.toLowerCase(), selector: sanitizePreviewText(payload.selector, 80), length: payload.text.length, masked: false },
        };
      }

      return { ok: false, error: `element <${tag.toLowerCase()}> is not editable` };
    }

    case "press": {
      if (isPreviewPasteChord(payload.key)) return { ok: false, error: PREVIEW_PASTE_CHORD_ERROR };
      let targetEl: Element | null = null;
      if (payload.selector) {
        const target = resolveTarget(doc, refs, payload.selector);
        if (!target.ok) return target;
        targetEl = target.element;
        focusElement(targetEl);
      } else {
        targetEl = doc.activeElement ?? doc.body ?? doc.documentElement;
      }
      if (!targetEl) return { ok: false, error: "no active target element for press" };

      const elWin = elementWindow(targetEl, win);
      const chord = parseKeyChord(payload.key);
      const normalizedKey = chord.key === "Space" ? " " : chord.key;
      const notCancelled = dispatchKeyEvent(targetEl, elWin, "keydown", chord);
      if (normalizedKey === "Enter" || normalizedKey.length === 1) {
        dispatchKeyEvent(targetEl, elWin, "keypress", chord);
      }
      dispatchKeyEvent(targetEl, elWin, "keyup", chord);

      const noMods = !chord.ctrlKey && !chord.metaKey && !chord.altKey;
      const targetTag = targetEl.tagName.toUpperCase();
      const targetRole = (targetEl.getAttribute("role") || "").toLowerCase();
      if (notCancelled && noMods && normalizedKey === "Enter") {
        if (targetTag === "INPUT") {
          const form = (targetEl as HTMLInputElement).form;
          if (form) {
            if (typeof form.requestSubmit === "function") form.requestSubmit();
            else form.submit?.();
          }
        } else if (
          targetTag === "BUTTON" ||
          (targetTag === "A" && targetEl.hasAttribute("href")) ||
          targetRole === "button" ||
          targetRole === "link"
        ) {
          if (typeof (targetEl as HTMLElement).click === "function") (targetEl as HTMLElement).click();
        }
      } else if (notCancelled && noMods && normalizedKey === " ") {
        const inputType = targetTag === "INPUT" ? (targetEl.getAttribute("type") || "text").toLowerCase() : "";
        if (
          targetTag === "BUTTON" ||
          targetRole === "button" ||
          inputType === "checkbox" ||
          inputType === "radio"
        ) {
          if (typeof (targetEl as HTMLElement).click === "function") (targetEl as HTMLElement).click();
        }
      }
      return { ok: true, data: { key: sanitizePreviewText(payload.key, 80) } };
    }

    case "scroll": {
      if (payload.selector && !payload.direction) {
        const target = resolveTarget(doc, refs, payload.selector);
        if (!target.ok) return target;
        scrollIntoViewInstant(target.element, "center");
        return {
          ok: true,
          data: {
            scrolledTarget: "element",
            selector: sanitizePreviewText(payload.selector, 80),
            ...readWindowScrollMetrics(doc, win),
          },
        };
      }
      if (payload.selector && payload.direction) {
        const target = resolveTarget(doc, refs, payload.selector);
        if (!target.ok) return target;
        const el = target.element as Element & {
          scrollLeft: number;
          scrollTop: number;
          scrollWidth: number;
          scrollHeight: number;
          clientWidth: number;
          clientHeight: number;
          scrollBy?: (dx: number, dy: number) => void;
          scrollTo?: ((options?: ScrollToOptions) => void) & ((x: number, y: number) => void);
        };
        const dir = payload.direction;
        const step = payload.amount ?? Math.max(100, Math.round(((dir === "left" || dir === "right" ? el.clientWidth : el.clientHeight) || 600) * 0.8));
        const maxX = Math.max(0, (el.scrollWidth ?? 0) - (el.clientWidth ?? 0));
        const maxY = Math.max(0, (el.scrollHeight ?? 0) - (el.clientHeight ?? 0));
        let nextX = el.scrollLeft ?? 0;
        let nextY = el.scrollTop ?? 0;
        if (dir === "top") nextY = 0;
        else if (dir === "bottom") nextY = maxY;
        else if (dir === "up") nextY = Math.max(0, nextY - step);
        else if (dir === "down") nextY = Math.min(maxY, nextY + step);
        else if (dir === "left") nextX = Math.max(0, nextX - step);
        else if (dir === "right") nextX = Math.min(maxX, nextX + step);
        if (typeof el.scrollTo === "function") {
          if (el.scrollTo.length <= 1) el.scrollTo({ left: nextX, top: nextY, behavior: "instant" });
          else el.scrollTo(nextX, nextY);
        } else {
          el.scrollLeft = nextX;
          el.scrollTop = nextY;
        }
        return {
          ok: true,
          data: {
            scrolledTarget: "container",
            selector: sanitizePreviewText(payload.selector, 80),
            direction: dir,
            ...readElementScrollMetrics(el),
          },
        };
      }
      if (!payload.direction) {
        return { ok: false, error: "scroll requires direction or selector" };
      }
      const dir = payload.direction;
      const before = readWindowScrollMetrics(doc, win);
      const horizontal = dir === "left" || dir === "right";
      const step = payload.amount ?? Math.max(100, Math.round((horizontal ? before.viewportWidth || 1000 : before.viewportHeight || 720) * 0.8));
      const scroller = (doc.scrollingElement ?? doc.documentElement ?? doc.body) as {
        scrollLeft?: number;
        scrollTop?: number;
      } | null;
      let nextX = before.scrollX;
      let nextY = before.scrollY;
      if (dir === "top") nextY = 0;
      else if (dir === "bottom") nextY = before.maxScrollY;
      else if (dir === "up") nextY = Math.max(0, before.scrollY - step);
      else if (dir === "down") nextY = Math.min(before.maxScrollY, before.scrollY + step);
      else if (dir === "left") nextX = Math.max(0, before.scrollX - step);
      else if (dir === "right") nextX = Math.min(before.maxScrollX, before.scrollX + step);

      if (typeof win.scrollTo === "function") {
        if (win.scrollTo.length <= 1) win.scrollTo({ left: nextX, top: nextY, behavior: "instant" });
        else win.scrollTo(nextX, nextY);
      } else {
        (win as { scrollX?: number }).scrollX = nextX;
        (win as { scrollY?: number }).scrollY = nextY;
        if (scroller) {
          scroller.scrollLeft = nextX;
          scroller.scrollTop = nextY;
        }
      }
      return {
        ok: true,
        data: {
          scrolledTarget: "window",
          direction: dir,
          ...readWindowScrollMetrics(doc, win),
        },
      };
    }

    case "hover": {
      const target = resolveTarget(doc, refs, payload.selector);
      if (!target.ok) return target;
      const el = target.element;
      const elWin = elementWindow(el, win);
      if (isHiddenElement(el, elWin)) {
        return { ok: false, error: "Selected element is hidden and cannot be hovered" };
      }
      scrollIntoViewInstant(el, "nearest");
      const rect = topViewportRect(el, win);
      if (rect.width < 1 || rect.height < 1) {
        return { ok: false, error: "Selected element is not visible in the preview viewport" };
      }
      const x = Math.round(rect.x + rect.width / 2);
      const y = Math.round(rect.y + rect.height / 2);
      dispatchHoverEvents(el, elWin, x, y);
      return {
        ok: true,
        data: {
          tag: el.tagName.toLowerCase(),
          text: elementText(el, 80),
          selector: sanitizePreviewText(payload.selector, 80),
          x,
          y,
        },
      };
    }

    case "rect": {
      const target = resolveTarget(doc, refs, payload.selector);
      if (!target.ok) return target;
      const el = target.element;
      const elWin = elementWindow(el, win);
      if (isHiddenElement(el, elWin)) {
        return { ok: false, error: "Selected element is not visible in the preview viewport" };
      }
      scrollIntoViewInstant(el, "center");
      const rect = topViewportRect(el, win);
      if (rect.width < 1 || rect.height < 1) {
        return { ok: false, error: "Selected element is not visible in the preview viewport" };
      }
      return {
        ok: true,
        data: {
          rect: {
            x: Math.round(rect.x),
            y: Math.round(rect.y),
            width: Math.round(rect.width),
            height: Math.round(rect.height),
          },
        },
      };
    }

    case "wait": {
      if (payload.ms !== undefined) {
        await new Promise<void>((resolve) => setTimeout(resolve, payload.ms));
        return { ok: true, data: { waitedMs: payload.ms } };
      }
      const timeout = typeof payload.timeoutMs === "number" && Number.isFinite(payload.timeoutMs)
        ? Math.min(PREVIEW_WAIT_MAX_MS, Math.max(100, Math.round(payload.timeoutMs)))
        : PREVIEW_WAIT_DEFAULT_MS;
      const checkCondition = (): PreviewDomActionResult | null => {
        if (payload.selector !== undefined) {
          const found = resolveTarget(doc, refs, payload.selector);
          if (found.ok && !isHiddenElement(found.element, elementWindow(found.element, win))) {
            return { ok: true, data: { selector: sanitizePreviewText(payload.selector, 80) } };
          }
        } else if (payload.text !== undefined) {
          const body = doc.body as ({ innerText?: unknown; textContent?: string | null } | null);
          const bodyText = body && typeof body.innerText === "string"
            ? body.innerText
            : body?.textContent ?? "";
          if (bodyText.includes(payload.text) || (doc.body && collectExtraVisibleText(doc.body).includes(payload.text))) {
            return { ok: true, data: { text: sanitizePreviewText(payload.text, 80) } };
          }
        }
        return null;
      };

      const immediate = checkCondition();
      if (immediate) return immediate;

      const ObserverCtor = (win as unknown as { MutationObserver?: typeof MutationObserver }).MutationObserver
        ?? (typeof MutationObserver === "function" ? MutationObserver : undefined);
      if (typeof ObserverCtor === "function" && doc.documentElement) {
        return await new Promise<PreviewDomActionResult>((resolve) => {
          let debounceTimer: ReturnType<typeof setTimeout> | null = null;
          let fallbackTimer: ReturnType<typeof setTimeout> | null = null;
          let deadlineTimer: ReturnType<typeof setTimeout> | null = null;
          let observer: MutationObserver | null = null;
          const finish = (result: PreviewDomActionResult): void => {
            observer?.disconnect();
            if (debounceTimer) clearTimeout(debounceTimer);
            if (fallbackTimer) clearTimeout(fallbackTimer);
            if (deadlineTimer) clearTimeout(deadlineTimer);
            resolve(result);
          };
          const probe = (): void => {
            const matched = checkCondition();
            if (matched) finish(matched);
          };
          observer = new ObserverCtor(() => {
            if (debounceTimer) return;
            debounceTimer = setTimeout(() => {
              debounceTimer = null;
              probe();
            }, 16);
          });
          observer.observe(doc.documentElement, {
            childList: true,
            subtree: true,
            characterData: true,
            attributes: true,
          });
          fallbackTimer = setInterval(probe, 250);
          deadlineTimer = setTimeout(() => {
            finish(checkCondition() ?? { ok: false, error: "timed out waiting for condition in preview" });
          }, timeout);
        });
      }

      const deadline = Date.now() + timeout;
      while (Date.now() <= deadline) {
        const matched = checkCondition();
        if (matched) return matched;
        await new Promise<void>((resolve) => setTimeout(resolve, PREVIEW_WAIT_POLL_MS));
      }
      return { ok: false, error: "timed out waiting for condition in preview" };
    }

    case "get": {
      if (payload.property === "title") {
        return {
          ok: true,
          data: { property: "title", value: sanitizePreviewText(doc.title ?? "", 240) },
        };
      }
      if (payload.property === "url") {
        return {
          ok: true,
          data: { property: "url", value: sanitizePreviewText(win.location?.href ?? "", 512) },
        };
      }
      const target = resolveTarget(doc, refs, payload.selector ?? "");
      if (!target.ok) return target;
      const el = target.element;
      if (payload.property === "value") {
        if (isPasswordInput(el)) {
          return { ok: true, data: { property: "value", value: "[redacted]", masked: true } };
        }
        const rawVal = typeof (el as HTMLInputElement).value === "string" ? (el as HTMLInputElement).value : "";
        return { ok: true, data: { property: "value", value: truncateUtf8Bytes(rawVal, PREVIEW_GET_MAX_BYTES) } };
      }
      if (payload.property === "html") {
        if (isPasswordInput(el)) {
          return { ok: true, data: { property: "html", value: "[redacted]", masked: true } };
        }
        let html = "";
        if (typeof el.cloneNode === "function") {
          const clone = el.cloneNode(true) as Element;
          if (typeof clone.querySelectorAll === "function") {
            for (const pw of Array.from(clone.querySelectorAll('input[type="password" i], input[type="password"]'))) {
              if (pw.hasAttribute("value")) pw.setAttribute("value", "[redacted]");
            }
          }
          html = (clone as HTMLElement).outerHTML ?? "";
        } else {
          html = (el as HTMLElement).outerHTML ?? "";
        }
        return { ok: true, data: { property: "html", value: truncateUtf8Bytes(html, PREVIEW_GET_MAX_BYTES) } };
      }
      const textEl = el as { innerText?: unknown; textContent?: string | null };
      const text = typeof textEl.innerText === "string" ? textEl.innerText : textEl.textContent ?? "";
      return { ok: true, data: { property: "text", value: truncateUtf8Bytes(text, PREVIEW_GET_MAX_BYTES) } };
    }
  }
}
