/**
 * Generates all 5 hard benchmark repositories + hidden `verifyPatch` suites
 * and writes a `bench-compare.ts`-compatible `tasks.json`.
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-ember-hard/setup-fixture.ts <dir>
 */

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { setupH1Mvcc, type HardTaskBundle } from "./task-h1-mvcc.ts";
import { setupH2Sheet } from "./task-h2-sheet.ts";
import { setupH3Scheduler } from "./task-h3-scheduler.ts";
import { setupH4Sql } from "./task-h4-sql.ts";
import { setupH5Merge } from "./task-h5-merge.ts";

export interface HardFixtureResult {
  readonly fixtureDir: string;
  readonly tasksPath: string;
  readonly tasks: readonly HardTaskBundle[];
}

export function setupHardFixture(targetDir: string): HardFixtureResult {
  const fixtureDir = resolve(targetDir);
  rmSync(fixtureDir, { recursive: true, force: true });
  mkdirSync(fixtureDir, { recursive: true });

  const tasks: HardTaskBundle[] = [
    setupH1Mvcc(fixtureDir),
    setupH2Sheet(fixtureDir),
    setupH3Scheduler(fixtureDir),
    setupH4Sql(fixtureDir),
    setupH5Merge(fixtureDir),
  ];

  const tasksPath = join(fixtureDir, "tasks.json");
  writeFileSync(tasksPath, `${JSON.stringify({ tasks }, null, 2)}\n`, "utf8");
  return { fixtureDir, tasksPath, tasks };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const target = process.argv[2] ?? "/tmp/selt-bench-ember-hard-fixture";
  const result = setupHardFixture(target);
  process.stdout.write(`${JSON.stringify({ fixtureDir: result.fixtureDir, tasksPath: result.tasksPath, taskIds: result.tasks.map((t) => t.id) }, null, 2)}\n`);
}
