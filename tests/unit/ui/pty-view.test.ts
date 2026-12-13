import { afterEach, describe, expect, it, vi } from "vitest";

const webglState = vi.hoisted(() => ({
  instances: [] as Array<{
    clearTextureAtlas: ReturnType<typeof vi.fn>;
    dispose: ReturnType<typeof vi.fn>;
    triggerLoss: () => void;
  }>,
}));

vi.mock("@xterm/xterm", () => ({ Terminal: class {} }));
vi.mock("@xterm/addon-fit", () => ({ FitAddon: class {} }));
vi.mock("@xterm/addon-webgl", () => ({
  WebglAddon: class {
    clearTextureAtlas = vi.fn();
    dispose = vi.fn();
    private lossCb: (() => void) | null = null;
    constructor() {
      webglState.instances.push({
        clearTextureAtlas: this.clearTextureAtlas,
        dispose: this.dispose,
        triggerLoss: () => this.lossCb?.(),
      });
    }
    onContextLoss(cb: () => void) {
      this.lossCb = cb;
      return { dispose: () => {} };
    }
  },
}));
vi.mock("@xterm/addon-search", () => ({ SearchAddon: class {} }));
vi.mock("../../../src/components/modals", () => ({ toast: vi.fn() }));

import { PtyView } from "../../../src/pty-view.ts";

function fixture() {
  vi.stubGlobal("getComputedStyle", () => ({ visibility: "visible" }));
  const container = { clientWidth: 960, clientHeight: 600 };
  const proposeDimensions = vi.fn(() => ({ cols: 120, rows: 30 }));
  const resize = vi.fn();
  const refresh = vi.fn();
  const loadAddon = vi.fn();
  const view = Object.assign(Object.create(PtyView.prototype), {
    disposed: false, visible: false, watchdog: null, refreshFont: false,
    webglAddon: null, webglAttempted: false, lastRender: 0, container,
    term: { element: { parentElement: container }, cols: 80, rows: 24, textarea: null, resize, refresh, loadAddon },
    fitAddon: { proposeDimensions }, correctedCols: (_parent: unknown, cols: number) => cols,
    readScrollAnchor: () => ({ pinToBottom: true, fromBottom: 0 }), restoreScrollAnchor: vi.fn(),
  }) as PtyView;
  return { view, proposeDimensions, resize, refresh, loadAddon };
}

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("PTY visibility and sizing", () => {
  it("keeps measurable background terminals from sending resizes until activation", () => {
    vi.useFakeTimers();
    const { view, proposeDimensions, resize } = fixture();
    view.fit();
    expect(proposeDimensions).not.toHaveBeenCalled();
    expect(resize).not.toHaveBeenCalled();
    view.setVisible(true);
    view.fit();
    expect(resize).toHaveBeenCalledExactlyOnceWith(120, 30);
    view.setVisible(false);
    view.fit();
    expect(resize).toHaveBeenCalledTimes(1);
  });

  it("does not resize the active terminal when its work pane is minimized", () => {
    const { view, proposeDimensions } = fixture();
    Object.assign(view, { visible: true });
    vi.stubGlobal("getComputedStyle", () => ({ visibility: "hidden" }));
    view.fit();
    expect(proposeDimensions).not.toHaveBeenCalled();
  });

  it("does not fit a disposed view even while marked visible", () => {
    const { view, proposeDimensions } = fixture();
    Object.assign(view, { disposed: true, visible: true });
    view.fit();
    expect(proposeDimensions).not.toHaveBeenCalled();
  });

  it("refreshes the texture atlas and rows on font load even when dimensions are unchanged", () => {
    webglState.instances.length = 0;
    const { view, resize, refresh } = fixture();
    Object.assign(view, {
      visible: true,
      refreshFont: true,
      term: {
        ...(view as unknown as { term: Record<string, unknown> }).term,
        cols: 120,
        rows: 30,
      },
      webglAddon: { clearTextureAtlas: vi.fn() },
    });
    const atlas = (view as unknown as { webglAddon: { clearTextureAtlas: ReturnType<typeof vi.fn> } }).webglAddon.clearTextureAtlas;
    view.fit();
    expect(resize).not.toHaveBeenCalled();
    expect(atlas).toHaveBeenCalledTimes(1);
    expect(refresh).toHaveBeenCalledExactlyOnceWith(0, 29);
  });

  it("schedules a post-layout atlas clear and repaint when becoming visible", () => {
    webglState.instances.length = 0;
    const rafQueue: Array<() => void> = [];
    vi.stubGlobal("requestAnimationFrame", (cb: () => void) => {
      rafQueue.push(cb);
      return rafQueue.length;
    });
    const { view, refresh, loadAddon } = fixture();
    view.setVisible(true);
    expect(loadAddon).toHaveBeenCalledTimes(1);
    expect(webglState.instances).toHaveLength(1);
    expect(refresh).not.toHaveBeenCalled();
    for (const cb of rafQueue) cb();
    expect(webglState.instances[0]!.clearTextureAtlas).toHaveBeenCalledTimes(1);
    expect(refresh).toHaveBeenCalledExactlyOnceWith(0, 23);
  });

  it("disposes a lost WebGL context and refreshes back onto the DOM renderer", () => {
    webglState.instances.length = 0;
    const { view, refresh } = fixture();
    view.setVisible(true);
    const addon = webglState.instances[0]!;
    addon.triggerLoss();
    expect(addon.dispose).toHaveBeenCalledTimes(1);
    expect((view as unknown as { webglAddon: unknown }).webglAddon).toBeNull();
    expect(refresh).toHaveBeenCalledExactlyOnceWith(0, 23);
  });
});
