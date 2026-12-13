import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";
import type { WebPreviewBounds, WebPreviewPickedElement, WebPreviewState, WebPreviewViewport } from "../../../shared/types.ts";
import { FakeEl, installFakeDom, type FakeDocument } from "./fake-dom.ts";

type WebPreviewModule = typeof import("../../../src/web-preview.ts");

let WebPreviewPaneClass: WebPreviewModule["WebPreviewPane"];
let fake: { document: FakeDocument; modalRoot: FakeEl; cleanup: () => void };
let prevWindow: unknown;
let prevRaf: unknown;
let prevCancelRaf: unknown;

let windowStub: ReturnType<typeof makeWindowStub>;

function makeWindowStub() {
  const listeners = new Map<string, Set<() => void>>();
  return {
    addEventListener(type: string, fn: () => void) {
      const set = listeners.get(type) ?? new Set();
      set.add(fn);
      listeners.set(type, set);
    },
    removeEventListener(type: string, fn: () => void) {
      listeners.get(type)?.delete(fn);
    },
    emit(type: string) {
      for (const fn of [...(listeners.get(type) ?? [])]) fn();
    },
  };
}

beforeAll(async () => {
  fake = installFakeDom();
  Object.setPrototypeOf(FakeEl.prototype, HTMLElement.prototype);
  const globals = globalThis as Record<string, unknown>;
  prevWindow = globals.window;
  prevRaf = globals.requestAnimationFrame;
  prevCancelRaf = globals.cancelAnimationFrame;
  windowStub = makeWindowStub();
  globals.window = windowStub;
  globals.requestAnimationFrame = (cb: () => void) => setTimeout(cb, 0) as unknown as number;
  globals.cancelAnimationFrame = (id: number) => clearTimeout(id);
  ({ WebPreviewPane: WebPreviewPaneClass } = await import("../../../src/web-preview.ts"));
});

afterAll(() => {
  const globals = globalThis as Record<string, unknown>;
  if (prevWindow === undefined) delete globals.window;
  else globals.window = prevWindow;
  if (prevRaf === undefined) delete globals.requestAnimationFrame;
  else globals.requestAnimationFrame = prevRaf;
  if (prevCancelRaf === undefined) delete globals.cancelAnimationFrame;
  else globals.cancelAnimationFrame = prevCancelRaf;
  fake.cleanup();
});

function baseState(overrides: Partial<WebPreviewState> = {}): WebPreviewState {
  return {
    previewId: "prev-1",
    projectId: "proj-1",
    url: "http://localhost:3000/",
    title: "App",
    loading: false,
    canGoBack: false,
    canGoForward: false,
    devToolsOpen: false,
    viewport: "desktop",
    errorCount: 0,
    errors: [],
    inspecting: false,
    canSend: false,
    ...overrides,
  };
}

function pickedElement(overrides: Partial<WebPreviewPickedElement> = {}): WebPreviewPickedElement {
  return {
    previewId: "prev-1",
    selector: "#submit-btn",
    tag: "button",
    text: "Submit",
    rect: { x: 10, y: 20, width: 100, height: 32 },
    url: "http://localhost:3000/",
    hasScreenshot: true,
    ...overrides,
  };
}

