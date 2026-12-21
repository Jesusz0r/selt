import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import {
  aggregateResults,
  buildPiCommand,
  collectSeltDesktopMetrics,
  formatMarkdownReport,
  parseTasksFile,
  type TaskRunResult,
} from "../bench-compare.ts";
import { setupFixture } from "./setup-fixture.ts";

test("setupFixture creates a repo passing existing tests and failing all 3 hidden patches", () => {
  const dir = mkdtempSync(join(tmpdir(), "selt-bench-test-fix-"));
  try {
    const res = setupFixture(dir);
    const tasks = parseTasksFile(res.tasksPath);
    assert.equal(tasks.length, 3);
    assert.deepEqual(
      tasks.map((t) => [t.id, t.expectedDelegation]),
      [
        ["t0_direct_bugfix", 0],
        ["t1_parallel_modules", 1],
        ["t2_dag_comments_feature", 2],
      ],
    );

    const cleanEnv = { ...process.env };
    delete cleanEnv.NODE_TEST_CONTEXT;

    // Baseline existing tests must pass at baseCommit.
    execFileSync("npm", ["test"], { cwd: res.repoDir, env: cleanEnv, stdio: "pipe" });

    // Each hidden patch must apply cleanly and fail against the buggy/incomplete base repo.
    for (const task of tasks) {
      const ws = mkdtempSync(join(tmpdir(), `selt-bench-patch-${task.id}-`));
      try {
        const archive = execFileSync("git", ["-C", res.repoDir, "archive", "--format=tar", res.baseCommit], {
          maxBuffer: 16 * 1024 * 1024,
        });
        execFileSync("tar", ["-xf", "-", "-C", ws], { input: archive, stdio: ["pipe", "pipe", "pipe"] });
        execFileSync("git", ["-C", ws, "-c", "commit.gpgsign=false", "init", "-q"], { stdio: "pipe" });
        execFileSync("git", ["-C", ws, "apply", task.verifyPatch!], { stdio: "pipe" });
        assert.throws(
          () => execFileSync("npm", ["test"], { cwd: ws, env: cleanEnv, stdio: "pipe" }),
          `Expected hidden patch for ${task.id} to fail on baseCommit`,
        );
      } finally {
        rmSync(ws, { recursive: true, force: true });
      }
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test("collectSeltDesktopMetrics aggregates leader + handoff traces, model split, and StandBy telemetry", () => {
  const root = mkdtempSync(join(tmpdir(), "selt-bench-test-metrics-"));
  try {
    const seltHome = join(root, "selt-home");
    const eventsDir = join(root, "selt-events");
    const leaderTraces = join(seltHome, ".selt", "agent-sessions", "proj-a", "core-leader", "traces");
    const workerTraces = join(seltHome, ".selt", "agent-sessions", "proj-a", "core-worker-1", "traces");
    mkdirSync(leaderTraces, { recursive: true });
    mkdirSync(workerTraces, { recursive: true });
    mkdirSync(eventsDir, { recursive: true });

    writeFileSync(
      join(leaderTraces, "turn-0001.json"),
      JSON.stringify({
        schemaVersion: 2,
        turn: 1,
        sessionId: "core-leader",
        provider: "opencode-go",
        model: "deepseek-v4.1-flash",
        settled: true,
        disposition: "success",
        inputTokens: 2000,
        cacheReadTokens: 1000,
        cacheWriteTokens: 200,
        outputTokens: 300,
        cost: { usd: 0.01 },
        tools: [
          { name: "handoff", ok: true, outputPreview: "ok" },
          { name: "spawn_subagent", ok: true, outputPreview: "ok" },
        ],
      }),
    );
    writeFileSync(
      join(workerTraces, "turn-0001.json"),
      JSON.stringify({
        schemaVersion: 2,
        turn: 1,
        sessionId: "core-worker-1",
        provider: "openrouter",
        model: "meta/muse-ember-1.1",
        settled: true,
        disposition: "success",
        inputTokens: 1500,
        cacheReadTokens: 500,
        cacheWriteTokens: 0,
        outputTokens: 400,
        cost: { usd: 0.02 },
        tools: [
          { name: "edit_file", ok: true, outputPreview: "ok" },
          { name: "bash", ok: true, outputPreview: "ok" },
        ],
      }),
    );
    writeFileSync(
      join(eventsDir, "term-1.jsonl"),
      `${JSON.stringify({ type: "subagent_spawn", runId: "r1" })}\n`,
    );
    writeFileSync(
      join(eventsDir, "term-1-bg-1.jsonl"),
      [
        JSON.stringify({
          type: "agent_settings",
          model: "openrouter/meta/muse-ember-1.1",
          usageTotals: {
            inputTokens: 1000,
            cacheReadTokens: 200,
            cacheWriteTokens: 0,
            outputTokens: 150,
            turns: 1,
            costNanoUsd: 4000000,
          },
        }),
      ].join("\n") + "\n",
    );
    writeFileSync(
      join(eventsDir, "session-inbox-term-1.json"),
      JSON.stringify([{ kind: "task_unblocked", body: "ready" }]),
    );

    const metrics = collectSeltDesktopMetrics({
      seltHome,
      eventsDir,
      standbyObserved: true,
      boardFinal: {
        board: {
          tasks: [
            { id: "t1", state: "Done" },
            { id: "t2", state: "Done" },
          ],
          notes: [{ id: "n1", topic: "contract" }],
          sessions: [{ terminalId: "term-2", status: "standby" }],
        },
        sessions: {
          sessions: [
            { terminalId: "term-1", kind: "agent", parentTerminalId: null },
            { terminalId: "term-2", kind: "agent", parentTerminalId: "term-1" },
          ],
        },
      },
    });

    assert.equal(metrics.turns, 3);
    assert.equal(metrics.toolCalls, 4);
    assert.equal(metrics.input, 2600); // (2000-1000-200) + (1500-500-0) + (1000-200-0)
    assert.equal(metrics.cacheRead, 1700);
    assert.equal(metrics.cacheWrite, 200);
    assert.equal(metrics.output, 850);
    assert.equal(metrics.costUsd, 0.034);
    assert.equal(metrics.editsWithoutCheck, 0);
    assert.equal(metrics.orchestration?.delegationLevel, 2);
    assert.equal(metrics.orchestration?.sessionsOpened, 2);
    assert.equal(metrics.orchestration?.handoffsOpened, 1);
    assert.equal(metrics.orchestration?.subagentsSpawned, 1);
    assert.equal(metrics.orchestration?.untracedSubagents, 0);
    assert.equal(metrics.orchestration?.planTasksDone, 2);
    assert.equal(metrics.orchestration?.planTasksTotal, 2);
    assert.equal(metrics.orchestration?.boardNotesPosted, 1);
    assert.equal(metrics.orchestration?.standbyObserved, true);
    assert.equal(metrics.orchestration?.taskUnblockedObserved, true);
    assert.ok(metrics.orchestration?.modelsUsed?.["opencode-go/deepseek-v4.1-flash"]);
    assert.ok(metrics.orchestration?.modelsUsed?.["openrouter/meta/muse-ember-1.1"]);

    const runResult: TaskRunResult = {
      taskId: "t2_dag_comments_feature",
      agent: "selt",
      run: 1,
      verified: true,
      verifyExitCode: 0,
      agentExitCode: 0,
      timedOut: false,
      durationMs: 12_340,
      diff: { filesChanged: 4, insertions: 80, deletions: 5 },
      metrics,
      expectedDelegation: 2,
      quality: {
        score: 4.5,
        correctness: 5,
        contractClarity: 5,
        edgeCases: 4,
        simplicity: 4,
        rationale: "Clean end-to-end contract.",
      },
    };
    const summary = aggregateResults([runResult]);
    assert.equal(summary[0]?.avgQualityScore, 4.5);
    const md = formatMarkdownReport(summary, [runResult]);
    assert.match(md, /Avg Quality/);
    assert.match(md, /## Orchestration & Model Split/);
    assert.match(md, /## Blind Quality Breakdown/);
    assert.match(md, /openrouter\/meta\/muse-ember-1\.1/);
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
});

test("buildPiCommand includes --no-extensions and parseTasksFile rejects bad expectedDelegation", () => {
  const cmd = buildPiCommand({ prompt: "hi", piBin: "/usr/local/bin/pi", provider: "opencode-go", model: "deepseek-v4.1-flash" });
  assert.ok(cmd.args.includes("--no-extensions"));

  const dir = mkdtempSync(join(tmpdir(), "selt-bench-test-parse-"));
  try {
    const file = join(dir, "bad.json");
    writeFileSync(
      file,
      JSON.stringify([{ id: "t", repo: ".", baseCommit: "HEAD", prompt: "p", verify: "true", expectedDelegation: 3 }]),
    );
    assert.throws(() => parseTasksFile(file), /expectedDelegation must be 0, 1, or 2/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
  assert.ok(readFileSync(new URL("../bench-compare.ts", import.meta.url), "utf8").includes("sendSeltCliCommand"));
});
