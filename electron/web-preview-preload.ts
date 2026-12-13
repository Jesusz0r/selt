/**
 * Isolated preload for localhost preview pages.
 *
 * It exposes nothing to the page (no contextBridge) and imports only
 * ipcRenderer. The element inspector lives entirely in this script: a closed
 * shadow root paints the highlight, capture-phase listeners pick the element,
 * and the result crosses to main as plain JSON on a one-way channel.
 */
import { ipcRenderer } from "electron";
import { PreviewDomRefStore, runPreviewDomAction, type PreviewDomActionPayload } from "./web-preview-dom.js";

const refStore = new PreviewDomRefStore();

const HIGHLIGHT_STYLE = {
  position: "fixed",
  pointerEvents: "none",
  border: "2px solid #7aa2f7",
  background: "rgba(122, 162, 247, 0.14)",
  zIndex: "2147483647",
  boxSizing: "border-box",
  display: "none",
  left: "0",
  top: "0",
  width: "0",
  height: "0",
} as const;

let inspecting = false;
let highlightHost: HTMLDivElement | null = null;
let highlightBox: HTMLDivElement | null = null;
let dragging = false;
let dragMoved = false;
let dragStart: { x: number; y: number } | null = null;
let dragTarget: Element | null = null;
let hoverRaf = 0;
let pendingMove: { clientX: number; clientY: number; buttons: number; target: EventTarget | null } | null = null;
let lastHoveredEl: Element | null = null;
let lastHoverScrollX = 0;
let lastHoverScrollY = 0;

/** Prefer the platform escaper; fall back to CSS identifier escaping. */
function escapeIdentifier(value: string): string {
  const escape = (globalThis as { CSS?: { escape?: (raw: string) => string } }).CSS?.escape;
  if (typeof escape === "function") return escape(value);
  return value.replace(/[^a-zA-Z0-9_-]/g, (ch) => `\\${ch}`);
}

function uniqueId(element: Element): string | null {
  const id = element.getAttribute("id");
  if (!id) return null;
  try {
    return document.querySelectorAll(`#${escapeIdentifier(id)}`).length === 1 ? id : null;
  } catch {
    return null;
  }
}

/** Minimal selector: unique #id, else tag.classes / nth-of-type up to 5 levels. */
function computeSelector(element: Element): string {
  const parts: string[] = [];
  let node: Element | null = element;
  for (let depth = 0; node && depth < 5; depth += 1) {
    const current: Element = node;
    const id = uniqueId(current);
    if (id) {
      parts.unshift(`#${escapeIdentifier(id)}`);
      break;
    }
    let part = current.tagName.toLowerCase();
    for (const name of Array.from(current.classList).slice(0, 3)) {
      part += `.${escapeIdentifier(name)}`;
    }
    const parent = current.parentElement;
    if (parent) {
      const sameTag = Array.from(parent.children).filter((child) => child.tagName === current.tagName);
      if (sameTag.length > 1) part += `:nth-of-type(${sameTag.indexOf(current) + 1})`;
    }
    parts.unshift(part);
    node = parent;
  }
  return parts.join(" > ");
}

function elementFromTarget(target: EventTarget | null): Element | null {
  if (!(target instanceof Element)) return null;
  if (highlightHost && (target === highlightHost || highlightHost.contains(target))) return null;
  return target;
}

function installClickSwallow(): void {
  const swallow = (e: MouseEvent): void => {
    e.preventDefault();
    e.stopPropagation();
    e.stopImmediatePropagation();
    cleanup();
  };
  const cleanup = (): void => {
    document.removeEventListener("click", swallow, true);
    clearTimeout(timer);
  };
  document.addEventListener("click", swallow, true);
  const timer = setTimeout(cleanup, 120);
}

function resetDrag(): void {
  dragging = false;
  dragMoved = false;
  dragStart = null;
  dragTarget = null;
  lastHoveredEl = null;
}