function createHarness(opts?: {
  onClearSession?: (previewId: string) => Promise<void> | void;
  onSetPersistent?: (previewId: string, persistent: boolean) => Promise<void> | void;
  onResolveHandoff?: (previewId: string, decision: "continue" | "cancel") => Promise<void> | void;
  onSendErrors?: (previewId: string, note: string) => Promise<{ ok: boolean; attachedImage: boolean; error?: string }>;
  onSendSelection?: (
    previewId: string,
    note: string,
    includeErrors: boolean,
  ) => Promise<{ ok: boolean; attachedImage: boolean; error?: string }>;
}) {
  const boundsCalls: WebPreviewBounds[] = [];
  const viewports: WebPreviewViewport[] = [];
  const historyCalls: Array<{ previewId: string; direction: "back" | "forward" }> = [];
  const devToolsCalls: string[] = [];
  const openExternalCalls: string[] = [];
  const clearErrorsCalls: string[] = [];
  const reloadCalls: string[] = [];
  const sendErrorsCalls: Array<{ previewId: string; note: string }> = [];
  const sendSelectionCalls: Array<{ previewId: string; note: string; includeErrors: boolean }> = [];

  const pane = new WebPreviewPaneClass({
    onNavigate: vi.fn(),
    onReload: (id) => reloadCalls.push(id),
    onHistory: (id, direction) => historyCalls.push({ previewId: id, direction }),
    onSetViewport: (_id, vp) => viewports.push(vp),
    onSetInspect: vi.fn(),
    onToggleDevTools: (id) => devToolsCalls.push(id),
    onOpenExternal: (url) => openExternalCalls.push(url),
    onClearErrors: (id) => clearErrorsCalls.push(id),
    onSendErrors: async (id, note) => {
      sendErrorsCalls.push({ previewId: id, note });
      return opts?.onSendErrors ? opts.onSendErrors(id, note) : { ok: true, attachedImage: false };
    },
    onClearSession: (id) => opts?.onClearSession?.(id),
    onSetPersistent: (id, persistent) => opts?.onSetPersistent?.(id, persistent),
    onResolveHandoff: (id, decision) => opts?.onResolveHandoff?.(id, decision),
    onSetBounds: (_id, bounds) => boundsCalls.push(bounds),
    onSendSelection: async (id, note, includeErrors) => {
      sendSelectionCalls.push({ previewId: id, note, includeErrors });
      return opts?.onSendSelection ? opts.onSendSelection(id, note, includeErrors) : { ok: true, attachedImage: true };
    },
  });

  const el = pane.element as unknown as FakeEl;
  fake.document.body.appendChild(el);

  const handoffBar = el.querySelector(".web-preview-handoff")!;
  const errorsPanel = el.querySelector(".web-preview-errors-panel")!;
  const pickedBar = el.querySelector(".web-preview-picked")!;
  const host = el.querySelector(".web-preview-host") as FakeEl & { getBoundingClientRect?: () => DOMRect };
  host.getBoundingClientRect = () => {
    const handoffOffset = handoffBar.hidden ? 0 : 38;
    const errorsOffset = errorsPanel.hidden ? 0 : 120;
    const pickedOffset = pickedBar.hidden ? 0 : 36;
    const top = 40 + handoffOffset + errorsOffset + pickedOffset;
    return { left: 100, top, width: 700, height: 600 - handoffOffset - errorsOffset - pickedOffset } as DOMRect;
  };

  return {
    pane,
    el,
    handoffBar,
    errorsPanel,
    pickedBar,
    host,
    boundsCalls,
    viewports,
    historyCalls,
    devToolsCalls,
    openExternalCalls,
    clearErrorsCalls,
    reloadCalls,
    sendErrorsCalls,
    sendSelectionCalls,
    buttonByText(text: string): FakeEl {
      const btn = el.querySelectorAll("button").find((b) => b.textContent === text);
      if (!btn) throw new Error(`Missing button "${text}"`);
      return btn;
    },
    actionButton(action: string): FakeEl {
      const btn = el.querySelector(`[data-preview-action="${action}"]`);
      if (!btn) throw new Error(`Missing [data-preview-action="${action}"] button`);
      return btn;
    },
    errorsToggleBtn(): FakeEl {
      const btn = el.querySelector(".web-preview-errors");
      if (!btn) throw new Error("Missing .web-preview-errors button");
      return btn;
    },
  };
}

