import { existsSync, readFileSync } from "node:fs";
import { createServer, type Server } from "node:http";
import { join } from "node:path";
import { test, expect } from "./fixtures.ts";
import type { CliControlDiscovery } from "../../shared/cli-protocol.ts";
import { sendCliRequest } from "../../shared/cli-transport.ts";

const mod = process.platform === "darwin" ? "Meta" : "Control";

async function startTestSite(): Promise<{ url: string; close: () => Promise<void> }> {
  const server: Server = createServer((_req, res) => {
    res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
    res.end(`<!doctype html>
<html>
  <body style="margin:0;padding:24px;background:rgb(32,74,135);color:#fff;font-family:sans-serif">
    <h1>Preview Test</h1>
    <input id="box" type="text" value="hello world" />
    <button id="cta" type="button">Action</button>
  </body>
</html>`);
  });
  await new Promise<void>((resolveListen) => server.listen(0, "127.0.0.1", resolveListen));
  const addr = server.address();
  if (!addr || typeof addr === "string") throw new Error("Expected TCP address");
  return {
    url: `http://127.0.0.1:${addr.port}/`,
    close: () => {
      server.closeAllConnections?.();
      return new Promise<void>((resolveClose) => server.close(() => resolveClose()));
    },
  };
}

async function readCliTarget(runRoot: string): Promise<CliControlDiscovery> {
  const discoveryPath = join(runRoot, "user-data", "cli-control.json");
  await expect.poll(() => existsSync(discoveryPath), { timeout: 10_000 }).toBe(true);
  return JSON.parse(readFileSync(discoveryPath, "utf8")) as CliControlDiscovery;
}