function flushMouseMove(): void {
  hoverRaf = 0;
  const move = pendingMove;
  pendingMove = null;
  if (!move || !inspecting || !highlightBox) return;
  if (dragging && (move.buttons & 1) === 0) {
    resetDrag();
  }
  if (dragging && dragStart) {
    const dx = move.clientX - dragStart.x;
    const dy = move.clientY - dragStart.y;
    const x = Math.min(dragStart.x, move.clientX);
    const y = Math.min(dragStart.y, move.clientY);
    const width = Math.abs(dx);
    const height = Math.abs(dy);
    if (!dragMoved && Math.hypot(dx, dy) >= 10) dragMoved = true;
    if (dragMoved) {
      lastHoveredEl = null;
      const style = highlightBox.style;
      style.display = "block";
      style.border = "2px dashed #7aa2f7";
      style.left = `${x}px`;
      style.top = `${y}px`;
      style.width = `${width}px`;
      style.height = `${height}px`;
      return;
    }
  }
  const element = elementFromTarget(move.target);
  if (!element) return;
  const sx = window.scrollX;
  const sy = window.scrollY;
  if (element === lastHoveredEl && sx === lastHoverScrollX && sy === lastHoverScrollY) return;
  lastHoveredEl = element;
  lastHoverScrollX = sx;
  lastHoverScrollY = sy;
  const rect = element.getBoundingClientRect();
  const style = highlightBox.style;
  style.display = "block";
  style.border = "2px solid #7aa2f7";
  style.left = `${rect.x}px`;
  style.top = `${rect.y}px`;
  style.width = `${rect.width}px`;
  style.height = `${rect.height}px`;
}

function onBlur(): void {
  if (!inspecting || !dragging) return;
  resetDrag();
  if (highlightBox) highlightBox.style.display = "none";
}

function onDragStart(event: DragEvent): void {
  if (!inspecting) return;
  event.preventDefault();
  event.stopPropagation();
}

function onMouseDown(event: MouseEvent): void {
  if (!inspecting || event.button !== 0) return;
  event.preventDefault();
  event.stopPropagation();
  event.stopImmediatePropagation();
  dragging = true;
  dragMoved = false;
  dragStart = { x: event.clientX, y: event.clientY };
  dragTarget = elementFromTarget(event.target);
  lastHoveredEl = null;
}

function onMouseMove(event: MouseEvent): void {
  if (!inspecting || !highlightBox) return;
  pendingMove = {
    clientX: event.clientX,
    clientY: event.clientY,
    buttons: event.buttons,
    target: event.target,
  };
  if (typeof requestAnimationFrame === "function") {
    if (!hoverRaf) hoverRaf = requestAnimationFrame(flushMouseMove);
  } else {
    flushMouseMove();
  }
}

function onMouseUp(event: MouseEvent): void {
  if (!inspecting || !dragging || event.button !== 0) return;
  event.preventDefault();
  event.stopPropagation();
  event.stopImmediatePropagation();
  const start = dragStart;
  const target = dragTarget;
  const moved = dragMoved;
  const x = start ? Math.min(start.x, event.clientX) : event.clientX;
  const y = start ? Math.min(start.y, event.clientY) : event.clientY;
  const width = start ? Math.abs(event.clientX - start.x) : 0;
  const height = start ? Math.abs(event.clientY - start.y) : 0;

  installClickSwallow();

  if (moved && width >= 8 && height >= 8) {
    stopInspect();
    const pointed = document.elementFromPoint(x + width / 2, y + height / 2);
    const contextEl = pointed instanceof Element ? pointed : target;
    const payload = {
      kind: "region" as const,
      selector: contextEl ? computeSelector(contextEl) : "body",
      tag: "region",
      text: contextEl ? (contextEl instanceof HTMLElement ? contextEl.innerText : contextEl.textContent ?? "").slice(0, 300) : "",
      rect: { x, y, width, height },
    };
    ipcRenderer.send("preview-view:picked", payload);
    return;
  }

  const element = elementFromTarget(event.target) ?? target;
  if (!element) {
    resetDrag();
    return;
  }
  const rect = element.getBoundingClientRect();
  const payload = {
    kind: "element" as const,
    selector: computeSelector(element),
    tag: element.tagName.toLowerCase(),
    text: (element instanceof HTMLElement ? element.innerText : element.textContent ?? "").slice(0, 300),
    rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
  };
  stopInspect();
  ipcRenderer.send("preview-view:picked", payload);
}

