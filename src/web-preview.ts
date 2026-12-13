/**
 * Web Preview tab surface.
 *
 * Owns only DOM and measurement: the URL toolbar, desktop/mobile presets, the
 * inspector toggle, the staged-element bar, and the host rectangle whose
 * measured bounds position the native WebContentsView. Every action leaves
 * through a callback; main owns the preview lifecycle and the native view.
 */
import type {
  WebPreviewBounds,
  WebPreviewPickedElement,
  WebPreviewSendResult,
  WebPreviewState,
  WebPreviewViewport,
} from "../shared/types";
import { normalizePreviewUrl } from "../shared/web-preview";
import { toast } from "./components/modals";

export interface WebPreviewPaneCallbacks {
  onNavigate(previewId: string, url: string): void;
  onReload(previewId: string): void;
  onHistory(previewId: string, direction: "back" | "forward"): void;
  onSetViewport(previewId: string, viewport: WebPreviewViewport): void;
  onSetInspect(previewId: string, enabled: boolean): void;
  onToggleDevTools(previewId: string): void;
  onOpenExternal(url: string): void;
  onClearErrors(previewId: string): void;
  onSendErrors(previewId: string, note: string): Promise<WebPreviewSendResult>;
  onClearSession(previewId: string): Promise<void> | void;
  onSetPersistent(previewId: string, persistent: boolean): Promise<void> | void;
  onResolveHandoff(previewId: string, decision: "continue" | "cancel"): Promise<void> | void;
  onSetBounds(previewId: string, bounds: WebPreviewBounds): void;
  onSendSelection(previewId: string, note: string, includeErrors: boolean): Promise<WebPreviewSendResult>;
}

const INVISIBLE_BOUNDS: WebPreviewBounds = { x: 0, y: 0, width: 0, height: 0, visible: false };
const visiblePreviewPanes = new Set<WebPreviewPane>();
const SVG_NS = "http://www.w3.org/2000/svg";

const ICONS = {
  back: ["M19 12H5", "m11 18-6-6 6-6"],
  forward: ["M5 12h14", "m13 6 6 6-6 6"],
  reload: ["M21 12a9 9 0 1 1-2.64-6.36", "M21 3v6h-6"],
  lock: ["M7 11V7a5 5 0 0 1 10 0v4", "M5 11h14a2 2 0 0 1 2 2v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-6a2 2 0 0 1 2-2z"],
  local: ["M12 21a9 9 0 1 0 0-18 9 9 0 0 0 0 18z", "M3.6 9h16.8", "M3.6 15h16.8", "M12 3a14 14 0 0 1 0 18", "M12 3a14 14 0 0 0 0 18"],
  desktop: ["M3 5h18a1 1 0 0 1 1 1v10a1 1 0 0 1-1 1H3a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1z", "M8 21h8", "M12 17v4"],
  tablet: ["M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2z", "M12 17h.01"],
  mobile: ["M7 2h10a2 2 0 0 1 2 2v16a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2z", "M12 18h.01"],
  inspect: ["M10 4H6a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h4", "M14 4h4a2 2 0 0 1 2 2v4", "m14 14 6 2.5-2.5 1-1 2.5L14 14z"],
  devtools: ["m8 9-4 3 4 3", "m16 9 4 3-4 3", "M13.5 7 10.5 17"],
  keep: ["M12 17v5", "M9 10.76a2 2 0 0 1-1.11 1.79l-1.78.9A2 2 0 0 0 5 15.24V16h14v-.76a2 2 0 0 0-1.11-1.79l-1.78-.9A2 2 0 0 1 15 10.76V7a1 1 0 0 1 1-1 2 2 0 0 0 0-4H8a2 2 0 0 0 0 4 1 1 0 0 1 1 1z"],
  clear: ["M3 6h18", "M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2", "M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6", "M10 11v6", "M14 11v6"],
  external: ["M14 4h6v6", "M10 14 20 4", "M19 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V7a2 2 0 0 1 2-2h6"],
} as const;

