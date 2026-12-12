import { execFileSync } from "node:child_process";
import { appendFileSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { isRecord } from "../shared/guards.ts";

export interface CiPlan {
  scope: "content" | "scoped" | "full";
  needsTypecheck: boolean;
  needsCoreBinary: boolean;
  needsBundles: boolean;
  runRustTests: boolean;
  testTargets: string[];
}

const FULL_PLAN: CiPlan = {
  scope: "full",
  needsTypecheck: true,
  needsCoreBinary: true,
  needsBundles: true,
  runRustTests: false,
  testTargets: [],
};

const CONTENT_TEST_TARGETS = [
  "tests/unit/scripts/audit-ledger.test.ts",
  "tests/unit/scripts/handoff-check.test.ts",
] as const;

const ELECTRON_AGENT_CORE_FILES = new Set([
  "agent-core/session.ts",
  "agent-core/host.ts",
  "agent-core/subagents.ts",
  "agent-core/stall.ts",
  "agent-core/tool-output.ts",
  "agent-core/mcp.ts",
  "agent-core/main/sidecar.ts",
]);

const ELECTRON_AGENT_CORE_PREFIXES = [
  "agent-core/session/",
  "agent-core/host/",
  "agent-core/subagents/",
  "agent-core/mcp/",
];

function isContentPath(path: string): boolean {
  return (path.startsWith("docs/") && !path.startsWith("docs/examples/") && path.endsWith(".md"))
    || path.startsWith("website/")
    || path === "README.md"
    || path === "CONTRIBUTING.md"
    || path === "RELEASING.md";
}

function isBuildPackagingPath(path: string): boolean {
  return path === "scripts/build.ts"
    || path === "scripts/build-core.ts"
    || path === "scripts/bundle-defs.ts"
    || /^scripts\/prepare-.*\.ts$/.test(path)
    || path === "scripts/package-release.sh"
    || path === "electron-builder.yml"
    || path.startsWith("tests/unit/build/");
}

function normalizeTargets(targets: Set<string>): string[] {
  const result = new Set(targets);
  if (result.has("tests/unit/electron")) {
    for (const target of [...result]) {
      if (target.startsWith("tests/unit/electron/")) result.delete(target);
    }
  }
  if (result.has("tests/unit/scripts")) {
    for (const target of [...result]) {
      if (target.startsWith("tests/unit/scripts/")) result.delete(target);
    }
  }
  return [...result].sort();
}

export function planCiRun(paths: readonly string[]): CiPlan {
  if (paths.length === 0) return { ...FULL_PLAN, testTargets: [] };

  let sawContent = false;
  let sawCode = false;
  let needsTypecheck = false;
  let needsCoreBinary = false;
  let needsBundles = false;
  let runRustTests = false;
  const targets = new Set<string>();

  for (const path of paths) {
    if (!path || path.split("/").some((part) => part === ".." || part === ".")) {
      return { ...FULL_PLAN, testTargets: [] };
    }

    if (isContentPath(path)) {
      sawContent = true;
      if (path.endsWith(".ts") || path.endsWith(".tsx")) needsTypecheck = true;
      for (const target of CONTENT_TEST_TARGETS) targets.add(target);
      continue;
    }

    if (
      path.startsWith("src/")
      || path.startsWith("tests/unit/ui/")
      || path === "scripts/theme-tokens.ts"
      || path === "tests/unit/scripts/theme-tokens.test.ts"
    ) {
      sawCode = true;
      needsTypecheck = true;
      targets.add("tests/unit/ui");
      targets.add("tests/unit/scripts/theme-tokens.test.ts");
      continue;
    }

    if (path.startsWith("agent-core/") || path.startsWith("tests/unit/agent-core/")) {
      sawCode = true;
      needsTypecheck = true;
      needsBundles = true;
      targets.add("tests/unit/agent-core");
      if (
        ELECTRON_AGENT_CORE_FILES.has(path)
        || ELECTRON_AGENT_CORE_PREFIXES.some((prefix) => path.startsWith(prefix))
      ) {
        needsCoreBinary = true;
        targets.add("tests/unit/electron");
        targets.add("tests/unit/preferences.test.ts");
      } else if (path === "agent-core/main.ts") {
        targets.add("tests/unit/electron/agent-environment.test.ts");
        targets.add("tests/unit/electron/subagents-host.test.ts");
      }
      continue;
    }

    if (
      path.startsWith("electron/")
      || path.startsWith("tests/unit/electron/")
      || path === "tests/unit/preferences.test.ts"
    ) {
      sawCode = true;
      needsTypecheck = true;
      needsCoreBinary = true;
      needsBundles = true;
      targets.add("tests/unit/electron");
      targets.add("tests/unit/preferences.test.ts");
      continue;
    }

    if (path.startsWith("core/")) {
      sawCode = true;
      needsTypecheck = true;
      needsCoreBinary = true;
      needsBundles = true;
      runRustTests = true;
      targets.add("tests/unit/electron");
      targets.add("tests/unit/build");
      continue;
    }

    if (
      path === "vite.config.ts"
      || path === "pnpm-workspace.yaml"
      || path.startsWith("tests/unit/security/")
    ) {
      sawCode = true;
      needsTypecheck = true;
      targets.add("tests/unit/security");
      if (path === "vite.config.ts") targets.add("tests/unit/ui");
      continue;
    }

    if (isBuildPackagingPath(path)) {
      sawCode = true;
      needsTypecheck = true;
      needsCoreBinary = true;
      needsBundles = true;
      targets.add("tests/unit/build");
      targets.add("tests/unit/scripts");
      continue;
    }

    if (
      (path.startsWith("scripts/") && path !== "scripts/ci-scope.ts")
      || path.startsWith("docs/examples/")
      || path.startsWith("tests/unit/scripts/")
    ) {
      sawCode = true;
      needsTypecheck = true;
      targets.add("tests/unit/scripts");
      continue;
    }

    if (path.startsWith("tests/e2e/")) {
      sawCode = true;
      needsTypecheck = true;
      targets.add("tests/unit/e2e");
      continue;
    }

    return { ...FULL_PLAN, testTargets: [] };
  }

  return {
    scope: !sawCode && sawContent ? "content" : "scoped",
    needsTypecheck,
    needsCoreBinary,
    needsBundles,
    runRustTests,
    testTargets: normalizeTargets(targets),
  };
}

function planForEvent(): CiPlan {
  const event: unknown = JSON.parse(readFileSync(process.env.GITHUB_EVENT_PATH!, "utf8"));
  if (!isRecord(event)) return { ...FULL_PLAN, testTargets: [] };
  let base: unknown;
  if (process.env.GITHUB_EVENT_NAME === "push") base = event.before;
  else if (process.env.GITHUB_EVENT_NAME === "pull_request" && isRecord(event.pull_request)
    && isRecord(event.pull_request.base)) base = event.pull_request.base.sha;
  if (typeof base !== "string" || !/^[a-f0-9]{40}$/.test(base) || /^0+$/.test(base)) {
    return { ...FULL_PLAN, testTargets: [] };
  }
  // Include deleted paths and both rename endpoints. Diff the actual checkout,
  // including the test merge commit on pull requests.
  const diff = execFileSync("git", ["diff", "--name-only", "--no-renames", "-z", base, "HEAD", "--"], {
    encoding: "utf8", timeout: 30_000, maxBuffer: 16 * 1024 * 1024,
  });
  return planCiRun(diff.split("\0").filter(Boolean));
}

if (process.argv[1] && fileURLToPath(import.meta.url) === resolve(process.argv[1])) {
  let plan: CiPlan = { ...FULL_PLAN, testTargets: [] };
  try {
    plan = planForEvent();
  } catch {
    console.warn("Cannot establish the changed files; using full CI coverage.");
  }
  if (!process.env.GITHUB_OUTPUT) throw new Error("GITHUB_OUTPUT is required");
  appendFileSync(
    process.env.GITHUB_OUTPUT,
    [
      `scope=${plan.scope}`,
      `needs_typecheck=${plan.needsTypecheck}`,
      `needs_core_binary=${plan.needsCoreBinary}`,
      `needs_bundles=${plan.needsBundles}`,
      `run_rust_tests=${plan.runRustTests}`,
      `test_targets=${plan.testTargets.join(" ")}`,
      "",
    ].join("\n"),
  );
  console.log(`CI coverage: ${plan.scope} (${plan.testTargets.join(" ") || "full suite"})`);
}