test.describe("Web Preview browser bar, Settings staging, and clipboard routing", () => {
  test("browser toolbar layout, omnibox editing, viewports, and offscreen captures while Settings is open", async ({
    page,
    projectRoot,
    runRoot,
  }) => {
    await expect(page.locator("#splash")).toBeHidden({ timeout: 15_000 });
    const site = await startTestSite();
    try {
      const target = await readCliTarget(runRoot);
      const openRes = await sendCliRequest(
        target,
        { type: "preview", action: "open", url: site.url, cwd: projectRoot, noFocus: true },
        { timeoutMs: 15_000 },
      );
      expect(openRes.ok).toBe(true);

      const toolbar = page.locator(".web-preview-toolbar");
      const urlInput = page.locator(".web-preview-url");
      const host = page.locator(".web-preview-host");
      await expect(toolbar).toBeVisible({ timeout: 10_000 });
      await expect(urlInput).toHaveValue(site.url);
      await expect(toolbar.locator("button", { hasText: /^Go$/ })).toHaveCount(0);

      // Single-row browser toolbar sits above the native WebContentsView host without overlap
      const toolbarBox = await toolbar.boundingBox();
      const hostBox = await host.boundingBox();
      expect(toolbarBox).not.toBeNull();
      expect(hostBox).not.toBeNull();
      expect(toolbarBox!.height).toBeGreaterThanOrEqual(36);
      expect(toolbarBox!.height).toBeLessThanOrEqual(46);
      expect(hostBox!.y).toBeGreaterThanOrEqual(toolbarBox!.y + toolbarBox!.height - 1);

      // Omnibox Escape restores URL; Cut + Paste work inside the address pill
      await urlInput.click();
      await urlInput.fill("https://draft.invalid/");
      await urlInput.press("Escape");
      await expect(urlInput).toHaveValue(site.url);

      await urlInput.click();
      await page.keyboard.press(`${mod}+a`);
      await page.keyboard.press(`${mod}+x`);
      await expect(urlInput).toHaveValue("");
      await page.keyboard.press(`${mod}+v`);
      await expect(urlInput).toHaveValue(site.url);

      // Viewport button cycles Desktop -> Tablet 768 -> Mobile 390 -> Desktop
      const viewportBtn = page.locator('[data-preview-action="viewport"]');
      const viewportTag = viewportBtn.locator(".web-preview-viewport-tag");
      await expect(viewportTag).toBeHidden();
      await viewportBtn.click();
      await expect(viewportTag).toHaveText("768");
      await viewportBtn.click();
      await expect(viewportTag).toHaveText("390");
      await viewportBtn.click();
      await expect(viewportTag).toBeHidden();

      // Open Settings modal (suspends WebPreviewPane and hides main WebContentsView)
      await page.locator("#btn-topbar-settings").click();
      const settingsModal = page.locator("#modal-root .settings-modal");
      await expect(settingsModal).toBeVisible();

      // While Settings stays open, CLI screenshot + viewport + snapshot succeed via offscreen stage
      const shotDesktop = await sendCliRequest(
        target,
        { type: "preview", action: "screenshot", cwd: projectRoot },
        { timeoutMs: 15_000 },
      );
      expect(shotDesktop.ok).toBe(true);
      const desktopData = shotDesktop.data as { imagePath: string; width: number; height: number; bytes: number };
      expect(existsSync(desktopData.imagePath)).toBe(true);
      expect(desktopData.bytes).toBeGreaterThan(500);
      expect(desktopData.width).toBeGreaterThan(0);
      expect(desktopData.height).toBeGreaterThan(0);

      const setMobile = await sendCliRequest(
        target,
        { type: "preview", action: "viewport", viewport: "mobile", cwd: projectRoot },
        { timeoutMs: 15_000 },
      );
      expect(setMobile.ok).toBe(true);
      expect((setMobile.data as { bounds: { width: number } }).bounds.width).toBe(390);

      const snap = await sendCliRequest(
        target,
        { type: "preview", action: "snapshot", interactive: true, cwd: projectRoot },
        { timeoutMs: 15_000 },
      );
      expect(snap.ok).toBe(true);
      expect(JSON.stringify(snap.data)).toContain("Action");

      const shotMobile = await sendCliRequest(
        target,
        { type: "preview", action: "screenshot", cwd: projectRoot },
        { timeoutMs: 15_000 },
      );
      expect(shotMobile.ok).toBe(true);
      const mobileData = shotMobile.data as { imagePath: string; width: number; height: number; bytes: number };
      expect(existsSync(mobileData.imagePath)).toBe(true);
      expect(mobileData.bytes).toBeGreaterThan(500);
      expect(mobileData.height).toBeGreaterThan(mobileData.width);

      // Opening/capturing in the background must never dismiss or cover Settings
      await expect(settingsModal).toBeVisible();

      // Closing Settings restores preview visibility on the main window
      await settingsModal.locator(".settings-close").click();
      await expect(settingsModal).toBeHidden();
      await expect
        .poll(async () => {
          const st = await sendCliRequest(target, { type: "preview", action: "status", cwd: projectRoot }, { timeoutMs: 10_000 });
          return st.ok ? (st.data as { visible: boolean }).visible : false;
        }, { timeout: 10_000 })
        .toBe(true);
    } finally {
      await site.close();
    }
  });

  test("routes Edit menu commands and Reload to the focused preview WebContentsView", async ({
    electronApp,
    page,
    projectRoot,
    runRoot,
  }) => {
    await expect(page.locator("#splash")).toBeHidden({ timeout: 15_000 });
    const site = await startTestSite();
    try {
      const target = await readCliTarget(runRoot);
      const openRes = await sendCliRequest(
        target,
        { type: "preview", action: "open", url: site.url, cwd: projectRoot },
        { timeoutMs: 15_000 },
      );
      expect(openRes.ok).toBe(true);

      await expect
        .poll(async () => {
          const st = await sendCliRequest(target, { type: "preview", action: "status", cwd: projectRoot }, { timeoutMs: 10_000 });
          return st.ok ? (st.data as { visible: boolean }).visible : false;
        }, { timeout: 10_000 })
        .toBe(true);

      // Mark Selt's own renderer so we prove View -> Reload hits only the preview
      await page.evaluate(() => {
        (window as any).__seltNoReload = "intact";
      });

      const outcome = await electronApp.evaluate(async ({ BrowserWindow, Menu, clipboard }, targetUrl) => {
        const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms));
        const win = BrowserWindow.getAllWindows().find((w) => !w.isDestroyed());
        if (!win) throw new Error("Missing main BrowserWindow");
        win.focus();
        const view = win.contentView.children.find((v: any) => v.webContents?.getURL?.()?.startsWith(targetUrl)) as any;
        if (!view) throw new Error("Missing preview WebContentsView");
        const wc = view.webContents;
        wc.focus();
        await wc.executeJavaScript('(() => { const i = document.getElementById("box"); i.focus(); i.setSelectionRange(0, 5); })()');
        await sleep(60);

        const menu = Menu.getApplicationMenu();
        if (!menu) throw new Error("Missing application menu");
        const clickMenuItem = (topLabel: string, itemLabel: string): void => {
          const top = menu.items.find((m) => m.label === topLabel);
          const item = top?.submenu?.items.find((i) => i.label === itemLabel);
          if (!item) throw new Error(`Missing menu item ${topLabel} -> ${itemLabel}`);
          (item.click as any)(item, win, {});
        };

        clickMenuItem("Edit", "Copy");
        await sleep(80);
        const copied = clipboard.readText();

        clickMenuItem("Edit", "Cut");
        await sleep(80);
        const afterCut = await wc.executeJavaScript('document.getElementById("box").value');

        clickMenuItem("Edit", "Undo");
        await sleep(80);
        const afterUndo = await wc.executeJavaScript('document.getElementById("box").value');

        clipboard.writeText("PASTED_OK");
        clickMenuItem("Edit", "Select All");
        await sleep(60);
        clickMenuItem("Edit", "Paste");
        await sleep(80);
        const afterPaste = await wc.executeJavaScript('document.getElementById("box").value');

        const reloadedPromise = new Promise<void>((resolveLoad) => {
          wc.once("did-finish-load", () => resolveLoad());
        });
        clickMenuItem("View", "Reload");
        await reloadedPromise;
        const afterReload = await wc.executeJavaScript('document.getElementById("box").value');

        return { copied, afterCut, afterUndo, afterPaste, afterReload };
      }, site.url);

      expect(outcome).toEqual({
        copied: "hello",
        afterCut: " world",
        afterUndo: "hello world",
        afterPaste: "PASTED_OK",
        afterReload: "hello world",
      });
      expect(await page.evaluate(() => (window as any).__seltNoReload)).toBe("intact");
    } finally {
      await site.close();
    }
  });
});
