import { mkdirSync, readFileSync, readdirSync, realpathSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { test, expect, closeOwnedElectron, launchOwnedElectron } from "./fixtures.ts";
import { EXTERNAL_CLIS } from "../../shared/types.ts";
import { mockLifecycleDialogs } from "./lifecycle-dialog.ts";

test("quit and restart restores open agent, shell and CLI tabs in every project", async ({ page, electronApp, runRoot }) => {
  await expect(page.locator("#splash")).toBeHidden();
  const first = (await page.evaluate(() => window.selt.projectList()))[0]!;
  expect(await page.evaluate((projectId) => window.selt.createTerminal({ type: "shell", projectId }), first.id)).toMatchObject({ ok: true });
  const second = join(runRoot, "second-project");
  mkdirSync(second);
  await electronApp.evaluate(({ dialog }, cwd) => {
    dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [cwd] });
  }, second);
  expect(await page.evaluate(() => window.selt.projectOpen())).toMatchObject({ cwd: second });
  await expect(page.locator(".project-tab")).toHaveCount(2);
  const secondProject = (await page.evaluate(() => window.selt.projectList())).find((p) => p.cwd === second)!;
  expect(await page.evaluate((projectId) => window.selt.createTerminal({ type: "shell", projectId }), secondProject.id)).toMatchObject({ ok: true });
  const bin = join(runRoot, "cli-bin");
  mkdirSync(bin);
  for (const cli of EXTERNAL_CLIS) {
    const executable = cli === "gemini" ? "agy" : cli;
    writeFileSync(join(bin, executable), "#!/bin/sh\nexec /bin/cat\n", { mode: 0o700 });
  }
  await electronApp.evaluate((_, bin) => {
    process.env.PATH = `${bin}:${process.env.PATH}`;
    process.env.CODEX_HOME = `${process.env.HOME}/.codex`;
    process.env.GROK_HOME = `${process.env.HOME}/.grok`;
    process.env.XDG_CONFIG_HOME = `${process.env.HOME}/.config`;
  }, bin);
  for (const cli of EXTERNAL_CLIS) {
    const created = await page.evaluate((cli) => window.selt.createTerminal({ cli }), cli);
    expect(created.ok, created.error).toBe(true);
  }
  await mockLifecycleDialogs(electronApp, 0);
  const closing = await page.evaluate(() => window.selt.createTerminal({ cli: "codex" }));
  expect(closing.ok).toBe(true);
  const closingInstance = (await page.evaluate(() => window.selt.getInstances())).find((entry) => entry.id === closing.id)!;
  expect(await page.evaluate(({ id, generation }) => window.selt.closeTerminal(id, generation), closingInstance)).toMatchObject({ ok: true });
  const before = await page.evaluate(() => window.selt.getInstances());
  expect(before).toHaveLength(9);
  const environment = await electronApp.evaluate(() => ({ ...process.env }));
  const env = Object.fromEntries(Object.entries(environment).filter((entry): entry is [string, string] => typeof entry[1] === "string"));
  delete env.SELT_INITIAL_CWD;
  await mockLifecycleDialogs(electronApp, 0);
  const closed = electronApp.waitForEvent("close");
  await electronApp.evaluate(({ app }) => { process.env.NODE_ENV = "production"; app.quit(); });
  await closed;
  await closeOwnedElectron(electronApp);
  const rosterDir = join(runRoot, "user-data", "terminal-rosters");
  const saved = readdirSync(rosterDir).flatMap((name) => JSON.parse(readFileSync(join(rosterDir, name), "utf8")).terminals);
  expect(saved.map((entry) => entry.id).sort()).toEqual(before.map((entry) => entry.id).sort());
  const replacement = await launchOwnedElectron(env, runRoot);
  try {
    const restored = await replacement.firstWindow();
    await expect(restored.locator(".project-tab")).toHaveCount(2);
    const projects = await restored.evaluate(() => window.selt.projectList());
    const secondRestored = projects.find((p) => realpathSync(p.cwd) === realpathSync(second))!;
    await restored.evaluate((id) => window.selt.projectActivate(id, "entry"), secondRestored.id);
    await expect(restored.locator(".terminal-tab:visible")).toHaveCount(7);
    const after = await restored.evaluate(() => window.selt.getInstances());
    expect(after.map((entry) => ({ id: entry.id, type: entry.type, cwd: realpathSync(entry.cwd), shellName: entry.shellName })).sort((a,b) => a.id.localeCompare(b.id)))
      .toEqual(before.map((entry) => ({ id: entry.id, type: entry.type, cwd: realpathSync(entry.cwd), shellName: entry.shellName })).sort((a,b) => a.id.localeCompare(b.id)));
    const firstRestored = projects.find((p) => realpathSync(p.cwd) !== realpathSync(second))!;
    await restored.evaluate((id) => window.selt.projectActivate(id, "entry"), firstRestored.id);
    await expect(restored.locator(".terminal-tab:visible")).toHaveCount(2);
  } finally { await closeOwnedElectron(replacement); }
});

