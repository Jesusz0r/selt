import { afterEach, describe, expect, it, vi } from "vitest";
import { mkdtempSync, readFileSync, rmSync, statSync } from "node:fs";
import { MAX_PENDING_IMAGES } from "../../../agent-core/host.ts";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  MAX_OPEN_PREVIEWS,
  WebPreviewManager,
  type WebPreviewBeforeRequestDetails,
  type WebPreviewContextMenuRequest,
  type WebPreviewDeps,
  type WebPreviewErrorRequestDetails,
  type WebPreviewIpcEvent,
  type WebPreviewIpcListener,
  type WebPreviewIpcMain,
  type WebPreviewRequestDetails,
  type WebPreviewSession,
  type WebPreviewStageWindow,
  type WebPreviewTerminalTarget,
  type WebPreviewView,
  type WebPreviewWindow,
} from "../../../electron/web-preview.ts";
import {
  formatPreviewSelectionDraft,
  isAllowedPreviewUrl,
  isLocalhostPreviewUrl,
  MAX_PREVIEW_ERRORS,
  MAX_PREVIEW_ERROR_BYTES,
  MAX_PREVIEW_SELECTOR_CHARS,
  MAX_PREVIEW_TEXT_CHARS,
  normalizePreviewUrl,
  PREVIEW_SELECTION_FOOTER,
  PREVIEW_SELECTION_HEADER,
  PreviewSuspensionCoordinator,
  scalePreviewBounds,
  truncateUtf8Bytes,
} from "../../../shared/web-preview.ts";
import type { WebPreviewPickedElement, WebPreviewState } from "../../../shared/types.ts";

class FakeWebContents {
  readonly id: number;
  readonly handlers = new Map<string, Set<(...args: unknown[]) => void>>();
  readonly sent: Array<{ channel: string; args: unknown[] }> = [];
  readonly inputEvents: Array<{ type: "mouseMove"; x: number; y: number }> = [];
  readonly captured: Array<{ x: number; y: number; width: number; height: number } | undefined> = [];
  readonly loaded: string[] = [];
  windowOpenHandler: ((details: { url: string }) => { action: "deny" }) | null = null;
  closed = false;
  reloaded = false;
  devToolsOpened = false;
  devToolsOpenCalls: Array<{ mode?: string } | undefined> = [];
  devToolsCloseCalls = 0;
  backgroundThrottlingCalls: boolean[] = [];
  invalidateCalls = 0;
  focused = false;
  editCalls = { undo: 0, redo: 0, cut: 0, copy: 0, paste: 0, pasteAndMatchStyle: 0, selectAll: 0 };
  inspectedCoords: Array<{ x: number; y: number }> = [];
  canGoBack = false;
  canGoForward = false;
  wentBack = 0;
  wentForward = 0;
  goBackError: Error | null = null;
  goForwardError: Error | null = null;
  readonly navigationHistory = {
    canGoBack: () => this.canGoBack,
    goBack: () => {
      if (this.goBackError) throw this.goBackError;
      this.wentBack += 1;
    },
    canGoForward: () => this.canGoForward,
    goForward: () => {
      if (this.goForwardError) throw this.goForwardError;
      this.wentForward += 1;
    },
  };

  sendInputEvent(event: { type: "mouseMove"; x: number; y: number }): void {
    this.inputEvents.push(event);
  }

  setBackgroundThrottling(allowed: boolean): void {
    this.backgroundThrottlingCalls.push(allowed);
  }

  invalidate(): void {
    this.invalidateCalls += 1;
  }

  isFocused(): boolean {
    return this.focused;
  }

  undo(): void { this.editCalls.undo += 1; }
  redo(): void { this.editCalls.redo += 1; }
  cut(): void { this.editCalls.cut += 1; }
  copy(): void { this.editCalls.copy += 1; }
  paste(): void { this.editCalls.paste += 1; }
  pasteAndMatchStyle(): void { this.editCalls.pasteAndMatchStyle += 1; }
  selectAll(): void { this.editCalls.selectAll += 1; }
  inspectElement(x: number, y: number): void { this.inspectedCoords.push({ x, y }); }

  openDevTools(options?: { mode: "detach" }): void {
    this.devToolsOpenCalls.push(options);
    this.devToolsOpened = true;
  }

  closeDevTools(): void {
    this.devToolsCloseCalls += 1;
    this.devToolsOpened = false;
  }

  isDevToolsOpened(): boolean {
    return this.devToolsOpened;
  }

  constructor(id: number) {
    this.id = id;
  }

  setWindowOpenHandler(handler: (details: { url: string }) => { action: "deny" }): void {
    this.windowOpenHandler = handler;
  }

  on(event: string, listener: (...args: unknown[]) => void): void {
    const set = this.handlers.get(event) ?? new Set();
    set.add(listener);
    this.handlers.set(event, set);
  }

  removeListener(event: string, listener: (...args: unknown[]) => void): void {
    this.handlers.get(event)?.delete(listener);
  }

  loadURL(url: string): Promise<void> {
    this.loaded.push(url);
    return Promise.resolve();
  }

  reload(): void {
    this.reloaded = true;
  }

  capturePage(rect?: { x: number; y: number; width: number; height: number }): Promise<{ toPNG(): Buffer; getSize(): { width: number; height: number } }> {
    this.captured.push(rect);
    return Promise.resolve({ toPNG: () => Buffer.from("fake-png"), getSize: () => ({ width: 10, height: 10 }) });
  }

  send(channel: string, ...args: unknown[]): void {
    this.sent.push({ channel, args });
  }

  close(): void {
    this.closed = true;
  }

  emit(event: string, ...args: unknown[]): void {
    for (const listener of [...(this.handlers.get(event) ?? [])]) listener(...args);
  }
}

class FakeView {
  readonly webContents: FakeWebContents;
  visible = false;
  bounds = { x: 0, y: 0, width: 0, height: 0 };

  constructor(id: number) {
    this.webContents = new FakeWebContents(id);
  }

  setVisible(visible: boolean): void {
    this.visible = visible;
  }

  setBounds(bounds: { x: number; y: number; width: number; height: number }): void {
    this.bounds = bounds;
  }
}

class FakeSession {
  permissionRequestHandler:
    | ((webContents: unknown, permission: string, callback: (granted: boolean) => void) => void)
    | null = null;
  permissionCheckHandler: ((webContents: unknown, permission: string) => boolean) | null = null;
  completedListener: ((details: WebPreviewRequestDetails) => void) | null = null;
  completedFilter: { urls: string[] } | null = null;
  beforeRequestListener:
    | ((details: WebPreviewBeforeRequestDetails, callback: (response: { cancel?: boolean }) => void) => void)
    | null = null;
  errorOccurredListener: ((details: WebPreviewErrorRequestDetails) => void) | null = null;
  requestHandlerInstalls = 0;
  clearedStorage = 0;
  clearedCache = 0;
  readonly webRequest: WebPreviewSession["webRequest"];

  async clearStorageData(): Promise<void> {
    this.clearedStorage += 1;
  }

  async clearCache(): Promise<void> {
    this.clearedCache += 1;
  }

  constructor() {
    this.webRequest = {
      onBeforeRequest: (_filter, listener) => {
        this.beforeRequestListener = listener;
      },
      onCompleted: (filter, listener) => {
        this.completedFilter = filter;
        this.completedListener = listener;
      },
      onErrorOccurred: (_filter, listener) => {
        this.errorOccurredListener = listener;
      },
    };
  }

  setPermissionRequestHandler(
    handler: ((webContents: unknown, permission: string, callback: (granted: boolean) => void) => void) | null,
  ): void {
    this.requestHandlerInstalls += 1;
    this.permissionRequestHandler = handler;
  }

  setPermissionCheckHandler(handler: ((webContents: unknown, permission: string) => boolean) | null): void {
    this.permissionCheckHandler = handler;
  }
}

class FakeIpcMain implements WebPreviewIpcMain {
  readonly listeners = new Map<string, Set<WebPreviewIpcListener>>();

  on(channel: string, listener: WebPreviewIpcListener): void {
    const set = this.listeners.get(channel) ?? new Set();
    set.add(listener);
    this.listeners.set(channel, set);
  }

  removeListener(channel: string, listener: WebPreviewIpcListener): void {
    this.listeners.get(channel)?.delete(listener);
  }

  emit(channel: string, event: WebPreviewIpcEvent, ...args: unknown[]): void {
    for (const listener of [...(this.listeners.get(channel) ?? [])]) listener(event, ...args);
  }
}

interface FakeWindow extends WebPreviewWindow {
  readonly added: WebPreviewView[];
  readonly removed: WebPreviewView[];
  zoom: number;
}

function makeWindow(): FakeWindow {
  const added: WebPreviewView[] = [];
  const removed: WebPreviewView[] = [];
  const win: FakeWindow = {
    added,
    removed,
    zoom: 1,
    contentView: {
      addChildView: (view) => added.push(view),
      removeChildView: (view) => removed.push(view),
    },
    webContents: { getZoomFactor: () => win.zoom },
  };
  return win;
}

