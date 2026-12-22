/**
 * Deterministic microbenchmark driving any compiled `selt-agent` binary against a
 * local mock Anthropic SSE server (zero LLM latency / zero variance):
 *   - M1_fast_10x:           10 fast `bash` calls in 1 turn (polling & wave overhead)
 *   - M2_bg_redirect_hang:   `sleep 3 >/dev/null 2>&1 & echo done` with timeout_s=3 (`trap -- wait EXIT` hang)
 *   - M3_open_pipe_drain:    `(sleep 4 &) ; echo done` (`join_with_budget` 2s+2s=4s stall)
 *   - M4_parallel_ro_bash:   4 slow read-only bash calls in 1 turn (serial vs parallel wave)
 *   - M5_stream_overlap:     1 slow read-only bash call emitted early while SSE keeps streaming 350ms
 *
 * Usage:
 *   node --experimental-strip-types --no-warnings scripts/bench-phase4/bash-micro.ts \
 *     --bin /tmp/selt-bash-bench-bins/selt-agent-baseline --label baseline
 */

import { spawn } from "node:child_process";
import http from "node:http";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

interface ToolSpec {
  id: string;
  name: string;
  input: Record<string, unknown>;
  /** Optional delay in ms AFTER emitting this tool_use block while keeping the SSE stream open. */
  afterDelayMs?: number;
}

interface Scenario {
  id: string;
  description: string;
  turns: ToolSpec[][];
}

function writeSse(res: http.ServerResponse, event: string, data: unknown): void {
  res.write(`event: ${event}\ndata: ${JSON.stringify(data)}\n\n`);
}

function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

