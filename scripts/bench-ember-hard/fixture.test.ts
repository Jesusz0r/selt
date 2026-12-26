import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { parseTasksFile } from "../bench-compare.ts";
import { setupHardFixture } from "./setup-fixture.ts";

test("hard ember fixture passes baseline tests and fails all 5 hidden verify patches", () => {
  const dir = mkdtempSync(join(tmpdir(), "selt-bench-hard-test-"));
  try {
    const res = setupHardFixture(dir);
    const tasks = parseTasksFile(res.tasksPath);
    assert.equal(tasks.length, 5);
    assert.deepEqual(
      tasks.map((t) => t.id),
      [
        "h1_mvcc_tx_bugs",
        "h2_formula_engine",
        "h3_dag_scheduler",
        "h4_mini_sql_engine",
        "h5_three_way_merge",
      ],
    );

    const cleanEnv = { ...process.env };
    delete cleanEnv.NODE_TEST_CONTEXT;

    for (const task of tasks) {
      // 1. Baseline repo passes its own tests
      execFileSync("npm", ["test"], { cwd: task.repo, env: cleanEnv, stdio: "pipe" });

      // 2. Hidden patch applies cleanly to isolated archive and fails against baseCommit
      const ws = mkdtempSync(join(tmpdir(), `selt-bench-hard-patch-${task.id}-`));
      try {
        const archive = execFileSync("git", ["-C", task.repo, "archive", "--format=tar", task.baseCommit], {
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
