import { execFileSync, spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { planCiRun } from "../../../scripts/ci-scope.ts";

const roots: string[] = [];
afterEach(() => {
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

describe("CI coverage planning", () => {
  it("runs content suite without typecheck or Rust when only Markdown docs change", () => {
    expect(planCiRun(["docs/reference/USER-GUIDE.md", "README.md"])).toEqual({
      scope: "content",
      needsTypecheck: false,
      needsCoreBinary: false,
      needsBundles: false,
      runRustTests: false,
      testTargets: [
        "tests/unit/scripts/audit-ledger.test.ts",
        "tests/unit/scripts/handoff-check.test.ts",
      ],
    });
  });

  it("enables typecheck for website TypeScript changes while staying in content scope", () => {
    expect(planCiRun(["docs/reference/USER-GUIDE.md", "website/app.ts", "README.md"])).toEqual({
      scope: "content",
      needsTypecheck: true,
      needsCoreBinary: false,
      needsBundles: false,
      runRustTests: false,
      testTargets: [
        "tests/unit/scripts/audit-ledger.test.ts",
        "tests/unit/scripts/handoff-check.test.ts",
      ],
    });
  });

  it("scopes UI changes to UI and theme-token tests without core binary or security suites", () => {
    const plan = planCiRun(["src/main.ts", "src/styles.css"]);
    expect(plan).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: false,
      needsBundles: false,
      runRustTests: false,
      testTargets: [
        "tests/unit/scripts/theme-tokens.test.ts",
        "tests/unit/ui",
      ],
    });
    expect(plan.testTargets).not.toContain("tests/unit/security");
  });

  it("scopes internal agent-core changes to agent-core tests with bundles-only build", () => {
    expect(planCiRun(["agent-core/reclaim.ts"])).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: false,
      needsBundles: true,
      runRustTests: false,
      testTargets: ["tests/unit/agent-core"],
    });
  });

  it("adds agent-core-spawning electron tests when agent-core/main.ts changes", () => {
    expect(planCiRun(["agent-core/main.ts"])).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: false,
      needsBundles: true,
      runRustTests: false,
      testTargets: [
        "tests/unit/agent-core",
        "tests/unit/electron/agent-environment.test.ts",
        "tests/unit/electron/subagents-host.test.ts",
      ],
    });
  });

  it("pulls in electron tests and core binary when an electron-imported agent-core boundary changes", () => {
    for (const boundary of [
      "agent-core/session.ts",
      "agent-core/session/messages.ts",
      "agent-core/host.ts",
      "agent-core/subagents.ts",
      "agent-core/stall.ts",
      "agent-core/tool-output.ts",
      "agent-core/mcp.ts",
      "agent-core/main/sidecar.ts",
    ]) {
      expect(planCiRun([boundary])).toEqual({
        scope: "scoped",
        needsTypecheck: true,
        needsCoreBinary: true,
        needsBundles: true,
        runRustTests: false,
        testTargets: [
          "tests/unit/agent-core",
          "tests/unit/electron",
          "tests/unit/preferences.test.ts",
        ],
      });
    }
  });

  it("scopes electron changes to electron tests with core binary, skipping agent-core and security", () => {
    expect(planCiRun(["electron/app-update.ts"])).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: true,
      needsBundles: true,
      runRustTests: false,
      testTargets: [
        "tests/unit/electron",
        "tests/unit/preferences.test.ts",
      ],
    });
  });

  it("runs Rust tests along with electron and build suites when core/ changes", () => {
    expect(planCiRun(["core/src/main.rs"])).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: true,
      needsBundles: true,
      runRustTests: true,
      testTargets: [
        "tests/unit/build",
        "tests/unit/electron",
      ],
    });
  });

  it("scopes Vite and security changes to security (plus UI for vite.config.ts)", () => {
    expect(planCiRun(["tests/unit/security/dompurify.test.ts"])).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: false,
      needsBundles: false,
      runRustTests: false,
      testTargets: ["tests/unit/security"],
    });
    expect(planCiRun(["vite.config.ts"])).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: false,
      needsBundles: false,
      runRustTests: false,
      testTargets: [
        "tests/unit/security",
        "tests/unit/ui",
      ],
    });
  });

  it("unions mixed UI and Electron changes cleanly without escalating to full", () => {
    expect(planCiRun(["src/main.ts", "electron/app-update.ts"])).toEqual({
      scope: "scoped",
      needsTypecheck: true,
      needsCoreBinary: true,
      needsBundles: true,
      runRustTests: false,
      testTargets: [
        "tests/unit/electron",
        "tests/unit/preferences.test.ts",
        "tests/unit/scripts/theme-tokens.test.ts",
        "tests/unit/ui",
      ],
    });
  });

  it.each([
    "shared/guards.ts",
    "scripts/ci-scope.ts",
    "package.json",
    "pnpm-lock.yaml",
    "tsconfig.json",
    "tests/tsconfig.json",
    "vitest.config.ts",
    ".github/workflows/lint.yml",
    "tests/test-support.ts",
    "tests/fixtures/verify-package.ts",
    "docs/example.ts",
    ".agents/skills/review/SKILL.md",
    "unknown.md",
  ])("falls back to full suite for global or unknown path %s", (path) => {
    expect(planCiRun(["website/index.html", path])).toEqual({
      scope: "full",
      needsTypecheck: true,
      needsCoreBinary: true,
      needsBundles: true,
      runRustTests: false,
      testTargets: [],
    });
  });

  it("requires a proven, nonempty diff without path traversal", () => {
    const full = {
      scope: "full",
      needsTypecheck: true,
      needsCoreBinary: true,
      needsBundles: true,
      runRustTests: false,
      testTargets: [],
    };
    expect(planCiRun([])).toEqual(full);
    expect(planCiRun(["docs/../electron/main.ts"])).toEqual(full);
    expect(planCiRun(["./src/main.ts"])).toEqual(full);
  });

  it("checks both sides of renames and writes all 6 GitHub outputs", () => {
    const root = mkdtempSync(join(tmpdir(), "selt-ci-scope-"));
    roots.push(root);
    const git = (...args: string[]) => execFileSync("git", args, { cwd: root, encoding: "utf8" });
    git("init", "-q");
    git("config", "user.name", "selt");
    git("config", "user.email", "dev@selt.local");
    writeFileSync(join(root, "runtime.ts"), "export const value = 1;\n");
    git("add", ".");
    git("commit", "-qm", "initial");
    const base = git("rev-parse", "HEAD").trim();
    git("mv", "runtime.ts", "README.md");
    git("commit", "-qm", "rename into content");
    const event = join(root, "event.json");
    const output = join(root, "output");
    writeFileSync(event, JSON.stringify({ pull_request: { base: { sha: base } } }));
    const result = spawnSync(process.execPath, ["--experimental-strip-types", resolve("scripts/ci-scope.ts")], {
      cwd: root,
      encoding: "utf8",
      env: { ...process.env, GITHUB_EVENT_NAME: "pull_request", GITHUB_EVENT_PATH: event, GITHUB_OUTPUT: output },
    });
    expect(result.status, result.stderr).toBe(0);
    expect(readFileSync(output, "utf8")).toBe(
      [
        "scope=full",
        "needs_typecheck=true",
        "needs_core_binary=true",
        "needs_bundles=true",
        "run_rust_tests=false",
        "test_targets=",
        "",
      ].join("\n"),
    );
  });

  it("uses full coverage when the base cannot be established", () => {
    const root = mkdtempSync(join(tmpdir(), "selt-ci-scope-"));
    roots.push(root);
    const event = join(root, "event.json");
    const output = join(root, "output");
    writeFileSync(event, JSON.stringify({ before: "0".repeat(40) }));
    const result = spawnSync(process.execPath, ["--experimental-strip-types", resolve("scripts/ci-scope.ts")], {
      encoding: "utf8",
      env: { ...process.env, GITHUB_EVENT_NAME: "push", GITHUB_EVENT_PATH: event, GITHUB_OUTPUT: output },
    });
    expect(result.status, result.stderr).toBe(0);
    expect(readFileSync(output, "utf8")).toBe(
      [
        "scope=full",
        "needs_typecheck=true",
        "needs_core_binary=true",
        "needs_bundles=true",
        "run_rust_tests=false",
        "test_targets=",
        "",
      ].join("\n"),
    );
  });
});