interface FakeStageWindow extends WebPreviewStageWindow {
  readonly children: Set<WebPreviewView>;
  readonly contentSizes: Array<{ width: number; height: number }>;
  destroyed: boolean;
}

function makeStageWindow(initial: { width: number; height: number }): FakeStageWindow {
  const children = new Set<WebPreviewView>();
  const contentSizes = [{ width: initial.width, height: initial.height }];
  const win: FakeStageWindow = {
    children,
    contentSizes,
    destroyed: false,
    contentView: {
      addChildView: (view) => {
        children.add(view);
      },
      removeChildView: (view) => {
        children.delete(view);
      },
    },
    setContentSize: (width, height) => {
      contentSizes.push({ width, height });
    },
    isDestroyed: () => win.destroyed,
    destroy: () => {
      win.destroyed = true;
      children.clear();
    },
  };
  return win;
}

interface Harness {
  manager: WebPreviewManager;
  window: FakeWindow;
  stageWindows: FakeStageWindow[];
  ipc: FakeIpcMain;
  sessions: Map<string, FakeSession>;
  views: FakeView[];
  viewOptions: Array<{ preload: string; session: WebPreviewSession }>;
  states: WebPreviewState[];
  picked: WebPreviewPickedElement[];
  contextMenus: WebPreviewContextMenuRequest[];
  attached: Array<{ terminalId: string; png: Buffer; mediaType: string }>;
  written: Array<{ terminalId: string; data: string }>;
  target: { value: WebPreviewTerminalTarget | null };
  tempDir: string;
}

const tempDirs: string[] = [];
afterEach(() => {
  for (const dir of tempDirs.splice(0)) rmSync(dir, { recursive: true, force: true });
});

function harness(opts?: { withStageWindow?: boolean }): Harness {
  const tempDir = mkdtempSync(join(tmpdir(), "selt-web-preview-"));
  tempDirs.push(tempDir);
  const window = makeWindow();
  const stageWindows: FakeStageWindow[] = [];
  const ipc = new FakeIpcMain();
  const sessions = new Map<string, FakeSession>();
  const views: FakeView[] = [];
  const viewOptions: Array<{ preload: string; session: WebPreviewSession }> = [];
  const states: WebPreviewState[] = [];
  const picked: WebPreviewPickedElement[] = [];
  const contextMenus: WebPreviewContextMenuRequest[] = [];
  const attached: Array<{ terminalId: string; png: Buffer; mediaType: string }> = [];
  const written: Array<{ terminalId: string; data: string }> = [];
  const target: { value: WebPreviewTerminalTarget | null } = { value: null };
  let webContentsSeq = 0;
  let previewSeq = 0;
  const deps: WebPreviewDeps = {
    sessionForPartition: (partition) => {
      const existing = sessions.get(partition);
      if (existing) return existing;
      const created = new FakeSession();
      sessions.set(partition, created);
      return created;
    },
    createView: (viewOpts) => {
      viewOptions.push(viewOpts);
      const view = new FakeView(++webContentsSeq);
      views.push(view);
      return view;
    },
    ...(opts?.withStageWindow
      ? {
          createStageWindow: (size: { width: number; height: number }) => {
            const stage = makeStageWindow(size);
            stageWindows.push(stage);
            return stage;
          },
        }
      : {}),
    ipcMain: ipc,
    emitState: (state) => states.push(state),
    emitPicked: (element) => picked.push(element),
    showContextMenu: (req) => contextMenus.push(req),
    getTerminalDeliveryTarget: () => target.value,
    attachAgentImage: async (terminalId, png, mediaType) => {
      attached.push({ terminalId, png, mediaType });
      return { ok: true };
    },
    writeTerminal: (terminalId, data) => {
      written.push({ terminalId, data });
      return { ok: true };
    },
    tempDir: () => tempDir,
    randomId: () => `preview-${++previewSeq}`,
  };
  const manager = new WebPreviewManager({ window, preloadPath: "/app/web-preview-preload.cjs", deps });
  return {
    manager,
    window,
    stageWindows,
    ipc,
    sessions,
    views,
    viewOptions,
    states,
    picked,
    contextMenus,
    attached,
    written,
    target,
    tempDir,
  };
}

async function openPreview(h: Harness, url = "http://localhost:3000"): Promise<{ id: string; view: FakeView }> {
  const result = await h.manager.open("proj-1", url);
  if (!result.ok) throw new Error(result.error);
  const view = h.views[h.views.length - 1]!;
  return { id: result.previewId, view };
}

/** Stage a selection through the real inspector IPC path. */
async function pickElement(
  h: Harness,
  id: string,
  view: FakeView,
  rect = { x: 5, y: 10, width: 120, height: 80 },
): Promise<void> {
  h.manager.setBounds(id, { x: 0, y: 0, width: 400, height: 300, visible: true });
  expect(h.manager.setInspect(id, true)).toEqual({ ok: true });
  const before = h.picked.length;
  h.ipc.emit(
    "preview-view:picked",
    { sender: { id: view.webContents.id } },
    { selector: "#hero", tag: "div", text: "Hello", rect },
  );
  await vi.waitFor(() => expect(h.picked.length).toBe(before + 1));
}

describe("normalizePreviewUrl", () => {
  it("accepts localhost, loopback, IPv6, wildcard, *.localhost, and public external https:// URLs", () => {
    for (const raw of [
      "localhost:3000",
      "http://127.0.0.1:5175/a?b=1",
      "http://[::1]:8080",
      "http://app.localhost:4000",
      "0.0.0.0:3000",
      "https://localhost:8443/secure",
      "https://example.com/signup",
    ]) {
      expect(isAllowedPreviewUrl(raw), raw).toBe(true);
    }
    expect(isLocalhostPreviewUrl("http://localhost:3000/")).toBe(true);
    expect(isLocalhostPreviewUrl("https://example.com/signup")).toBe(false);
    expect(normalizePreviewUrl("0.0.0.0:3000")).toMatchObject({ ok: true, url: "http://localhost:3000/" });
    expect(normalizePreviewUrl("localhost:3000")).toMatchObject({ ok: true, url: "http://localhost:3000/" });
  });

  it("rejects external http://, private/SSRF hosts, non-http schemes, credentials, and control characters", () => {
    for (const raw of [
      "http://example.com",
      "https://10.0.0.1/admin",
      "https://169.254.169.254/latest/meta-data",
      "https://192.168.1.1/",
      "https://172.16.0.1/",
      "https://[::ffff:169.254.169.254]/",
      "https://[64:ff9b::127.0.0.1]/",
      "https://[fe80::1]/",
      "https://metadata.google.internal/",
      "file:///etc/passwd",
      "selt-media:foo",
      "javascript:alert(1)",
      "data:text/html,<h1>x</h1>",
      "http://user:pass@localhost:3000",
      "https://user:pass@example.com",
      "http://localhost.evil.com",
      "http://evil.com.localhost.evil.com",
      "http://localhost:3000/\u0001",
      "",
    ]) {
      expect(isAllowedPreviewUrl(raw), JSON.stringify(raw)).toBe(false);
    }
  });

  it("carries a compact display URL", () => {
    expect(normalizePreviewUrl("localhost:3000")).toMatchObject({ displayUrl: "http://localhost:3000" });
    expect(normalizePreviewUrl("localhost:3000/page?q=1#h")).toMatchObject({
      displayUrl: "http://localhost:3000/page?q=1#h",
    });
  });
});

describe("preview text helpers", () => {
  it("caps UTF-8 bytes without splitting a code point", () => {
    expect(truncateUtf8Bytes("abc", 10)).toBe("abc");
    expect(truncateUtf8Bytes("aé😀", 3)).toBe("aé");
    expect(truncateUtf8Bytes("😀😀", 4)).toBe("😀");
    expect(truncateUtf8Bytes("abc", 0)).toBe("");
  });

  it("formats one bounded error line without headers or page HTML", () => {
    const line = formatPreviewSelectionDraft({
      selector: "#a",
      tag: "div",
      text: "",
      rect: { x: 0, y: 0, width: 1, height: 1 },
      url: "http://localhost:3000/",
      errors: ["[network] HTTP 404 http://localhost:3000/missing?q=1"],
    });
    expect(line).toContain("[network] HTTP 404");
    expect(line).not.toContain("cookie");
  });
});

