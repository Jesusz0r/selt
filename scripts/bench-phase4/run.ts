/**
 * Phase 4 Option A multi-agent benchmark runner:
 *   Selt (v0.3.20 desktop, full Level 0–2 orchestration) vs OpenCode vs Pi
 *
 * Defaults:
 *   Planner / orchestrator / verifier: opencode-go / deepseek-v4.1-flash (effort: high)
 *   Executor (subagents / handoffs):   openrouter/meta/muse-ember-1.1
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-phase4/run.ts [options]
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
import { setupFixture } from "./setup-fixture.ts";

function printHelp(): void {
  const lines = [
    "Usage: node --experimental-strip-types --no-warnings scripts/bench-phase4/run.ts [options]",
    "",
    "Options:",
    "  --out <dir>              Output directory (default: /tmp/selt-bench-phase4-out)",
    "  --agents <list>          Comma-separated agents (default: selt,opencode,pi)",
    "  --tasks-filter <list>    Comma-separated task IDs to run (default: all 3 tiers)",
    "  --runs <n>               Repetitions per task and agent (default: 1)",
    "  --selt-mode <mode>       desktop or headless (default: desktop)",
    "  --selt-bin <path>        Path to selt-agent binary",
    "  --selt-app-bin <path>    Path to Selt desktop app binary",
    "  --provider <id>          Planner/verifier provider (default: opencode-go)",
    "  --model <id>             Planner/verifier model (default: deepseek-v4.1-flash)",
    "  --effort <level>         Reasoning effort (default: high)",
    "  --subagent-model <p/m>   Executor model (default: openrouter/meta/muse-ember-1.1)",
    "  --subagent-effort <lvl>  Executor reasoning effort",
    "  --no-judge               Skip blind quality judging",
    "  --keep-worktrees         Keep temporary worktrees for inspection",
    "  --help, -h               Show this help text",
  ];
  process.stdout.write(`${lines.join("\n")}\n`);
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let outDir = "/tmp/selt-bench-phase4-out";
  let agents: AgentName[] = ["selt", "opencode", "pi"];
  let taskFilter: Set<string> | null = null;
  let runs = 1;
  let seltMode: SeltMode = "desktop";
  let seltBin = resolveDefaultSeltBin();
  let seltAppBin = resolveDefaultSeltAppBin();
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

  const fixture = setupFixture(join(outDir, "fixture"));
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
    seltMode,
    subagentModel,
    subagentEffort,
    judge,
    keepWorktrees,
  };

  process.stdout.write(
    `Phase 4 benchmark: agents=${agents.join(",")} seltMode=${seltMode} planner=${provider}/${model} (${effort}) executor=${subagentModel} judge=${judge} runs=${runs}\n`,
  );
  const { summary, runs: results } = await runBenchmark(tasks, options);
  process.stdout.write(`\n${formatMarkdownReport(summary, results)}\n`);
  process.stdout.write(`Saved report to ${join(outDir, "summary.md")} and ${join(outDir, "results.json")}\n`);
}

void main().catch((err) => {
  console.error(`bench-phase4: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
