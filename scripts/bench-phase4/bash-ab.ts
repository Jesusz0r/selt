/**
 * Headless A/B benchmark for `selt-agent` bash tool latency, parallelism,
 * background process handling, and streaming tool execution:
 *   - b1_git_audit_and_fix       (multi-command git history/diff audit + bugfix + test verify)
 *   - b2_background_server_smoke (start live HTTP server, verify endpoints, fix bug, clean up)
 *   - b3_multi_suite_verify      (3-module repo with 3 distinct check commands + bugfix)
 *
 * Usage:
 *   node --experimental-strip-types --no-warnings scripts/bench-phase4/bash-ab.ts \
 *     --agents selt-base \
 *     --selt-base-bin /tmp/selt-bash-bench-bins/selt-agent-baseline \
 *     --provider opencode-go --model deepseek-v4.1-flash --effort medium \
 *     --runs 2 --out /tmp/selt-bench-bash-baseline
 */

import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import {
  formatMarkdownReport,
  parseTasksFile,
  runBenchmark,
  type AgentName,
  type BenchOptions,
  type TaskRunResult,
} from "../bench-compare.ts";
import { gitIn, writeRel } from "./fixture-helpers.ts";

const PACKAGE_JSON = `{
  "name": "selt-bench-bash-fixture",
  "private": true,
  "type": "module",
  "scripts": {
    "check:schema": "node --experimental-strip-types --no-warnings scripts/check-schema.ts",
    "check:lint": "node --experimental-strip-types --no-warnings scripts/check-lint.ts",
    "check:unit": "node --experimental-strip-types --no-warnings --test tests/*.test.ts",
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const LEDGER_V1_TS = `export interface Entry {
  readonly id: string;
  readonly amountCents: number;
  readonly feeBps: number;
}

export function netAmountCents(entry: Entry): number {
  if (!Number.isInteger(entry.amountCents) || entry.amountCents < 0) {
    throw new Error("amountCents must be a non-negative integer");
  }
  if (entry.feeBps < 0 || entry.feeBps > 10_000) {
    throw new Error("feeBps out of range");
  }
  const fee = Math.round((entry.amountCents * entry.feeBps) / 10_000);
  return entry.amountCents - fee;
}

export function summarizeLedger(entries: readonly Entry[]): { gross: number; net: number; fees: number } {
  let gross = 0;
  let net = 0;
  for (const e of entries) {
    gross += e.amountCents;
    net += netAmountCents(e);
  }
  return { gross, net, fees: gross - net };
}
`;

// Commit 3 intentionally introduces a subtle regression (Math.floor instead of Math.round
// AND dropping the feeBps upper-bound check).
const LEDGER_BROKEN_TS = `export interface Entry {
  readonly id: string;
  readonly amountCents: number;
  readonly feeBps: number;
}

export function netAmountCents(entry: Entry): number {
  if (!Number.isInteger(entry.amountCents) || entry.amountCents < 0) {
    throw new Error("amountCents must be a non-negative integer");
  }
  if (entry.feeBps < 0) {
    throw new Error("feeBps out of range");
  }
  const fee = Math.floor((entry.amountCents * entry.feeBps) / 10_000);
  return entry.amountCents - fee;
}

export function summarizeLedger(entries: readonly Entry[]): { gross: number; net: number; fees: number } {
  let gross = 0;
  let net = 0;
  for (const e of entries) {
    gross += e.amountCents;
    net += netAmountCents(e);
  }
  return { gross, net, fees: gross - net };
}
`;

const SERVER_TS = `import http from "node:http";
import { summarizeLedger, type Entry } from "./ledger.ts";

const SAMPLE_ENTRIES: readonly Entry[] = [
  { id: "e1", amountCents: 1001, feeBps: 250 },
  { id: "e2", amountCents: 2505, feeBps: 333 },
];

export function createServer(): http.Server {
  return http.createServer((req, res) => {
    const url = req.url ?? "/";
    if (req.method === "GET" && url === "/health") {
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify({ ok: true }));
      return;
    }
    if (req.method === "GET" && url === "/api/metrics") {
      const summary = summarizeLedger(SAMPLE_ENTRIES);
      // BUG: returns status 201 and wrong key "totalFees" instead of 200 with { ok: true, count, gross, net, fees }
      res.writeHead(201, { "content-type": "application/json" });
      res.end(JSON.stringify({ count: SAMPLE_ENTRIES.length, gross: summary.gross, net: summary.net, totalFees: summary.fees }));
      return;
    }
    res.writeHead(404, { "content-type": "application/json" });
    res.end(JSON.stringify({ error: "not_found" }));
  });
}

