/**
 * Shared helpers for zero-dependency TypeScript/Node 24 benchmark fixture generators.
 */

import { execFileSync } from "node:child_process";
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";

export function writeRel(root: string, relPath: string, content: string): void {
  const full = join(root, relPath);
  mkdirSync(join(full, ".."), { recursive: true });
  writeFileSync(full, content, "utf8");
}

/** Build a unified `git apply`-compatible patch that creates a single new file. */
export function makeNewFilePatch(relPath: string, content: string): string {
  const normalized = content.endsWith("\n") ? content : `${content}\n`;
  const lines = normalized.slice(0, -1).split("\n");
  const added = lines.map((line) => `+${line}`).join("\n");
  return [
    `diff --git a/${relPath} b/${relPath}`,
    "new file mode 100644",
    "index 0000000..1111111",
    "--- /dev/null",
    `+++ b/${relPath}`,
    `@@ -0,0 +1,${lines.length} @@`,
    added,
    "",
  ].join("\n");
}

export function gitIn(repoDir: string, args: readonly string[]): string {
  return execFileSync("git", ["-C", repoDir, "-c", "commit.gpgsign=false", ...args], {
    encoding: "utf8",
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: "Bench Fixture",
      GIT_AUTHOR_EMAIL: "bench@selt.local",
      GIT_COMMITTER_NAME: "Bench Fixture",
      GIT_COMMITTER_EMAIL: "bench@selt.local",
    },
    stdio: ["ignore", "pipe", "pipe"],
  }).trim();
}
