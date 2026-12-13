import { describe, expect, it } from "vitest";
import { PreviewDomRefStore, runPreviewDomAction } from "../../../electron/web-preview-dom.ts";

class FakeElement {
  readonly tagName: string;
  readonly attrs = new Map<string, string>();
  readonly children: FakeElement[] = [];
  readonly events: string[] = [];
  value = "";
  checked = false;
  textContent = "";
  outerHTML = "";
  isConnected = true;
  clicked = false;
  focused = false;
  form: { requestSubmit?: () => void } | null = null;
  options: Array<{ value: string; textContent: string }> = [];
  shadowRoot: { children: FakeElement[] } | null = null;
  ownerDocument: { baseURI: string } = { baseURI: "https://example.com/signup" };

  constructor(tag: string, attrs: Record<string, string> = {}, text = "") {
    this.tagName = tag.toUpperCase();
    for (const [k, v] of Object.entries(attrs)) this.attrs.set(k, v);
    this.textContent = text;
    this.outerHTML = `<${tag.toLowerCase()}>${text}</${tag.toLowerCase()}>`;
  }

  hasAttribute(name: string): boolean {
    return this.attrs.has(name);
  }

  getAttribute(name: string): string | null {
    return this.attrs.get(name) ?? null;
  }

  setAttribute(name: string, val: string): void {
    this.attrs.set(name, val);
  }

  closest(selector: string): FakeElement | null {
    if (selector.toLowerCase() === this.tagName.toLowerCase()) return this;
    return null;
  }

  cloneNode(): FakeElement {
    const clone = new FakeElement(this.tagName, Object.fromEntries(this.attrs), this.textContent);
    clone.outerHTML = this.outerHTML;
    clone.children.push(...this.children);
    return clone;
  }

  querySelectorAll(selector: string): FakeElement[] {
    if (!selector.includes("password")) return [];
    const out: FakeElement[] = [];
    const visit = (node: FakeElement): void => {
      for (const child of node.children) {
        if (child.tagName === "INPUT" && (child.getAttribute("type") || "").toLowerCase() === "password") {
          out.push(child);
        }
        visit(child);
      }
    };
    visit(this);
    return out;
  }

  append(...kids: FakeElement[]): this {
    this.children.push(...kids);
    return this;
  }

  click(): void {
    this.clicked = true;
    this.events.push("click");
  }

  focus(): void {
    this.focused = true;
  }

  scrollIntoView(): void {}

  dispatchEvent(ev: { type: string }): boolean {
    this.events.push(ev.type);
    return true;
  }
}

function makeFakeDoc(root: FakeElement, title = "Sign Up", href = "https://example.com/signup") {
  const bySelector = new Map<string, FakeElement>();
  const register = (selector: string, el: FakeElement) => bySelector.set(selector, el);
  const doc = {
    title,
    body: root,
    documentElement: root,
    activeElement: null as FakeElement | null,
    getElementById: (id: string) => bySelector.get(`#${id}`) ?? null,
    querySelector: (selector: string) => bySelector.get(selector) ?? null,
  } as unknown as Document;
  const win = {
    location: { href },
    Event: class {
      type: string;
      constructor(type: string) {
        this.type = type;
      }
    },
    MouseEvent: class {
      type: string;
      constructor(type: string) {
        this.type = type;
      }
    },
    KeyboardEvent: class {
      type: string;
      constructor(type: string) {
        this.type = type;
      }
    },
    getComputedStyle: () => ({ display: "block", visibility: "visible" }),
  } as unknown as Window;
  return { doc, win, register };
}