function onClick(event: MouseEvent): void {
  if (!inspecting) return;
  event.preventDefault();
  event.stopPropagation();
  event.stopImmediatePropagation();
  const element = elementFromTarget(event.target);
  if (!element) return;
  const rect = element.getBoundingClientRect();
  const payload = {
    kind: "element" as const,
    selector: computeSelector(element),
    tag: element.tagName.toLowerCase(),
    text: (element instanceof HTMLElement ? element.innerText : element.textContent ?? "").slice(0, 300),
    rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
  };
  stopInspect();
  ipcRenderer.send("preview-view:picked", payload);
}

function onKeyDown(event: KeyboardEvent): void {
  if (!inspecting || event.key !== "Escape") return;
  event.preventDefault();
  event.stopPropagation();
  event.stopImmediatePropagation();
  stopInspect();
  ipcRenderer.send("preview-view:cancel-inspect");
}

function startInspect(): void {
  if (inspecting) return;
  inspecting = true;
  highlightHost = document.createElement("div");
  highlightHost.setAttribute("data-selt-inspector", "1");
  const shadow = highlightHost.attachShadow({ mode: "closed" });
  highlightBox = document.createElement("div");
  Object.assign(highlightBox.style, HIGHLIGHT_STYLE);
  shadow.append(highlightBox);
  document.documentElement.append(highlightHost);
  document.addEventListener("mousedown", onMouseDown, true);
  document.addEventListener("mousemove", onMouseMove, true);
  window.addEventListener("mouseup", onMouseUp, true);
  window.addEventListener("blur", onBlur);
  document.addEventListener("dragstart", onDragStart, true);
  document.addEventListener("click", onClick, true);
  document.addEventListener("keydown", onKeyDown, true);
}

function stopInspect(): void {
  if (!inspecting) return;
  inspecting = false;
  if (hoverRaf && typeof cancelAnimationFrame === "function") {
    cancelAnimationFrame(hoverRaf);
  }
  hoverRaf = 0;
  pendingMove = null;
  resetDrag();
  document.removeEventListener("mousedown", onMouseDown, true);
  document.removeEventListener("mousemove", onMouseMove, true);
  window.removeEventListener("mouseup", onMouseUp, true);
  window.removeEventListener("blur", onBlur);
  document.removeEventListener("dragstart", onDragStart, true);
  document.removeEventListener("click", onClick, true);
  document.removeEventListener("keydown", onKeyDown, true);
  highlightHost?.remove();
  highlightHost = null;
  highlightBox = null;
}

ipcRenderer.on("preview-view:set-inspect", (_event, enabled: unknown) => {
  if (enabled === true) startInspect();
  else stopInspect();
});

ipcRenderer.on("preview-view:action", (_event, raw: unknown) => {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return;
  const rec = raw as { requestId?: unknown } & PreviewDomActionPayload;
  if (typeof rec.requestId !== "string" || !rec.requestId) return;
  const requestId = rec.requestId;
  void runPreviewDomAction(document, window, refStore, rec)
    .then((result) => {
      ipcRenderer.send("preview-view:action-result", { requestId, ...result });
    })
    .catch((err: unknown) => {
      ipcRenderer.send("preview-view:action-result", {
        requestId,
        ok: false,
        error: err instanceof Error ? err.message : String(err),
      });
    });
});