describe("WebPreviewPane", () => {
  it("cycles viewport presets and wires history, reload, DevTools, external URL, and Clear lock", async () => {
    let releaseClear!: () => void;
    const clearCalls: string[] = [];
    const h = createHarness({
      onClearSession: (id) => {
        clearCalls.push(id);
        return new Promise<void>((resolve) => {
          releaseClear = resolve;
        });
      },
    });

    h.pane.showPreview(baseState({ canGoBack: true, canGoForward: false, loading: true, devToolsOpen: true }));
    const toolbar = h.el.querySelector(".web-preview-toolbar")!;
    const siteIcon = h.el.querySelector(".web-preview-site-icon")!;
    const urlInput = h.el.querySelector(".web-preview-url")!;
    const backBtn = h.actionButton("back");
    const forwardBtn = h.actionButton("forward");
    const reloadBtn = h.actionButton("reload");
    const viewportBtn = h.actionButton("viewport");
    const viewportTag = viewportBtn.querySelector(".web-preview-viewport-tag")!;
    const devToolsBtn = h.actionButton("devtools");
    const externalBtn = h.actionButton("external");
    const clearBtn = h.actionButton("clear");

    expect(backBtn.disabled).toBe(false);
    expect(forwardBtn.disabled).toBe(true);
    expect(toolbar.classList.contains("loading")).toBe(true);
    expect(reloadBtn.classList.contains("loading")).toBe(true);
    expect(siteIcon.classList.contains("secure")).toBe(false);
    expect(devToolsBtn.classList.contains("active")).toBe(true);
    expect(devToolsBtn.getAttribute("aria-pressed")).toBe("true");
    expect(h.el.querySelectorAll("button").some((b) => b.textContent === "Go")).toBe(false);

    h.pane.updateState(baseState({ url: "https://example.com/docs", loading: false }));
    expect(siteIcon.classList.contains("secure")).toBe(true);
    expect(toolbar.classList.contains("loading")).toBe(false);

    // Escape in URL omnibox restores current page URL and blurs input
    urlInput.focus();
    urlInput.value = "https://typed-draft";
    urlInput.dispatch("keydown", { key: "Escape" });
    expect(urlInput.value).toBe("https://example.com/docs");
    expect(fake.document.activeElement).not.toBe(urlInput);

    backBtn.click();
    reloadBtn.click();
    devToolsBtn.click();
    externalBtn.click();
    expect(h.historyCalls).toEqual([{ previewId: "prev-1", direction: "back" }]);
    expect(h.reloadCalls).toEqual(["prev-1"]);
    expect(h.devToolsCalls).toEqual(["prev-1"]);
    expect(h.openExternalCalls).toEqual(["https://example.com/docs"]);

    // Viewport cycles Desktop -> Tablet 768px -> Mobile 390px -> Desktop
    const stage = h.el.querySelector(".web-preview-stage")!;
    expect(viewportTag.hidden).toBe(true);
    expect(viewportTag.textContent).toBe("");
    viewportBtn.click();
    expect(viewportTag.hidden).toBe(false);
    expect(viewportTag.textContent).toBe("768");
    expect(viewportBtn.classList.contains("active")).toBe(true);
    expect(stage.classList.contains("tablet")).toBe(true);
    viewportBtn.click();
    expect(viewportTag.hidden).toBe(false);
    expect(viewportTag.textContent).toBe("390");
    expect(stage.classList.contains("mobile")).toBe(true);
    viewportBtn.click();
    expect(viewportTag.hidden).toBe(true);
    expect(viewportTag.textContent).toBe("");
    expect(viewportBtn.classList.contains("active")).toBe(false);
    expect(stage.classList.contains("tablet")).toBe(false);
    expect(stage.classList.contains("mobile")).toBe(false);
    expect(h.viewports).toEqual(["tablet", "mobile", "desktop"]);

    // Clear session disables button until promise settles, preventing double triggers
    clearBtn.click();
    clearBtn.click();
    expect(clearCalls).toEqual(["prev-1"]);
    expect(clearBtn.disabled).toBe(true);
    releaseClear();
    await vi.waitFor(() => expect(clearBtn.disabled).toBe(false));
    h.pane.dispose();
  });

  it("opens/closes errors drawer cleanly, re-measures bounds before clearing, and submits on Enter", async () => {
    const h = createHarness();
    h.pane.showPreview(
      baseState({
        errorCount: 2,
        errors: ["[console] ReferenceError: x", "[network] 500 http://localhost:3000/api"],
      }),
    );

    const badge = h.errorsToggleBtn();
    expect(badge.hidden).toBe(false);
    expect(badge.textContent).toBe("2 errors");
    expect(h.errorsPanel.hidden).toBe(true);
    expect(h.boundsCalls.at(-1)?.y).toBe(40);

    // Toggle errors drawer open -> panel shown -> host moves down by 120px
    badge.click();
    expect(h.errorsPanel.hidden).toBe(false);
    expect(badge.getAttribute("aria-expanded")).toBe("true");
    expect(h.el.querySelectorAll(".web-preview-errors-item")).toHaveLength(2);
    expect(h.boundsCalls.at(-1)?.y).toBe(160);

    // Enter inside errorsNoteInput submits note + clears panel immediately BEFORE syncBounds(true)
    const errorsNote = h.errorsPanel.querySelector(".web-preview-note")!;
    errorsNote.value = "Look at line 12";
    errorsNote.dispatch("keydown", { key: "Enter", shiftKey: false, isComposing: false });
    await vi.waitFor(() => expect(h.sendErrorsCalls).toEqual([{ previewId: "prev-1", note: "Look at line 12" }]));
    expect(h.errorsPanel.hidden).toBe(true);
    expect(errorsNote.value).toBe("");
    expect(h.boundsCalls.at(-1)?.y).toBe(40);

    // Reopen drawer and click Clear -> hides immediately & measures expanded host height right away
    badge.click();
    expect(h.boundsCalls.at(-1)?.y).toBe(160);
    const panelClearBtn = h.errorsPanel.querySelectorAll("button").find((b) => b.textContent === "Clear")!;
    panelClearBtn.click();
    expect(h.errorsPanel.hidden).toBe(true);
    expect(h.clearErrorsCalls).toEqual(["prev-1"]);
    expect(h.boundsCalls.at(-1)?.y).toBe(40);
    h.pane.dispose();
  });

  it("handles showPicked ordering, Enter submission, and auto-clears stale pickedBar on navigation", async () => {
    const h = createHarness();
    h.pane.showPreview(baseState({ canSend: false }));
    expect(h.pickedBar.hidden).toBe(true);

    // preview:picked arrives BEFORE preview:state(canSend: true)
    h.pane.showPicked(pickedElement());
    expect(h.pickedBar.hidden).toBe(false);
    expect(h.boundsCalls.at(-1)?.y).toBe(76);

    h.pane.updateState(baseState({ canSend: true }));
    expect(h.pickedBar.hidden).toBe(false);

    // Navigation clears selection on main -> canSend: true -> false auto-clears pickedBar
    h.pane.updateState(baseState({ url: "http://localhost:3000/next", canSend: false }));
    expect(h.pickedBar.hidden).toBe(true);
    expect(h.boundsCalls.at(-1)?.y).toBe(40);

    // Stage another element and submit via Enter inside noteInput
    h.pane.showPicked(pickedElement({ selector: "#save-btn", text: "Save" }));
    h.pane.updateState(baseState({ canSend: true }));
    const noteInput = h.pickedBar.querySelector(".web-preview-note")!;
    noteInput.value = "Make it green";
    noteInput.dispatch("keydown", { key: "Enter", shiftKey: false, isComposing: false });
    await vi.waitFor(() =>
      expect(h.sendSelectionCalls).toEqual([{ previewId: "prev-1", note: "Make it green", includeErrors: false }]),
    );
    expect(h.pickedBar.hidden).toBe(true);
    expect(h.boundsCalls.at(-1)?.y).toBe(40);
    h.pane.dispose();
  });

  it("supports handoff banner bounds & locks, Keep session toggle, and region pick includeErrors checkbox", async () => {
    let releasePersist!: () => void;
    const persistCalls: Array<{ id: string; persistent: boolean }> = [];
    let releaseHandoff!: () => void;
    const handoffCalls: Array<{ id: string; decision: "continue" | "cancel" }> = [];
    const h = createHarness({
      onSetPersistent: (id, persistent) => {
        persistCalls.push({ id, persistent });
        return new Promise<void>((resolve) => {
          releasePersist = resolve;
        });
      },
      onResolveHandoff: (id, decision) => {
        handoffCalls.push({ id, decision });
        return new Promise<void>((resolve) => {
          releaseHandoff = resolve;
        });
      },
    });

    h.pane.showPreview(baseState({ persistent: true, handoff: { reason: "Log in with SSO" }, errorCount: 2, errors: ["[console] e1", "[console] e2"] }));
    const keepBtn = h.actionButton("keep");
    expect(keepBtn.classList.contains("active")).toBe(true);
    expect(keepBtn.getAttribute("aria-pressed")).toBe("true");
    keepBtn.click();
    keepBtn.click();
    expect(persistCalls).toEqual([{ id: "prev-1", persistent: false }]);
    expect(keepBtn.disabled).toBe(true);
    releasePersist();
    await vi.waitFor(() => expect(keepBtn.disabled).toBe(false));

    expect(h.handoffBar.hidden).toBe(false);
    expect(h.el.querySelector(".web-preview-handoff-text")?.textContent).toBe("Agent waiting: Log in with SSO");
    expect(h.boundsCalls.at(-1)?.y).toBe(78);

    const continueBtn = h.handoffBar.querySelectorAll("button").find((b) => b.textContent === "Continue")!;
    continueBtn.click();
    continueBtn.click();
    expect(handoffCalls).toEqual([{ id: "prev-1", decision: "continue" }]);
    expect(continueBtn.disabled).toBe(true);
    releaseHandoff();
    await vi.waitFor(() => expect(continueBtn.disabled).toBe(false));

    h.pane.updateState(baseState({ errorCount: 2, errors: ["[console] e1", "[console] e2"] }));
    expect(h.handoffBar.hidden).toBe(true);
    expect(h.boundsCalls.at(-1)?.y).toBe(40);

    // Region pick + Include errors checkbox
    h.pane.showPicked(pickedElement({ kind: "region", selector: ".card", tag: "region", rect: { x: 0, y: 0, width: 180, height: 90 } }));
    h.pane.updateState(baseState({ canSend: true, errorCount: 2, errors: ["[console] e1", "[console] e2"] }));
    expect(h.el.querySelector(".web-preview-picked-summary")?.textContent).toBe("📷 Area 180×90 (.card)");
    const includeLabel = h.el.querySelector(".web-preview-include-errors")!;
    expect(includeLabel.hidden).toBe(false);
    expect(includeLabel.querySelector("span")?.textContent).toBe("Include 2 errors");
    const checkbox = includeLabel.querySelector("input") as unknown as { checked: boolean };
    expect(checkbox.checked).toBe(true);
    checkbox.checked = false;
    h.pickedBar.querySelectorAll("button").find((b) => b.textContent === "Send to terminal")!.click();
    await vi.waitFor(() =>
      expect(h.sendSelectionCalls).toEqual([{ previewId: "prev-1", note: "", includeErrors: false }]),
    );
    h.pane.dispose();
  });

  it("avoids rebuilding unchanged errors DOM and skips hidden-pane window focus/resize bounds IPC", async () => {
    const h = createHarness();
    h.pane.showPreview(baseState({ errorCount: 1, errors: ["[console] persistent bug"] }));
    h.errorsToggleBtn().click();
    const firstLi = h.el.querySelectorAll(".web-preview-errors-item")[0]!;

    // Unchanged errors on loading/title state update preserve existing <li> node
    h.pane.updateState(baseState({ loading: true, title: "Updated Title", errorCount: 1, errors: ["[console] persistent bug"] }));
    expect(h.el.querySelectorAll(".web-preview-errors-item")[0]).toBe(firstLi);

    // Changing errors updates the list cleanly
    h.pane.updateState(baseState({ loading: false, errorCount: 2, errors: ["[console] persistent bug", "[network] 500"] }));
    expect(h.el.querySelectorAll(".web-preview-errors-item")).toHaveLength(2);
    expect(h.el.querySelectorAll(".web-preview-errors-item")[0]).not.toBe(firstLi);

    // Hidden pane skips redundant window focus/resize IPC
    const beforeHide = h.boundsCalls.length;
    h.pane.hideView();
    expect(h.boundsCalls.length).toBe(beforeHide + 1);
    const afterHide = h.boundsCalls.length;
    windowStub.emit("focus");
    windowStub.emit("resize");
    await new Promise((resolve) => setTimeout(resolve, 45));
    expect(h.boundsCalls.length).toBe(afterHide);
    h.pane.dispose();
  });
});