test("quit and restart restores standalone General tabs without an open project", async ({ page, electronApp, runRoot }) => {
  await expect(page.locator("#splash")).toBeHidden();
  const initial = (await page.evaluate(() => window.selt.projectList()))[0]!;
  await mockLifecycleDialogs(electronApp, 0);
  expect(await page.evaluate((id) => window.selt.projectClose(id), initial.id)).toMatchObject({ ok: true });
  await expect(page.locator(".project-tab")).toHaveCount(0);

  const agent = await page.evaluate(() => window.selt.createTerminal({ type: "agent", projectId: null }));
  expect(agent.ok).toBe(true);
  const shell = await page.evaluate(() => window.selt.createTerminal({ type: "shell", projectId: null }));
  expect(shell.ok).toBe(true);
  await expect(page.locator(".terminal-tab:visible")).toHaveCount(2);
  const before = await page.evaluate(() => window.selt.getInstances());
  expect(before).toHaveLength(2);

  const environment = await electronApp.evaluate(() => ({ ...process.env }));
  const env = Object.fromEntries(Object.entries(environment).filter((entry): entry is [string, string] => typeof entry[1] === "string"));
  delete env.SELT_INITIAL_CWD;
  await mockLifecycleDialogs(electronApp, 0);
  const closed = electronApp.waitForEvent("close");
  await electronApp.evaluate(({ app }) => { process.env.NODE_ENV = "production"; app.quit(); });
  await closed;
  await closeOwnedElectron(electronApp);

  const standaloneRoster = JSON.parse(readFileSync(join(runRoot, "user-data", "terminal-rosters", "standalone.json"), "utf8")).terminals;
  expect(standaloneRoster.map((entry: { id: string }) => entry.id).sort()).toEqual(before.map((entry) => entry.id).sort());

  const replacement = await launchOwnedElectron(env, runRoot);
  try {
    const restored = await replacement.firstWindow();
    await expect(restored.locator("#splash")).toBeHidden({ timeout: 15_000 });
    expect(await restored.evaluate(() => window.selt.projectList())).toHaveLength(0);
    await expect(restored.locator("#topbar-project-meta")).toHaveText("General");
    await expect(restored.locator("#terminal-empty")).toBeHidden();
    await expect(restored.locator(".terminal-tab:visible")).toHaveCount(2);
    const after = await restored.evaluate(() => window.selt.getInstances());
    expect(after.map((entry) => ({ id: entry.id, type: entry.type })).sort((a, b) => a.id.localeCompare(b.id)))
      .toEqual(before.map((entry) => ({ id: entry.id, type: entry.type })).sort((a, b) => a.id.localeCompare(b.id)));
  } finally {
    await closeOwnedElectron(replacement);
  }
});