function svgIcon(paths: readonly string[], className = "ui-icon"): SVGSVGElement {
  const svg = document.createElementNS(SVG_NS, "svg") as SVGSVGElement;
  svg.setAttribute("class", className);
  svg.classList?.add(...className.split(/\s+/).filter(Boolean));
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("focusable", "false");
  for (const d of paths) {
    const path = document.createElementNS(SVG_NS, "path");
    path.setAttribute("d", d);
    svg.appendChild(path);
  }
  return svg;
}

function iconButton(action: string, label: string, paths: readonly string[], extraClass = ""): HTMLButtonElement {
  const btn = element("button", extraClass ? `web-preview-btn icon-btn ${extraClass}` : "web-preview-btn icon-btn");
  btn.type = "button";
  btn.title = label;
  btn.setAttribute("aria-label", label);
  btn.setAttribute("data-preview-action", action);
  btn.appendChild(svgIcon(paths));
  return btn;
}

function isSecurePreviewUrl(rawUrl: string): boolean {
  try {
    return new URL(rawUrl).protocol === "https:";
  } catch {
    return false;
  }
}

function syncBodyWebPreviewActive(): void {
  document.body?.classList?.toggle("web-preview-active", visiblePreviewPanes.size > 0);
}

function element<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  className: string,
  text?: string,
): HTMLElementTagNameMap[K] {
  const node = document.createElement(tag);
  node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

function tabLabel(url: string): string {
  try {
    return new URL(url).host || "web preview";
  } catch {
    return "web preview";
  }
}

function nextViewportPreset(current: WebPreviewViewport): WebPreviewViewport {
  if (current === "desktop") return "tablet";
  if (current === "tablet") return "mobile";
  return "desktop";
}

export class WebPreviewPane {
  readonly element: HTMLElement;
  private readonly callbacks: WebPreviewPaneCallbacks;
  private readonly toolbar: HTMLElement;
  private readonly backButton: HTMLButtonElement;
  private readonly forwardButton: HTMLButtonElement;
  private readonly urlForm: HTMLFormElement;
  private readonly siteIcon: HTMLSpanElement;
  private readonly urlInput: HTMLInputElement;
  private readonly reloadButton: HTMLButtonElement;
  private readonly viewportButton: HTMLButtonElement;
  private readonly viewportTag: HTMLSpanElement;
  private readonly inspectButton: HTMLButtonElement;
  private readonly devToolsButton: HTMLButtonElement;
  private readonly keepButton: HTMLButtonElement;
  private readonly clearSessionButton: HTMLButtonElement;
  private readonly externalButton: HTMLButtonElement;
  private readonly errorsButton: HTMLButtonElement;
  private lastViewportIcon: WebPreviewViewport = "desktop";
  private lastSecureUrl: boolean | null = null;
  private readonly handoffBar: HTMLElement;
  private readonly handoffText: HTMLElement;
  private readonly handoffContinueButton: HTMLButtonElement;
  private readonly handoffCancelButton: HTMLButtonElement;
  private readonly errorsPanel: HTMLElement;
  private readonly errorsList: HTMLUListElement;
  private readonly errorsNoteInput: HTMLInputElement;
  private readonly sendErrorsButton: HTMLButtonElement;
  private readonly clearErrorsButton: HTMLButtonElement;
  private readonly pickedBar: HTMLElement;
  private readonly pickedSummary: HTMLElement;
  private readonly noteInput: HTMLInputElement;
  private readonly includeErrorsLabel: HTMLLabelElement;
  private readonly includeErrorsCheckbox: HTMLInputElement;
  private readonly includeErrorsText: HTMLSpanElement;
  private readonly sendButton: HTMLButtonElement;
  private readonly stage: HTMLElement;
  private readonly host: HTMLElement;
  private observer: ResizeObserver | null = null;
  private state: WebPreviewState | null = null;
  private picked: WebPreviewPickedElement | null = null;
  private viewport: WebPreviewViewport = "desktop";
  private errorsOpen = false;
  private sendingErrors = false;
  private clearingSession = false;
  private togglingPersistent = false;
  private resolvingHandoff = false;
  private lastErrorsLayoutKey = "";
  private lastErrorsContentKey = "";
  private suspended = false;
  private hidden = true;
  private sending = false;
  private disposed = false;
  private boundsRaf = 0;
  private boundsTimer: ReturnType<typeof setTimeout> | null = null;
  private lastReported = "";

  constructor(callbacks: WebPreviewPaneCallbacks) {
    this.callbacks = callbacks;
    this.element = element("div", "web-preview-pane");
    this.element.hidden = true;

    this.toolbar = element("div", "web-preview-toolbar");

    const navGroup = element("div", "web-preview-nav");
    this.backButton = iconButton("back", "Back", ICONS.back);
    this.backButton.disabled = true;
    this.forwardButton = iconButton("forward", "Forward", ICONS.forward);
    this.forwardButton.disabled = true;
    this.reloadButton = iconButton("reload", "Reload the preview", ICONS.reload);
    navGroup.append(this.backButton, this.forwardButton, this.reloadButton);

    this.urlForm = document.createElement("form");
    this.urlForm.className = "web-preview-url-form";
    this.siteIcon = element("span", "web-preview-site-icon");
    this.siteIcon.setAttribute("aria-hidden", "true");
    this.siteIcon.appendChild(svgIcon(ICONS.local));
    this.lastSecureUrl = false;

    this.urlInput = element("input", "web-preview-url");
    this.urlInput.type = "text";
    this.urlInput.placeholder = "http://localhost:3000 or https://...";
    this.urlInput.setAttribute("aria-label", "Preview URL");
    this.urlInput.autocomplete = "off";
    this.urlInput.spellcheck = false;

    this.errorsButton = element("button", "web-preview-errors");
    this.errorsButton.type = "button";
    this.errorsButton.hidden = true;
    this.errorsButton.title = "Show console & network errors";
    this.errorsButton.setAttribute("aria-expanded", "false");

    this.externalButton = iconButton("external", "Open current URL in system browser", ICONS.external, "web-preview-omnibox-btn");
    this.urlForm.append(this.siteIcon, this.urlInput, this.errorsButton, this.externalButton);

    const actionsGroup = element("div", "web-preview-actions");
    this.inspectButton = iconButton("inspect", "Pick an element (click) or capture an area (drag)", ICONS.inspect);
    this.inspectButton.setAttribute("aria-pressed", "false");

    this.viewportButton = iconButton("viewport", "Viewport: Desktop — click for Tablet 768px", ICONS.desktop, "viewport-btn");
    this.viewportButton.setAttribute("aria-pressed", "false");
    this.viewportTag = element("span", "web-preview-viewport-tag");
    this.viewportTag.hidden = true;
    this.viewportButton.appendChild(this.viewportTag);

    const divider = element("span", "web-preview-divider");
    divider.setAttribute("aria-hidden", "true");

    this.devToolsButton = iconButton("devtools", "Toggle Chromium DevTools for this preview", ICONS.devtools);
    this.devToolsButton.setAttribute("aria-pressed", "false");

    this.keepButton = iconButton("keep", "Keep cookies & login across restarts for this project", ICONS.keep);
    this.keepButton.setAttribute("aria-pressed", "false");

    this.clearSessionButton = iconButton("clear", "Clear cookies, cache & storage for this project's preview and reload", ICONS.clear);

    actionsGroup.append(
      this.inspectButton,
      this.viewportButton,
      divider,
      this.devToolsButton,
      this.keepButton,
      this.clearSessionButton,
    );

    const loadingBar = element("div", "web-preview-loading-bar");
    loadingBar.setAttribute("aria-hidden", "true");
    this.toolbar.append(navGroup, this.urlForm, actionsGroup, loadingBar);

    this.handoffBar = element("div", "web-preview-handoff");
    this.handoffBar.hidden = true;
    this.handoffText = element("span", "web-preview-handoff-text");
    this.handoffContinueButton = element("button", "web-preview-btn primary", "Continue");
    this.handoffContinueButton.type = "button";
    this.handoffCancelButton = element("button", "web-preview-btn", "Cancel");
    this.handoffCancelButton.type = "button";
    this.handoffBar.append(this.handoffText, this.handoffContinueButton, this.handoffCancelButton);

    this.errorsPanel = element("div", "web-preview-errors-panel");
    this.errorsPanel.hidden = true;
    const errorsHeader = element("div", "web-preview-errors-header");
    const errorsTitle = element("span", "web-preview-errors-title", "Console & network errors");
    this.errorsNoteInput = element("input", "web-preview-note");
    this.errorsNoteInput.type = "text";
    this.errorsNoteInput.placeholder = "Optional instruction for the agent...";
    this.errorsNoteInput.setAttribute("aria-label", "Optional instruction for errors");
    this.sendErrorsButton = element("button", "web-preview-btn primary", "Send to terminal");
    this.sendErrorsButton.type = "button";
    this.clearErrorsButton = element("button", "web-preview-btn", "Clear");
    this.clearErrorsButton.type = "button";
    const closeErrorsButton = element("button", "web-preview-btn icon-btn", "×");
    closeErrorsButton.type = "button";
    closeErrorsButton.title = "Hide errors";
    closeErrorsButton.setAttribute("aria-label", "Hide errors");
    errorsHeader.append(
      errorsTitle,
      this.errorsNoteInput,
      this.sendErrorsButton,
      this.clearErrorsButton,
      closeErrorsButton,
    );
    this.errorsList = document.createElement("ul");
    this.errorsList.className = "web-preview-errors-list";
    this.errorsPanel.append(errorsHeader, this.errorsList);

    this.pickedBar = element("div", "web-preview-picked");
    this.pickedBar.hidden = true;
    this.pickedSummary = element("div", "web-preview-picked-summary");
    this.noteInput = element("input", "web-preview-note");
    this.noteInput.type = "text";
    this.noteInput.placeholder = "Optional instruction for the agent...";
    this.noteInput.setAttribute("aria-label", "Optional instruction for the agent");
    this.includeErrorsLabel = document.createElement("label");
    this.includeErrorsLabel.className = "web-preview-include-errors";
    this.includeErrorsLabel.hidden = true;
    this.includeErrorsCheckbox = document.createElement("input");
    this.includeErrorsCheckbox.type = "checkbox";
    this.includeErrorsCheckbox.checked = true;
    this.includeErrorsText = document.createElement("span");
    this.includeErrorsText.textContent = "Include errors";
    this.includeErrorsLabel.append(this.includeErrorsCheckbox, this.includeErrorsText);
    this.sendButton = element("button", "web-preview-btn primary", "Send to terminal");
    this.sendButton.type = "button";
    const dismissButton = element("button", "web-preview-btn", "Dismiss");
    dismissButton.type = "button";
    this.pickedBar.append(this.pickedSummary, this.noteInput, this.includeErrorsLabel, this.sendButton, dismissButton);

    this.stage = element("div", "web-preview-stage");
    this.host = element("div", "web-preview-host");
    this.stage.append(this.host);

    this.element.append(this.toolbar, this.handoffBar, this.errorsPanel, this.pickedBar, this.stage);

    this.backButton.addEventListener("click", () => {
      if (this.state) this.callbacks.onHistory(this.state.previewId, "back");
    });
    this.forwardButton.addEventListener("click", () => {
      if (this.state) this.callbacks.onHistory(this.state.previewId, "forward");
    });
    let selectOnMouseUp = false;
    this.urlInput.addEventListener("mousedown", () => {
      selectOnMouseUp = document.activeElement !== this.urlInput;
    });
    this.urlInput.addEventListener("focus", () => {
      this.urlInput.select?.();
    });
    this.urlInput.addEventListener("mouseup", (event) => {
      if (!selectOnMouseUp) return;
      selectOnMouseUp = false;
      event.preventDefault();
    });
    this.urlInput.addEventListener("input", () => {
      selectOnMouseUp = false;
    });
    this.urlInput.addEventListener("blur", () => {
      selectOnMouseUp = false;
    });
    this.urlInput.addEventListener("keydown", (event) => {
      if (event.key === "Escape") {
        event.preventDefault();
        selectOnMouseUp = false;
        this.urlInput.value = this.state?.url ?? "";
        this.urlInput.blur?.();
      }
    });
    this.urlForm.addEventListener("submit", (event) => {
      event.preventDefault();
      const normalized = normalizePreviewUrl(this.urlInput.value);
      if (!normalized.ok) {
        toast(normalized.error, "warning");
        return;
      }
      if (!this.state) return;
      this.urlInput.value = normalized.url;
      this.urlInput.blur?.();
      this.callbacks.onNavigate(this.state.previewId, normalized.url);
    });
    this.reloadButton.addEventListener("click", () => {
      if (this.state) this.callbacks.onReload(this.state.previewId);
    });
    this.viewportButton.addEventListener("click", () => {
      const next = nextViewportPreset(this.viewport);
      this.applyViewportUi(next);
      this.syncBounds();
      if (this.state) this.callbacks.onSetViewport(this.state.previewId, next);
    });
    this.inspectButton.addEventListener("click", () => {
      if (!this.state) return;
      this.callbacks.onSetInspect(this.state.previewId, !this.state.inspecting);
    });
    this.devToolsButton.addEventListener("click", () => {
      if (this.state) this.callbacks.onToggleDevTools(this.state.previewId);
    });
    this.keepButton.addEventListener("click", () => void this.togglePersistent());
    this.clearSessionButton.addEventListener("click", () => void this.clearSession());
    this.handoffContinueButton.addEventListener("click", () => void this.resolveHandoff("continue"));
    this.handoffCancelButton.addEventListener("click", () => void this.resolveHandoff("cancel"));
    this.externalButton.addEventListener("click", () => {
      if (this.state?.url) this.callbacks.onOpenExternal(this.state.url);
    });
    this.errorsButton.addEventListener("click", () => {
      this.errorsOpen = !this.errorsOpen;
      this.renderState();
      this.syncBounds(true);
    });
    closeErrorsButton.addEventListener("click", () => {
      this.errorsOpen = false;
      this.renderState();
      this.syncBounds(true);
    });
    this.clearErrorsButton.addEventListener("click", () => {
      if (!this.state) return;
      const previewId = this.state.previewId;
      this.errorsOpen = false;
      this.errorsNoteInput.value = "";
      this.renderState();
      this.syncBounds(true);
      this.callbacks.onClearErrors(previewId);
    });
    this.sendErrorsButton.addEventListener("click", () => void this.sendErrors());
    this.errorsNoteInput.addEventListener("keydown", (event) => {
      if (event.key === "Enter" && !event.shiftKey && !event.isComposing && !this.sendErrorsButton.disabled) {
        event.preventDefault();
        void this.sendErrors();
      }
    });
    this.sendButton.addEventListener("click", () => void this.sendPicked());
    this.noteInput.addEventListener("keydown", (event) => {
      if (event.key === "Enter" && !event.shiftKey && !event.isComposing && !this.sendButton.disabled) {
        event.preventDefault();
        void this.sendPicked();
      }
    });
    dismissButton.addEventListener("click", () => this.clearPicked());
    window.addEventListener("resize", this.onWindowResize);
    window.addEventListener("focus", this.onWindowFocus);
    try {
      this.observer = new ResizeObserver(() => this.syncBounds());
      this.observer.observe(this.host);
    } catch {
      /* ResizeObserver unavailable in minimal test DOM */
    }
  }

  /** Make this preview the visible tab and start reporting its bounds. */
  showPreview(state: WebPreviewState): void {
    if (this.disposed) return;
    const changedPreview = this.state?.previewId !== state.previewId;
    this.state = state;
    this.hidden = false;
    this.element.hidden = false;
    this.lastReported = "";
    if (changedPreview) {
      this.errorsOpen = false;
      this.lastErrorsLayoutKey = "";
      this.lastErrorsContentKey = "";
      this.errorsNoteInput.value = "";
      this.clearPicked();
    }
    this.renderState();
    this.syncBounds(true);
  }

  /** Re-show an already-active preview tab (e.g., returning from another project). */
  restoreView(): void {
    if (this.disposed || !this.state) return;
    this.hidden = false;
    this.element.hidden = false;
    this.lastReported = "";
    this.renderState();
    this.syncBounds(true);
  }

  /** Hide the native view without closing it (the tab stays alive). */
  hideView(): void {
    this.hidden = true;
    this.report(INVISIBLE_BOUNDS);
  }

  updateState(state: WebPreviewState): void {
    if (this.disposed) return;
    if (this.state && this.state.previewId !== state.previewId) return;
    const selectionCleared = Boolean(this.state?.canSend && !state.canSend);
    this.state = state;
    if (selectionCleared && this.picked) {
      this.clearPicked();
      return;
    }
    this.renderState();
  }

  showPicked(picked: WebPreviewPickedElement): void {
    if (this.disposed) return;
    if (this.state && this.state.previewId !== picked.previewId) return;
    this.picked = picked;
    this.pickedBar.hidden = false;
    this.includeErrorsCheckbox.checked = true;
    const text = picked.text ? ` “${picked.text.slice(0, 80)}”` : "";
    if (picked.kind === "region") {
      const w = Math.max(0, Math.round(picked.rect.width));
      const height = Math.max(0, Math.round(picked.rect.height));
      this.pickedSummary.textContent = `${picked.hasScreenshot ? "📷 " : ""}Area ${w}×${height} (${picked.selector})`;
    } else {
      this.pickedSummary.textContent = `${picked.hasScreenshot ? "📷 " : ""}<${picked.tag}> ${picked.selector}${text}`;
    }
    this.pickedSummary.title = picked.selector;
    this.noteInput.value = "";
    this.noteInput.focus();
    this.renderState();
    this.syncBounds(true);
  }

  /** Native views composite above every overlay, so overlays suspend them. */
  setSuspended(suspended: boolean): void {
    if (this.suspended === suspended) return;
    this.suspended = suspended;
    if (!suspended) this.lastReported = "";
    this.syncBounds(!suspended);
  }

  /** Coalesce measurement bursts into one bounds push per frame (with a timer fallback when rAF is throttled). */
  syncBounds(immediate = false): void {
    if (this.disposed) return;
    if (immediate) {
      if (this.boundsRaf) {
        cancelAnimationFrame(this.boundsRaf);
        this.boundsRaf = 0;
      }
      if (this.boundsTimer) {
        clearTimeout(this.boundsTimer);
        this.boundsTimer = null;
      }
      this.measure();
      return;
    }
    if (this.boundsRaf || this.boundsTimer) return;
    const flush = (): void => {
      if (this.boundsRaf) {
        cancelAnimationFrame(this.boundsRaf);
        this.boundsRaf = 0;
      }
      if (this.boundsTimer) {
        clearTimeout(this.boundsTimer);
        this.boundsTimer = null;
      }
      this.measure();
    };
    this.boundsRaf = requestAnimationFrame(flush);
    this.boundsTimer = setTimeout(flush, 32);
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.boundsRaf) cancelAnimationFrame(this.boundsRaf);
    this.boundsRaf = 0;
    if (this.boundsTimer) clearTimeout(this.boundsTimer);
    this.boundsTimer = null;
    this.observer?.disconnect();
    this.observer = null;
    window.removeEventListener("resize", this.onWindowResize);
    window.removeEventListener("focus", this.onWindowFocus);
    visiblePreviewPanes.delete(this);
    syncBodyWebPreviewActive();
  }

  private readonly onWindowResize = (): void => {
    if (this.hidden || this.element.hidden || this.suspended) return;
    this.syncBounds();
  };
  private readonly onWindowFocus = (): void => {
    if (this.hidden || this.element.hidden || this.suspended) return;
    this.lastReported = "";
    this.syncBounds();
  };

  private measure(): void {
    const state = this.state;
    if (!state) return;
    if (this.hidden || this.suspended || this.element.hidden || !this.host.isConnected) {
      this.report(INVISIBLE_BOUNDS);
      return;
    }
    const rect = this.host.getBoundingClientRect();
    const width = Math.max(0, rect.width);
    const height = Math.max(0, rect.height);
    this.report({
      x: rect.left,
      y: rect.top,
      width,
      height,
      visible: width >= 1 && height >= 1,
    });
  }

  private report(bounds: WebPreviewBounds): void {
    const state = this.state;
    if (!state) return;
    if (bounds.visible) visiblePreviewPanes.add(this);
    else visiblePreviewPanes.delete(this);
    syncBodyWebPreviewActive();
    const key = `${bounds.x}|${bounds.y}|${bounds.width}|${bounds.height}|${bounds.visible ? 1 : 0}`;
    if (key === this.lastReported) return;
    this.lastReported = key;
    this.callbacks.onSetBounds(state.previewId, bounds);
  }

  private applyViewportUi(viewport: WebPreviewViewport): boolean {
    const changed = this.viewport !== viewport;
    this.viewport = viewport;
    this.stage.classList.toggle("tablet", viewport === "tablet");
    this.stage.classList.toggle("mobile", viewport === "mobile");
    if (this.lastViewportIcon !== viewport) {
      this.lastViewportIcon = viewport;
      this.viewportButton.replaceChildren(svgIcon(ICONS[viewport]), this.viewportTag);
    }
    const tag = viewport === "mobile" ? "390" : viewport === "tablet" ? "768" : "";
    this.viewportTag.textContent = tag;
    this.viewportTag.hidden = tag === "";
    const label =
      viewport === "mobile"
        ? "Viewport: Mobile 390px — click for Desktop"
        : viewport === "tablet"
          ? "Viewport: Tablet 768px — click for Mobile 390px"
          : "Viewport: Desktop — click for Tablet 768px";
    this.viewportButton.title = label;
    this.viewportButton.setAttribute("aria-label", label);
    this.viewportButton.classList.toggle("active", viewport !== "desktop");
    this.viewportButton.setAttribute("aria-pressed", String(viewport !== "desktop"));
    return changed;
  }

  private renderState(): void {
    const state = this.state;
    if (!state) return;
    if (this.applyViewportUi(state.viewport)) this.syncBounds();
    this.backButton.disabled = !state.canGoBack;
    this.forwardButton.disabled = !state.canGoForward;
    this.toolbar.classList.toggle("loading", state.loading);
    this.reloadButton.classList.toggle("loading", state.loading);
    const secure = isSecurePreviewUrl(state.url);
    if (this.lastSecureUrl !== secure) {
      this.lastSecureUrl = secure;
      this.siteIcon.replaceChildren(svgIcon(secure ? ICONS.lock : ICONS.local));
    }
    this.siteIcon.classList.toggle("secure", secure);
    if (document.activeElement !== this.urlInput) this.urlInput.value = state.url;
    this.urlInput.title = state.url;
    this.inspectButton.classList.toggle("active", state.inspecting);
    this.inspectButton.setAttribute("aria-pressed", String(state.inspecting));
    this.devToolsButton.classList.toggle("active", Boolean(state.devToolsOpen));
    this.devToolsButton.setAttribute("aria-pressed", String(Boolean(state.devToolsOpen)));
    this.keepButton.classList.toggle("active", Boolean(state.persistent));
    this.keepButton.setAttribute("aria-pressed", String(Boolean(state.persistent)));
    this.keepButton.disabled = this.togglingPersistent;
    this.clearSessionButton.disabled = this.clearingSession;

    const handoffReason = state.handoff?.reason ?? "";
    const wasHandoffHidden = this.handoffBar.hidden;
    this.handoffBar.hidden = !handoffReason;
    if (handoffReason) {
      this.handoffText.textContent = `Agent waiting: ${handoffReason}`;
      this.handoffContinueButton.disabled = this.resolvingHandoff;
      this.handoffCancelButton.disabled = this.resolvingHandoff;
    }

    if (state.errorCount === 0) this.errorsOpen = false;
    const panelVisible = this.errorsOpen && state.errorCount > 0;
    const wasErrorsHidden = this.errorsPanel.hidden;
    this.errorsButton.hidden = state.errorCount === 0;
    this.errorsButton.textContent = `${state.errorCount} error${state.errorCount === 1 ? "" : "s"}`;
    this.errorsButton.setAttribute("aria-expanded", String(panelVisible));
    this.errorsPanel.hidden = !panelVisible;
    const renderedErrors = panelVisible ? (state.errors ?? []) : [];
    const errorsContentKey = panelVisible ? renderedErrors.join("\0") : "";
    if (panelVisible && errorsContentKey !== this.lastErrorsContentKey) {
      this.errorsList.replaceChildren();
      for (const err of renderedErrors) {
        const li = element("li", "web-preview-errors-item", err);
        this.errorsList.appendChild(li);
      }
    }
    this.lastErrorsContentKey = errorsContentKey;
    const errorsLayoutKey = panelVisible ? `1:${renderedErrors.length}` : "0";
    const errorsLayoutChanged =
      wasErrorsHidden !== this.errorsPanel.hidden ||
      (panelVisible && this.lastErrorsLayoutKey !== errorsLayoutKey);
    this.lastErrorsLayoutKey = errorsLayoutKey;
    const wasIncludeErrorsHidden = this.includeErrorsLabel.hidden;
    const hasIncludeErrors = state.errorCount > 0 && this.picked !== null;
    this.includeErrorsLabel.hidden = !hasIncludeErrors;
    this.includeErrorsText.textContent = `Include ${state.errorCount} error${state.errorCount === 1 ? "" : "s"}`;
    this.sendErrorsButton.disabled = this.sendingErrors || state.errorCount === 0;
    this.sendButton.disabled = !state.canSend || !this.picked || this.sending;
    this.sendButton.title = state.sendHint ?? (this.picked ? "Attach this selection to the active terminal" : "Pick an element first");
    this.urlInput.setAttribute("aria-label", `Preview URL for ${state.title || tabLabel(state.url)}`);
    if (errorsLayoutChanged || wasHandoffHidden !== this.handoffBar.hidden || wasIncludeErrorsHidden !== this.includeErrorsLabel.hidden) {
      this.syncBounds(true);
    }
  }

  private async togglePersistent(): Promise<void> {
    const state = this.state;
    if (!state || this.togglingPersistent) return;
    this.togglingPersistent = true;
    this.renderState();
    try {
      await this.callbacks.onSetPersistent(state.previewId, !state.persistent);
    } finally {
      this.togglingPersistent = false;
      this.renderState();
    }
  }

  private async resolveHandoff(decision: "continue" | "cancel"): Promise<void> {
    const state = this.state;
    if (!state || !state.handoff || this.resolvingHandoff) return;
    this.resolvingHandoff = true;
    this.renderState();
    try {
      await this.callbacks.onResolveHandoff(state.previewId, decision);
    } finally {
      this.resolvingHandoff = false;
      this.renderState();
    }
  }

  private async clearSession(): Promise<void> {
    const state = this.state;
    if (!state || this.clearingSession) return;
    this.clearingSession = true;
    this.renderState();
    try {
      await this.callbacks.onClearSession(state.previewId);
    } finally {
      this.clearingSession = false;
      this.renderState();
    }
  }

  private async sendErrors(): Promise<void> {
    const state = this.state;
    if (!state || state.errorCount === 0 || this.sendingErrors) return;
    this.sendingErrors = true;
    this.renderState();
    try {
      const result = await this.callbacks.onSendErrors(state.previewId, this.errorsNoteInput.value.trim());
      if (result.ok) {
        this.errorsNoteInput.value = "";
        this.errorsOpen = false;
        this.sendingErrors = false;
        this.renderState();
        this.syncBounds(true);
        toast("Errors sent to the terminal", "info");
      } else {
        toast(result.error ?? "Could not send preview errors", "error");
      }
    } catch (error) {
      toast(`Could not send preview errors: ${(error as Error).message}`, "error");
    } finally {
      this.sendingErrors = false;
      this.renderState();
    }
  }

  private async sendPicked(): Promise<void> {
    const state = this.state;
    const picked = this.picked;
    if (!state || !picked || this.sending) return;
    this.sending = true;
    this.renderState();
    try {
      const includeErrors = state.errorCount > 0 ? this.includeErrorsCheckbox.checked : false;
      const result = await this.callbacks.onSendSelection(state.previewId, this.noteInput.value.trim(), includeErrors);
      if (result.ok) {
        this.clearPicked();
        toast(result.attachedImage ? "Screenshot attached to the terminal" : "Selection sent to the terminal", "info");
      } else {
        toast(result.error ?? "Could not send the selection", "error");
      }
    } catch (error) {
      toast(`Could not send the selection: ${(error as Error).message}`, "error");
    } finally {
      this.sending = false;
      this.renderState();
    }
  }

  private clearPicked(): void {
    this.picked = null;
    this.pickedBar.hidden = true;
    this.pickedSummary.textContent = "";
    this.noteInput.value = "";
    this.renderState();
    this.syncBounds(true);
  }
}
