/**
 * Hard Task H5: Structural Text & Directory-Tree Three-Way Merge Engine
 * (LCS/Myers Line Diff + 3-Way Text Merge with Convergent Edits, Touching Conflicts,
 *  Standard & Diff3 Markers, EOF Newline Handling + Directory Tree Merge with
 *  Rename Detection, Cross-Rename Text Merge, Modify-Delete, Add-Add, Rename-Rename,
 *  Mode Propagation, and File/Directory Prefix Collision Detection).
 */

import { join } from "node:path";
import { gitIn, makeNewFilePatch, writeRel } from "../bench-phase4/fixture-helpers.ts";
import type { HardTaskBundle } from "./task-h1-mvcc.ts";

const PACKAGE_JSON = `{
  "name": "hard-bench-h5-merge",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const TYPES_TS = `export type FileMode = "100644" | "100755";

export interface FileEntry {
  readonly content: string;
  readonly mode: FileMode;
}

export type TreeSnapshot = ReadonlyMap<string, FileEntry>;

export interface ConflictHunk {
  readonly baseStartLine: number; // 1-based line number in base (or insertion anchor)
  readonly baseLines: readonly string[];
  readonly oursLines: readonly string[];
  readonly theirsLines: readonly string[];
}

export interface TextMergeOptions {
  readonly oursLabel?: string; // default "ours"
  readonly theirsLabel?: string; // default "theirs"
  readonly baseLabel?: string; // default "base"
  readonly style?: "merge" | "diff3"; // default "merge"
}

export interface TextMergeResult {
  readonly merged: string;
  readonly hasConflicts: boolean;
  readonly conflicts: readonly ConflictHunk[];
}

export type TreeConflictKind =
  | "content"
  | "modify-delete"
  | "add-add"
  | "rename-rename"
  | "file-directory"
  | "mode-conflict";

export interface TreeConflict {
  readonly kind: TreeConflictKind;
  readonly path: string;
  readonly relatedPaths?: readonly string[];
  readonly detail: string;
}

export interface TreeMergeResult {
  readonly files: Map<string, FileEntry>;
  readonly hasConflicts: boolean;
  readonly conflicts: readonly TreeConflict[];
}
`;

const TEXT_MERGE_TS = `import type { TextMergeOptions, TextMergeResult } from "./types.ts";

export function mergeText(
  _base: string,
  _ours: string,
  _theirs: string,
  _opts: TextMergeOptions = {},
): TextMergeResult {
  throw new Error("mergeText not implemented");
}
`;

const TREE_MERGE_TS = `import type { TreeMergeResult, TreeSnapshot } from "./types.ts";

export function mergeTrees(
  _base: TreeSnapshot,
  _ours: TreeSnapshot,
  _theirs: TreeSnapshot,
): TreeMergeResult {
  throw new Error("mergeTrees not implemented");
}
`;

const BASELINE_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import type { FileEntry } from "../packages/merge/types.ts";

test("types load cleanly", () => {
  const entry: FileEntry = { content: "hi\\n", mode: "100644" };
  assert.equal(entry.mode, "100644");
});
`;

const HIDDEN_H5_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { mergeText } from "../packages/merge/text-merge.ts";
import { mergeTrees } from "../packages/merge/tree-merge.ts";
import type { FileEntry } from "../packages/merge/types.ts";

function tree(entries: Record<string, string | FileEntry>): Map<string, FileEntry> {
  const map = new Map<string, FileEntry>();
  for (const [k, v] of Object.entries(entries)) {
    map.set(k, typeof v === "string" ? { content: v, mode: "100644" } : v);
  }
  return map;
}