describe("Web Preview DOM actions", () => {
  it("captures snapshots with @eN refs, redacts passwords, skips inspector overlay, and runs click/fill/type/press/get", async () => {
    const body = new FakeElement("body");
    const heading = new FakeElement("h1", {}, "Create account");
    const email = new FakeElement("input", { type: "email", placeholder: "Email" });
    const pass = new FakeElement("input", { type: "password", "aria-label": "Password" });
    pass.value = "super-secret";
    let submitted = false;
    pass.form = {
      requestSubmit: () => {
        submitted = true;
      },
    };
    const submit = new FakeElement("button", { type: "submit" }, "Continue");
    const inspector = new FakeElement("div", { "data-selt-inspector": "1" });
    inspector.append(new FakeElement("button", {}, "Hidden overlay button"));
    body.append(heading, email, pass, submit, inspector);

    const { doc, win, register } = makeFakeDoc(body);
    register("#email", email);
    const refs = new PreviewDomRefStore();

    const snap = await runPreviewDomAction(doc, win, refs, { action: "snapshot", interactive: true, compact: true });
    expect(snap.ok).toBe(true);
    if (!snap.ok) throw new Error(snap.error);
    const text = String(snap.data.snapshot);
    expect(text).toContain("[h1] Create account");
    expect(text).toContain('@e1 [input:email] "Email"');
    expect(text).toContain('@e2 [input:password] "Password" (value="[redacted]")');
    expect(text).not.toContain("super-secret");
    expect(text).toContain('@e3 [button] "Continue"');
    expect(text).not.toContain("Hidden overlay button");

    const filledEmail = await runPreviewDomAction(doc, win, refs, { action: "fill", selector: "@e1", text: "dev@example.com" });
    expect(filledEmail).toMatchObject({ ok: true, data: { masked: false, length: 15 } });
    expect(email.value).toBe("dev@example.com");
    expect(email.events).toEqual(["input", "change"]);

    const typedPass = await runPreviewDomAction(doc, win, refs, { action: "type", selector: "@e2", text: "!" });
    expect(typedPass).toMatchObject({ ok: true, data: { masked: true, length: 1 } });
    expect(pass.value).toBe("super-secret!");

    const redacted = await runPreviewDomAction(doc, win, refs, { action: "get", property: "value", selector: "@e2" });
    expect(redacted).toEqual({ ok: true, data: { property: "value", value: "[redacted]", masked: true } });

    const pressed = await runPreviewDomAction(doc, win, refs, { action: "press", key: "Enter", selector: "@e2" });
    expect(pressed).toEqual({ ok: true, data: { key: "Enter" } });
    expect(submitted).toBe(true);

    const paste = await runPreviewDomAction(doc, win, refs, { action: "press", key: "Control+v" });
    expect(paste).toEqual({ ok: false, error: "press cannot paste the clipboard; use fill or type with the text" });

    const clicked = await runPreviewDomAction(doc, win, refs, { action: "click", selector: "@e3" });
    expect(clicked).toMatchObject({ ok: true, data: { tag: "button", text: "Continue" } });
    expect(submit.clicked).toBe(true);

    expect(await runPreviewDomAction(doc, win, refs, { action: "get", property: "url" })).toEqual({
      ok: true,
      data: { property: "url", value: "https://example.com/signup" },
    });

    submit.isConnected = false;
    const stale = await runPreviewDomAction(doc, win, refs, { action: "click", selector: "@e3" });
    expect(stale.ok).toBe(false);
    if (!stale.ok) expect(stale.error).toContain("stale ref @e3");
  });

  it("handles Buffer-free sandbox, select without option bloat, shadow DOM, file/disabled/inert guards, target=_blank, Enter on button, and HTML password redaction", async () => {
    const body = new FakeElement("body");
    const select = new FakeElement("select", { "aria-label": "Country" });
    select.options = Array.from({ length: 12 }, (_, i) => ({ value: `c${i}`, textContent: `Country ${i}` }));

    const shadowHost = new FakeElement("custom-widget");
    const shadowButton = new FakeElement("button", {}, "Shadow Action");
    shadowHost.shadowRoot = { children: [shadowButton] };

    const fileInput = new FakeElement("input", { type: "file", "aria-label": "Avatar" });
    const disabledBtn = new FakeElement("button", { disabled: "" }, "Disabled");
    const inertDiv = new FakeElement("div", { inert: "" });
    inertDiv.append(new FakeElement("button", {}, "Inert Button"));
    const blankLink = new FakeElement("a", { href: "/docs", target: "_blank" }, "Docs");

    const form = new FakeElement("form");
    const pw = new FakeElement("input", { type: "password", value: "topsecret" });
    form.append(pw);
    form.outerHTML = '<form><input type="password" value="topsecret"></form>';
    form.cloneNode = () => {
      const cloned = new FakeElement("form");
      const pwClone = new FakeElement("input", { type: "password", value: "topsecret" });
      cloned.children.push(pwClone);
      Object.defineProperty(cloned, "outerHTML", {
        get: () => `<form><input type="password" value="${pwClone.getAttribute("value")}"></form>`,
      });
      return cloned;
    };

    body.append(select, shadowHost, fileInput, disabledBtn, inertDiv, blankLink, form);
    const { doc, win, register } = makeFakeDoc(body);
    register("#form", form);
    const refs = new PreviewDomRefStore();

    // Verify runSnapshot works in a sandbox where globalThis.Buffer is undefined
    const origBuffer = globalThis.Buffer;
    (globalThis as unknown as { Buffer?: unknown }).Buffer = undefined;
    try {
      const snap = await runPreviewDomAction(doc, win, refs, { action: "snapshot", interactive: true, compact: true });
      expect(snap.ok).toBe(true);
      if (!snap.ok) throw new Error(snap.error);
      const text = String(snap.data.snapshot);
      expect(text).toContain('@e1 [select] "Country" (options=["Country 0"');
      expect(text).toContain(",+4 more])");
      expect(text).toContain('@e2 [button] "Shadow Action"');
      expect(text).not.toContain("Inert Button");
      expect(snap.data.count).toBe(6);
    } finally {
      (globalThis as unknown as { Buffer?: unknown }).Buffer = origBuffer;
    }

    const fileErr = await runPreviewDomAction(doc, win, refs, { action: "fill", selector: "@e3", text: "/tmp/a.png" });
    expect(fileErr.ok).toBe(false);
    if (!fileErr.ok) expect(fileErr.error).toContain("file inputs");

    const disabledClick = await runPreviewDomAction(doc, win, refs, { action: "click", selector: "@e4" });
    expect(disabledClick).toEqual({ ok: false, error: "element is disabled" });

    const blankClick = await runPreviewDomAction(doc, win, refs, { action: "click", selector: "@e5" });
    expect(blankClick).toMatchObject({
      ok: true,
      data: { newTabBlocked: true, href: "https://example.com/docs" },
    });

    await runPreviewDomAction(doc, win, refs, { action: "press", key: "Enter", selector: "@e2" });
    expect(shadowButton.clicked).toBe(true);

    const safeHtml = await runPreviewDomAction(doc, win, refs, { action: "get", property: "html", selector: "#form" });
    expect(safeHtml.ok).toBe(true);
    if (safeHtml.ok) {
      expect(String(safeHtml.data.value)).not.toContain("topsecret");
      expect(String(safeHtml.data.value)).toContain("[redacted]");
    }
  });

  it("supports scroll, hover, rect, and accessible same-origin iframes (skipping cross-origin frames safely)", async () => {
    const body = new FakeElement("body");
    const scroller = new FakeElement("div", { id: "feed" }) as FakeElement & {
      scrollLeft: number;
      scrollTop: number;
      scrollWidth: number;
      scrollHeight: number;
      clientWidth: number;
      clientHeight: number;
      scrolledIntoView?: boolean;
    };
    scroller.scrollLeft = 0;
    scroller.scrollTop = 0;
    scroller.scrollWidth = 400;
    scroller.scrollHeight = 2000;
    scroller.clientWidth = 400;
    scroller.clientHeight = 500;
    (scroller as { getBoundingClientRect?: () => { left: number; top: number; width: number; height: number } }).getBoundingClientRect =
      () => ({ left: 20, top: 80, width: 400, height: 500 });

    const menuTrigger = new FakeElement("button", {}, "Menu") as FakeElement & {
      getBoundingClientRect?: () => { left: number; top: number; width: number; height: number };
    };
    menuTrigger.getBoundingClientRect = () => ({ left: 100, top: 40, width: 80, height: 30 });

    const sameOriginFrame = new FakeElement("iframe", { title: "Checkout" }) as FakeElement & {
      contentDocument?: unknown;
      contentWindow?: unknown;
      getBoundingClientRect?: () => { left: number; top: number; width: number; height: number };
    };
    sameOriginFrame.getBoundingClientRect = () => ({ left: 50, top: 120, width: 320, height: 240 });

    const frameBody = new FakeElement("body");
    const frameBtn = new FakeElement("button", {}, "Pay inside iframe") as FakeElement & {
      ownerDocument?: unknown;
      getBoundingClientRect?: () => { left: number; top: number; width: number; height: number };
    };
    frameBtn.getBoundingClientRect = () => ({ left: 10, top: 20, width: 100, height: 32 });
    frameBody.append(frameBtn);

    const frameWin = {
      frameElement: sameOriginFrame,
      getComputedStyle: () => ({ display: "block", visibility: "visible" }),
      Event: class {
        type: string;
        constructor(type: string) { this.type = type; }
      },
      MouseEvent: class {
        type: string;
        constructor(type: string) { this.type = type; }
      },
    } as unknown as Window;
    const frameDoc = {
      body: frameBody,
      documentElement: frameBody,
      defaultView: frameWin,
      querySelector: (sel: string) => (sel === ".frame-pay" ? frameBtn : null),
      querySelectorAll: () => [],
    } as unknown as Document;
    frameBtn.ownerDocument = frameDoc;
    sameOriginFrame.contentDocument = frameDoc;
    sameOriginFrame.contentWindow = frameWin;

    const crossOriginFrame = new FakeElement("iframe", { title: "Ads" });
    Object.defineProperty(crossOriginFrame, "contentDocument", {
      get() {
        throw new Error("Blocked a frame with origin from accessing a cross-origin frame");
      },
    });

    body.append(scroller, menuTrigger, sameOriginFrame, crossOriginFrame);
    const { doc, win, register } = makeFakeDoc(body);
    register("#feed", scroller);
    (doc as unknown as { querySelectorAll: (sel: string) => unknown[] }).querySelectorAll = (sel: string) =>
      sel === "iframe" ? [sameOriginFrame, crossOriginFrame] : [];
    (doc as unknown as { scrollingElement: unknown }).scrollingElement = {
      scrollLeft: 0,
      scrollTop: 0,
      scrollWidth: 1000,
      scrollHeight: 3000,
      clientWidth: 1000,
      clientHeight: 700,
    };
    Object.assign(win, {
      innerWidth: 1000,
      innerHeight: 700,
      scrollX: 0,
      scrollY: 0,
      scrollTo: (x: number, y: number) => {
        (win as unknown as { scrollX: number; scrollY: number }).scrollX = x;
        (win as unknown as { scrollX: number; scrollY: number }).scrollY = y;
      },
    });

    const refs = new PreviewDomRefStore();
    const snap = await runPreviewDomAction(doc, win, refs, { action: "snapshot", interactive: true, compact: true });
    expect(snap.ok).toBe(true);
    if (!snap.ok) throw new Error(snap.error);
    expect(String(snap.data.snapshot)).toContain('[iframe] "Checkout"');
    expect(String(snap.data.snapshot)).toContain('@e2 [button] "Pay inside iframe"');

    // Click inside same-origin iframe by @e2 and via CSS selector fallback
    const clickedRef = await runPreviewDomAction(doc, win, refs, { action: "click", selector: "@e2" });
    expect(clickedRef.ok).toBe(true);
    expect(frameBtn.clicked).toBe(true);

    // rect accounts for iframe offset (50 + 10 = 60, 120 + 20 = 140)
    const iframeRect = await runPreviewDomAction(doc, win, refs, { action: "rect", selector: ".frame-pay" });
    expect(iframeRect).toEqual({
      ok: true,
      data: { rect: { x: 60, y: 140, width: 100, height: 32 } },
    });

    // hover dispatches pointer + mouse events at center (140, 55)
    const hovered = await runPreviewDomAction(doc, win, refs, { action: "hover", selector: "@e1" });
    expect(hovered).toMatchObject({ ok: true, data: { x: 140, y: 55 } });
    expect(menuTrigger.events).toEqual(expect.arrayContaining(["mouseover", "mouseenter", "mousemove"]));

    // window scroll & container scroll
    const winScrolled = await runPreviewDomAction(doc, win, refs, { action: "scroll", direction: "down", amount: 300 });
    expect(winScrolled).toMatchObject({ ok: true, data: { scrolledTarget: "window", scrollY: 300, maxScrollY: 2300 } });

    const containerScrolled = await runPreviewDomAction(doc, win, refs, {
      action: "scroll",
      selector: "#feed",
      direction: "bottom",
    });
    expect(containerScrolled).toMatchObject({ ok: true, data: { scrolledTarget: "container", scrollY: 1500, maxScrollY: 1500 } });

    // scroll uses behavior: "instant" when scrollTo accepts an options object, and hover rejects 0x0 elements
    let capturedOpts: unknown = null;
    (win as unknown as { scrollTo: (opts?: ScrollToOptions) => void }).scrollTo = (opts?: ScrollToOptions) => {
      capturedOpts = opts;
    };
    await runPreviewDomAction(doc, win, refs, { action: "scroll", direction: "top" });
    expect(capturedOpts).toMatchObject({ left: 0, top: 0, behavior: "instant" });

    const collapsed = new FakeElement("button", { id: "zero" }, "Hidden Box") as FakeElement & {
      getBoundingClientRect?: () => { left: number; top: number; width: number; height: number };
    };
    collapsed.getBoundingClientRect = () => ({ left: 0, top: 0, width: 0, height: 0 });
    body.append(collapsed);
    register("#zero", collapsed);
    const hoverZero = await runPreviewDomAction(doc, win, refs, { action: "hover", selector: "#zero" });
    expect(hoverZero.ok).toBe(false);
  });
});