async function runScenario(
  binPath: string,
  scenario: Scenario,
  cwd: string,
): Promise<{ ms: number; toolErrors: number; toolResults: Array<{ isError: boolean; text: string }> }> {
  let turnIdx = 0;
  const capturedResults: Array<{ isError: boolean; text: string }> = [];

  const server = http.createServer(async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const c of req) chunks.push(c as Buffer);
    const body = JSON.parse(Buffer.concat(chunks).toString("utf8")) as {
      messages?: Array<{ role?: string; content?: unknown }>;
    };
    const lastUser = body.messages?.[body.messages.length - 1];
    if (lastUser?.role === "user" && Array.isArray(lastUser.content)) {
      for (const blk of lastUser.content as Array<{
        type?: string;
        is_error?: boolean;
        content?: unknown;
      }>) {
        if (blk?.type === "tool_result") {
          capturedResults.push({
            isError: blk.is_error === true,
            text: typeof blk.content === "string" ? blk.content.slice(0, 120) : "",
          });
        }
      }
    }

    res.writeHead(200, {
      "content-type": "text/event-stream",
      "cache-control": "no-cache",
      connection: "close",
    });

    const tools = scenario.turns[turnIdx] ?? null;
    turnIdx += 1;

    writeSse(res, "message_start", {
      type: "message_start",
      message: {
        id: `msg_${turnIdx}`,
        type: "message",
        role: "assistant",
        model: "claude-sonnet-4-6",
        content: [],
        stop_reason: null,
        usage: { input_tokens: 100, output_tokens: 1 },
      },
    });

    if (tools && tools.length > 0) {
      for (let idx = 0; idx < tools.length; idx++) {
        const t = tools[idx]!;
        writeSse(res, "content_block_start", {
          type: "content_block_start",
          index: idx,
          content_block: { type: "tool_use", id: t.id, name: t.name, input: {} },
        });
        writeSse(res, "content_block_delta", {
          type: "content_block_delta",
          index: idx,
          delta: { type: "input_json_delta", partial_json: JSON.stringify(t.input) },
        });
        writeSse(res, "content_block_stop", { type: "content_block_stop", index: idx });
        if (t.afterDelayMs && t.afterDelayMs > 0) {
          await sleep(t.afterDelayMs);
        }
      }
      writeSse(res, "message_delta", {
        type: "message_delta",
        delta: { stop_reason: "tool_use" },
        usage: { output_tokens: 30 },
      });
    } else {
      writeSse(res, "content_block_start", {
        type: "content_block_start",
        index: 0,
        content_block: { type: "text", text: "" },
      });
      writeSse(res, "content_block_delta", {
        type: "content_block_delta",
        index: 0,
        delta: { type: "text_delta", text: "done" },
      });
      writeSse(res, "content_block_stop", { type: "content_block_stop", index: 0 });
      writeSse(res, "message_delta", {
        type: "message_delta",
        delta: { stop_reason: "end_turn" },
        usage: { output_tokens: 5 },
      });
    }
    writeSse(res, "message_stop", { type: "message_stop" });
    res.end();
  });

  await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
  const addr = server.address();
  if (!addr || typeof addr !== "object") throw new Error("server failed to bind");
  const baseUrl = `http://127.0.0.1:${addr.port}`;

  const sessDir = mkdtempSync(join(tmpdir(), `selt-micro-${scenario.id}-`));
  const t0 = performance.now();
  try {
    await new Promise<void>((resolveRun, rejectRun) => {
      const child = spawn(
        binPath,
        [
          "-p",
          `run ${scenario.id}`,
          "--provider",
          "anthropic",
          "--model",
          "claude-sonnet-4-6",
          "--cwd",
          cwd,
          "--permissions",
          "always",
        ],
        {
          cwd,
          env: {
            ...process.env,
            ANTHROPIC_API_KEY: "sk-ant-bench-dummy",
            ANTHROPIC_BASE_URL: baseUrl,
            SELT_CORE_SESSION_DIR: sessDir,
            SELT_TEST_ALLOW_LOOPBACK_MCP: "1",
          },
          stdio: ["ignore", "pipe", "pipe"],
        },
      );
      let stderr = "";
      child.stderr.on("data", (d) => {
        stderr += d.toString();
      });
      child.on("error", rejectRun);
      child.on("close", (code) => {
        if (code !== 0) {
          rejectRun(new Error(`selt-agent exited ${code}: ${stderr.slice(0, 400)}`));
        } else {
          resolveRun();
        }
      });
    });
  } finally {
    await new Promise<void>((r) => server.close(() => r()));
    rmSync(sessDir, { recursive: true, force: true });
  }
  const ms = Math.round(performance.now() - t0);
  return {
    ms,
    toolErrors: capturedResults.filter((r) => r.isError).length,
    toolResults: capturedResults,
  };
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let binPath = "/tmp/selt-bash-bench-bins/selt-agent-baseline";
  let label = "baseline";
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--bin") binPath = resolve(argv[++i]!);
    else if (argv[i] === "--label") label = argv[++i]!;
  }

  const ws = mkdtempSync(join(tmpdir(), "selt-bash-micro-ws-"));
  writeFileSync(join(ws, "a.txt"), "hello\n", "utf8");
  // Initialize a small git repo with 1 commit for read-only git commands
  const { execFileSync } = await import("node:child_process");
  execFileSync("git", ["-c", "commit.gpgsign=false", "init", "-q"], { cwd: ws });
  execFileSync("git", ["add", "-A"], { cwd: ws });
  execFileSync(
    "git",
    ["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
    {
      cwd: ws,
      env: {
        ...process.env,
        GIT_AUTHOR_NAME: "bench",
        GIT_AUTHOR_EMAIL: "bench@selt.local",
        GIT_COMMITTER_NAME: "bench",
        GIT_COMMITTER_EMAIL: "bench@selt.local",
      },
    },
  );

  // Create a read-only probe script in ws? Better: use real read-only binaries (`sleep` isn't read-only;
  // use `find` / `git` / `ls` and `python3`? Wait: `sleep` is a clean read-only wait OR `git log` / `wc`).
  // For M4 (parallel read-only bash), use 4 distinct read-only commands that each take ~250ms:
  // `git rev-list --all --count` is fast; `ls` is fast; for deterministic 250ms read-only load,
  // create 600 small files in ws and run `find . -type f`, `wc -l`, `grep -r`, `git status` — or
  // run `bash` with `sleep 0.25`? Wait: `sleep` IS side-effect-free, OR even better: 4 real read-only
  // `git` + `find` commands in the actual Selt workspace!
  const repoCwd = resolve(".");

  const scenarios: Scenario[] = [
    {
      id: "M1_fast_10x",
      description: "10 fast bash calls (`echo ok-N`) in 1 turn",
      turns: [
        Array.from({ length: 10 }, (_, i) => ({
          id: `t1_${i}`,
          name: "bash",
          input: { command: `echo ok-${i}` },
        })),
      ],
    },
    {
      id: "M2_bg_redirect_hang",
      description: "`sleep 3 >/dev/null 2>&1 & echo done` (timeout_s=3)",
      turns: [
        [
          {
            id: "t2_0",
            name: "bash",
            input: { command: "sleep 3 >/dev/null 2>&1 & echo done", timeout_s: 3 },
          },
        ],
      ],
    },
    {
      id: "M3_open_pipe_drain",
      description: "`(sleep 4 &) ; echo done` (open stdout/stderr pipe drain)",
      turns: [
        [
          {
            id: "t3_0",
            name: "bash",
            input: { command: "(sleep 4 &) ; echo done", timeout_s: 6 },
          },
        ],
      ],
    },
    {
      id: "M4_parallel_ro_bash",
      description: "4 read-only bash calls (`git log`, `git status`, `find`, `wc`) in 1 turn",
      turns: [
        [
          { id: "t4_0", name: "bash", input: { command: "git log -n 200 --oneline" } },
          { id: "t4_1", name: "bash", input: { command: "git status -s" } },
          { id: "t4_2", name: "bash", input: { command: "find crates apps -name '*.rs'" } },
          { id: "t4_3", name: "bash", input: { command: "git diff --stat HEAD~5..HEAD" } },
        ],
      ],
    },
    {
      id: "M5_stream_overlap",
      description: "Tool #1 emitted early while SSE streams Tool #2 over 350ms",
      turns: [
        [
          {
            id: "t5_0",
            name: "bash",
            input: { command: "git log -n 500 --stat" },
            afterDelayMs: 350,
          },
          {
            id: "t5_1",
            name: "bash",
            input: { command: "git status -s" },
          },
        ],
      ],
    },
  ];

  console.log(`\n=== Bash Microbenchmark (${label}) ===`);
  console.log(`| Scenario | Wall ms | Tool Errors | Notes |`);
  console.log(`| --- | ---: | ---: | --- |`);
  const summary: Record<string, { ms: number; toolErrors: number }> = {};
  for (const s of scenarios) {
    const cwd = s.id === "M4_parallel_ro_bash" || s.id === "M5_stream_overlap" ? repoCwd : ws;
    const res = await runScenario(binPath, s, cwd);
    summary[s.id] = { ms: res.ms, toolErrors: res.toolErrors };
    const firstNote = res.toolResults[0]?.text.replace(/\s+/g, " ").slice(0, 60) ?? "";
    console.log(`| ${s.id} | ${res.ms} | ${res.toolErrors} | ${firstNote} |`);
  }
  rmSync(ws, { recursive: true, force: true });
}

void main().catch((err) => {
  console.error(err);
  process.exit(1);
});