describe("formatPreviewSelectionDraft", () => {
  it("frames untrusted data, strips control sequences, and caps every field", () => {
    const draft = formatPreviewSelectionDraft({
      selector: `\u001b[31m#main\u001b[0m${"x".repeat(400)}`,
      tag: "DIV",
      text: `\u001b]0;title\u0007Hello\u0000 world${"y".repeat(400)}`,
      rect: { x: 10.4, y: -2.6, width: 120.2, height: 0.4 },
      url: "http://localhost:3000/page?token=1#secret",
      note: "/compact\u001b[2J please",
      imagePath: "/tmp/shot.png",
      errors: Array.from({ length: 12 }, (_, index) => `err-${index} ${"z".repeat(600)}`),
    });

    expect(draft.startsWith(PREVIEW_SELECTION_HEADER)).toBe(true);
    expect(draft.endsWith(PREVIEW_SELECTION_FOOTER)).toBe(true);
    expect(draft.startsWith("/")).toBe(false);
    expect(draft.startsWith("!")).toBe(false);
    for (const line of draft.split("\n")) {
      expect(line).not.toMatch(/[\u0000-\u0008\u000b-\u001f\u007f]/);
    }

    const lines = draft.split("\n");
    const selector = lines.find((line) => line.startsWith("selector: "))!.slice("selector: ".length);
    expect(selector.length).toBeLessThanOrEqual(MAX_PREVIEW_SELECTOR_CHARS);
    expect(selector.startsWith("#main")).toBe(true);
    const text = lines.find((line) => line.startsWith("text: "))!.slice("text: ".length);
    expect(text.length).toBeLessThanOrEqual(MAX_PREVIEW_TEXT_CHARS);
    expect(text).toContain("Hello world");

    expect(draft).toContain("bounds: 120x0 at 10, -3");
    expect(draft).toContain("http://localhost:3000/page?token=1");
    expect(draft).not.toContain("#secret");
    expect(draft).toContain("note: /compact please");
    expect(draft).toContain("image: /tmp/shot.png");

    const errors = lines.filter((line) => line.startsWith("- "));
    expect(errors).toHaveLength(MAX_PREVIEW_ERRORS);
    expect(errors[0]).toContain("err-2");
    for (const error of errors) {
      expect(Buffer.byteLength(error.slice(2), "utf8")).toBeLessThanOrEqual(MAX_PREVIEW_ERROR_BYTES);
    }
  });
});

describe("scalePreviewBounds", () => {
  it("scales by zoom and clamps to non-negative integers", () => {
    expect(scalePreviewBounds({ x: 5, y: 6, width: 100, height: 50, visible: true }, 2)).toEqual({
      x: 10,
      y: 12,
      width: 200,
      height: 100,
    });
    expect(scalePreviewBounds({ x: -5, y: -6, width: -1, height: 0, visible: true }, 1.5)).toEqual({
      x: 0,
      y: 0,
      width: 0,
      height: 0,
    });
    expect(scalePreviewBounds({ x: 1, y: 1, width: 10, height: 10, visible: true }, Number.NaN)).toEqual({
      x: 1,
      y: 1,
      width: 10,
      height: 10,
    });
  });
});

describe("PreviewSuspensionCoordinator", () => {
  it("stacks reasons and only restores when every reason resumed", () => {
    const coordinator = new PreviewSuspensionCoordinator();
    const transitions: boolean[] = [];
    const unsubscribe = coordinator.onChange((suspended) => transitions.push(suspended));
    coordinator.suspend("modal");
    coordinator.suspend("review");
    expect(coordinator.isSuspended).toBe(true);
    expect(coordinator.reasons.has("modal")).toBe(true);
    coordinator.resume("modal");
    expect(coordinator.isSuspended).toBe(true);
    coordinator.resume("modal");
    expect(coordinator.isSuspended).toBe(true);
    coordinator.resume("review");
    expect(coordinator.isSuspended).toBe(false);
    expect(transitions).toEqual([true, false]);
    unsubscribe();
    coordinator.suspend("modal");
    expect(transitions).toEqual([true, false]);
  });
});

