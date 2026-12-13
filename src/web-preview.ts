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
  private readonly backButton: HTMLButtonElement;
  private readonly forwardButton: HTMLButtonElement;
  private readonly urlForm: HTMLFormElement;
  private readonly urlInput: HTMLInputElement;
  private readonly reloadButton: HTMLButtonElement;
  private readonly viewportButton: HTMLButtonElement;
  private readonly inspectButton: HTMLButtonElement;
  private readonly devToolsButton: HTMLButtonElement;
  private readonly keepButton: HTMLButtonElement;
  private readonly clearSessionButton: HTMLButtonElement;
  private readonly externalButton: HTMLButtonElement;
  private readonly errorsButton: HTMLButtonElement;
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

    const toolbar = element("div", "web-preview-toolbar");

    this.backButton = element("button", "web-preview-btn icon-btn", "←");
    this.backButton.type = "button";
    this.backButton.title = "Back";
    this.backButton.setAttribute("aria-label", "Back");
    this.backButton.disabled = true;

    this.forwardButton = element("button", "web-preview-btn icon-btn", "→");
    this.forwardButton.type = "button";
    this.forwardButton.title = "Forward";
    this.forwardButton.setAttribute("aria-label", "Forward");
    this.forwardButton.disabled = true;

    this.reloadButton = element("button", "web-preview-btn icon-btn", "↻");
    this.reloadButton.type = "button";
    this.reloadButton.title = "Reload the preview";
    this.reloadButton.setAttribute("aria-label", "Reload the preview");

    this.urlForm = document.createElement("form");
    this.urlForm.className = "web-preview-url-form";
    this.urlInput = element("input", "web-preview-url");
    this.urlInput.type = "text";
    this.urlInput.placeholder = "http://localhost:3000 or https://...";
    this.urlInput.setAttribute("aria-label", "Preview URL");
    this.urlInput.autocomplete = "off";
    this.urlInput.spellcheck = false;
    const goButton = element("button", "web-preview-btn", "Go");
    goButton.type = "submit";
    this.urlForm.append(this.urlInput, goButton);

    this.viewportButton = element("button", "web-preview-btn", "Desktop");
    this.viewportButton.type = "button";
    this.viewportButton.title = "Cycle Desktop / Tablet 768px / Mobile 390px";
    this.viewportButton.setAttribute("aria-pressed", "false");

    this.inspectButton = element("button", "web-preview-btn", "Inspect");
    this.inspectButton.type = "button";
    this.inspectButton.title = "Pick an element (click) or capture an area (drag)";
    this.inspectButton.setAttribute("aria-pressed", "false");

    this.devToolsButton = element("button", "web-preview-btn", "DevTools");
    this.devToolsButton.type = "button";
    this.devToolsButton.title = "Toggle Chromium DevTools for this preview";
    this.devToolsButton.setAttribute("aria-pressed", "false");

    this.keepButton = element("button", "web-preview-btn", "Keep");
    this.keepButton.type = "button";
    this.keepButton.title = "Keep cookies & login across restarts for this project";
    this.keepButton.setAttribute("aria-pressed", "false");

    this.clearSessionButton = element("button", "web-preview-btn", "Clear");
    this.clearSessionButton.type = "button";
    this.clearSessionButton.title = "Clear cookies, cache & storage for this project's preview and reload";

    this.externalButton = element("button", "web-preview-btn icon-btn", "↗");
    this.externalButton.type = "button";
    this.externalButton.title = "Open current URL in system browser";
    this.externalButton.setAttribute("aria-label", "Open in system browser");

    this.errorsButton = element("button", "web-preview-errors");
    this.errorsButton.type = "button";
    this.errorsButton.hidden = true;
    this.errorsButton.title = "Show console & network errors";
    this.errorsButton.setAttribute("aria-expanded", "false");

    toolbar.append(
      this.backButton,
      this.forwardButton,
      this.reloadButton,
      this.urlForm,
      this.viewportButton,
      this.inspectButton,
      this.devToolsButton,
      this.keepButton,
      this.clearSessionButton,
      this.externalButton,
      this.errorsButton,
    );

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

    this.element.append(toolbar, this.handoffBar, this.errorsPanel, this.pickedBar, this.stage);

    this.backButton.addEventListener("click", () => {
      if (this.state) this.callbacks.onHistory(this.state.previewId, "back");
    });
    this.forwardButton.addEventListener("click", () => {
      if (this.state) this.callbacks.onHistory(this.state.previewId, "forward");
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

  private readonly onWindowResize = (): void => this.syncBounds();
  private readonly onWindowFocus = (): void => {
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
    this.viewportButton.textContent = viewport === "mobile" ? "Mobile 390px" : viewport === "tablet" ? "Tablet 768px" : "Desktop";
    this.viewportButton.setAttribute("aria-pressed", String(viewport !== "desktop"));
    return changed;
  }

  private renderState(): void {
    const state = this.state;
    if (!state) return;
    if (this.applyViewportUi(state.viewport)) this.syncBounds();
    this.backButton.disabled = !state.canGoBack;
    this.forwardButton.disabled = !state.canGoForward;
    this.reloadButton.classList.toggle("loading", state.loading);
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
    if (panelVisible) {
      this.errorsList.replaceChildren();
      for (const err of renderedErrors) {
        const li = element("li", "web-preview-errors-item", err);
        this.errorsList.appendChild(li);
      }
    }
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
