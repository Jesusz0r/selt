/**
 * Live Web Preview (localhost + approved external https://) and visual inspector.
 *
 * This module owns the native view lifecycle: one WebContentsView per
 * preview tab, an isolated in-memory session per project (permissions denied,
 * navigation restricted to localhost http(s) and public external https://),
 * a bounded error buffer, the element inspector and DOM action handshakes,
 * PNG capture, and delivery of a staged selection to a terminal.
 *
 * Electron stays behind WebPreviewDeps: unit tests drive fake views, sessions
 * and IPC, and electron/main.ts supplies the production adapters. Nothing
 * here touches the app BrowserWindow beyond the injected contentView.
 */
import { randomUUID } from "node:crypto";
import { unlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { MAX_IMAGE_BYTES, MAX_PENDING_IMAGES } from "../agent-core/host.js";
import { evictOldest } from "../shared/evict-oldest.js";
import { isRecord } from "../shared/guards.js";
import type {
  WebPreviewBounds,
  WebPreviewOpenResult,
  WebPreviewPickedElement,
  WebPreviewSendResult,
  WebPreviewState,
  WebPreviewViewport,
} from "../shared/types.js";
import {
  formatPreviewConsoleLogLine,
  formatPreviewErrorLine,
  formatPreviewErrorsDraft,
  formatPreviewNetworkLogLine,
  formatPreviewSelectionDraft,
  isAllowedPreviewUrl,
  isLocalhostPreviewHostname,
  isLocalhostPreviewUrl,
  MAX_PREVIEW_CONSOLE_LOGS,
  MAX_PREVIEW_ERRORS,
  MAX_PREVIEW_NETWORK_LOGS,
  normalizePreviewUrl,
  type PreviewLogKind,
  sanitizePreviewText,
  scalePreviewBounds,
} from "../shared/web-preview.js";
import type { PreviewDomActionPayload } from "./web-preview-dom.js";

/** Hard cap on concurrently open preview views. */
export const MAX_OPEN_PREVIEWS = 8;
const MAX_TEMP_IMAGES = 64;
const DNS_CACHE_TTL_MS = 30_000;
const MAX_DNS_CACHE = 256;
const OFFSCREEN_VIEWPORT_SIZES: Record<WebPreviewViewport, { width: number; height: number }> = {
  desktop: { width: 1280, height: 800 },
  tablet: { width: 768, height: 1024 },
  mobile: { width: 390, height: 844 },
};
const STAGE_PAINT_SETTLE_MS = 60;
const STAGE_CAPTURE_RETRY_DELAYS_MS = [50, 100, 150, 250] as const;

export interface WebPreviewRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** The small native-image surface the capture path uses. */
export interface WebPreviewImage {
  toPNG(): Buffer;
  getSize(): { width: number; height: number };
  resize?(options: { width?: number; height?: number }): WebPreviewImage;
  toJPEG?(quality: number): Buffer;
}

export type WebPreviewStatusResult =
  | {
      ok: true;
      previewId: string;
      projectId: string;
      url: string;
      title: string;
      loading: boolean;
      canGoBack?: boolean;
      canGoForward?: boolean;
      viewport: WebPreviewViewport;
      visible: boolean;
      bounds: { width: number; height: number };
      errors: string[];
    }
  | { ok: false; error: string };

export type WebPreviewLogsResult =
  | {
      ok: true;
      previewId: string;
      url: string;
      title: string;
      loading: boolean;
      viewport: WebPreviewViewport;
      kind: PreviewLogKind;
      console: string[];
      network: string[];
      errors: string[];
    }
  | { ok: false; error: string };

export type WebPreviewScreenshotResult =
  | {
      ok: true;
      previewId: string;
      url: string;
      title: string;
      loading: boolean;
      viewport: WebPreviewViewport;
      width: number;
      height: number;
      bytes: number;
      mediaType: "image/png" | "image/jpeg";
      imagePath: string;
      errors: string[];
    }
  | { ok: false; error: string };

export type WebPreviewActionResult =
  | {
      ok: true;
      previewId: string;
      url: string;
      title: string;
      loading: boolean;
      viewport: WebPreviewViewport;
      errors: string[];
      data: Record<string, unknown>;
    }
  | { ok: false; error: string };

/** The preview page's webContents, structurally typed. */
export interface WebPreviewWebContents {
  readonly id: number;
  setWindowOpenHandler(handler: (details: { url: string }) => { action: "deny" }): void;
  on(event: string, listener: (...args: unknown[]) => void): void;
  removeListener(event: string, listener: (...args: unknown[]) => void): void;
  loadURL(url: string): Promise<void>;
  reload(): void;
  capturePage(rect?: WebPreviewRect): Promise<WebPreviewImage>;
  send(channel: string, ...args: unknown[]): void;
  sendInputEvent?(event: { type: "mouseMove"; x: number; y: number }): void;
  setBackgroundThrottling?(allowed: boolean): void;
  invalidate?(): void;
  isFocused?(): boolean;
  undo?(): void;
  redo?(): void;
  cut?(): void;
  copy?(): void;
  paste?(): void;
  pasteAndMatchStyle?(): void;
  selectAll?(): void;
  inspectElement?(x: number, y: number): void;
  openDevTools?(options?: { mode: "detach" }): void;
  closeDevTools?(): void;
  isDevToolsOpened?(): boolean;
  readonly navigationHistory?: {
    canGoBack(): boolean;
    goBack(): void;
    canGoForward(): boolean;
    goForward(): void;
  };
  close(): void;
}

/** A WebContentsView: a child of the window content view plus its webContents. */
export interface WebPreviewView {
  readonly webContents: WebPreviewWebContents;
  setVisible(visible: boolean): void;
  setBounds(bounds: WebPreviewRect): void;
}

/** The app window surface the preview attaches to. */
export interface WebPreviewWindow {
  readonly contentView: {
    addChildView(view: WebPreviewView): void;
    removeChildView(view: WebPreviewView): void;
  };
  readonly webContents: {
    getZoomFactor(): number;
  };
}

/** Hidden offscreen staging window used to paint and capture occluded previews. */
export interface WebPreviewStageWindow {
  readonly contentView: {
    addChildView(view: WebPreviewView): void;
    removeChildView(view: WebPreviewView): void;
  };
  setContentSize(width: number, height: number): void;
  isDestroyed?(): boolean;
  destroy(): void;
}

export interface WebPreviewRequestDetails {
  readonly id?: number;
  readonly url: string;
  readonly method?: string;
  readonly resourceType?: string;
  readonly statusCode: number;
  readonly webContentsId?: number;
}

export interface WebPreviewBeforeRequestDetails {
  readonly id?: number;
  readonly url: string;
  readonly method?: string;
  readonly resourceType?: string;
  readonly webContentsId?: number;
}

export interface WebPreviewErrorRequestDetails {
  readonly id?: number;
  readonly url: string;
  readonly method?: string;
  readonly resourceType?: string;
  readonly error?: string;
  readonly webContentsId?: number;
}

/** One isolated session partition (never persistent). */
export interface WebPreviewSession {
  setPermissionRequestHandler(
    handler: ((webContents: unknown, permission: string, callback: (granted: boolean) => void) => void) | null,
  ): void;
  setPermissionCheckHandler(handler: ((webContents: unknown, permission: string) => boolean) | null): void;
  clearStorageData?(): Promise<void>;
  clearCache?(): Promise<void>;
  readonly webRequest: {
    onBeforeRequest?(
      filter: { urls: string[] },
      listener: (details: WebPreviewBeforeRequestDetails, callback: (response: { cancel?: boolean }) => void) => void,
    ): void;
    onCompleted(filter: { urls: string[] }, listener: (details: WebPreviewRequestDetails) => void): void;
    onErrorOccurred?(
      filter: { urls: string[] },
      listener: (details: WebPreviewErrorRequestDetails) => void,
    ): void;
  };
}

export interface WebPreviewIpcEvent {
  readonly sender: { readonly id: number };
}

export type WebPreviewIpcListener = (event: WebPreviewIpcEvent, ...args: unknown[]) => void;

export interface WebPreviewIpcMain {
  on(channel: string, listener: WebPreviewIpcListener): void;
  removeListener(channel: string, listener: WebPreviewIpcListener): void;
}

/** What main knows about a terminal that could receive visual context. */
export interface WebPreviewTerminalTarget {
  kind: "agent" | "external-cli" | "shell";
  busy: boolean;
  blocked: boolean;
  /** Non-null only for a persistent agent session that can receive images. */
  sessionFile: string | null;
  pendingImageCount: number;
}

export interface WebPreviewContextMenuRequest {
  previewId: string;
  x: number;
  y: number;
  isEditable: boolean;
  selectionText: string;
  linkURL: string;
  editFlags: {
    canUndo: boolean;
    canRedo: boolean;
    canCut: boolean;
    canCopy: boolean;
    canPaste: boolean;
    canSelectAll: boolean;
  };
  canGoBack: boolean;
  canGoForward: boolean;
  actions: {
    undo: () => void;
    redo: () => void;
    cut: () => void;
    copy: () => void;
    paste: () => void;
    pasteAndMatchStyle: () => void;
    selectAll: () => void;
    back: () => void;
    forward: () => void;
    reload: () => void;
    inspectElement: () => void;
  };
}

export interface WebPreviewDeps {
  /** In-memory partition for one project (`session.fromPartition`). */
  sessionForPartition(partition: string): WebPreviewSession;
  /** Production builds a WebContentsView with sandboxed webPreferences. */
  createView(opts: { preload: string; session: WebPreviewSession }): WebPreviewView;
  /** Optional hidden offscreen window for capturing occluded or background previews. */
  createStageWindow?(opts: { width: number; height: number }): WebPreviewStageWindow;
  /** Optional native context menu handler for right-clicks inside the preview page. */
  showContextMenu?(request: WebPreviewContextMenuRequest): void;
  ipcMain: WebPreviewIpcMain;
  emitState(state: WebPreviewState): void;
  emitPicked(picked: WebPreviewPickedElement): void;
  getTerminalDeliveryTarget(terminalId: string): WebPreviewTerminalTarget | null;
  attachAgentImage(
    terminalId: string,
    png: Buffer,
    mediaType: "image/png",
  ): Promise<{ ok: boolean; error?: string }>;
  writeTerminal(
    terminalId: string,
    data: string,
  ): { ok: boolean; error?: string } | Promise<{ ok: boolean; error?: string }>;
  /** Optional DNS SSRF precheck for external preview hosts. */
  resolveHostError?(hostname: string): Promise<string | null>;
  /** Private directory for external-CLI screenshots (defaults to tmpdir()). */
  tempDir?(): string;
  randomId?(): string;
}

export interface WebPreviewManagerOptions {
  window: WebPreviewWindow;
  preloadPath: string;
  deps: WebPreviewDeps;
}

interface PreviewSelection {
  payload: { kind: "element" | "region"; selector: string; tag: string; text: string; rect: WebPreviewRect; url: string };
  /** Null when capture failed; the text draft can still be inspected. */
  png: Buffer | null;
}

interface PendingPreviewAction {
  payload: PreviewDomActionPayload;
  deadlineMs: number;
  resumeOnLoad: boolean;
  resolve: (res: { ok: true; data: Record<string, unknown> } | { ok: false; error: string }) => void;
  timer: ReturnType<typeof setTimeout>;
}

interface PreviewEntry {
  readonly id: string;
  readonly projectId: string;
  partition: string;
  persistent: boolean;
  view: WebPreviewView;
  readonly errors: string[];
  readonly consoleLogs: string[];
  readonly networkLogs: string[];
  readonly listeners: Array<{ event: string; listener: (...args: unknown[]) => void }>;
  readonly loadWaiters: Set<() => void>;
  readonly boundsWaiters: Set<() => void>;
  readonly pendingActions: Map<string, PendingPreviewAction>;
  url: string;
  title: string;
  loading: boolean;
  lastLoadError: string | null;
  viewport: WebPreviewViewport;
  inspecting: boolean;
  devToolsOpen: boolean;
  handoff: { reason: string; terminalId: string | null } | null;
  visible: boolean;
  focused: boolean;
  throttled: boolean;
  bounds: WebPreviewRect;
  mountedOn: "main" | "stage";
  stageActive: boolean;
  stageBounds: WebPreviewRect | null;
  lastMainBounds: WebPreviewRect | null;
  lastMainViewport: WebPreviewViewport | null;
  activeCaptures: number;
  selection: PreviewSelection | null;
}

function clampInteger(value: number, min: number, max: number): number {
  if (!Number.isFinite(value)) return min;
  return Math.min(max, Math.max(min, Math.round(value)));
}

/** Clamp a page rect into the view before cropping a capture. */
function clampCrop(rect: WebPreviewRect, bounds: WebPreviewRect): WebPreviewRect {
  const x = clampInteger(rect.x, 0, bounds.width);
  const y = clampInteger(rect.y, 0, bounds.height);
  const width = clampInteger(rect.width, 0, bounds.width - x);
  const height = clampInteger(rect.height, 0, bounds.height - y);
  return { x, y, width, height };
}

function readRect(value: unknown): WebPreviewRect | null {
  if (!isRecord(value)) return null;
  const { x, y, width, height } = value;
  if (typeof x !== "number" || typeof y !== "number" || typeof width !== "number" || typeof height !== "number") {
    return null;
  }
  return { x, y, width, height };
}

function preventEventDefault(event: unknown): void {
  if (!isRecord(event)) return;
  const preventDefault = event.preventDefault;
  if (typeof preventDefault === "function") preventDefault.call(event);
}

function isAbortedLoadError(err: unknown): boolean {
  if (!isRecord(err)) return false;
  return err.errno === -3 || err.code === "ERR_ABORTED";
}

function navigationUrl(args: readonly unknown[]): string | null {
  const first = args[0];
  if (isRecord(first) && typeof first.url === "string") return first.url;
  const second = args[1];
  return typeof second === "string" ? second : null;
}

/** Console message from either the Electron 37 details-object or legacy positional shape. */
function readConsoleEntry(
  args: readonly unknown[],
): { level: "log" | "info" | "warn" | "error"; message: string; url?: string } | null {
  const details = args[0];
  let level: "log" | "info" | "warn" | "error" | null = null;
  let message = "";
  let source: string | undefined;
  const mapLevel = (raw: unknown): "log" | "info" | "warn" | "error" | null => {
    if (raw === "error" || raw === 3) return "error";
    if (raw === "warning" || raw === "warn" || raw === 2) return "warn";
    if (raw === "info" || raw === 0) return "info";
    if (raw === "debug" || raw === "verbose" || raw === 1) return "log";
    if (typeof raw === "number") return raw >= 3 ? "error" : raw === 2 ? "warn" : raw === 1 ? "log" : "info";
    return null;
  };
  if (isRecord(details)) {
    level = mapLevel(details.level);
    if (typeof details.message === "string") message = details.message;
    if (typeof details.sourceId === "string") source = details.sourceId;
  }
  if (!level && args[1] !== undefined) level = mapLevel(args[1]);
  if (!message && typeof args[2] === "string") message = args[2];
  if (!source && typeof args[4] === "string") source = args[4];
  if (!level || !message.trim()) return null;
  const url = source && /^https?:/i.test(source) ? source : undefined;
  return { level, message, ...(url ? { url } : {}) };
}

function readPickedPayload(
  value: unknown,
): { kind: "element" | "region"; selector: string; tag: string; text: string; rect: WebPreviewRect } | null {
  if (!isRecord(value)) return null;
  const kind = value.kind === "region" ? "region" : "element";
  const selector = typeof value.selector === "string" ? value.selector : "";
  const tag = typeof value.tag === "string" ? value.tag : "";
  const text = typeof value.text === "string" ? value.text : "";
  const rect = readRect(value.rect);
  if (!selector || !tag || !rect) return null;
  return { kind, selector, tag, text, rect };
}

async function writeToTerminal(
  deps: WebPreviewDeps,
  terminalId: string,
  data: string,
): Promise<{ ok: boolean; error?: string }> {
  try {
    return await deps.writeTerminal(terminalId, data);
  } catch {
    return { ok: false, error: "Could not write to the terminal" };
  }
}

export class WebPreviewManager {
  private readonly window: WebPreviewWindow;
  private readonly preloadPath: string;
  private readonly deps: WebPreviewDeps;
  private readonly previews = new Map<string, PreviewEntry>();
  private readonly byWebContentsId = new Map<number, PreviewEntry>();
  /** Partitions that already have deny-all handlers and the error listener. */
  private readonly configuredPartitions = new Set<string>();
  /** Short-lived positive DNS check cache for external hosts on redirect/subframe. */
  private readonly verifiedHosts = new Map<string, number>();
  /** In-flight network request start timestamps keyed by webRequest details.id. */
  private readonly requestStarts = new Map<number, number>();
  /** External-CLI screenshots retained until dispose() (bounded to MAX_TEMP_IMAGES). */
  private readonly tempImages = new Set<string>();
  private readonly onPicked: WebPreviewIpcListener;
  private readonly onCancelInspect: WebPreviewIpcListener;
  private readonly onActionResult: WebPreviewIpcListener;
  private stageWindow: WebPreviewStageWindow | null = null;
  private activeStagePreviewId: string | null = null;
  private stageCapturePreviewId: string | null = null;
  private stageLock: Promise<void> = Promise.resolve();
  private disposed = false;

  constructor(options: WebPreviewManagerOptions) {
    this.window = options.window;
    this.preloadPath = options.preloadPath;
    this.deps = options.deps;
    this.onPicked = (event, ...args) => {
      const entry = this.byWebContentsId.get(event.sender.id);
      if (!entry || !entry.inspecting || this.disposed) return;
      const payload = readPickedPayload(args[0]);
      if (!payload) return;
      entry.inspecting = false;
      void this.capturePicked(entry, payload);
    };
    this.onCancelInspect = (event) => {
      const entry = this.byWebContentsId.get(event.sender.id);
      if (!entry || !entry.inspecting || this.disposed) return;
      entry.inspecting = false;
      this.emitState(entry);
    };
    this.onActionResult = (event, ...args) => {
      const entry = this.byWebContentsId.get(event.sender.id);
      if (!entry || this.disposed) return;
      const raw = args[0];
      if (!isRecord(raw) || typeof raw.requestId !== "string") return;
      const pending = entry.pendingActions.get(raw.requestId);
      if (!pending) return;
      entry.pendingActions.delete(raw.requestId);
      this.syncBackgroundThrottling(entry);
      clearTimeout(pending.timer);
      if (raw.ok === true && isRecord(raw.data)) {
        pending.resolve({ ok: true, data: raw.data });
      } else {
        const error = typeof raw.error === "string" && raw.error ? raw.error : "Preview DOM action failed";
        pending.resolve({ ok: false, error });
      }
    };
    this.deps.ipcMain.on("preview-view:picked", this.onPicked);
    this.deps.ipcMain.on("preview-view:cancel-inspect", this.onCancelInspect);
    this.deps.ipcMain.on("preview-view:action-result", this.onActionResult);
  }

  /** Open one preview for a project (localhost http(s) or external https://). */
  async open(
    projectId: string,
    rawUrl: string,
    opts?: { persistent?: boolean; storageKey?: string },
  ): Promise<WebPreviewOpenResult> {
    if (this.disposed) return { ok: false, error: "Web Preview is unavailable" };
    if (!projectId) return { ok: false, error: "Open a project first" };
    const normalized = normalizePreviewUrl(rawUrl);
    if (!normalized.ok) return normalized;
    const host = new URL(normalized.url).hostname;
    if (!isLocalhostPreviewHostname(host) && this.deps.resolveHostError) {
      const hostErr = await this.deps.resolveHostError(host);
      if (hostErr) return { ok: false, error: hostErr };
      if (this.disposed) return { ok: false, error: "Web Preview is unavailable" };
    }
    if (this.previews.size >= MAX_OPEN_PREVIEWS) {
      return { ok: false, error: `Close a preview tab first (limit ${MAX_OPEN_PREVIEWS})` };
    }

    const persistent = Boolean(opts?.persistent && opts.storageKey);
    const partition = persistent && opts?.storageKey
      ? `persist:selt-preview:${opts.storageKey}`
      : `selt-preview:${projectId}`;
    const session = this.deps.sessionForPartition(partition);
    this.configureSession(partition, session);

    let view: WebPreviewView;
    try {
      view = this.deps.createView({ preload: this.preloadPath, session });
    } catch {
      return { ok: false, error: "Could not create the preview" };
    }

    const id = this.deps.randomId?.() ?? randomUUID();
    const entry: PreviewEntry = {
      id,
      projectId,
      partition,
      persistent,
      view,
      errors: [],
      consoleLogs: [],
      networkLogs: [],
      listeners: [],
      loadWaiters: new Set(),
      boundsWaiters: new Set(),
      pendingActions: new Map(),
      url: normalized.url,
      title: "",
      loading: true,
      lastLoadError: null,
      viewport: "desktop",
      inspecting: false,
      devToolsOpen: false,
      handoff: null,
      visible: false,
      focused: false,
      throttled: false,
      bounds: { x: 0, y: 0, width: 0, height: 0 },
      mountedOn: "main",
      stageActive: false,
      stageBounds: null,
      lastMainBounds: null,
      lastMainViewport: null,
      activeCaptures: 0,
      selection: null,
    };

    try {
      this.window.contentView.addChildView(view);
    } catch {
      try {
        view.webContents.close();
      } catch {
        /* the view never became live */
      }
      return { ok: false, error: "The application window is not available" };
    }
    view.setVisible(false);
    view.setBounds({ x: 0, y: 0, width: 0, height: 0 });
    this.previews.set(id, entry);
    this.byWebContentsId.set(view.webContents.id, entry);
    this.installViewEvents(entry);
    this.syncBackgroundThrottling(entry);
    this.emitState(entry);

    // Fire-and-forget: the tab appears immediately and failures land in the
    // bounded error buffer instead of blocking the IPC call.
    void view.webContents.loadURL(normalized.url).catch((err: unknown) => {
      if (!this.previews.has(id) || isAbortedLoadError(err)) return;
      entry.loading = false;
      this.syncBackgroundThrottling(entry);
      entry.lastLoadError = `Could not load ${normalized.displayUrl}`;
      this.notifyWaiters(entry.loadWaiters);
      this.pushError(
        entry,
        formatPreviewErrorLine({ source: "load", message: `Could not load ${normalized.displayUrl}`, url: normalized.url }),
      );
    });

    return { ok: true, previewId: id, url: normalized.url };
  }

  /** Position the native view; at most one preview is visible at a time. */
  setBounds(previewId: string, bounds: WebPreviewBounds): void {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return;
    const rawZoom = this.window.webContents.getZoomFactor();
    const zoom = Number.isFinite(rawZoom) && rawZoom > 0 ? rawZoom : 1;
    const scaled = scalePreviewBounds(bounds, zoom);
    if (!bounds.visible || scaled.width < 1 || scaled.height < 1) {
      if (entry.mountedOn === "main") entry.view.setVisible(false);
      entry.visible = false;
      entry.focused = false;
      this.syncBackgroundThrottling(entry);
      this.notifyWaiters(entry.boundsWaiters);
      return;
    }
    for (const other of this.previews.values()) {
      if (other !== entry && other.visible) {
        other.view.setVisible(false);
        other.visible = false;
        other.focused = false;
        this.syncBackgroundThrottling(other);
      }
    }
    const wasStaged = entry.mountedOn === "stage";
    if (wasStaged) this.unstageToMain(entry);
    entry.lastMainBounds = {
      x: 0,
      y: 0,
      width: Math.max(1, Math.round(scaled.width / zoom)),
      height: Math.max(1, Math.round(scaled.height / zoom)),
    };
    entry.lastMainViewport = entry.viewport;
    entry.bounds = scaled;
    entry.view.setBounds(scaled);
    entry.view.setVisible(true);
    if (wasStaged) entry.view.webContents.invalidate?.();
    entry.visible = true;
    this.syncBackgroundThrottling(entry);
    this.notifyWaiters(entry.boundsWaiters);
  }

  /** Toggle the inspector overlay inside the preview page. */
  setInspect(previewId: string, enabled: boolean): { ok: boolean; error?: string } {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    try {
      entry.view.webContents.send("preview-view:set-inspect", enabled);
    } catch {
      return { ok: false, error: "The preview page is not available" };
    }
    entry.inspecting = enabled;
    this.emitState(entry);
    return { ok: true };
  }

  async navigate(previewId: string, rawUrl: string): Promise<{ ok: boolean; url?: string; error?: string }> {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    const normalized = normalizePreviewUrl(rawUrl);
    if (!normalized.ok) return normalized;
    const host = new URL(normalized.url).hostname;
    if (!isLocalhostPreviewHostname(host) && this.deps.resolveHostError) {
      const hostErr = await this.deps.resolveHostError(host);
      if (hostErr) return { ok: false, error: hostErr };
      if (this.disposed || this.previews.get(previewId) !== entry) {
        return { ok: false, error: "Preview is closed" };
      }
    }
    entry.url = normalized.url;
    entry.loading = true;
    entry.lastLoadError = null;
    this.syncBackgroundThrottling(entry);
    this.emitState(entry);
    try {
      await entry.view.webContents.loadURL(normalized.url);
      return { ok: true, url: normalized.url };
    } catch (err) {
      if (isAbortedLoadError(err)) return { ok: true, url: entry.url };
      entry.loading = false;
      entry.lastLoadError = `Could not load ${normalized.displayUrl}`;
      this.syncBackgroundThrottling(entry);
      this.notifyWaiters(entry.loadWaiters);
      this.pushError(
        entry,
        formatPreviewErrorLine({ source: "load", message: `Could not load ${normalized.displayUrl}`, url: normalized.url }),
      );
      return { ok: false, error: `Could not load ${normalized.displayUrl}` };
    }
  }

  isVisible(previewId: string): boolean {
    const entry = this.previews.get(previewId);
    return Boolean(entry && !this.disposed && entry.visible && entry.bounds.width > 0 && entry.bounds.height > 0);
  }

  getProjectId(previewId: string): string | null {
    return this.previews.get(previewId)?.projectId ?? null;
  }

  getProjectPreviewId(projectId: string, previewId?: string): string | null {
    if (!projectId) return null;
    if (previewId !== undefined) {
      const explicit = this.previews.get(previewId);
      return explicit && explicit.projectId === projectId ? explicit.id : null;
    }
    let fallback: string | null = null;
    for (const entry of this.previews.values()) {
      if (entry.projectId !== projectId) continue;
      if (entry.visible) return entry.id;
      fallback = entry.id;
    }
    return fallback;
  }

  setViewport(previewId: string, viewport: WebPreviewViewport): { ok: boolean; changed?: boolean; error?: string } {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    if (viewport !== "desktop" && viewport !== "tablet" && viewport !== "mobile") {
      return { ok: false, error: "Invalid preview viewport" };
    }
    const changed = entry.viewport !== viewport;
    entry.viewport = viewport;
    if (
      !entry.visible &&
      this.deps.createStageWindow &&
      (this.stageCapturePreviewId === null || this.stageCapturePreviewId === entry.id)
    ) {
      this.stageOffscreen(entry);
    }
    this.emitState(entry);
    return { ok: true, changed };
  }

  toggleDevTools(previewId: string): { ok: boolean; open?: boolean; error?: string } {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    const wc = entry.view.webContents;
    const currentlyOpen = wc.isDevToolsOpened?.() ?? entry.devToolsOpen;
    if (currentlyOpen) {
      try {
        wc.closeDevTools?.();
      } catch {
        return { ok: false, error: "Could not close preview DevTools" };
      }
      entry.devToolsOpen = false;
      this.emitState(entry);
      return { ok: true, open: false };
    }
    if (typeof wc.openDevTools !== "function") {
      return { ok: false, error: "DevTools are unavailable for this preview" };
    }
    try {
      wc.openDevTools({ mode: "detach" });
    } catch {
      return { ok: false, error: "Could not open preview DevTools" };
    }
    entry.devToolsOpen = true;
    this.emitState(entry);
    return { ok: true, open: true };
  }

  async clearSession(previewId: string): Promise<{ ok: boolean; error?: string }> {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    const session = this.deps.sessionForPartition(entry.partition);
    try {
      await session.clearStorageData?.();
      await session.clearCache?.();
    } catch {
      return { ok: false, error: "Could not clear preview session storage" };
    }
    if (!this.previews.has(previewId) || this.disposed) return { ok: false, error: "Preview is closed" };
    entry.errors.length = 0;
    entry.consoleLogs.length = 0;
    entry.networkLogs.length = 0;
    entry.lastLoadError = null;
    entry.inspecting = false;
    entry.selection = null;
    this.emitState(entry);
    const reloaded = this.reload(previewId);
    return reloaded.ok ? { ok: true } : reloaded;
  }

  async setProjectPersistent(
    projectId: string,
    persistent: boolean,
    storageKey: string,
  ): Promise<{ ok: boolean; persistent: boolean; error?: string }> {
    if (this.disposed) return { ok: false, persistent, error: "Web Preview is unavailable" };
    if (!projectId || !storageKey) return { ok: false, persistent, error: "Open a project first" };
    const targetPartition = persistent ? `persist:selt-preview:${storageKey}` : `selt-preview:${projectId}`;
    const session = this.deps.sessionForPartition(targetPartition);
    this.configureSession(targetPartition, session);

    for (const entry of [...this.previews.values()]) {
      if (entry.projectId !== projectId) continue;
      if (entry.partition === targetPartition && entry.persistent === persistent) continue;

      let nextView: WebPreviewView;
      try {
        nextView = this.deps.createView({ preload: this.preloadPath, session });
      } catch {
        return { ok: false, persistent: entry.persistent, error: "Could not switch preview session" };
      }
      const onStage =
        entry.mountedOn === "stage" && this.stageWindow !== null && !this.stageWindow.isDestroyed?.();
      const targetContentView = onStage ? this.stageWindow!.contentView : this.window.contentView;
      try {
        targetContentView.addChildView(nextView);
      } catch {
        try {
          nextView.webContents.close();
        } catch {
          /* ignore */
        }
        return { ok: false, persistent: entry.persistent, error: "The application window is not available" };
      }

      const oldView = entry.view;
      const oldListeners = entry.listeners.splice(0);
      this.teardownView(oldView, oldListeners, entry.pendingActions, "Preview session switched");
      this.byWebContentsId.delete(oldView.webContents.id);

      entry.view = nextView;
      entry.partition = targetPartition;
      entry.persistent = persistent;
      entry.inspecting = false;
      entry.devToolsOpen = false;
      entry.selection = null;
      entry.lastLoadError = null;
      entry.title = "";
      entry.errors.length = 0;
      entry.consoleLogs.length = 0;
      entry.networkLogs.length = 0;
      entry.loading = true;
      entry.focused = false;
      entry.throttled = false;
      this.byWebContentsId.set(nextView.webContents.id, entry);
      if (onStage) {
        const bounds = entry.stageBounds ?? { x: 0, y: 0, ...this.offscreenSizeFor(entry) };
        entry.stageBounds = bounds;
        nextView.setBounds(bounds);
        nextView.setVisible(entry.stageActive);
      } else {
        entry.mountedOn = "main";
        entry.stageActive = false;
        entry.stageBounds = null;
        nextView.setBounds(entry.bounds);
        nextView.setVisible(entry.visible);
      }
      this.installViewEvents(entry);
      this.syncBackgroundThrottling(entry);
      this.emitState(entry);

      const loadUrl = entry.url;
      void nextView.webContents.loadURL(loadUrl).catch((err: unknown) => {
        if (this.disposed || this.previews.get(entry.id) !== entry || isAbortedLoadError(err)) return;
        entry.loading = false;
        this.syncBackgroundThrottling(entry);
        entry.lastLoadError = `Could not load ${loadUrl}`;
        this.notifyWaiters(entry.loadWaiters);
        this.pushError(entry, formatPreviewErrorLine({ source: "load", message: `Could not load ${loadUrl}`, url: loadUrl }));
      });
    }
    return { ok: true, persistent };
  }

  setHandoff(previewId: string, reason: string, terminalId: string | null): { ok: boolean; error?: string } {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    const clean = sanitizePreviewText(reason, 240) || "Complete the step in Web Preview, then continue";
    entry.handoff = { reason: clean, terminalId };
    this.emitState(entry);
    return { ok: true };
  }

  clearHandoff(previewId: string): void {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed || entry.handoff === null) return;
    entry.handoff = null;
    this.emitState(entry);
  }

  async resolveHandoff(previewId: string, decision: "continue" | "cancel"): Promise<{ ok: boolean; error?: string }> {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    if (!entry.handoff) return { ok: false, error: "No pending agent handoff on this preview" };
    const { terminalId } = entry.handoff;
    if (terminalId) {
      const target = this.deps.getTerminalDeliveryTarget(terminalId);
      if (target?.kind === "agent") {
        if (!target.blocked) {
          return {
            ok: false,
            error: "The agent is not waiting for handoff yet; try again or answer in the terminal",
          };
        }
        const command = decision === "continue" ? "/approve once" : "/approve deny";
        const written = await writeToTerminal(this.deps, terminalId, `\x05\x15${command}\r`);
        if (!written.ok) {
          return { ok: false, error: written.error ?? "Could not answer the agent handoff prompt" };
        }
      }
    }
    if (!this.previews.has(previewId) || this.disposed) return { ok: false, error: "Preview is closed" };
    entry.handoff = null;
    this.emitState(entry);
    return { ok: true };
  }

  clearErrors(previewId: string): void {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return;
    entry.lastLoadError = null;
    if (entry.errors.length === 0) return;
    entry.errors.length = 0;
    this.emitState(entry);
  }

  getLastLoadError(previewId: string): string | null {
    return this.previews.get(previewId)?.lastLoadError ?? null;
  }

  getStatus(previewId: string, opts?: { clearErrors?: boolean }): WebPreviewStatusResult {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    const errors = [...entry.errors];
    if (opts?.clearErrors && entry.errors.length > 0) {
      entry.errors.length = 0;
      this.emitState(entry);
    }
    const history = entry.view.webContents.navigationHistory;
    const reportedBounds =
      entry.mountedOn === "stage" && entry.stageBounds ? entry.stageBounds : entry.bounds;
    return {
      ok: true,
      previewId: entry.id,
      projectId: entry.projectId,
      url: entry.url,
      title: entry.title,
      loading: entry.loading,
      ...(history ? { canGoBack: history.canGoBack(), canGoForward: history.canGoForward() } : {}),
      viewport: entry.viewport,
      visible: entry.visible,
      bounds: { width: reportedBounds.width, height: reportedBounds.height },
      errors,
    };
  }

  getLogs(previewId: string, opts?: { kind?: PreviewLogKind; clear?: boolean }): WebPreviewLogsResult {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    const kind: PreviewLogKind = opts?.kind ?? "all";
    const wantConsole = kind === "all" || kind === "console";
    const wantNetwork = kind === "all" || kind === "network";
    const wantErrors = kind === "all" || kind === "errors";
    const result: WebPreviewLogsResult = {
      ok: true,
      previewId: entry.id,
      url: entry.url,
      title: entry.title,
      loading: entry.loading,
      viewport: entry.viewport,
      kind,
      console: wantConsole ? [...entry.consoleLogs] : [],
      network: wantNetwork ? [...entry.networkLogs] : [],
      errors: wantErrors ? [...entry.errors] : [],
    };
    if (opts?.clear) {
      if (wantConsole) entry.consoleLogs.length = 0;
      if (wantNetwork) entry.networkLogs.length = 0;
      if (wantErrors && entry.errors.length > 0) {
        entry.errors.length = 0;
        this.emitState(entry);
      }
    }
    return result;
  }

  navigateHistory(previewId: string, direction: "back" | "forward"): { ok: boolean; error?: string } {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    const history = entry.view.webContents.navigationHistory;
    if (!history) {
      return { ok: false, error: "Preview history navigation is unavailable" };
    }
    if (direction === "back") {
      if (!history.canGoBack()) return { ok: false, error: "Preview has no previous page in history" };
      entry.loading = true;
      entry.lastLoadError = null;
      this.syncBackgroundThrottling(entry);
      this.emitState(entry);
      try {
        history.goBack();
        return { ok: true };
      } catch {
        entry.loading = false;
        this.syncBackgroundThrottling(entry);
        this.notifyWaiters(entry.loadWaiters);
        this.emitState(entry);
        return { ok: false, error: "Could not navigate preview history" };
      }
    }
    if (!history.canGoForward()) return { ok: false, error: "Preview has no next page in history" };
    entry.loading = true;
    entry.lastLoadError = null;
    this.syncBackgroundThrottling(entry);
    this.emitState(entry);
    try {
      history.goForward();
      return { ok: true };
    } catch {
      entry.loading = false;
      this.syncBackgroundThrottling(entry);
      this.notifyWaiters(entry.loadWaiters);
      this.emitState(entry);
      return { ok: false, error: "Could not navigate preview history" };
    }
  }

  waitForLoad(previewId: string, timeoutMs = 8_000): Promise<void> {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed || !entry.loading || timeoutMs <= 0) return Promise.resolve();
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const done = (): void => {
        entry.loadWaiters.delete(done);
        if (timer) {
          clearTimeout(timer);
          timer = null;
        }
        resolve();
      };
      entry.loadWaiters.add(done);
      timer = setTimeout(done, timeoutMs);
      timer.unref?.();
    });
  }

  waitForVisible(previewId: string, timeoutMs = 2_000): Promise<boolean> {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return Promise.resolve(false);
    const isVisibleNow = (): boolean => entry.visible && entry.bounds.width > 0 && entry.bounds.height > 0;
    if (isVisibleNow()) return Promise.resolve(true);
    if (timeoutMs <= 0) return Promise.resolve(false);
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const check = (): void => {
        if (!this.previews.has(previewId) || this.disposed) {
          finish(false);
          return;
        }
        if (isVisibleNow()) finish(true);
      };
      const finish = (ok: boolean): void => {
        entry.boundsWaiters.delete(check);
        if (timer) {
          clearTimeout(timer);
          timer = null;
        }
        resolve(ok);
      };
      entry.boundsWaiters.add(check);
      timer = setTimeout(() => finish(isVisibleNow()), timeoutMs);
      timer.unref?.();
    });
  }

  waitForBoundsChange(previewId: string, timeoutMs = 600): Promise<void> {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed || timeoutMs <= 0) return Promise.resolve();
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout> | null = null;
      const done = (): void => {
        entry.boundsWaiters.delete(done);
        if (timer) {
          clearTimeout(timer);
          timer = null;
        }
        resolve();
      };
      entry.boundsWaiters.add(done);
      timer = setTimeout(done, timeoutMs);
      timer.unref?.();
    });
  }

  private offscreenSizeFor(entry: PreviewEntry): { width: number; height: number } {
    if (entry.lastMainBounds && entry.lastMainViewport === entry.viewport) {
      return { width: entry.lastMainBounds.width, height: entry.lastMainBounds.height };
    }
    return OFFSCREEN_VIEWPORT_SIZES[entry.viewport];
  }

  private ensureStageWindow(size: { width: number; height: number }): WebPreviewStageWindow | null {
    if (this.stageWindow && !this.stageWindow.isDestroyed?.()) return this.stageWindow;
    this.stageWindow = null;
    this.activeStagePreviewId = null;
    if (!this.deps.createStageWindow) return null;
    try {
      this.stageWindow = this.deps.createStageWindow(size);
      return this.stageWindow;
    } catch {
      this.stageWindow = null;
      return null;
    }
  }

  private destroyStageWindow(): void {
    const win = this.stageWindow;
    this.stageWindow = null;
    this.activeStagePreviewId = null;
    if (!win) return;
    try {
      if (!win.isDestroyed?.()) win.destroy();
    } catch {
      /* already destroyed */
    }
  }

  private withStageLock<T>(fn: () => Promise<T>): Promise<T> {
    const run = this.stageLock.then(fn, fn);
    this.stageLock = run.then(() => undefined, () => undefined);
    return run;
  }

  private stageOffscreen(entry: PreviewEntry): { staged: boolean; needsPaint: boolean } {
    if (entry.visible || !this.deps.createStageWindow) return { staged: false, needsPaint: false };
    const target = this.offscreenSizeFor(entry);
    const stage = this.ensureStageWindow(target);
    if (!stage) return { staged: false, needsPaint: false };

    for (const other of this.previews.values()) {
      if (other !== entry && other.mountedOn === "stage" && other.stageActive) {
        other.view.setVisible(false);
        other.stageActive = false;
        this.syncBackgroundThrottling(other);
      }
    }

    let needsPaint = false;
    if (entry.mountedOn !== "stage") {
      try {
        this.window.contentView.removeChildView(entry.view);
      } catch {
        /* view may not be attached */
      }
      try {
        stage.contentView.addChildView(entry.view);
      } catch {
        return { staged: false, needsPaint: false };
      }
      entry.mountedOn = "stage";
      needsPaint = true;
    }

    if (
      !entry.stageBounds ||
      entry.stageBounds.width !== target.width ||
      entry.stageBounds.height !== target.height ||
      needsPaint
    ) {
      stage.setContentSize(target.width, target.height);
      entry.stageBounds = { x: 0, y: 0, width: target.width, height: target.height };
      entry.view.setBounds(entry.stageBounds);
      needsPaint = true;
    }

    if (!entry.stageActive) {
      entry.view.setVisible(true);
      entry.stageActive = true;
      needsPaint = true;
    }

    this.activeStagePreviewId = entry.id;
    this.syncBackgroundThrottling(entry);
    if (needsPaint) entry.view.webContents.invalidate?.();
    return { staged: true, needsPaint };
  }

  private unstageToMain(entry: PreviewEntry): void {
    if (entry.mountedOn !== "stage") return;
    try {
      this.stageWindow?.contentView.removeChildView(entry.view);
    } catch {
      /* stage window may be gone */
    }
    try {
      this.window.contentView.addChildView(entry.view);
    } catch {
      /* main window may be gone */
    }
    entry.mountedOn = "main";
    entry.stageActive = false;
    entry.stageBounds = null;
    if (this.activeStagePreviewId === entry.id) this.activeStagePreviewId = null;
  }

  private viewportBounds(entry: PreviewEntry): WebPreviewRect {
    if (entry.mountedOn === "stage" && entry.stageBounds) {
      return {
        x: 0,
        y: 0,
        width: entry.stageBounds.width,
        height: entry.stageBounds.height,
      };
    }
    const rawZoom = this.window.webContents.getZoomFactor();
    const zoom = Number.isFinite(rawZoom) && rawZoom > 0 ? rawZoom : 1;
    return {
      x: 0,
      y: 0,
      width: Math.max(0, Math.round(entry.bounds.width / zoom)),
      height: Math.max(0, Math.round(entry.bounds.height / zoom)),
    };
  }

  private async tryCapturePage(
    entry: PreviewEntry,
    cropRect?: WebPreviewRect,
  ): Promise<
    | { kind: "ok"; image: WebPreviewImage; size: { width: number; height: number }; buf: Buffer }
    | { kind: "empty" | "invalid-crop" }
  > {
    let crop: WebPreviewRect | undefined;
    if (cropRect) {
      crop = clampCrop(cropRect, this.viewportBounds(entry));
      if (crop.width < 1 || crop.height < 1) return { kind: "invalid-crop" };
    }
    const image = crop ? await entry.view.webContents.capturePage(crop) : await entry.view.webContents.capturePage();
    const size = image.getSize();
    const buf = Buffer.from(image.toPNG());
    if (size.width < 1 || size.height < 1 || buf.length === 0) return { kind: "empty" };
    return { kind: "ok", image, size, buf };
  }

  async captureScreenshot(previewId: string, cropRect?: WebPreviewRect): Promise<WebPreviewScreenshotResult> {
    if (this.disposed) return { ok: false, error: "Web Preview is unavailable" };
    const entry = this.previews.get(previewId);
    if (!entry) return { ok: false, error: "Preview is closed" };

    entry.activeCaptures += 1;
    this.syncBackgroundThrottling(entry);

    let captured: { image: WebPreviewImage; size: { width: number; height: number }; buf: Buffer } | null = null;
    try {
      if (entry.visible || !this.deps.createStageWindow) {
        try {
          const direct = await this.tryCapturePage(entry, cropRect);
          if (direct.kind === "invalid-crop") {
            return { ok: false, error: "Selected element is not visible in the preview viewport" };
          }
          if (direct.kind === "ok") {
            captured = direct;
          } else if (!this.deps.createStageWindow) {
            return { ok: false, error: "Could not capture the preview (empty image)" };
          }
        } catch {
          if (entry.visible || !this.deps.createStageWindow) {
            return { ok: false, error: "Could not capture the preview" };
          }
        }
      }

      if (!captured) {
        if (!this.previews.has(previewId) || this.disposed) return { ok: false, error: "Preview is closed" };
        const stagedResult = await this.withStageLock(async (): Promise<
          | { ok: true; image: WebPreviewImage; size: { width: number; height: number }; buf: Buffer }
          | { ok: false; error: string }
        > => {
          this.stageCapturePreviewId = entry.id;
          try {
            if (!this.previews.has(previewId) || this.disposed) return { ok: false, error: "Preview is closed" };
            if (!entry.visible) {
              const { staged, needsPaint } = this.stageOffscreen(entry);
              if (!staged) return { ok: false, error: "Could not capture the preview" };
              if (needsPaint) {
                await new Promise<void>((resolve) => {
                  const timer = setTimeout(resolve, STAGE_PAINT_SETTLE_MS);
                  timer.unref?.();
                });
              }
            }

            let lastHadError = false;
            for (let attempt = 0; attempt <= STAGE_CAPTURE_RETRY_DELAYS_MS.length; attempt += 1) {
              if (!this.previews.has(previewId) || this.disposed) return { ok: false, error: "Preview is closed" };
              try {
                const res = await this.tryCapturePage(entry, cropRect);
                if (res.kind === "invalid-crop") {
                  return { ok: false, error: "Selected element is not visible in the preview viewport" };
                }
                if (res.kind === "ok") return { ok: true, ...res };
                lastHadError = false;
              } catch {
                lastHadError = true;
              }

              const delay = STAGE_CAPTURE_RETRY_DELAYS_MS[attempt];
              if (delay === undefined) break;
              if (!entry.visible) {
                this.stageOffscreen(entry);
                entry.view.webContents.invalidate?.();
              }
              await new Promise<void>((resolve) => {
                const timer = setTimeout(resolve, delay);
                timer.unref?.();
              });
            }
            return {
              ok: false,
              error: lastHadError ? "Could not capture the preview" : "Could not capture the preview (empty image)",
            };
          } finally {
            if (this.stageCapturePreviewId === entry.id) this.stageCapturePreviewId = null;
          }
        });
        if (!stagedResult.ok) return stagedResult;
        captured = stagedResult;
      }
    } finally {
      entry.activeCaptures = Math.max(0, entry.activeCaptures - 1);
      this.syncBackgroundThrottling(entry);
    }

    if (!this.previews.has(previewId) || this.disposed) return { ok: false, error: "Preview is closed" };

    let targetImg = captured.image;
    let size = captured.size;
    let buf = captured.buf;
    let mediaType: "image/png" | "image/jpeg" = "image/png";

    if (buf.length > MAX_IMAGE_BYTES && typeof targetImg.resize === "function" && size.width > 1440) {
      targetImg = targetImg.resize({ width: 1440 });
      size = targetImg.getSize();
      buf = Buffer.from(targetImg.toPNG());
    }
    if (buf.length > MAX_IMAGE_BYTES && typeof targetImg.toJPEG === "function") {
      buf = Buffer.from(targetImg.toJPEG(85));
      mediaType = "image/jpeg";
    }
    if (buf.length === 0) {
      return { ok: false, error: "Could not capture the preview (empty image)" };
    }
    if (buf.length > MAX_IMAGE_BYTES) {
      return { ok: false, error: "Preview screenshot exceeds size limit" };
    }

    const dir = this.deps.tempDir?.() ?? tmpdir();
    const ext = mediaType === "image/jpeg" ? ".jpg" : ".png";
    const imagePath = join(dir, `selt-preview-shot-${this.deps.randomId?.() ?? randomUUID()}${ext}`);
    try {
      await writeFile(imagePath, buf, { mode: 0o600, flag: "wx" });
    } catch {
      return { ok: false, error: "Could not save the preview screenshot" };
    }
    this.trackTempImage(imagePath);

    return {
      ok: true,
      previewId: entry.id,
      url: entry.url,
      title: entry.title,
      loading: entry.loading,
      viewport: entry.viewport,
      width: size.width,
      height: size.height,
      bytes: buf.length,
      mediaType,
      imagePath,
      errors: [...entry.errors],
    };
  }

  async runAction(
    previewId: string,
    payload: PreviewDomActionPayload,
    opts?: { expectedOrigin?: string; timeoutMs?: number },
  ): Promise<WebPreviewActionResult> {
    if (this.disposed) return { ok: false, error: "Web Preview is unavailable" };
    const entry = this.previews.get(previewId);
    if (!entry) return { ok: false, error: "Preview is closed" };
    if (opts?.expectedOrigin) {
      let currentOrigin = "";
      try {
        currentOrigin = new URL(entry.url).origin;
      } catch {
        currentOrigin = "";
      }
      if (currentOrigin !== opts.expectedOrigin) {
        return {
          ok: false,
          error: `Preview origin changed from ${opts.expectedOrigin} to ${currentOrigin || "unknown"}; inspect the page and approve the new origin`,
        };
      }
    }

    const requestId = this.deps.randomId?.() ?? randomUUID();
    const timeoutMs = opts?.timeoutMs ?? 12_000;
    const deadlineMs = Date.now() + timeoutMs;

    if (payload.action === "wait" && payload.ms !== undefined) {
      const waitMs = payload.ms;
      const waited = await new Promise<{ ok: true; data: Record<string, unknown> } | { ok: false; error: string }>((resolve) => {
        const timer = setTimeout(() => {
          entry.pendingActions.delete(requestId);
          this.syncBackgroundThrottling(entry);
          resolve({ ok: true, data: { waitedMs: waitMs } });
        }, waitMs);
        timer.unref?.();
        entry.pendingActions.set(requestId, { payload, deadlineMs, resumeOnLoad: false, resolve, timer });
        this.syncBackgroundThrottling(entry);
      });
      if (!waited.ok) return waited;
      if (this.disposed || !this.previews.has(previewId)) return { ok: false, error: "Preview is closed" };
      return {
        ok: true,
        previewId: entry.id,
        url: entry.url,
        title: entry.title,
        loading: entry.loading,
        viewport: entry.viewport,
        errors: [...entry.errors],
        data: waited.data,
      };
    }

    if (
      !entry.visible &&
      this.deps.createStageWindow &&
      (entry.mountedOn === "stage" ||
        entry.bounds.width < 1 ||
        entry.bounds.height < 1 ||
        entry.lastMainViewport !== entry.viewport)
    ) {
      if (this.stageCapturePreviewId !== null && this.stageCapturePreviewId !== entry.id) {
        await this.stageLock;
      }
      if (this.disposed || !this.previews.has(previewId)) return { ok: false, error: "Preview is closed" };
      if (!entry.visible) {
        const { staged, needsPaint } = this.stageOffscreen(entry);
        if (staged && needsPaint) {
          await new Promise<void>((resolve) => {
            const timer = setTimeout(resolve, STAGE_PAINT_SETTLE_MS);
            timer.unref?.();
          });
        }
        if (this.disposed || !this.previews.has(previewId)) return { ok: false, error: "Preview is closed" };
      }
    }

    const rawResult = await new Promise<{ ok: true; data: Record<string, unknown> } | { ok: false; error: string }>((resolve) => {
      const timer = setTimeout(() => {
        entry.pendingActions.delete(requestId);
        this.syncBackgroundThrottling(entry);
        resolve({ ok: false, error: `Preview ${payload.action} timed out` });
      }, timeoutMs);
      timer.unref?.();
      entry.pendingActions.set(requestId, { payload, deadlineMs, resumeOnLoad: false, resolve, timer });
      this.syncBackgroundThrottling(entry);
      try {
        entry.view.webContents.send("preview-view:action", { requestId, ...payload });
      } catch {
        entry.pendingActions.delete(requestId);
        this.syncBackgroundThrottling(entry);
        clearTimeout(timer);
        resolve({ ok: false, error: "The preview page is not available" });
      }
    });

    if (!rawResult.ok) return rawResult;

    if (
      payload.action === "hover" &&
      (entry.visible || entry.stageActive) &&
      typeof rawResult.data.x === "number" &&
      typeof rawResult.data.y === "number"
    ) {
      try {
        entry.view.webContents.sendInputEvent?.({
          type: "mouseMove",
          x: Math.round(rawResult.data.x),
          y: Math.round(rawResult.data.y),
        });
      } catch {
        /* ignore input simulation failures on mock/destroyed views */
      }
    }

    if (payload.action === "click" || payload.action === "press") {
      await new Promise<void>((resolve) => {
        const beat = setTimeout(resolve, 80);
        beat.unref?.();
      });
      if (!this.disposed && this.previews.has(previewId) && entry.loading) {
        await this.waitForLoad(previewId, 6_000);
      }
    }

    if (this.disposed || !this.previews.has(previewId)) {
      return { ok: false, error: "Preview is closed" };
    }
    return {
      ok: true,
      previewId: entry.id,
      url: entry.url,
      title: entry.title,
      loading: entry.loading,
      viewport: entry.viewport,
      errors: [...entry.errors],
      data: rawResult.data,
    };
  }

  reload(previewId: string): { ok: boolean; error?: string } {
    const entry = this.previews.get(previewId);
    if (!entry || this.disposed) return { ok: false, error: "Preview is closed" };
    try {
      entry.loading = true;
      entry.lastLoadError = null;
      this.syncBackgroundThrottling(entry);
      this.emitState(entry);
      entry.view.webContents.reload();
      return { ok: true };
    } catch {
      entry.loading = false;
      this.syncBackgroundThrottling(entry);
      this.notifyWaiters(entry.loadWaiters);
      return { ok: false, error: "Could not reload the preview" };
    }
  }

  clearFocus(): void {
    for (const entry of this.previews.values()) {
      entry.focused = false;
    }
  }

  private getFocusedEntry(): PreviewEntry | null {
    if (this.disposed) return null;
    for (const entry of this.previews.values()) {
      if (entry.visible && entry.view.webContents.isFocused?.()) return entry;
    }
    for (const entry of this.previews.values()) {
      if (entry.visible && entry.focused) return entry;
    }
    return null;
  }

  /** Execute a native clipboard/edit action on whichever visible preview holds focus. */
  runFocusedEditCommand(command: "undo" | "redo" | "cut" | "copy" | "paste" | "select-all"): boolean {
    const entry = this.getFocusedEntry();
    if (!entry) return false;
    const wc = entry.view.webContents;
    switch (command) {
      case "undo":
        wc.undo?.();
        return true;
      case "redo":
        wc.redo?.();
        return true;
      case "cut":
        wc.cut?.();
        return true;
      case "copy":
        wc.copy?.();
        return true;
      case "paste":
        wc.paste?.();
        return true;
      case "select-all":
        wc.selectAll?.();
        return true;
    }
  }

  /** Reload whichever visible preview currently holds keyboard focus. */
  reloadFocused(): boolean {
    const entry = this.getFocusedEntry();
    return entry ? this.reload(entry.id).ok : false;
  }

  /** Destroy one preview view and its webContents. */
  close(previewId: string): void {
    const entry = this.previews.get(previewId);
    if (!entry) return;
    if (!this.disposed && entry.handoff?.terminalId) {
      const target = this.deps.getTerminalDeliveryTarget(entry.handoff.terminalId);
      if (target?.kind === "agent" && target.blocked) {
        void writeToTerminal(this.deps, entry.handoff.terminalId, "\x05\x15/approve deny\r");
      }
    }
    entry.handoff = null;
    this.previews.delete(previewId);
    this.byWebContentsId.delete(entry.view.webContents.id);
    if (this.activeStagePreviewId === entry.id) this.activeStagePreviewId = null;
    this.notifyWaiters(entry.loadWaiters);
    this.notifyWaiters(entry.boundsWaiters);
    this.teardownView(entry.view, entry.listeners.splice(0), entry.pendingActions, "Preview is closed");
    if (this.previews.size === 0) this.destroyStageWindow();
  }

  private teardownView(
    view: WebPreviewView,
    listeners: Array<{ event: string; listener: (...args: unknown[]) => void }>,
    pendingActions: Map<string, PendingPreviewAction>,
    pendingError: string,
  ): void {
    for (const [reqId, pending] of pendingActions) {
      clearTimeout(pending.timer);
      pendingActions.delete(reqId);
      pending.resolve({ ok: false, error: pendingError });
    }
    for (const { event, listener } of listeners) {
      try {
        view.webContents.removeListener(event, listener);
      } catch {
        /* the webContents may already be gone */
      }
    }
    try {
      this.window.contentView.removeChildView(view);
    } catch {
      /* the window may already be gone */
    }
    try {
      this.stageWindow?.contentView.removeChildView(view);
    } catch {
      /* the stage window may already be gone */
    }
    try {
      if (view.webContents.isDevToolsOpened?.()) view.webContents.closeDevTools?.();
    } catch {
      /* already destroyed */
    }
    try {
      view.webContents.close();
    } catch {
      /* already destroyed */
    }
  }

  closeProject(projectId: string): void {
    for (const [id, entry] of [...this.previews]) {
      if (entry.projectId === projectId) this.close(id);
    }
  }

  /**
   * Deliver the staged selection to a terminal. Agent tabs receive the PNG as
   * pending media plus a bracketed-paste draft; external CLIs receive a
   * private temp PNG path; plain shells are rejected.
   */
  async sendSelection(
    previewId: string,
    terminalId: string,
    note?: string,
    includeErrors = true,
  ): Promise<WebPreviewSendResult> {
    if (this.disposed) return { ok: false, attachedImage: false, error: "Web Preview is unavailable" };
    const entry = this.previews.get(previewId);
    if (!entry) return { ok: false, attachedImage: false, error: "Preview is closed" };
    const selection = entry.selection;
    if (!selection) return { ok: false, attachedImage: false, error: "Pick an element in the preview first" };
    if (!selection.png) {
      return { ok: false, attachedImage: false, error: "The screenshot is missing. Pick the element again." };
    }
    const target = this.deps.getTerminalDeliveryTarget(terminalId);
    if (!target) return { ok: false, attachedImage: false, error: "Select an active agent terminal to send visual context" };
    const safeNote = typeof note === "string" ? note : undefined;
    const errors = includeErrors ? entry.errors : [];

    if (target.kind === "agent") {
      if (target.busy) {
        return { ok: false, attachedImage: false, error: "The agent is busy. Wait for it to finish or stop it, then send." };
      }
      if (target.blocked) {
        return { ok: false, attachedImage: false, error: "The agent is waiting for approval. Answer it, then send." };
      }
      if (target.sessionFile === null) {
        return { ok: false, attachedImage: false, error: "This agent session cannot receive images. Start a new agent terminal." };
      }
      if (target.pendingImageCount >= MAX_PENDING_IMAGES) {
        return {
          ok: false,
          attachedImage: false,
          error: `The agent already has ${MAX_PENDING_IMAGES} pending images. Send or clear them first.`,
        };
      }
      let attached: { ok: boolean; error?: string };
      try {
        attached = await this.deps.attachAgentImage(terminalId, selection.png, "image/png");
      } catch {
        return { ok: false, attachedImage: false, error: "Could not attach the screenshot" };
      }
      if (!attached.ok) {
        return { ok: false, attachedImage: false, error: attached.error ?? "Could not attach the screenshot" };
      }
      const draft = formatPreviewSelectionDraft({ ...selection.payload, note: safeNote, errors });
      // The trailing standalone paste-end refreshes AgentTui's pending-image
      // counter; no \r, so the draft is never auto-submitted.
      const written = await writeToTerminal(this.deps, terminalId, `\x1b[200~${draft}\x1b[201~\x1b[201~`);
      if (!written.ok) {
        return { ok: false, attachedImage: true, error: written.error ?? "Could not write the selection to the terminal" };
      }
      return { ok: true, attachedImage: true };
    }

    if (target.kind === "external-cli") {
      const dir = this.deps.tempDir?.() ?? tmpdir();
      const path = join(dir, `selt-preview-${this.deps.randomId?.() ?? randomUUID()}.png`);
      try {
        await writeFile(path, selection.png, { mode: 0o600, flag: "wx" });
      } catch {
        return { ok: false, attachedImage: false, error: "Could not save the screenshot for the terminal" };
      }
      this.trackTempImage(path);
      const draft = formatPreviewSelectionDraft({
        ...selection.payload,
        note: safeNote,
        imagePath: path,
        errors,
      });
      const written = await writeToTerminal(this.deps, terminalId, `\x1b[200~${draft}\x1b[201~`);
      if (!written.ok) {
        return { ok: false, attachedImage: false, error: written.error ?? "Could not write the selection to the terminal" };
      }
      return { ok: true, attachedImage: false };
    }

    return { ok: false, attachedImage: false, error: "Select an active agent terminal to send visual context" };
  }

  /** Deliver captured console/network errors to a terminal without auto-submitting. */
  async sendErrors(previewId: string, terminalId: string, note?: string): Promise<WebPreviewSendResult> {
    if (this.disposed) return { ok: false, attachedImage: false, error: "Web Preview is unavailable" };
    const entry = this.previews.get(previewId);
    if (!entry) return { ok: false, attachedImage: false, error: "Preview is closed" };
    if (entry.errors.length === 0) return { ok: false, attachedImage: false, error: "No preview errors to send" };
    const target = this.deps.getTerminalDeliveryTarget(terminalId);
    if (!target || target.kind === "shell") {
      return { ok: false, attachedImage: false, error: "Select an active agent terminal to send errors" };
    }
    if (target.kind === "agent") {
      if (target.busy) {
        return { ok: false, attachedImage: false, error: "The agent is busy. Wait for it to finish or stop it, then send." };
      }
      if (target.blocked) {
        return { ok: false, attachedImage: false, error: "The agent is waiting for approval. Answer it, then send." };
      }
    }
    const safeNote = typeof note === "string" ? note : undefined;
    const draft = formatPreviewErrorsDraft({ url: entry.url, errors: entry.errors, note: safeNote });
    const written = await writeToTerminal(this.deps, terminalId, `\x1b[200~${draft}\x1b[201~`);
    if (!written.ok) {
      return { ok: false, attachedImage: false, error: written.error ?? "Could not write preview errors to the terminal" };
    }
    return { ok: true, attachedImage: false };
  }

  /** Close every preview, drop IPC listeners and prune temp screenshots. */
  async dispose(): Promise<void> {
    if (this.disposed) return;
    this.disposed = true;
    for (const id of [...this.previews.keys()]) this.close(id);
    this.destroyStageWindow();
    this.deps.ipcMain.removeListener("preview-view:picked", this.onPicked);
    this.deps.ipcMain.removeListener("preview-view:cancel-inspect", this.onCancelInspect);
    this.deps.ipcMain.removeListener("preview-view:action-result", this.onActionResult);
    const temps = [...this.tempImages];
    this.tempImages.clear();
    await Promise.all(temps.map((path) => unlink(path).catch(() => {})));
  }

  private trackTempImage(path: string): void {
    this.tempImages.add(path);
    while (this.tempImages.size > MAX_TEMP_IMAGES) {
      const oldest = this.tempImages.values().next().value;
      if (oldest === undefined) break;
      this.tempImages.delete(oldest);
      void unlink(oldest).catch(() => {});
    }
  }

  private async isHostVerified(hostname: string): Promise<boolean> {
    if (!this.deps.resolveHostError) return true;
    const key = hostname.trim().toLowerCase();
    const now = Date.now();
    const cachedUntil = this.verifiedHosts.get(key);
    if (cachedUntil !== undefined && cachedUntil > now) return true;
    if (cachedUntil !== undefined) this.verifiedHosts.delete(key);
    const err = await this.deps.resolveHostError(key);
    if (err) return false;
    this.verifiedHosts.set(key, now + DNS_CACHE_TTL_MS);
    evictOldest(this.verifiedHosts, MAX_DNS_CACHE);
    return true;
  }

  private configureSession(partition: string, session: WebPreviewSession): void {
    if (this.configuredPartitions.has(partition)) return;
    this.configuredPartitions.add(partition);
    session.setPermissionRequestHandler((_webContents, _permission, callback) => callback(false));
    session.setPermissionCheckHandler(() => false);
    session.webRequest.onBeforeRequest?.({ urls: ["http://*/*", "https://*/*"] }, (details, callback) => {
      if (typeof details.id === "number") {
        this.requestStarts.set(details.id, Date.now());
        evictOldest(this.requestStarts, 256);
      }
      if (details.resourceType !== "mainFrame" && details.resourceType !== "subFrame") {
        callback({});
        return;
      }
      if (details.resourceType === "subFrame" && (details.url === "about:blank" || details.url === "about:srcdoc")) {
        callback({});
        return;
      }
      const normalized = normalizePreviewUrl(details.url);
      if (!normalized.ok) {
        callback({ cancel: true });
        return;
      }
      if (details.resourceType === "subFrame" && details.webContentsId !== undefined) {
        const entry = this.byWebContentsId.get(details.webContentsId);
        if (entry && isLocalhostPreviewUrl(normalized.url) && !isLocalhostPreviewUrl(entry.url)) {
          callback({ cancel: true });
          return;
        }
      }
      const host = new URL(normalized.url).hostname;
      if (isLocalhostPreviewHostname(host) || !this.deps.resolveHostError) {
        callback({});
        return;
      }
      void this.isHostVerified(host).then(
        (ok) => callback(ok ? {} : { cancel: true }),
        () => callback({ cancel: true }),
      );
    });
    session.webRequest.onCompleted({ urls: ["http://*/*", "https://*/*"] }, (details) => {
      let durationMs: number | undefined;
      if (typeof details.id === "number") {
        const startedAt = this.requestStarts.get(details.id);
        this.requestStarts.delete(details.id);
        if (startedAt !== undefined) durationMs = Math.max(0, Date.now() - startedAt);
      }
      if (details.webContentsId === undefined) return;
      const entry = this.byWebContentsId.get(details.webContentsId);
      if (!entry) return;
      this.pushNetworkLog(
        entry,
        formatPreviewNetworkLogLine({
          method: details.method,
          statusCode: details.statusCode,
          url: details.url,
          resourceType: details.resourceType,
          durationMs,
        }),
      );
      if (!Number.isFinite(details.statusCode) || details.statusCode < 400) return;
      this.pushError(
        entry,
        formatPreviewErrorLine({
          source: "network",
          message: "Request failed",
          url: details.url,
          statusCode: details.statusCode,
        }),
      );
    });
    session.webRequest.onErrorOccurred?.({ urls: ["http://*/*", "https://*/*"] }, (details) => {
      let durationMs: number | undefined;
      if (typeof details.id === "number") {
        const startedAt = this.requestStarts.get(details.id);
        this.requestStarts.delete(details.id);
        if (startedAt !== undefined) durationMs = Math.max(0, Date.now() - startedAt);
      }
      if (details.error === "net::ERR_ABORTED") return;
      if (details.webContentsId === undefined) return;
      const entry = this.byWebContentsId.get(details.webContentsId);
      if (!entry) return;
      this.pushNetworkLog(
        entry,
        formatPreviewNetworkLogLine({
          method: details.method,
          error: details.error || "FAILED",
          url: details.url,
          resourceType: details.resourceType,
          durationMs,
        }),
      );
      this.pushError(
        entry,
        formatPreviewErrorLine({
          source: "network",
          message: details.error || "Request failed",
          url: details.url,
        }),
      );
    });
  }

  private installViewEvents(entry: PreviewEntry): void {
    const webContents = entry.view.webContents;
    webContents.setWindowOpenHandler(() => ({ action: "deny" }));
    const listen = (event: string, listener: (...args: unknown[]) => void) => {
      webContents.on(event, listener);
      entry.listeners.push({ event, listener });
    };

    const blockForeignNavigation = (...args: unknown[]) => {
      const url = navigationUrl(args);
      if (url === null || isAllowedPreviewUrl(url)) return;
      preventEventDefault(args[0]);
    };
    const blockForeignFrame = (...args: unknown[]) => {
      const url = navigationUrl(args);
      if (url === null || url === "about:blank" || url === "about:srcdoc") return;
      if (!isAllowedPreviewUrl(url)) {
        preventEventDefault(args[0]);
        return;
      }
      if (isLocalhostPreviewUrl(url) && !isLocalhostPreviewUrl(entry.url)) {
        preventEventDefault(args[0]);
      }
    };
    listen("will-navigate", blockForeignNavigation);
    listen("will-redirect", blockForeignNavigation);
    listen("will-frame-navigate", blockForeignFrame);
    listen("focus", () => {
      for (const other of this.previews.values()) other.focused = false;
      entry.focused = true;
    });
    listen("blur", () => {
      entry.focused = false;
    });

    listen("did-start-loading", () => {
      entry.loading = true;
      entry.lastLoadError = null;
      this.syncBackgroundThrottling(entry);
      this.emitState(entry);
    });
    listen("did-stop-loading", () => {
      entry.loading = false;
      this.notifyWaiters(entry.loadWaiters);
      const now = Date.now();
      for (const [reqId, pending] of [...entry.pendingActions]) {
        if (!pending.resumeOnLoad) continue;
        pending.resumeOnLoad = false;
        const remaining = pending.deadlineMs - now;
        if (remaining <= 150) continue;
        try {
          entry.view.webContents.send("preview-view:action", {
            requestId: reqId,
            ...pending.payload,
            timeoutMs: Math.max(200, remaining - 100),
          });
        } catch {
          clearTimeout(pending.timer);
          entry.pendingActions.delete(reqId);
          pending.resolve({ ok: false, error: "The preview page is not available" });
        }
      }
      this.syncBackgroundThrottling(entry);
      this.emitState(entry);
    });
    listen("page-title-updated", (...args) => {
      const title = args[1];
      if (typeof title !== "string") return;
      entry.title = sanitizePreviewText(title, 120);
      this.emitState(entry);
    });
    listen("did-navigate", (...args) => {
      // A new document has a fresh preload; the old inspector and refs are gone.
      entry.inspecting = false;
      entry.title = "";
      entry.selection = null;
      for (const [reqId, pending] of [...entry.pendingActions]) {
        if (pending.payload.action === "wait") {
          if (pending.payload.ms === undefined) pending.resumeOnLoad = true;
          continue;
        }
        clearTimeout(pending.timer);
        entry.pendingActions.delete(reqId);
        pending.resolve({
          ok: false,
          error: `Preview navigated while running ${pending.payload.action}; retry on the new page`,
        });
      }
      this.syncBackgroundThrottling(entry);
      this.noteNavigated(entry, args[1]);
    });
    listen("did-navigate-in-page", (...args) => {
      if (args[2] === false) return;
      entry.loading = false;
      this.syncBackgroundThrottling(entry);
      this.notifyWaiters(entry.loadWaiters);
      this.noteNavigated(entry, args[1]);
    });
    listen("did-fail-load", (...args) => {
      if (args[1] === -3) return; // ERR_ABORTED: a superseded load, not a failure
      const description = typeof args[2] === "string" && args[2] ? args[2] : "Failed to load";
      const url = typeof args[3] === "string" ? args[3] : undefined;
      const isMainFrame = args[4] !== false;
      if (isMainFrame) {
        entry.lastLoadError = description;
        entry.loading = false;
        this.syncBackgroundThrottling(entry);
        this.notifyWaiters(entry.loadWaiters);
      }
      this.pushError(
        entry,
        formatPreviewErrorLine({ source: "load", message: description, ...(url ? { url } : {}) }),
      );
    });
    listen("render-process-gone", () => {
      entry.loading = false;
      entry.inspecting = false;
      entry.lastLoadError = "Preview page crashed";
      this.notifyWaiters(entry.loadWaiters);
      for (const [reqId, pending] of [...entry.pendingActions]) {
        clearTimeout(pending.timer);
        entry.pendingActions.delete(reqId);
        pending.resolve({ ok: false, error: "Preview page crashed; reload or reopen the preview" });
      }
      this.syncBackgroundThrottling(entry);
      this.pushError(entry, formatPreviewErrorLine({ source: "load", message: "Preview page crashed" }));
    });
    listen("devtools-opened", () => {
      entry.devToolsOpen = true;
      this.emitState(entry);
    });
    listen("devtools-closed", () => {
      entry.devToolsOpen = false;
      this.emitState(entry);
    });
    listen("console-message", (...args) => {
      const consoleEntry = readConsoleEntry(args);
      if (!consoleEntry) return;
      this.pushConsoleLog(entry, formatPreviewConsoleLogLine(consoleEntry));
      if (consoleEntry.level === "error") {
        this.pushError(
          entry,
          formatPreviewErrorLine({
            source: "console",
            message: consoleEntry.message,
            ...(consoleEntry.url ? { url: consoleEntry.url } : {}),
          }),
        );
      }
    });
    listen("context-menu", (...args) => {
      if (this.disposed || entry.inspecting || !this.deps.showContextMenu) return;
      const params = isRecord(args[1]) ? args[1] : null;
      if (!params) return;
      const rawFlags = isRecord(params.editFlags) ? params.editFlags : {};
      const x = typeof params.x === "number" && Number.isFinite(params.x) ? Math.round(params.x) : 0;
      const y = typeof params.y === "number" && Number.isFinite(params.y) ? Math.round(params.y) : 0;
      const linkURL = typeof params.linkURL === "string" && isAllowedPreviewUrl(params.linkURL) ? params.linkURL : "";
      const selectionText = typeof params.selectionText === "string" ? params.selectionText : "";
      const history = entry.view.webContents.navigationHistory;
      const alive = (): boolean => !this.disposed && this.previews.get(entry.id) === entry;
      this.deps.showContextMenu({
        previewId: entry.id,
        x,
        y,
        isEditable: params.isEditable === true,
        selectionText,
        linkURL,
        editFlags: {
          canUndo: rawFlags.canUndo === true,
          canRedo: rawFlags.canRedo === true,
          canCut: rawFlags.canCut === true,
          canCopy: rawFlags.canCopy === true,
          canPaste: rawFlags.canPaste === true,
          canSelectAll: rawFlags.canSelectAll !== false,
        },
        canGoBack: history?.canGoBack() ?? false,
        canGoForward: history?.canGoForward() ?? false,
        actions: {
          undo: () => { if (alive()) entry.view.webContents.undo?.(); },
          redo: () => { if (alive()) entry.view.webContents.redo?.(); },
          cut: () => { if (alive()) entry.view.webContents.cut?.(); },
          copy: () => { if (alive()) entry.view.webContents.copy?.(); },
          paste: () => { if (alive()) entry.view.webContents.paste?.(); },
          pasteAndMatchStyle: () => { if (alive()) entry.view.webContents.pasteAndMatchStyle?.(); },
          selectAll: () => { if (alive()) entry.view.webContents.selectAll?.(); },
          back: () => { if (alive()) this.navigateHistory(entry.id, "back"); },
          forward: () => { if (alive()) this.navigateHistory(entry.id, "forward"); },
          reload: () => { if (alive()) this.reload(entry.id); },
          inspectElement: () => { if (alive()) entry.view.webContents.inspectElement?.(x, y); },
        },
      });
    });
  }

  private noteNavigated(entry: PreviewEntry, rawUrl: unknown): void {
    if (typeof rawUrl !== "string") return;
    const normalized = normalizePreviewUrl(rawUrl);
    if (!normalized.ok) return;
    entry.url = normalized.url;
    this.emitState(entry);
  }

  private async capturePicked(
    entry: PreviewEntry,
    payload: { kind: "element" | "region"; selector: string; tag: string; text: string; rect: WebPreviewRect },
  ): Promise<void> {
    let png: Buffer | null = null;
    try {
      const crop = clampCrop(payload.rect, this.viewportBounds(entry));
      const image =
        crop.width > 0 && crop.height > 0
          ? await entry.view.webContents.capturePage(crop)
          : await entry.view.webContents.capturePage();
      const bytes = image.toPNG();
      png = bytes.length > 0 ? Buffer.from(bytes) : null;
    } catch {
      this.pushError(entry, formatPreviewErrorLine({ source: "load", message: "Could not capture the selected element" }));
    }
    if (!this.previews.has(entry.id)) return;
    entry.selection = { payload: { ...payload, url: entry.url }, png };
    this.deps.emitPicked({
      previewId: entry.id,
      kind: payload.kind,
      selector: payload.selector,
      tag: payload.tag,
      text: payload.text,
      rect: payload.rect,
      url: entry.url,
      hasScreenshot: png !== null,
    });
    this.emitState(entry);
  }

  private syncBackgroundThrottling(entry: PreviewEntry): void {
    const shouldThrottle =
      !entry.visible && !entry.loading && entry.pendingActions.size === 0 && entry.activeCaptures === 0;
    if (entry.throttled === shouldThrottle) return;
    entry.throttled = shouldThrottle;
    try {
      entry.view.webContents.setBackgroundThrottling?.(shouldThrottle);
    } catch {
      /* ignore throttling failures on destroyed/mock views */
    }
  }

  private notifyWaiters(waiters: Set<() => void>): void {
    for (const waiter of [...waiters]) waiter();
  }

  private pushConsoleLog(entry: PreviewEntry, line: string): void {
    entry.consoleLogs.push(line);
    while (entry.consoleLogs.length > MAX_PREVIEW_CONSOLE_LOGS) entry.consoleLogs.shift();
  }

  private pushNetworkLog(entry: PreviewEntry, line: string): void {
    entry.networkLogs.push(line);
    while (entry.networkLogs.length > MAX_PREVIEW_NETWORK_LOGS) entry.networkLogs.shift();
  }

  private pushError(entry: PreviewEntry, line: string): void {
    entry.errors.push(line);
    while (entry.errors.length > MAX_PREVIEW_ERRORS) entry.errors.shift();
    this.emitState(entry);
  }

  private emitState(entry: PreviewEntry): void {
    if (this.disposed) return;
    const history = entry.view.webContents.navigationHistory;
    this.deps.emitState({
      previewId: entry.id,
      projectId: entry.projectId,
      url: entry.url,
      title: entry.title,
      loading: entry.loading,
      ...(history ? { canGoBack: history.canGoBack(), canGoForward: history.canGoForward() } : {}),
      devToolsOpen: entry.devToolsOpen,
      persistent: entry.persistent,
      ...(entry.handoff ? { handoff: { reason: entry.handoff.reason } } : {}),
      viewport: entry.viewport,
      errorCount: entry.errors.length,
      errors: [...entry.errors],
      inspecting: entry.inspecting,
      canSend: entry.selection !== null,
      ...(entry.selection === null ? { sendHint: "Inspect an element to send visual context" } : {}),
    });
  }
}