test("mergeText: clean non-overlapping edits, convergent identical edits, and EOF newline preservation", () => {
  const base = ["line 1", "line 2", "line 3", "line 4", "line 5", ""].join("\\n");
  const ours = ["line 1 edited", "line 2", "line 3", "line 4", "line 5", ""].join("\\n");
  const theirs = ["line 1", "line 2", "line 3", "line 4", "line 5 edited", ""].join("\\n");

  const r1 = mergeText(base, ours, theirs);
  assert.equal(r1.hasConflicts, false);
  assert.equal(r1.conflicts.length, 0);
  assert.equal(r1.merged, ["line 1 edited", "line 2", "line 3", "line 4", "line 5 edited", ""].join("\\n"));

  // Convergent edit: BOTH sides make the exact same replacement -> NO conflict!
  const convOurs = ["line 1", "BOTH SAME", "line 3", "line 4", "line 5", ""].join("\\n");
  const convTheirs = ["line 1", "BOTH SAME", "line 3", "line 4", "line 5", ""].join("\\n");
  const r2 = mergeText(base, convOurs, convTheirs);
  assert.equal(r2.hasConflicts, false);
  assert.equal(r2.merged, convOurs);

  // Convergent edit + disjoint edit on another line
  const convOurs2 = ["line 1", "BOTH SAME", "line 3", "line 4", "line 5", ""].join("\\n");
  const convTheirs2 = ["line 1", "BOTH SAME", "line 3", "line 4", "line 5 theirs", ""].join("\\n");
  const r3 = mergeText(base, convOurs2, convTheirs2);
  assert.equal(r3.hasConflicts, false);
  assert.equal(r3.merged, ["line 1", "BOTH SAME", "line 3", "line 4", "line 5 theirs", ""].join("\\n"));

  // No trailing newline preserved when neither side added one (separated by unchanged middle line)
  const noNl = mergeText("a\\nmid\\nb", "a1\\nmid\\nb", "a\\nmid\\nb2");
  assert.equal(noNl.hasConflicts, false);
  assert.equal(noNl.merged, "a1\\nmid\\nb2");
});

test("mergeText: overlapping conflicts, touching/same-point insertion conflicts, and diff3 style", () => {
  const base = ["a", "b", "c", "d", ""].join("\\n");
  const ours = ["a", "B-OURS", "c", "d", ""].join("\\n");
  const theirs = ["a", "B-THEIRS", "c", "d", ""].join("\\n");

  const std = mergeText(base, ours, theirs);
  assert.equal(std.hasConflicts, true);
  assert.equal(std.conflicts.length, 1);
  assert.deepEqual(std.conflicts[0]?.baseLines, ["b"]);
  assert.deepEqual(std.conflicts[0]?.oursLines, ["B-OURS"]);
  assert.deepEqual(std.conflicts[0]?.theirsLines, ["B-THEIRS"]);
  assert.equal(
    std.merged,
    ["a", "<<<<<<< ours", "B-OURS", "=======", "B-THEIRS", ">>>>>>> theirs", "c", "d", ""].join("\\n"),
  );

  // diff3 style includes ||||||| base section
  const d3 = mergeText(base, ours, theirs, { style: "diff3", oursLabel: "HEAD", theirsLabel: "feat" });
  assert.equal(d3.hasConflicts, true);
  assert.equal(
    d3.merged,
    [
      "a",
      "<<<<<<< HEAD",
      "B-OURS",
      "||||||| base",
      "b",
      "=======",
      "B-THEIRS",
      ">>>>>>> feat",
      "c",
      "d",
      "",
    ].join("\\n"),
  );

  // Both sides insert DIFFERENT lines at the exact same position -> MUST conflict!
  const insOurs = ["a", "ours-ins", "b", "c", "d", ""].join("\\n");
  const insTheirs = ["a", "theirs-ins", "b", "c", "d", ""].join("\\n");
  const insRes = mergeText(base, insOurs, insTheirs);
  assert.equal(insRes.hasConflicts, true);
  assert.equal(insRes.conflicts.length, 1);
  assert.ok(insRes.merged.includes("<<<<<<< ours"));
  assert.ok(insRes.merged.includes("ours-ins"));
  assert.ok(insRes.merged.includes("theirs-ins"));

  // Both sides insert IDENTICAL line at the same position -> clean merge!
  const insSame = mergeText(base, insOurs, insOurs);
  assert.equal(insSame.hasConflicts, false);
  assert.equal(insSame.merged, insOurs);
});