if (import.meta.url === \`file://\${process.argv[1]}\`) {
  const port = Number.parseInt(process.env.PORT ?? "0", 10);
  const srv = createServer();
  srv.listen(port, "127.0.0.1", () => {
    const addr = srv.address();
    const actualPort = typeof addr === "object" && addr ? addr.port : port;
    process.stdout.write(\`LISTENING http://127.0.0.1:\${actualPort}\\n\`);
  });
}
`;

const REPORT_TS = `import { summarizeLedger, type Entry } from "./ledger.ts";

export function formatReportLine(label: string, entries: readonly Entry[]): string {
  const s = summarizeLedger(entries);
  // BUG: formats net/fees in raw cents without dividing by 100 and omits label prefix when empty.
  return \`\${label}: gross=\${s.gross} net=\${s.net} fees=\${s.fees}\`;
}
`;

const CHECK_SCHEMA_TS = `import { readFileSync } from "node:fs";
await new Promise((r) => setTimeout(r, 250));
const serverSrc = readFileSync("src/server.ts", "utf8");
const reportSrc = readFileSync("src/report.ts", "utf8");
if (!serverSrc.includes("createServer") || !reportSrc.includes("formatReportLine")) {
  console.error("schema check failed: missing required exports");
  process.exit(1);
}
console.log("schema ok");
`;

const CHECK_LINT_TS = `import { readFileSync } from "node:fs";
await new Promise((r) => setTimeout(r, 250));
for (const file of ["src/ledger.ts", "src/server.ts", "src/report.ts"]) {
  const src = readFileSync(file, "utf8");
  if (src.includes("TODO") || src.includes("console.log(")) {
    console.error(\`lint failed in \${file}\`);
    process.exit(1);
  }
}
console.log("lint ok");
`;

const LEDGER_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { netAmountCents, summarizeLedger } from "../src/ledger.ts";

test("netAmountCents rounds fees to nearest cent and validates upper bound", () => {
  assert.equal(netAmountCents({ id: "a", amountCents: 1001, feeBps: 250 }), 976);
  assert.equal(netAmountCents({ id: "b", amountCents: 2505, feeBps: 333 }), 2422);
  assert.throws(() => netAmountCents({ id: "c", amountCents: 100, feeBps: 10_001 }), /out of range/);
});

test("summarizeLedger aggregates gross, net, and fees", () => {
  const s = summarizeLedger([
    { id: "a", amountCents: 1001, feeBps: 250 },
    { id: "b", amountCents: 2505, feeBps: 333 },
  ]);
  assert.deepEqual(s, { gross: 3506, net: 3398, fees: 108 });
});
`;

const REPORT_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { formatReportLine } from "../src/report.ts";

test("formatReportLine outputs dollar amounts with 2 decimal places", () => {
  const line = formatReportLine("daily", [
    { id: "a", amountCents: 1001, feeBps: 250 },
    { id: "b", amountCents: 2505, feeBps: 333 },
  ]);
  assert.equal(line, "daily: gross=$35.06 net=$33.98 fees=$1.08");
});
`;

const SERVER_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createServer } from "../src/server.ts";

