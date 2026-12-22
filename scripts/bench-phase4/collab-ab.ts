/**
 * A/B benchmark runner comparing Selt v0.3.24 (`5851d8e4`: `3fcc2e41` + `fc32e3d3`)
 * against baseline Selt v0.3.23 (`1eef71cd`) in desktop mode on cross-agent/cross-session
 * integration tasks.
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-phase4/collab-ab.ts \
 *     --selt-bin /Applications/Selt.app/Contents/MacOS/selt-agent \
 *     --selt-app-bin /Applications/Selt.app/Contents/MacOS/selt \
 *     --selt-base-bin /tmp/selt-base-1eef71cd/target/release/selt-agent \
 *     --selt-base-app-bin /tmp/selt-base-1eef71cd/target/release/selt \
 *     --out /tmp/selt-bench-collab-ab
 */

import { join, resolve } from "node:path";
import {
  formatMarkdownReport,
  parseTasksFile,
  resolveDefaultSeltAppBin,
  resolveDefaultSeltBin,
  runBenchmark,
  type AgentName,
  type BenchOptions,
  type SeltMode,
} from "../bench-compare.ts";
import { setupCollabFixture } from "./collab-fixture.ts";

function printHelp(): void {
  const lines = [
    "Usage: node --experimental-strip-types --no-warnings scripts/bench-phase4/collab-ab.ts [options]",
    "",
    "Options:",
    "  --out <dir>                 Output directory (default: /tmp/selt-bench-collab-ab)",
    "  --agents <list>             Comma-separated agents (default: selt-base,selt)",
    "  --tasks-filter <list>       Comma-separated task IDs (default: all 4 collab tasks)",
    "  --runs <n>                  Repetitions per task and agent (default: 1)",
    "  --selt-mode <mode>          desktop or headless (default: desktop)",
    "  --selt-bin <path>           v0.3.24 selt-agent binary",
    "  --selt-app-bin <path>       v0.3.24 selt desktop app binary",
    "  --selt-base-bin <path>      v0.3.23 baseline selt-agent binary",
    "  --selt-base-app-bin <path>  v0.3.23 baseline selt desktop app binary",
    "  --provider <id>             Coordinator/verifier provider (default: opencode-go)",
    "  --model <id>                Coordinator/verifier model (default: deepseek-v4.1-flash)",
    "  --effort <level>            Reasoning effort (default: high)",
    "  --subagent-model <p/m>      Executor model for subagents/handoffs (default: openrouter/meta/muse-ember-1.1)",
    "  --subagent-effort <lvl>     Executor reasoning effort",
    "  --no-judge                  Skip blind diff quality judging",
    "  --keep-worktrees            Keep temporary worktrees for inspection",
    "  --help, -h                  Show this help text",
  ];
  process.stdout.write(`${lines.join("\n")}\n`);
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let outDir = "/tmp/selt-bench-collab-ab";
  let agents: AgentName[] = ["selt-base", "selt"];
  let taskFilter: Set<string> | null = null;
  let runs = 1;
  let seltMode: SeltMode = "desktop";
  let seltBin = resolveDefaultSeltBin();
  let seltAppBin = resolveDefaultSeltAppBin();
  let seltBaseBin: string | undefined;
  let seltBaseAppBin: string | undefined;
  let provider = "opencode-go";
  let model = "deepseek-v4.1-flash";
  let effort = "high";
  let subagentModel = "openrouter/meta/muse-ember-1.1";
  let subagentEffort: string | undefined;
  let judge = true;
  let keepWorktrees = false;

  const take = (i: number, flag: string): string => {
    const val = argv[i + 1];
    if (!val || val.startsWith("--")) throw new Error(`${flag} requires a value`);
    return val;
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--help" || arg === "-h") {
      printHelp();
      return;
    } else if (arg === "--out") {
      outDir = resolve(take(i++, arg));
    } else if (arg === "--agents") {
      agents = take(i++, arg)
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean) as AgentName[];
    } else if (arg === "--tasks-filter") {
      taskFilter = new Set(
        take(i++, arg)
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean),
      );
    } else if (arg === "--runs") {
      runs = Number.parseInt(take(i++, arg), 10);
      if (!Number.isInteger(runs) || runs <= 0) throw new Error("--runs must be a positive integer");
    } else if (arg === "--selt-mode") {
      const raw = take(i++, arg);
      if (raw !== "desktop" && raw !== "headless") {
        throw new Error(`--selt-mode must be 'desktop' or 'headless' (got '${raw}')`);
      }
      seltMode = raw;
    } else if (arg === "--selt-bin") {
      seltBin = resolve(take(i++, arg));
    } else if (arg === "--selt-app-bin") {
      seltAppBin = resolve(take(i++, arg));
    } else if (arg === "--selt-base-bin") {
      seltBaseBin = resolve(take(i++, arg));
    } else if (arg === "--selt-base-app-bin") {
      seltBaseAppBin = resolve(take(i++, arg));
    } else if (arg === "--provider") {
      provider = take(i++, arg);
    } else if (arg === "--model") {
      model = take(i++, arg);
    } else if (arg === "--effort") {
      effort = take(i++, arg);
    } else if (arg === "--subagent-model") {
      subagentModel = take(i++, arg);
    } else if (arg === "--subagent-effort") {
      subagentEffort = take(i++, arg);
    } else if (arg === "--no-judge") {
      judge = false;
    } else if (arg === "--keep-worktrees") {
      keepWorktrees = true;
    } else {
      throw new Error(`unknown option '${arg}'`);
    }
  }

  const fixture = setupCollabFixture(join(outDir, "fixture"));
  const allTasks = parseTasksFile(fixture.tasksPath);
  const tasks = taskFilter ? allTasks.filter((t) => taskFilter!.has(t.id)) : allTasks;
  if (tasks.length === 0) {
    throw new Error("no tasks matched --tasks-filter");
  }

  const options: BenchOptions = {
    agents,
    runs,
    outDir,
    provider,
    model,
    effort,
    seltBin,
    seltAppBin,
    seltBaseBin,
    seltBaseAppBin,
    seltMode,
    subagentModel,
    subagentEffort,
    judge,
    keepWorktrees,
  };

  process.stdout.write(
    `Collab A/B benchmark: agents=${agents.join(",")} seltMode=${seltMode} coordinator=${provider}/${model} (${effort}) executor=${subagentModel} judge=${judge} runs=${runs}\n`,
  );
  const { summary, runs: results } = await runBenchmark(tasks, options);
  process.stdout.write(`\n${formatMarkdownReport(summary, results)}\n`);
  process.stdout.write(`Saved report to ${join(outDir, "summary.md")} and ${join(outDir, "results.json")}\n`);
}

void main().catch((err) => {
  console.error(`collab-ab: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