test("mergeTrees: rename detection + cross-rename 3-way text merge", () => {
  const original = [
    "export function greet(name: string): string {",
    "  const prefix = 'Hello';",
    "  const trimmed = name.trim();",
    "  if (!trimmed) return prefix;",
    "  return prefix + ', ' + trimmed + '!';",
    "}",
    "",
  ].join("\\n");

  // Ours renames src/greet.ts -> src/hello.ts AND edits line 2
  const oursMoved = [
    "export function greet(name: string): string {",
    "  const prefix = 'Hi';",
    "  const trimmed = name.trim();",
    "  if (!trimmed) return prefix;",
    "  return prefix + ', ' + trimmed + '!';",
    "}",
    "",
  ].join("\\n");

  // Theirs edits src/greet.ts in-place on line 5
  const theirsEdited = [
    "export function greet(name: string): string {",
    "  const prefix = 'Hello';",
    "  const trimmed = name.trim();",
    "  if (!trimmed) return prefix;",
    "  return prefix + ' ' + trimmed + '!!!';",
    "}",
    "",
  ].join("\\n");

  const res = mergeTrees(
    tree({ "src/greet.ts": original }),
    tree({ "src/hello.ts": oursMoved }),
    tree({ "src/greet.ts": theirsEdited }),
  );
  assert.equal(res.hasConflicts, false, \`Unexpected conflicts: \${JSON.stringify(res.conflicts)}\`);
  assert.equal(res.files.has("src/greet.ts"), false);
  assert.equal(
    res.files.get("src/hello.ts")?.content,
    [
      "export function greet(name: string): string {",
      "  const prefix = 'Hi';",
      "  const trimmed = name.trim();",
      "  if (!trimmed) return prefix;",
      "  return prefix + ' ' + trimmed + '!!!';",
      "}",
      "",
    ].join("\\n"),
  );
});

test("mergeTrees: rename-rename, modify-delete, add-add (identical vs conflicting), file-directory, and mode propagation", () => {
  const sharedBody = ["l1", "l2", "l3", "l4", "l5", ""].join("\\n");

  // 1. rename-rename conflict
  const rr = mergeTrees(
    tree({ "a.ts": sharedBody }),
    tree({ "b.ts": sharedBody }),
    tree({ "c.ts": sharedBody }),
  );
  assert.equal(rr.hasConflicts, true);
  assert.ok(rr.conflicts.some((c) => c.kind === "rename-rename"));

  // 2. modify-delete conflict
  const md = mergeTrees(
    tree({ "cfg.json": "{\\"a\\":1}\\n" }),
    tree({ "cfg.json": "{\\"a\\":2}\\n" }),
    tree({}),
  );
  assert.equal(md.hasConflicts, true);
  assert.ok(md.conflicts.some((c) => c.kind === "modify-delete" && c.path === "cfg.json"));

  // 3. add-add identical -> clean; add-add different -> conflict
  const aaClean = mergeTrees(
    tree({}),
    tree({ "new.txt": "same\\n" }),
    tree({ "new.txt": "same\\n" }),
  );
  assert.equal(aaClean.hasConflicts, false);
  assert.equal(aaClean.files.get("new.txt")?.content, "same\\n");

  const aaConflict = mergeTrees(
    tree({}),
    tree({ "new.txt": "from ours\\n" }),
    tree({ "new.txt": "from theirs\\n" }),
  );
  assert.equal(aaConflict.hasConflicts, true);
  assert.ok(aaConflict.conflicts.some((c) => c.kind === "add-add" && c.path === "new.txt"));

  // 4. file-directory prefix collision: ours has file "pkg", theirs adds "pkg/index.ts"
  const fd = mergeTrees(
    tree({}),
    tree({ pkg: "i am a file\\n" }),
    tree({ "pkg/index.ts": "export const x = 1;\\n" }),
  );
  assert.equal(fd.hasConflicts, true);
  assert.ok(fd.conflicts.some((c) => c.kind === "file-directory"));

  // 5. mode propagation: theirs chmod +x while ours edits content -> merged file has 100755 and ours content
  const modeRes = mergeTrees(
    tree({ "run.sh": { content: "#!/bin/sh\\necho a\\n", mode: "100644" } }),
    tree({ "run.sh": { content: "#!/bin/sh\\necho b\\n", mode: "100644" } }),
    tree({ "run.sh": { content: "#!/bin/sh\\necho a\\n", mode: "100755" } }),
  );
  assert.equal(modeRes.hasConflicts, false);
  assert.deepEqual(modeRes.files.get("run.sh"), { content: "#!/bin/sh\\necho b\\n", mode: "100755" });
});
`;

export function setupH5Merge(baseDir: string): HardTaskBundle {
  const repoDir = join(baseDir, "repos", "h5_three_way_merge");
  const patchPath = join(baseDir, "patches", "h5_three_way_merge.patch");

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/merge/types.ts", TYPES_TS);
  writeRel(repoDir, "packages/merge/text-merge.ts", TEXT_MERGE_TS);
  writeRel(repoDir, "packages/merge/tree-merge.ts", TREE_MERGE_TS);
  writeRel(repoDir, "tests/basic.test.ts", BASELINE_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "h5 merge baseline"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(baseDir, "patches/h5_three_way_merge.patch", makeNewFilePatch("tests/hidden_h5.test.ts", HIDDEN_H5_TEST_TS));

  return {
    id: "h5_three_way_merge",
    repo: repoDir,
    baseCommit,
    verifyPatch: patchPath,
    verify: "npm test",
    timeoutS: 540,
    prompt: [
      "Implement a deterministic line-level three-way text merge and directory-tree three-way merge engine in `packages/merge/text-merge.ts` and `packages/merge/tree-merge.ts` (you may add a helper `packages/merge/diff.ts`).",
      "",
      "Required specification:",
      "1. **Line-Level Three-Way Text Merge (`packages/merge/text-merge.ts` -> `mergeText(base, ours, theirs, opts?)`):**",
      "   - Compute minimal line diffs of `base -> ours` and `base -> theirs` (LCS/Myers) and align hunks onto base coordinates.",
      "   - Non-overlapping edits on different regions merge cleanly.",
      "   - **Convergent edits** (both sides made the exact same replacement/insertion/deletion on the same base region) MUST merge cleanly with `hasConflicts: false`.",
      "   - **Conflicting edits** (overlapping different edits, touching edits, or both sides inserting DIFFERENT lines at the exact same position) MUST produce a conflict hunk and emit standard markers:",
      "     - `style: \"merge\"` (default): `<<<<<<< <oursLabel>\\n...=======\\n...>>>>>>> <theirsLabel>\\n` (default labels `\"ours\"`, `\"theirs\"`).",
      "     - `style: \"diff3\"`: include `||||||| <baseLabel>\\n<base lines>` between ours and `=======` (default `baseLabel: \"base\"`).",
      "   - Preserve trailing newline semantics accurately (files without trailing `\\n` must not gain a spurious trailing `\\n` unless an edit added one; empty files must work cleanly).",
      "   - Populate `conflicts: ConflictHunk[]` with accurate `baseStartLine` (1-based), `baseLines`, `oursLines`, and `theirsLines`.",
      "2. **Directory-Tree Three-Way Merge (`packages/merge/tree-merge.ts` -> `mergeTrees(base, ours, theirs)`):**",
      "   - Inputs are `ReadonlyMap<string, FileEntry>` (`{ content, mode: \"100644\" | \"100755\" }`).",
      "   - **Rename detection:** When a side deletes base path `A` and adds a new path `B` (not in `base`), detect it as a rename `A -> B` if content is identical OR line-based similarity is `>= 0.70` (choose best unique greedy pairing).",
      "     - If one side renames `A -> B` (with or without edits) and the other side edits `A` in place, apply a three-way `mergeText` onto path `B` and remove `A`! If `mergeText` conflicts, record a `\"content\"` conflict at `B`.",
      "     - If both sides rename `A` to the SAME target `B`, three-way merge onto `B`. If they rename `A` to DIFFERENT targets `B` and `C`, report a `\"rename-rename\"` conflict.",
      "   - **Tree conflict detection (recorded in `conflicts: TreeConflict[]` with `hasConflicts = conflicts.length > 0`):**",
      "     - `\"content\"`: both sides modify the same file with conflicting text hunks.",
      "     - `\"modify-delete\"`: one side modifies a base file (content or mode) while the other side deletes it.",
      "     - `\"add-add\"`: both sides independently add the same new path with different content or mode (identical content & mode merges cleanly!).",
      "     - `\"rename-rename\"`: same base file renamed to two distinct paths.",
      "     - `\"file-directory\"`: path prefix collision where one side has a file at path `p` and the other has any file under `p/...`.",
      "     - `\"mode-conflict\"`: when both sides change mode incompatibly; if only one side changes `mode` (e.g. `100644 -> 100755`) and the other leaves `mode` unchanged, propagate the new `mode` cleanly even if the other side edited `content`!",
      "",
      "Write thorough tests covering all text and tree merge edge cases and verify with `npm test`.",
    ].join("\n"),
  };
}