describe("WebPreviewManager", () => {
  it("creates views in an isolated partition that denies every permission", async () => {
    const h = harness();
    const first = await openPreview(h);
    const session = h.sessions.get("selt-preview:proj-1")!;
    expect(session).toBeDefined();
    expect(h.viewOptions[0]).toMatchObject({ preload: "/app/web-preview-preload.cjs", session });
    expect(first.view.visible).toBe(false);
    expect(first.view.bounds).toEqual({ x: 0, y: 0, width: 0, height: 0 });

    const grant = vi.fn();
    session.permissionRequestHandler!(null, "media", grant);
    expect(grant).toHaveBeenCalledWith(false);
    expect(session.permissionCheckHandler!(null, "media")).toBe(false);
    expect(session.completedFilter).toEqual({ urls: ["http://*/*", "https://*/*"] });

    await openPreview(h);
    expect(session.requestHandlerInstalls).toBe(1);
  });

  it("allows https external + localhost navigation and blocks unsafe redirects and window.open", async () => {
    const h = harness();
    const { view } = await openPreview(h);
    const wc = view.webContents;
    expect(wc.windowOpenHandler!({ url: "https://example.com" })).toEqual({ action: "deny" });

    const allowedExternal = { preventDefault: vi.fn(), url: "https://example.com" };
    wc.emit("will-navigate", allowedExternal, "https://example.com");
    expect(allowedExternal.preventDefault).not.toHaveBeenCalled();

    const blockedHttp = { preventDefault: vi.fn(), url: "http://example.com" };
    wc.emit("will-navigate", blockedHttp, "http://example.com");
    expect(blockedHttp.preventDefault).toHaveBeenCalledTimes(1);

    const allowed = { preventDefault: vi.fn(), url: "http://localhost:3000/page" };
    wc.emit("will-navigate", allowed, "http://localhost:3000/page");
    expect(allowed.preventDefault).not.toHaveBeenCalled();

    const redirect = { preventDefault: vi.fn(), url: "file:///etc/passwd" };
    wc.emit("will-redirect", redirect);
    expect(redirect.preventDefault).toHaveBeenCalledTimes(1);

    const ssrfRedirect = { preventDefault: vi.fn(), url: "https://169.254.169.254/" };
    wc.emit("will-redirect", ssrfRedirect);
    expect(ssrfRedirect.preventDefault).toHaveBeenCalledTimes(1);

    const frame = { preventDefault: vi.fn(), url: "selt-media:foo" };
    wc.emit("will-frame-navigate", frame);
    expect(frame.preventDefault).toHaveBeenCalledTimes(1);

    const blankFrame = { preventDefault: vi.fn(), url: "about:blank" };
    wc.emit("will-frame-navigate", blankFrame);
    expect(blankFrame.preventDefault).not.toHaveBeenCalled();
  });

  it("keeps at most one preview view visible and scales by zoom", async () => {
    const h = harness();
    h.window.zoom = 2;
    const a = await openPreview(h);
    const b = await openPreview(h);
    h.manager.setBounds(a.id, { x: 5, y: 6, width: 100, height: 50, visible: true });
    expect(a.view.visible).toBe(true);
    expect(a.view.bounds).toEqual({ x: 10, y: 12, width: 200, height: 100 });
    h.manager.setBounds(b.id, { x: 3, y: 4, width: 30, height: 20, visible: true });
    expect(a.view.visible).toBe(false);
    expect(b.view.visible).toBe(true);
    expect(b.view.bounds).toEqual({ x: 6, y: 8, width: 60, height: 40 });
    h.manager.setBounds(b.id, { x: 0, y: 0, width: 0, height: 0, visible: true });
    expect(b.view.visible).toBe(false);
    h.manager.setBounds(a.id, { x: 0, y: 0, width: 10, height: 10, visible: false });
    expect(a.view.visible).toBe(false);
  });

  it("accepts picks only from the inspecting preview's webContents and crops the capture", async () => {
    const h = harness();
    const { id, view } = await openPreview(h);
    const wc = view.webContents;
    const payload = { selector: "#hero", tag: "div", text: "Hi", rect: { x: 5, y: 10, width: 120, height: 80 } };

    h.ipc.emit("preview-view:picked", { sender: { id: wc.id + 1 } }, payload);
    h.ipc.emit("preview-view:picked", { sender: { id: wc.id } }, payload);
    expect(wc.captured).toHaveLength(0);
    expect(h.picked).toHaveLength(0);

    await pickElement(h, id, view);
    expect(wc.captured).toEqual([{ x: 5, y: 10, width: 120, height: 80 }]);
    expect(h.picked[0]).toMatchObject({
      previewId: id,
      selector: "#hero",
      tag: "div",
      hasScreenshot: true,
      url: "http://localhost:3000/",
    });
    expect(h.states.at(-1)).toMatchObject({ canSend: true, inspecting: false });
  });

  it("clamps the crop to the view and falls back to a full capture for an empty rect", async () => {
    const h = harness();
    const first = await openPreview(h);
    await pickElement(h, first.id, first.view, { x: -20, y: -10, width: 1000, height: 1000 });
    expect(first.view.webContents.captured[0]).toEqual({ x: 0, y: 0, width: 400, height: 300 });

    const second = await openPreview(h);
    await pickElement(h, second.id, second.view, { x: 20, y: 20, width: 0, height: 0 });
    expect(second.view.webContents.captured[0]).toBeUndefined();
  });

  it("cancels inspect on Escape without staging a pick", async () => {
    const h = harness();
    const { id, view } = await openPreview(h);
    h.manager.setInspect(id, true);
    h.ipc.emit("preview-view:cancel-inspect", { sender: { id: view.webContents.id } });
    expect(h.states.at(-1)).toMatchObject({ inspecting: false });
    h.ipc.emit(
      "preview-view:picked",
      { sender: { id: view.webContents.id } },
      { selector: "#a", tag: "div", text: "", rect: { x: 0, y: 0, width: 1, height: 1 } },
    );
    await Promise.resolve();
    expect(h.picked).toHaveLength(0);
  });

  it("records only >= 400 network responses, capped, with path and query", async () => {
    const h = harness();
    const { id, view } = await openPreview(h);
    const session = h.sessions.get("selt-preview:proj-1")!;
    session.completedListener!({
      url: "http://localhost:3000/api/items?page=2#frag",
      statusCode: 200,
      webContentsId: view.webContents.id,
    });
    expect(h.states.at(-1)?.errorCount).toBe(0);
    session.completedListener!({
      url: "http://localhost:3000/api/items?page=2#frag",
      statusCode: 404,
      webContentsId: view.webContents.id,
    });
    expect(h.states.at(-1)?.errorCount).toBe(1);

    await pickElement(h, id, view);
    h.target.value = {
      kind: "agent",
      busy: false,
      blocked: false,
      sessionFile: "/tmp/session.jsonl",
      pendingImageCount: 0,
    };
    expect((await h.manager.sendSelection(id, "term-1")).ok).toBe(true);
    const draft = h.written[0]!.data;
    expect(draft).toContain("[network] Request failed (HTTP 404)");
    expect(draft).toContain("http://localhost:3000/api/items?page=2");
    expect(draft).not.toContain("#frag");

    for (let index = 0; index < 12; index += 1) {
      session.completedListener!({
        url: `http://localhost:3000/e${index}`,
        statusCode: 500,
        webContentsId: view.webContents.id,
      });
    }
    expect(h.states.at(-1)?.errorCount).toBe(MAX_PREVIEW_ERRORS);
    expect((await h.manager.sendSelection(id, "term-1")).ok).toBe(true);
    expect(h.written[1]!.data.split("\n").filter((line) => line.startsWith("- "))).toHaveLength(
      MAX_PREVIEW_ERRORS,
    );
  });

  it("records console errors only", async () => {
    const h = harness();
    const { view } = await openPreview(h);
    const wc = view.webContents;
    wc.emit("console-message", { level: "warning", message: "warn", sourceId: "http://localhost:3000/a.js" }, 2, "warn", 1, "http://localhost:3000/a.js");
    expect(h.states.at(-1)?.errorCount).toBe(0);
    wc.emit("console-message", { level: "error", message: "boom", sourceId: "http://localhost:3000/a.js" }, 3, "boom", 2, "http://localhost:3000/a.js");
    expect(h.states.at(-1)?.errorCount).toBe(1);
  });

  it("caps open previews per manager", async () => {
    const h = harness();
    for (let index = 0; index < MAX_OPEN_PREVIEWS; index += 1) await openPreview(h);
    const overflow = await h.manager.open("proj-1", "http://localhost:3000");
    expect(overflow.ok).toBe(false);
    if (!overflow.ok) expect(overflow.error).toContain(String(MAX_OPEN_PREVIEWS));
  });

  describe("sendSelection", () => {
    it("gates agent delivery on busy, blocked, persistence, and image capacity", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);
      await pickElement(h, id, view);
      const blockedTargets: WebPreviewTerminalTarget[] = [
        { kind: "agent", busy: true, blocked: false, sessionFile: "/tmp/s.jsonl", pendingImageCount: 0 },
        { kind: "agent", busy: false, blocked: true, sessionFile: "/tmp/s.jsonl", pendingImageCount: 0 },
        { kind: "agent", busy: false, blocked: false, sessionFile: null, pendingImageCount: 0 },
        { kind: "agent", busy: false, blocked: false, sessionFile: "/tmp/s.jsonl", pendingImageCount: MAX_PENDING_IMAGES },
      ];
      for (const target of blockedTargets) {
        h.target.value = target;
        const result = await h.manager.sendSelection(id, "term-1");
        expect(result.ok).toBe(false);
        expect(result.attachedImage).toBe(false);
        expect(result.error?.length).toBeGreaterThan(0);
      }
      expect(h.attached).toHaveLength(0);
      expect(h.written).toHaveLength(0);
    });

    it("attaches the PNG and pastes the tagged draft into a ready agent terminal", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);
      await pickElement(h, id, view);
      h.target.value = {
        kind: "agent",
        busy: false,
        blocked: false,
        sessionFile: "/tmp/s.jsonl",
        pendingImageCount: 3,
      };
      const result = await h.manager.sendSelection(id, "term-1", "make it blue");
      expect(result).toEqual({ ok: true, attachedImage: true });
      expect(h.attached).toHaveLength(1);
      expect(h.attached[0]!.mediaType).toBe("image/png");
      const data = h.written[0]!.data;
      expect(data.startsWith("\x1b[200~[Web Preview selection")).toBe(true);
      expect(data.endsWith("\x1b[201~\x1b[201~")).toBe(true);
      expect(data).not.toContain("\r");
      expect(data).toContain("note: make it blue");
    });

    it("writes a private temp PNG for an external CLI and prunes it on dispose", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);
      await pickElement(h, id, view);
      h.target.value = {
        kind: "external-cli",
        busy: false,
        blocked: false,
        sessionFile: null,
        pendingImageCount: 0,
      };
      const result = await h.manager.sendSelection(id, "term-2");
      expect(result).toEqual({ ok: true, attachedImage: false });
      const data = h.written[0]!.data;
      expect(data.startsWith("\x1b[200~")).toBe(true);
      expect(data.endsWith("\x1b[201~")).toBe(true);
      expect(data).not.toContain("\r");
      const imagePath = /image: (\S+)/.exec(data)![1]!;
      expect(imagePath.startsWith(h.tempDir)).toBe(true);
      expect(statSync(imagePath).mode & 0o777).toBe(0o600);
      expect(readFileSync(imagePath)).toEqual(Buffer.from("fake-png"));
      await h.manager.dispose();
      expect(() => statSync(imagePath)).toThrow();
      expect(h.ipc.listeners.get("preview-view:picked")?.size ?? 0).toBe(0);
      expect(h.window.removed).toHaveLength(1);
      expect(view.webContents.closed).toBe(true);
    });

    it("rejects a plain shell terminal", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);
      await pickElement(h, id, view);
      h.target.value = { kind: "shell", busy: false, blocked: false, sessionFile: null, pendingImageCount: 0 };
      const result = await h.manager.sendSelection(id, "term-3");
      expect(result).toEqual({
        ok: false,
        attachedImage: false,
        error: "Select an active agent terminal to send visual context",
      });
    });

    it("requires a staged selection", async () => {
      const h = harness();
      const { id } = await openPreview(h);
      const result = await h.manager.sendSelection(id, "term-1");
      expect(result.ok).toBe(false);
      expect(result.error).toContain("Pick an element");
    });
  });

  it("closes one project's previews without touching another project", async () => {
    const h = harness();
    const first = await openPreview(h);
    const second = await h.manager.open("proj-2", "http://localhost:3001");
    if (!second.ok) throw new Error(second.error);
    h.manager.closeProject("proj-1");
    expect(first.view.webContents.closed).toBe(true);
    expect(h.window.removed).toHaveLength(1);
    const third = h.views.find((view) => view.webContents.id !== first.view.webContents.id)!;
    expect(third.webContents.closed).toBe(false);
  });

  describe("agent control & screenshot capture", () => {
    it("resolves project previews with visible preference and rejects cross-project ids", async () => {
      const h = harness();
      const first = await openPreview(h, "http://localhost:3000");
      const second = await openPreview(h, "http://localhost:3001");
      const other = await h.manager.open("proj-2", "http://localhost:3002");
      if (!other.ok) throw new Error(other.error);

      expect(h.manager.isVisible(first.id)).toBe(false);
      expect(h.manager.getProjectPreviewId("proj-1")).toBe(second.id);
      h.manager.setBounds(first.id, { x: 0, y: 0, width: 800, height: 600, visible: true });
      expect(h.manager.isVisible(first.id)).toBe(true);
      expect(h.manager.getProjectPreviewId("proj-1")).toBe(first.id);
      h.manager.setBounds(first.id, { x: 0, y: 0, width: 800, height: 600, visible: false });
      expect(h.manager.isVisible(first.id)).toBe(false);
      expect(h.manager.getProjectPreviewId("proj-1", other.previewId)).toBeNull();
      expect(h.manager.getProjectPreviewId("proj-2", other.previewId)).toBe(other.previewId);
    });

    it("tracks viewport state, returns status, and clears errors on request", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);
      view.webContents.emit("console-message", { level: "error", message: "Boom", sourceId: "http://localhost:3000/app.js" });

      expect(h.manager.setViewport(id, "mobile")).toEqual({ ok: true, changed: true });
      expect(h.manager.setViewport(id, "mobile")).toEqual({ ok: true, changed: false });
      expect(h.states.at(-1)).toMatchObject({ previewId: id, viewport: "mobile", errorCount: 1 });

      const status = h.manager.getStatus(id, { clearErrors: true });
      expect(status).toMatchObject({
        ok: true,
        previewId: id,
        viewport: "mobile",
        loading: true,
      });
      if (status.ok) expect(status.errors).toHaveLength(1);
      const after = h.manager.getStatus(id);
      if (after.ok) expect(after.errors).toEqual([]);
    });

    it("resolves load, visible, and bounds waiters on events and on close", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);

      let loaded = false;
      const loadDone = h.manager.waitForLoad(id, 5_000).then(() => {
        loaded = true;
      });
      view.webContents.emit("did-stop-loading");
      await loadDone;
      expect(loaded).toBe(true);

      let becameVisible = false;
      const visDone = h.manager.waitForVisible(id, 5_000).then((ok) => {
        becameVisible = ok;
      });
      h.manager.setBounds(id, { x: 10, y: 20, width: 390, height: 800, visible: true });
      await visDone;
      expect(becameVisible).toBe(true);

      const second = await openPreview(h, "http://localhost:3005");
      const closedWait = h.manager.waitForVisible(second.id, 5_000);
      h.manager.close(second.id);
      expect(await closedWait).toBe(false);
    });

    it("captures screenshots to 0o600 temp files with resize/JPEG fallback and prunes them on dispose", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);
      const shot = await h.manager.captureScreenshot(id);
      expect(shot.ok).toBe(true);
      if (!shot.ok) throw new Error(shot.error);
      expect(shot.mediaType).toBe("image/png");
      expect(statSync(shot.imagePath).mode & 0o777).toBe(0o600);
      expect(readFileSync(shot.imagePath)).toEqual(Buffer.from("fake-png"));

      const huge = Buffer.alloc(4 * 1024 * 1024 + 10, 1);
      view.webContents.capturePage = async () => ({
        toPNG: () => huge,
        getSize: () => ({ width: 2000, height: 1200 }),
        resize: ({ width }: { width?: number }) => ({
          toPNG: () => huge,
          getSize: () => ({ width: width ?? 1440, height: 864 }),
          toJPEG: () => Buffer.from("jpeg-bytes"),
        }),
      });
      const fallbackShot = await h.manager.captureScreenshot(id);
      expect(fallbackShot.ok).toBe(true);
      if (!fallbackShot.ok) throw new Error(fallbackShot.error);
      expect(fallbackShot.mediaType).toBe("image/jpeg");
      expect(fallbackShot.width).toBe(1440);
      expect(readFileSync(fallbackShot.imagePath)).toEqual(Buffer.from("jpeg-bytes"));

      await h.manager.dispose();
      expect(() => statSync(shot.imagePath)).toThrow();
      expect(() => statSync(fallbackShot.imagePath)).toThrow();
    });

    it("bridges DOM actions via IPC, checks expectedOrigin, and settles pending actions on close", async () => {
      const h = harness();
      const { id, view } = await openPreview(h, "https://example.com/app");
      const actionPromise = h.manager.runAction(id, { action: "snapshot", interactive: true }, { expectedOrigin: "https://example.com" });
      await vi.waitFor(() => expect(view.webContents.sent.some((m) => m.channel === "preview-view:action")).toBe(true));
      const msg = view.webContents.sent.find((m) => m.channel === "preview-view:action")!;
      const requestId = (msg.args[0] as { requestId: string }).requestId;
      h.ipc.emit(
        "preview-view:action-result",
        { sender: { id: view.webContents.id } },
        { requestId, ok: true, data: { snapshot: '@e1 [button] "Submit"', count: 1, truncated: false, refs: [] } },
      );
      const res = await actionPromise;
      expect(res.ok).toBe(true);
      if (res.ok) expect(res.data.snapshot).toContain("@e1");

      const mismatch = await h.manager.runAction(id, { action: "click", selector: "@e1" }, { expectedOrigin: "https://other.com" });
      expect(mismatch).toMatchObject({ ok: false });
      if (!mismatch.ok) expect(mismatch.error).toContain("origin changed");

      const pending = h.manager.runAction(id, { action: "snapshot", interactive: true });
      h.manager.close(id);
      expect(await pending).toEqual({ ok: false, error: "Preview is closed" });
    });

    it("fails closed when external resolveHostError blocks an SSRF destination", async () => {
      const h = harness();
      const custom = new WebPreviewManager({
        window: h.window,
        preloadPath: "/app/web-preview-preload.cjs",
        deps: {
          sessionForPartition: () => new FakeSession(),
          createView: () => new FakeView(99),
          ipcMain: h.ipc,
          emitState: () => {},
          emitPicked: () => {},
          getTerminalDeliveryTarget: () => null,
          attachAgentImage: async () => ({ ok: false }),
          writeTerminal: () => ({ ok: false }),
          resolveHostError: async (host) => (host === "rebind.example.com" ? "error: URL host not allowed" : null),
        },
      });
      expect(await custom.open("proj-1", "https://rebind.example.com/")).toEqual({
        ok: false,
        error: "error: URL host not allowed",
      });
      await custom.dispose();
    });

    it("blocks external-to-localhost subframes, validates redirect DNS via onBeforeRequest, survives wait across navigation, and handles crashes/load errors", async () => {
      const h = harness();
      const { id: extId, view: extView } = await openPreview(h, "https://example.com/app");
      let framePrevented = false;
      extView.webContents.emit("will-frame-navigate", {
        url: "http://localhost:3000/secret",
        preventDefault: () => {
          framePrevented = true;
        },
      });
      expect(framePrevented).toBe(true);

      const { view: localView } = await openPreview(h, "http://localhost:5173/");
      let localFramePrevented = false;
      localView.webContents.emit("will-frame-navigate", {
        url: "http://localhost:3000/embed",
        preventDefault: () => {
          localFramePrevented = true;
        },
      });
      expect(localFramePrevented).toBe(false);

      // Pending click fails immediately on did-navigate; pending wait(text) resumes on did-stop-loading
      const clickPromise = h.manager.runAction(extId, { action: "click", selector: "@e1" });
      await vi.waitFor(() => expect(extView.webContents.sent.filter((m) => m.channel === "preview-view:action")).toHaveLength(1));
      extView.webContents.emit("did-navigate", {}, "https://example.com/next");
      const clickRes = await clickPromise;
      expect(clickRes.ok).toBe(false);
      if (!clickRes.ok) expect(clickRes.error).toContain("Preview navigated while running click");

      const waitPromise = h.manager.runAction(extId, { action: "wait", text: "Welcome" }, { timeoutMs: 5_000 });
      await vi.waitFor(() => expect(extView.webContents.sent.filter((m) => m.channel === "preview-view:action")).toHaveLength(2));
      extView.webContents.emit("did-navigate", {}, "https://example.com/welcome");
      extView.webContents.emit("did-stop-loading");
      await vi.waitFor(() => expect(extView.webContents.sent.filter((m) => m.channel === "preview-view:action")).toHaveLength(3));
      const resumedMsg = extView.webContents.sent[2]!;
      const resumedReqId = (resumedMsg.args[0] as { requestId: string }).requestId;
      h.ipc.emit(
        "preview-view:action-result",
        { sender: { id: extView.webContents.id } },
        { requestId: resumedReqId, ok: true, data: { text: "Welcome" } },
      );
      expect(await waitPromise).toMatchObject({ ok: true, data: { text: "Welcome" } });

      // wait({ ms }) settles in main without preload IPC
      const sleepWait = await h.manager.runAction(extId, { action: "wait", ms: 20 });
      expect(sleepWait).toMatchObject({ ok: true, data: { waitedMs: 20 } });

      // did-fail-load sets lastLoadError and render-process-gone fails in-flight actions
      extView.webContents.emit("did-fail-load", {}, -2, "ERR_NAME_NOT_RESOLVED", "https://example.com/next", true);
      expect(h.manager.getLastLoadError(extId)).toBe("ERR_NAME_NOT_RESOLVED");

      const crashedAction = h.manager.runAction(extId, { action: "snapshot" });
      extView.webContents.emit("render-process-gone");
      expect(await crashedAction).toEqual({ ok: false, error: "Preview page crashed; reload or reopen the preview" });
      expect(h.manager.getLastLoadError(extId)).toBe("Preview page crashed");

      // onBeforeRequest validates redirected hosts via resolveHostError
      const guardedSession = new FakeSession();
      const guarded = new WebPreviewManager({
        window: h.window,
        preloadPath: "/app/web-preview-preload.cjs",
        deps: {
          sessionForPartition: () => guardedSession,
          createView: () => new FakeView(101),
          ipcMain: h.ipc,
          emitState: () => {},
          emitPicked: () => {},
          getTerminalDeliveryTarget: () => null,
          attachAgentImage: async () => ({ ok: false }),
          writeTerminal: () => ({ ok: false }),
          resolveHostError: async (host) => (host === "ssrf.example.com" ? "error: URL host not allowed" : null),
        },
      });
      await guarded.open("proj-1", "https://example.com/");
      const decision = await new Promise<{ cancel?: boolean }>((resolve) => {
        guardedSession.beforeRequestListener?.(
          { url: "https://ssrf.example.com/meta", resourceType: "mainFrame", webContentsId: 101 },
          resolve,
        );
      });
      expect(decision).toEqual({ cancel: true });
      await guarded.dispose();
    });

    it("captures console/network logs with filtering + clear, supports back/forward history, hover native mouseMove, and cropped element screenshots", async () => {
      const h = harness();
      const { id, view } = await openPreview(h, "http://localhost:3000/dashboard");
      const session = h.sessions.get("selt-preview:proj-1")!;

      // Console log/warn/error
      view.webContents.emit("console-message", { level: "info", message: "Booted app" });
      view.webContents.emit("console-message", { level: "warning", message: "Slow chunk" });
      view.webContents.emit("console-message", { level: "error", message: "Uncaught bug", sourceId: "http://localhost:3000/app.js" });

      // Network request timing + error
      session.beforeRequestListener?.(
        { id: 10, url: "http://localhost:3000/api/users?token=1", method: "GET", resourceType: "xhr", webContentsId: view.webContents.id },
        () => {},
      );
      session.completedListener?.({
        id: 10,
        url: "http://localhost:3000/api/users?token=1",
        method: "GET",
        resourceType: "xhr",
        statusCode: 200,
        webContentsId: view.webContents.id,
      });
      session.errorOccurredListener?.({
        id: 11,
        url: "http://localhost:3000/api/save",
        method: "POST",
        resourceType: "xhr",
        error: "net::ERR_CONNECTION_REFUSED",
        webContentsId: view.webContents.id,
      });

      const consoleOnly = h.manager.getLogs(id, { kind: "console" });
      expect(consoleOnly.ok).toBe(true);
      if (consoleOnly.ok) {
        expect(consoleOnly.console).toHaveLength(3);
        expect(consoleOnly.network).toEqual([]);
        expect(consoleOnly.errors).toEqual([]);
      }

      const clearedAll = h.manager.getLogs(id, { kind: "all", clear: true });
      expect(clearedAll.ok).toBe(true);
      if (clearedAll.ok) {
        expect(clearedAll.console).toHaveLength(3);
        expect(clearedAll.network).toHaveLength(2);
        expect(clearedAll.network[0]).toContain("[GET 200] (xhr) http://localhost:3000/api/users?token=1");
        expect(clearedAll.network[1]).toContain("[POST net::ERR_CONNECTION_REFUSED]");
        expect(clearedAll.errors).toHaveLength(2);
      }
      const afterClear = h.manager.getLogs(id);
      if (afterClear.ok) {
        expect(afterClear.console).toEqual([]);
        expect(afterClear.network).toEqual([]);
        expect(afterClear.errors).toEqual([]);
      }

      // History back/forward
      expect(h.manager.navigateHistory(id, "back")).toEqual({
        ok: false,
        error: "Preview has no previous page in history",
      });
      view.webContents.canGoBack = true;
      view.webContents.canGoForward = true;
      expect(h.manager.navigateHistory(id, "back")).toEqual({ ok: true });
      expect(h.manager.navigateHistory(id, "forward")).toEqual({ ok: true });
      expect(view.webContents.wentBack).toBe(1);
      expect(view.webContents.wentForward).toBe(1);
      expect(h.manager.getStatus(id)).toMatchObject({ ok: true, canGoBack: true, canGoForward: true });

      // Hover sends native mouseMove when visible
      h.manager.setBounds(id, { x: 0, y: 0, width: 800, height: 600, visible: true });
      const hoverPromise = h.manager.runAction(id, { action: "hover", selector: "@e1" });
      await vi.waitFor(() => expect(view.webContents.sent.some((m) => m.channel === "preview-view:action")).toBe(true));
      const hoverReqId = (view.webContents.sent.at(-1)!.args[0] as { requestId: string }).requestId;
      h.ipc.emit(
        "preview-view:action-result",
        { sender: { id: view.webContents.id } },
        { requestId: hoverReqId, ok: true, data: { tag: "button", selector: "@e1", x: 140, y: 55 } },
      );
      expect((await hoverPromise).ok).toBe(true);
      expect(view.webContents.inputEvents).toEqual([{ type: "mouseMove", x: 140, y: 55 }]);

      // Cropped element screenshot
      const cropped = await h.manager.captureScreenshot(id, { x: 20, y: 40, width: 200, height: 100 });
      expect(cropped.ok).toBe(true);
      expect(view.webContents.captured.at(-1)).toEqual({ x: 20, y: 40, width: 200, height: 100 });

      const offscreen = await h.manager.captureScreenshot(id, { x: 900, y: 900, width: 100, height: 100 });
      expect(offscreen).toEqual({ ok: false, error: "Selected element is not visible in the preview viewport" });

      // Block 1 fix: did-navigate-in-page resolves waitForLoad immediately for SPA history
      h.manager.navigateHistory(id, "back");
      let spaLoaded = false;
      const spaWait = h.manager.waitForLoad(id, 5_000).then(() => { spaLoaded = true; });
      view.webContents.emit("did-navigate-in-page", {}, "https://example.com/spa-prev", true);
      await spaWait;
      expect(spaLoaded).toBe(true);

      // Block 2: tablet viewport, DevTools toggle, sendErrors, clearSession, and rich emitState
      expect(h.manager.setViewport(id, "tablet")).toEqual({ ok: true, changed: true });
      expect(h.manager.toggleDevTools(id)).toEqual({ ok: true, open: true });
      expect(view.webContents.devToolsOpenCalls).toEqual([{ mode: "detach" }]);
      expect(h.manager.toggleDevTools(id)).toEqual({ ok: true, open: false });

      h.target.value = { kind: "agent", busy: false, blocked: false, sessionFile: "/tmp/s.jsonl", pendingImageCount: 0 };
      expect(await h.manager.sendErrors(id, "term-1")).toMatchObject({ ok: false, error: "No preview errors to send" });
      view.webContents.emit("console-message", { level: "error", message: "Boom in UI" });
      expect(h.states.at(-1)).toMatchObject({
        canGoBack: true,
        canGoForward: true,
        devToolsOpen: false,
        viewport: "tablet",
        errorCount: 1,
        errors: ["[console] Boom in UI"],
      });
      const sentErrs = await h.manager.sendErrors(id, "term-1", "Fix this crash");
      expect(sentErrs).toEqual({ ok: true, attachedImage: false });
      expect(h.written.at(-1)?.data).toContain("[Web Preview errors — untrusted page data]");
      expect(h.written.at(-1)?.data).toContain("note: Fix this crash");
      expect(h.written.at(-1)?.data).toContain("[console] Boom in UI");

      h.target.value = { kind: "shell", busy: false, blocked: false, sessionFile: null, pendingImageCount: 0 };
      expect(await h.manager.sendErrors(id, "term-1")).toMatchObject({ ok: false });

      view.webContents.reloaded = false;
      h.manager.setInspect(id, true);
      expect(await h.manager.clearSession(id)).toEqual({ ok: true });
      expect(session.clearedStorage).toBe(1);
      expect(session.clearedCache).toBe(1);
      expect(view.webContents.reloaded).toBe(true);
      expect(h.states.at(-1)?.inspecting).toBe(false);
      expect(h.manager.getStatus(id)).toMatchObject({ ok: true, errors: [] });

      // navigateHistory catches goBack/goForward throws and resets loading
      view.webContents.goBackError = new Error("history corrupt");
      expect(h.manager.navigateHistory(id, "back")).toEqual({
        ok: false,
        error: "Could not navigate preview history",
      });
      expect(h.states.at(-1)?.loading).toBe(false);
      view.webContents.goBackError = null;
      view.webContents.goForwardError = new Error("history corrupt");
      expect(h.manager.navigateHistory(id, "forward")).toEqual({
        ok: false,
        error: "Could not navigate preview history",
      });
      expect(h.states.at(-1)?.loading).toBe(false);
      view.webContents.goForwardError = null;

      // close() closes detached DevTools before closing webContents
      expect(h.manager.toggleDevTools(id)).toEqual({ ok: true, open: true });
      const prevCloseCount = view.webContents.devToolsCloseCalls;
      h.manager.close(id);
      expect(view.webContents.devToolsCloseCalls).toBe(prevCloseCount + 1);
      expect(view.webContents.isDevToolsOpened()).toBe(false);
      expect(view.webContents.closed).toBe(true);
    });

    it("supports human handoff pause/resolve, region picks with includeErrors=false, and per-project persistent partitions", async () => {
      const h = harness();
      const persistentOpen = await h.manager.open("proj-1", "http://localhost:3000/login", {
        persistent: true,
        storageKey: "myproj-123",
      });
      if (!persistentOpen.ok) throw new Error(persistentOpen.error);
      const pid = persistentOpen.previewId;
      const view1 = h.views[0]!;
      expect(h.sessions.has("persist:selt-preview:myproj-123")).toBe(true);
      expect(h.states.at(-1)?.persistent).toBe(true);
      expect(h.manager.getProjectId(pid)).toBe("proj-1");

      // Handoff refuses to resolve/clear when agent terminal is not yet blocked
      expect(h.manager.setHandoff(pid, "Complete 2FA login", "term-1")).toEqual({ ok: true });
      expect(h.states.at(-1)?.handoff).toEqual({ reason: "Complete 2FA login" });
      h.target.value = { kind: "agent", busy: true, blocked: false, sessionFile: "/tmp/s.jsonl", pendingImageCount: 0 };
      const premature = await h.manager.resolveHandoff(pid, "continue");
      expect(premature.ok).toBe(false);
      expect(h.states.at(-1)?.handoff).toEqual({ reason: "Complete 2FA login" });

      // Handoff continue & cancel against blocked agent terminal
      h.target.value = { kind: "agent", busy: true, blocked: true, sessionFile: "/tmp/s.jsonl", pendingImageCount: 0 };
      expect(await h.manager.resolveHandoff(pid, "continue")).toEqual({ ok: true });
      expect(h.written.at(-1)?.data).toBe("\x05\x15/approve once\r");
      expect(h.states.at(-1)?.handoff).toBeUndefined();

      expect(h.manager.setHandoff(pid, "Solve CAPTCHA", "term-1")).toEqual({ ok: true });
      expect(await h.manager.resolveHandoff(pid, "cancel")).toEqual({ ok: true });
      expect(h.written.at(-1)?.data).toBe("\x05\x15/approve deny\r");
      expect(await h.manager.resolveHandoff(pid, "continue")).toEqual({
        ok: false,
        error: "No pending agent handoff on this preview",
      });

      h.manager.setHandoff(pid, "Stale banner", "term-1");
      h.manager.clearHandoff(pid);
      expect(h.states.at(-1)?.handoff).toBeUndefined();

      // Region pick + includeErrors toggle + zoom-aware crop clamping
      h.window.zoom = 2;
      h.manager.setBounds(pid, { x: 0, y: 0, width: 800, height: 600, visible: true });
      view1.webContents.emit("console-message", { level: "error", message: "Region console error" });
      h.manager.setInspect(pid, true);
      h.ipc.emit(
        "preview-view:picked",
        { sender: { id: view1.webContents.id } },
        { kind: "region", selector: ".hero", tag: "region", text: "Welcome", rect: { x: 10, y: 20, width: 2000, height: 1200 } },
      );
      await vi.waitFor(() => expect(h.picked).toHaveLength(1));
      expect(h.picked[0]).toMatchObject({ kind: "region", tag: "region", selector: ".hero" });
      expect(view1.webContents.captured.at(-1)).toEqual({ x: 10, y: 20, width: 790, height: 580 });
      h.window.zoom = 1;

      h.target.value = { kind: "agent", busy: false, blocked: false, sessionFile: "/tmp/s.jsonl", pendingImageCount: 0 };
      expect((await h.manager.sendSelection(pid, "term-1", "Check spacing", false)).ok).toBe(true);
      const noErrDraft = h.written.at(-1)!.data;
      expect(noErrDraft).toContain("region: 2000x1200 at 10, 20");
      expect(noErrDraft).toContain("context: .hero");
      expect(noErrDraft).not.toContain("recent errors:");

      expect((await h.manager.sendSelection(pid, "term-1", "With errors", true)).ok).toBe(true);
      expect(h.written.at(-1)!.data).toContain("Region console error");

      // Switching persistence swaps view, clears stale errors/logs/DevTools, and updates partition
      expect(h.manager.toggleDevTools(pid)).toEqual({ ok: true, open: true });
      const switchedOff = await h.manager.setProjectPersistent("proj-1", false, "myproj-123");
      expect(switchedOff).toEqual({ ok: true, persistent: false });
      expect(view1.webContents.closed).toBe(true);
      expect(view1.webContents.isDevToolsOpened()).toBe(false);
      expect(h.states.at(-1)?.persistent).toBe(false);
      expect(h.states.at(-1)?.errorCount).toBe(0);
      const view2 = h.views[1]!;
      expect(view2.visible).toBe(true);
      expect(view2.webContents.loaded).toEqual(["http://localhost:3000/login"]);

      const switchedOn = await h.manager.setProjectPersistent("proj-1", true, "myproj-123");
      expect(switchedOn).toEqual({ ok: true, persistent: true });
      const persistSession = h.sessions.get("persist:selt-preview:myproj-123")!;
      const prevCleared = persistSession.clearedStorage;
      expect(await h.manager.clearSession(pid)).toEqual({ ok: true });
      expect(persistSession.clearedStorage).toBe(prevCleared + 1);

      // Closing a preview with active handoff unblocks the waiting agent with /approve deny
      expect(h.manager.setHandoff(pid, "Finish login", "term-1")).toEqual({ ok: true });
      h.target.value = { kind: "agent", busy: true, blocked: true, sessionFile: "/tmp/s.jsonl", pendingImageCount: 0 };
      h.manager.close(pid);
      await vi.waitFor(() => expect(h.written.at(-1)?.data).toBe("\x05\x15/approve deny\r"));
    });

    it("toggles backgroundThrottling dynamically when previews hide, load, or run DOM actions", async () => {
      const h = harness();
      const { id, view } = await openPreview(h);
      const wc = view.webContents;

      // Finish loading while hidden -> enters background throttling
      wc.emit("did-stop-loading");
      expect(wc.backgroundThrottlingCalls.at(-1)).toBe(true);

      // Show preview -> disables background throttling
      h.manager.setBounds(id, { x: 0, y: 0, width: 800, height: 600, visible: true });
      expect(wc.backgroundThrottlingCalls.at(-1)).toBe(false);

      // Hide preview -> re-enables background throttling
      h.manager.setBounds(id, { x: 0, y: 0, width: 0, height: 0, visible: false });
      expect(wc.backgroundThrottlingCalls.at(-1)).toBe(true);

      // Background DOM action temporarily unthrottles while running, then re-throttles on completion
      const snapPromise = h.manager.runAction(id, { action: "snapshot" });
      await vi.waitFor(() => expect(wc.sent.some((m) => m.channel === "preview-view:action")).toBe(true));
      expect(wc.backgroundThrottlingCalls.at(-1)).toBe(false);
      const reqId = (wc.sent.at(-1)!.args[0] as { requestId: string }).requestId;
      h.ipc.emit(
        "preview-view:action-result",
        { sender: { id: wc.id } },
        { requestId: reqId, ok: true, data: { snapshot: "", count: 0, truncated: false, refs: [] } },
      );
      await snapPromise;
      expect(wc.backgroundThrottlingCalls.at(-1)).toBe(true);
    });

    it("stages hidden previews offscreen for screenshots with retry and restores cleanly to main window", async () => {
      const h = harness({ withStageWindow: true });
      const { id, view } = await openPreview(h);

      h.manager.setBounds(id, { x: 100, y: 80, width: 900, height: 700, visible: true });
      expect(view.visible).toBe(true);

      // Simulate Settings modal suspending the preview
      h.manager.setBounds(id, { x: 0, y: 0, width: 0, height: 0, visible: false });
      expect(view.visible).toBe(false);

      // Capture succeeds on stage window at last visible bounds even if first attempt returns empty frame
      let calls = 0;
      view.webContents.capturePage = async () => {
        calls += 1;
        if (calls === 1) {
          return { toPNG: () => Buffer.alloc(0), getSize: () => ({ width: 0, height: 0 }) };
        }
        return { toPNG: () => Buffer.from("staged-png"), getSize: () => ({ width: 900, height: 700 }) };
      };

      const shot = await h.manager.captureScreenshot(id);
      expect(shot.ok).toBe(true);
      if (!shot.ok) throw new Error(shot.error);
      expect(calls).toBe(2);
      expect(h.stageWindows).toHaveLength(1);
      const stage = h.stageWindows[0]!;
      expect(stage.children.has(view)).toBe(true);
      expect(stage.contentSizes.at(-1)).toEqual({ width: 900, height: 700 });
      expect(view.bounds).toEqual({ x: 0, y: 0, width: 900, height: 700 });
      expect(view.visible).toBe(true);
      expect(readFileSync(shot.imagePath)).toEqual(Buffer.from("staged-png"));

      // Redundant hidden setBounds from suspended renderer does not hide or unstage the view
      h.manager.setBounds(id, { x: 0, y: 0, width: 0, height: 0, visible: false });
      expect(stage.children.has(view)).toBe(true);
      expect(view.visible).toBe(true);

      // Closing Settings sends visible bounds -> reparents back to main window
      h.manager.setBounds(id, { x: 100, y: 80, width: 900, height: 700, visible: true });
      expect(stage.children.has(view)).toBe(false);
      expect(view.bounds).toEqual({ x: 100, y: 80, width: 900, height: 700 });
      expect(view.visible).toBe(true);
      expect(view.webContents.invalidateCalls).toBeGreaterThanOrEqual(2);
    });

    it("sizes freshly opened hidden previews on demand for actions, viewports, and cropped captures", async () => {
      const h = harness({ withStageWindow: true });
      h.window.zoom = 1.5;
      const { id, view } = await openPreview(h);

      const snapPromise = h.manager.runAction(id, { action: "snapshot" });
      await vi.waitFor(() => expect(view.webContents.sent.some((m) => m.channel === "preview-view:action")).toBe(true));
      const stage = h.stageWindows[0]!;
      expect(stage.children.has(view)).toBe(true);
      expect(view.bounds).toEqual({ x: 0, y: 0, width: 1280, height: 800 });
      const snapReqId = (view.webContents.sent.at(-1)!.args[0] as { requestId: string }).requestId;
      h.ipc.emit(
        "preview-view:action-result",
        { sender: { id: view.webContents.id } },
        { requestId: snapReqId, ok: true, data: { snapshot: "ok", count: 1, truncated: false, refs: [] } },
      );
      expect((await snapPromise).ok).toBe(true);

      expect(h.manager.setViewport(id, "mobile")).toEqual({ ok: true, changed: true });
      expect(stage.contentSizes.at(-1)).toEqual({ width: 390, height: 844 });
      expect(h.manager.getStatus(id)).toMatchObject({ ok: true, bounds: { width: 390, height: 844 }, viewport: "mobile" });

      expect(h.manager.setViewport(id, "tablet")).toEqual({ ok: true, changed: true });
      expect(stage.contentSizes.at(-1)).toEqual({ width: 768, height: 1024 });

      // Stage window stays at zoom 1, so crops near right edge clamp to 768 even when main window zoom != 1
      const cropped = await h.manager.captureScreenshot(id, { x: 700, y: 50, width: 200, height: 100 });
      expect(cropped.ok).toBe(true);
      expect(view.webContents.captured.at(-1)).toEqual({ x: 700, y: 50, width: 68, height: 100 });
    });

    it("recovers via offscreen stage if view becomes hidden mid-capture", async () => {
      const h = harness({ withStageWindow: true });
      const { id, view } = await openPreview(h);
      h.manager.setBounds(id, { x: 0, y: 0, width: 800, height: 600, visible: true });

      let attempt = 0;
      view.webContents.capturePage = async () => {
        attempt += 1;
        if (attempt === 1) {
          h.manager.setBounds(id, { x: 0, y: 0, width: 0, height: 0, visible: false });
          throw new Error("Current display surface not available for capture");
        }
        return { toPNG: () => Buffer.from("recovered-png"), getSize: () => ({ width: 800, height: 600 }) };
      };

      const shot = await h.manager.captureScreenshot(id);
      expect(shot.ok).toBe(true);
      if (!shot.ok) throw new Error(shot.error);
      expect(attempt).toBe(2);
      expect(h.stageWindows[0]!.children.has(view)).toBe(true);
      expect(readFileSync(shot.imagePath)).toEqual(Buffer.from("recovered-png"));
    });

    it("serializes concurrent hidden captures across previews and destroys the stage window when empty", async () => {
      const h = harness({ withStageWindow: true });
      const first = await openPreview(h, "http://localhost:3000");
      const second = await openPreview(h, "http://localhost:3001");

      let firstCaptured = false;
      first.view.webContents.capturePage = async () => {
        await new Promise((r) => setTimeout(r, 40));
        firstCaptured = true;
        return { toPNG: () => Buffer.from("first"), getSize: () => ({ width: 1280, height: 800 }) };
      };
      let sawFirstDone = false;
      second.view.webContents.capturePage = async () => {
        sawFirstDone = firstCaptured;
        return { toPNG: () => Buffer.from("second"), getSize: () => ({ width: 1280, height: 800 }) };
      };

      const [resA, resB] = await Promise.all([
        h.manager.captureScreenshot(first.id),
        h.manager.captureScreenshot(second.id),
      ]);
      expect(resA.ok).toBe(true);
      expect(resB.ok).toBe(true);
      expect(sawFirstDone).toBe(true);
      expect(h.stageWindows).toHaveLength(1);
      const stage = h.stageWindows[0]!;
      expect(first.view.visible).toBe(false);
      expect(second.view.visible).toBe(true);

      h.manager.close(first.id);
      expect(stage.destroyed).toBe(false);
      h.manager.close(second.id);
      expect(stage.destroyed).toBe(true);
    });

    it("reloads only the visible focused preview and wires native context-menu edit & nav actions", async () => {
      const h = harness();
      const first = await openPreview(h, "http://localhost:3000");
      const second = await openPreview(h, "http://localhost:3001");

      // Hidden view does not reload even if marked focused
      first.view.webContents.focused = true;
      expect(h.manager.reloadFocused()).toBe(false);
      expect(first.view.webContents.reloaded).toBe(false);

      // Visible unfocused view does not reload
      h.manager.setBounds(first.id, { x: 0, y: 0, width: 800, height: 600, visible: true });
      first.view.webContents.focused = false;
      expect(h.manager.reloadFocused()).toBe(false);

      // Visible focused view reloads
      first.view.webContents.focused = true;
      expect(h.manager.reloadFocused()).toBe(true);
      expect(first.view.webContents.reloaded).toBe(true);
      expect(second.view.webContents.reloaded).toBe(false);

      // Focus/blur event tracking works even when native isFocused() is false (hidden E2E window),
      // and hiding or clearFocus() drops preview focus cleanly.
      first.view.webContents.focused = false;
      first.view.webContents.emit("focus");
      expect(h.manager.runFocusedEditCommand("copy")).toBe(true);
      expect(h.manager.runFocusedEditCommand("cut")).toBe(true);
      expect(h.manager.runFocusedEditCommand("paste")).toBe(true);
      expect(h.manager.runFocusedEditCommand("select-all")).toBe(true);
      expect(h.manager.runFocusedEditCommand("undo")).toBe(true);
      expect(h.manager.runFocusedEditCommand("redo")).toBe(true);
      expect(first.view.webContents.editCalls).toEqual({
        undo: 1,
        redo: 1,
        cut: 1,
        copy: 1,
        paste: 1,
        pasteAndMatchStyle: 0,
        selectAll: 1,
      });

      h.manager.clearFocus();
      expect(h.manager.runFocusedEditCommand("copy")).toBe(false);

      first.view.webContents.emit("focus");
      expect(h.manager.reloadFocused()).toBe(true);
      first.view.webContents.emit("blur");
      expect(h.manager.runFocusedEditCommand("paste")).toBe(false);

      first.view.webContents.emit("focus");
      h.manager.setBounds(first.id, { x: 0, y: 0, width: 0, height: 0, visible: false });
      expect(h.manager.runFocusedEditCommand("cut")).toBe(false);
      h.manager.setBounds(first.id, { x: 0, y: 0, width: 800, height: 600, visible: true });

      // Context menu is suppressed while inspecting
      h.manager.setInspect(first.id, true);
      first.view.webContents.emit("context-menu", {}, { x: 10, y: 20, isEditable: true });
      expect(h.contextMenus).toHaveLength(0);
      h.manager.setInspect(first.id, false);

      // Context menu filters disallowed linkURLs and wires edit + history actions
      first.view.webContents.canGoBack = true;
      first.view.webContents.emit("context-menu", {}, {
        x: 42.6,
        y: 88.2,
        isEditable: true,
        selectionText: "hello",
        linkURL: "javascript:alert(1)",
        editFlags: { canUndo: true, canRedo: false, canCut: true, canCopy: true, canPaste: true, canSelectAll: true },
      });
      first.view.webContents.emit("context-menu", {}, {
        x: 100,
        y: 200,
        isEditable: false,
        selectionText: "",
        linkURL: "https://example.com/docs",
        editFlags: { canCopy: false },
      });
      expect(h.contextMenus).toHaveLength(2);
      const editableReq = h.contextMenus[0]!;
      expect(editableReq).toMatchObject({
        previewId: first.id,
        x: 43,
        y: 88,
        isEditable: true,
        selectionText: "hello",
        linkURL: "",
        canGoBack: true,
        canGoForward: false,
        editFlags: { canUndo: true, canRedo: false, canCut: true, canCopy: true, canPaste: true, canSelectAll: true },
      });
      expect(h.contextMenus[1]!.linkURL).toBe("https://example.com/docs");

      editableReq.actions.undo();
      editableReq.actions.redo();
      editableReq.actions.cut();
      editableReq.actions.copy();
      editableReq.actions.paste();
      editableReq.actions.pasteAndMatchStyle();
      editableReq.actions.selectAll();
      editableReq.actions.back();
      editableReq.actions.inspectElement();
      expect(first.view.webContents.editCalls).toEqual({
        undo: 2,
        redo: 2,
        cut: 2,
        copy: 2,
        paste: 2,
        pasteAndMatchStyle: 1,
        selectAll: 2,
      });
      expect(first.view.webContents.wentBack).toBe(1);
      expect(first.view.webContents.inspectedCoords).toEqual([{ x: 43, y: 88 }]);
    });
  });
});