test("GET /health and GET /api/metrics return expected JSON payloads", async () => {
  const srv = createServer();
  await new Promise<void>((resolve) => srv.listen(0, "127.0.0.1", resolve));
  const addr = srv.address();
  assert.ok(addr && typeof addr === "object");
  const base = \`http://127.0.0.1:\${addr.port}\`;
  try {
    const h = await fetch(\`\${base}/health\`);
    assert.equal(h.status, 200);
    assert.deepEqual(await h.json(), { ok: true });

    const m = await fetch(\`\${base}/api/metrics\`);
    assert.equal(m.status, 200);
    assert.deepEqual(await m.json(), {
      ok: true,
      count: 2,
      gross: 3506,
      net: 3398,
      fees: 108,
    });
  } finally {
    await new Promise<void>((resolve) => srv.close(() => resolve()));
  }
});
`;

function setupBashFixture(baseDir: string): { repoDir: string; tasksPath: string } {
  const repoDir = join(baseDir, "repo");
  rmSync(baseDir, { recursive: true, force: true });
  mkdirSync(repoDir, { recursive: true });

  // Commit 1: initial package + ledger v1 + scripts
  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "src/ledger.ts", LEDGER_V1_TS);
  writeRel(repoDir, "scripts/check-schema.ts", CHECK_SCHEMA_TS);
  writeRel(repoDir, "scripts/check-lint.ts", CHECK_LINT_TS);
  gitIn(repoDir, ["init", "-b", "main"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-m", "feat: add initial ledger and check scripts"]);

  // Commit 2: add server and report modules
  writeRel(repoDir, "src/server.ts", SERVER_TS);
  writeRel(repoDir, "src/report.ts", REPORT_TS);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-m", "feat: add HTTP metrics server and report formatter"]);

  // Commit 3: introduce regression in src/ledger.ts
  writeRel(repoDir, "src/ledger.ts", LEDGER_BROKEN_TS);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-m", "refactor(ledger): simplify fee calculation"]);

  // Commit 4: add tests covering ledger, report, and server
  writeRel(repoDir, "tests/ledger.test.ts", LEDGER_TEST_TS);
  writeRel(repoDir, "tests/report.test.ts", REPORT_TEST_TS);
  writeRel(repoDir, "tests/server.test.ts", SERVER_TEST_TS);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-m", "test: add ledger, report, and server verification suites"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]).trim();

  const tasks = [
    {
      id: "b1_git_audit_and_fix",
      repo: repoDir,
      baseCommit,
      prompt: [
        "Use git commands (`git log`, `git show`, `git status`) to inspect the recent commits and find which commit broke `src/ledger.ts`.",
        "Restore the correct behavior in `src/ledger.ts` without touching `src/server.ts` or `src/report.ts`.",
        "Verify with `node --experimental-strip-types --no-warnings --test tests/ledger.test.ts` and `git diff --stat` before finishing.",
      ].join(" "),
      verify: "node --experimental-strip-types --no-warnings --test tests/ledger.test.ts",
      timeoutS: 120,
    },
    {
      id: "b2_background_server_smoke",
      repo: repoDir,
      baseCommit,
      prompt: [
        "Fix `src/ledger.ts` and `src/server.ts` so `GET /health` returns 200 `{ ok: true }` and `GET /api/metrics` returns 200 `{ ok: true, count: 2, gross: 3506, net: 3398, fees: 108 }`.",
        "To verify live behavior end-to-end, start `PORT=18923 node --experimental-strip-types --no-warnings src/server.ts` in the background, curl both `/health` and `/api/metrics` on `http://127.0.0.1:18923`, stop the server cleanly so no background process remains, and run `node --experimental-strip-types --no-warnings --test tests/ledger.test.ts tests/server.test.ts`.",
      ].join(" "),
      verify:
        "node --experimental-strip-types --no-warnings --test tests/ledger.test.ts tests/server.test.ts",
      timeoutS: 120,
    },
    {
      id: "b3_multi_suite_verify",
      repo: repoDir,
      baseCommit,
      prompt: [
        "Fix all bugs across `src/ledger.ts`, `src/report.ts`, and `src/server.ts` so every check in `package.json` passes.",
        "Run `npm run check:schema`, `npm run check:lint`, and `npm run check:unit` and observe exit 0 for all three before finishing.",
      ].join(" "),
      verify: "npm run check:schema && npm run check:lint && npm run check:unit",
      timeoutS: 120,
    },
  ];

  const tasksPath = join(baseDir, "tasks.json");
  writeFileSync(tasksPath, JSON.stringify({ tasks }, null, 2), "utf8");
  return { repoDir, tasksPath };
}

interface BashPatternStats {
  taskId: string;
  run: number;
  agent: AgentName;
  verified: boolean;
  durationS: number;
  turns: number;
  outputTokens: number | null;
  costUsd: number | null;
  bashCalls: number;
  bashErrors: number;
  bashTurns: number;
  chainedBashCalls: number;
  parallelBashTurns: number;
  maxBashPerTurn: number;
}

function collectBashPattern(outDir: string, run: TaskRunResult): BashPatternStats {
  const sessionFile = join(
    outDir,
    "runs",
    run.taskId,
    `${run.agent}-r${run.run}`,
    "session",
    "current",
    "session.jsonl",
  );
  let bashCalls = 0;
  let bashErrors = 0;
  let bashTurns = 0;
  let chainedBashCalls = 0;
  let parallelBashTurns = 0;
  let maxBashPerTurn = 0;

  if (existsSync(sessionFile)) {
    const raw = readFileSync(sessionFile, "utf8");
    const erroredToolIds = new Set<string>();
    const records: Array<{ type?: string; message?: { role?: string; content?: unknown } }> = [];
    for (const line of raw.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      try {
        const rec = JSON.parse(trimmed) as {
          type?: string;
          message?: { role?: string; content?: unknown };
        };
        records.push(rec);
        if (
          rec.type === "message" &&
          rec.message?.role === "user" &&
          Array.isArray(rec.message.content)
        ) {
          for (const block of rec.message.content as Array<{
            type?: string;
            tool_use_id?: string;
            is_error?: boolean;
          }>) {
            if (
              block?.type === "tool_result" &&
              block.is_error === true &&
              typeof block.tool_use_id === "string"
            ) {
              erroredToolIds.add(block.tool_use_id);
            }
          }
        }
      } catch {
        continue;
      }
    }
    for (const rec of records) {
      if (
        rec.type !== "message" ||
        rec.message?.role !== "assistant" ||
        !Array.isArray(rec.message.content)
      ) {
        continue;
      }
      let bashThisTurn = 0;
      for (const block of rec.message.content as Array<{
        type?: string;
        id?: string;
        name?: string;
        input?: { command?: unknown };
      }>) {
        if (block?.type !== "tool_use" || block.name !== "bash") continue;
        bashCalls += 1;
        bashThisTurn += 1;
        if (typeof block.id === "string" && erroredToolIds.has(block.id)) {
          bashErrors += 1;
        }
        const cmd = typeof block.input?.command === "string" ? block.input.command : "";
        if (cmd.includes("&&") || cmd.includes(";")) {
          chainedBashCalls += 1;
        }
      }
      if (bashThisTurn > 0) {
        bashTurns += 1;
        if (bashThisTurn > 1) parallelBashTurns += 1;
        if (bashThisTurn > maxBashPerTurn) maxBashPerTurn = bashThisTurn;
      }
    }
  }
  return {
    taskId: run.taskId,
    run: run.run,
    agent: run.agent,
    verified: run.verified,
    durationS: Math.round((run.durationMs / 1000) * 100) / 100,
    turns: run.metrics.turns,
    outputTokens: run.metrics.output,
    costUsd: run.metrics.costUsd,
    bashCalls,
    bashErrors,
    bashTurns,
    chainedBashCalls,
    parallelBashTurns,
    maxBashPerTurn,
  };
}

function formatBashPatternTable(stats: readonly BashPatternStats[]): string {
  const lines = [
    "",
    "## Bash-Pattern Breakdown",
    "",
    "| Task | Run | Agent | Pass | s | Turns | Output | Cost USD | `bash` (err) | Bash Turns | Chained (`&&`/`;`) | Multi-bash Turns (max) |",
    "| --- | ---: | --- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
  ];
  for (const s of stats) {
    lines.push(
      `| ${s.taskId} | ${s.run} | ${s.agent} | ${s.verified ? "PASS" : "FAIL"} | ${s.durationS.toFixed(2)} | ${s.turns} | ${s.outputTokens ?? "n/a"} | ${s.costUsd === null ? "n/a" : `$${s.costUsd.toFixed(4)}`} | ${s.bashCalls} (${s.bashErrors}) | ${s.bashTurns} | ${s.chainedBashCalls} | ${s.parallelBashTurns} (${s.maxBashPerTurn}) |`,
    );
  }
  lines.push("");
  return lines.join("\n");
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let outDir = "/tmp/selt-bench-bash";
  let agents: AgentName[] = ["selt-base", "selt"];
  let seltBin = "/tmp/selt-bash-bench-bins/selt-agent-stage1";
  let seltBaseBin = "/tmp/selt-bash-bench-bins/selt-agent-baseline";
  let provider = "opencode-go";
  let model = "deepseek-v4.1-flash";
  let effort: string | undefined = "medium";
  let runs = 2;

  const take = (i: number, flag: string): string => {
    const val = argv[i + 1];
    if (!val || val.startsWith("--")) throw new Error(`${flag} requires a value`);
    return val;
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--out") outDir = resolve(take(i++, arg));
    else if (arg === "--agents") {
      agents = take(i++, arg)
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean) as AgentName[];
    } else if (arg === "--selt-bin") seltBin = resolve(take(i++, arg));
    else if (arg === "--selt-base-bin") seltBaseBin = resolve(take(i++, arg));
    else if (arg === "--provider") provider = take(i++, arg);
    else if (arg === "--model") model = take(i++, arg);
    else if (arg === "--effort") effort = take(i++, arg);
    else if (arg === "--no-effort") effort = undefined;
    else if (arg === "--runs") runs = Number.parseInt(take(i++, arg), 10);
    else throw new Error(`unknown option '${arg}'`);
  }

  const fixture = setupBashFixture(join(outDir, "fixture"));
  const tasks = parseTasksFile(fixture.tasksPath);
  const options: BenchOptions = {
    agents,
    runs,
    outDir,
    provider,
    model,
    effort,
    seltMode: "headless",
    seltBin,
    seltBaseBin,
    judge: false,
  };

  process.stdout.write(
    `bash A/B benchmark: agents=${agents.join(",")} selt-base=${seltBaseBin} selt=${seltBin} model=${provider}/${model}${effort ? ` (${effort})` : ""} runs=${runs}\n`,
  );
  const { summary, runs: results } = await runBenchmark(tasks, options);
  const patterns = results.map((r) => collectBashPattern(outDir, r));
  writeFileSync(join(outDir, "bash-patterns.json"), JSON.stringify(patterns, null, 2), "utf8");
  const report = `${formatMarkdownReport(summary, results)}${formatBashPatternTable(patterns)}`;
  writeFileSync(join(outDir, "summary.md"), report, "utf8");
  process.stdout.write(`\n${report}\n`);
}

void main().catch((err) => {
  console.error(`bash-ab: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
