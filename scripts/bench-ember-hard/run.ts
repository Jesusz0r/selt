/**
 * Hard 5-task A/B benchmark runner comparing `muse-ember-1.1` in Selt vs Muse Code:
 *   - Selt:      selt-agent -p --provider openrouter --model meta/muse-ember-1.1 --effort high
 *   - Muse Code: muse exec --model muse-ember-1.1 --reasoning-effort high --json --yolo ...
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-ember-hard/run.ts [options]
 */

import { join, resolve } from "node:path";
import {
  formatMarkdownReport,
  parseTasksFile,
  resolveDefaultMuseBin,
  resolveDefaultSeltAppBin,
  resolveDefaultSeltBin,
  runBenchmark,
  type AgentName,
  type BenchOptions,
  type SeltMode,
} from "../bench-compare.ts";
import { setupHardFixture } from "./setup-fixture.ts";

function printHelp(): void {
  const lines = [
    "Usage: node --experimental-strip-types --no-warnings scripts/bench-ember-hard/run.ts [options]",
    "",
    "Options:",
    "  --out <dir>              Output directory (default: /tmp/selt-bench-ember-hard-out)",
    "  --agents <list>          Comma-separated agents (default: selt,muse)",
    "  --tasks-filter <list>    Comma-separated task IDs (h1_mvcc_tx_bugs,h2_formula_engine,h3_dag_scheduler,h4_mini_sql_engine,h5_three_way_merge)",
    "  --runs <n>               Repetitions per task and agent (default: 1)",
    "  --selt-mode <mode>       headless or desktop (default: headless)",
    "  --selt-bin <path>        Path to selt-agent binary",
    "  --selt-base-bin <path>   Path to baseline selt-agent binary (for selt-base A/B)",
    "  --selt-app-bin <path>    Path to Selt desktop app binary",
    "  --muse-bin <path>        Path to muse CLI binary",
    "  --provider <id>          Selt provider (default: openrouter)",
    "  --model <id>             Selt model id (default: meta/muse-ember-1.1)",
    "  --muse-model <id>        Muse Code model id (default: muse-ember-1.1)",
    "  --effort <level>         Reasoning effort for both harnesses (default: high)",
    "  --judge                  Run blind diff quality judging via selt-agent",
    "  --keep-worktrees         Keep temporary worktrees for inspection",
    "  --help, -h               Show this help text",
  ];
  process.stdout.write(`${lines.join("\n")}\n`);
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let outDir = "/tmp/selt-bench-ember-hard-out";
  let agents: AgentName[] = ["selt", "muse"];
  let taskFilter: Set<string> | null = null;
  let runs = 1;
  let seltMode: SeltMode = "headless";
  let seltBin = resolveDefaultSeltBin();
  let seltBaseBin: string | undefined;
  let seltAppBin = resolveDefaultSeltAppBin();
  let museBin = resolveDefaultMuseBin() ?? undefined;
  let provider = "openrouter";
  let model = "meta/muse-ember-1.1";
  let museModel = "muse-ember-1.1";
  let effort = "high";
  let judge = false;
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
    } else if (arg === "--selt-base-bin") {
      seltBaseBin = resolve(take(i++, arg));
    } else if (arg === "--selt-app-bin") {
      seltAppBin = resolve(take(i++, arg));
    } else if (arg === "--muse-bin") {
      museBin = take(i++, arg);
    } else if (arg === "--provider") {
      provider = take(i++, arg);
    } else if (arg === "--model") {
      model = take(i++, arg);
    } else if (arg === "--muse-model") {
      museModel = take(i++, arg);
    } else if (arg === "--effort") {
      effort = take(i++, arg);
    } else if (arg === "--judge") {
      judge = true;
    } else if (arg === "--keep-worktrees") {
      keepWorktrees = true;
    } else {
      throw new Error(`unknown option '${arg}'`);
    }
  }

  const fixture = setupHardFixture(join(outDir, "fixture"));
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
    museModel,
    effort,
    seltMode,
    seltBin,
    seltBaseBin,
    seltAppBin,
    museBin,
    judge,
    keepWorktrees,
  };

  process.stdout.write(
    `Hard Ember Benchmark: agents=${agents.join(",")} selt=${provider}/${model} (${seltMode}) muse=${museModel} effort=${effort} tasks=${tasks.map((t) => t.id).join(",")} runs=${runs}\n`,
  );
  const { summary, runs: results } = await runBenchmark(tasks, options);
  process.stdout.write(`\n${formatMarkdownReport(summary, results)}\n`);
  process.stdout.write(`Saved report to ${join(outDir, "summary.md")} and ${join(outDir, "results.json")}\n`);
}

void main().catch((err) => {
  console.error(`bench-ember-hard: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
