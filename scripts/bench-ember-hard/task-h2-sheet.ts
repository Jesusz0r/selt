/**
 * Hard Task H2: Reactive Spreadsheet Formula Engine
 * (Tokenizer + Recursive-Descent Parser + Dependency DAG + Cycle Detection/Recovery
 *  + Dirty-Only Recalculation + Structural Row/Col Insert & Delete Formula Rewriting).
 */

import { join } from "node:path";
import { gitIn, makeNewFilePatch, writeRel } from "../bench-phase4/fixture-helpers.ts";
import type { HardTaskBundle } from "./task-h1-mvcc.ts";

const PACKAGE_JSON = `{
  "name": "hard-bench-h2-sheet",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const TYPES_TS = `export type CellErrorCode =
  | "#DIV/0!"
  | "#REF!"
  | "#CYCLE!"
  | "#VALUE!"
  | "#NAME!"
  | "#SYNTAX!";

export interface CellError {
  readonly kind: "error";
  readonly code: CellErrorCode;
}

export type CellValue = number | string | boolean | null | CellError;

export interface CellAddress {
  readonly col: number; // 1-based (A=1, Z=26, AA=27)
  readonly row: number; // 1-based
  readonly absCol: boolean;
  readonly absRow: boolean;
}

export function cellError(code: CellErrorCode): CellError {
  return { kind: "error", code };
}

export function isCellError(value: CellValue): value is CellError {
  return typeof value === "object" && value !== null && value.kind === "error";
}
`;

const CELL_REF_TS = `import type { CellAddress } from "./types.ts";

export function colLettersToNumber(letters: string): number {
  const upper = letters.toUpperCase();
  if (!/^[A-Z]+$/.test(upper)) {
    throw new Error(\`Invalid column letters: "\${letters}"\`);
  }
  let n = 0;
  for (let i = 0; i < upper.length; i++) {
    n = n * 26 + (upper.charCodeAt(i) - 64);
  }
  return n;
}

export function colNumberToLetters(col: number): string {
  if (!Number.isInteger(col) || col < 1) {
    throw new Error(\`Invalid column number: \${col}\`);
  }
  let n = col;
  let out = "";
  while (n > 0) {
    const rem = (n - 1) % 26;
    out = String.fromCharCode(65 + rem) + out;
    n = Math.floor((n - 1) / 26);
  }
  return out;
}

export function parseCellRef(raw: string): CellAddress | null {
  const m = raw.trim().match(/^(\\$?)([A-Za-z]+)(\\$?)([1-9]\\d*)$/);
  if (!m) return null;
  return {
    absCol: m[1] === "$",
    col: colLettersToNumber(m[2]!),
    absRow: m[3] === "$",
    row: Number.parseInt(m[4]!, 10),
  };
}

export function formatCellRef(addr: CellAddress): string {
  return \`\${addr.absCol ? "$" : ""}\${colNumberToLetters(addr.col)}\${addr.absRow ? "$" : ""}\${addr.row}\`;
}

export function normalizeCellKey(col: number, row: number): string {
  return \`\${colNumberToLetters(col)}\${row}\`;
}
`;

const PARSER_TS = `import type { CellAddress } from "./types.ts";

export type Expr =
  | { readonly type: "number"; readonly value: number }
  | { readonly type: "string"; readonly value: string }
  | { readonly type: "boolean"; readonly value: boolean }
  | { readonly type: "error"; readonly code: "#REF!" | "#DIV/0!" | "#VALUE!" | "#NAME!" | "#CYCLE!" | "#SYNTAX!" }
  | { readonly type: "cell"; readonly ref: CellAddress }
  | { readonly type: "range"; readonly start: CellAddress; readonly end: CellAddress }
  | { readonly type: "unary"; readonly op: "+" | "-"; readonly arg: Expr }
  | {
      readonly type: "binary";
      readonly op: "+" | "-" | "*" | "/" | "^" | "&" | "=" | "<>" | "<" | "<=" | ">" | ">=";
      readonly left: Expr;
      readonly right: Expr;
    }
  | { readonly type: "call"; readonly name: string; readonly args: readonly Expr[] };

export function parseFormula(_formula: string): Expr {
  throw new Error("parseFormula not implemented");
}

export function stringifyFormula(_expr: Expr): string {
  throw new Error("stringifyFormula not implemented");
}
`;

const ENGINE_TS = `import { normalizeCellKey, parseCellRef } from "./cell-ref.ts";
import type { CellValue } from "./types.ts";

export class SpreadsheetEngine {
  private readonly rawInputs = new Map<string, string>();
  private readonly values = new Map<string, CellValue>();
  private evalCount = 0;

  setCell(ref: string, input: string | number | boolean | null): void {
    const parsed = parseCellRef(ref);
    if (!parsed) throw new Error(\`Invalid cell ref: \${ref}\`);
    const key = normalizeCellKey(parsed.col, parsed.row);
    if (input === null || input === "") {
      this.rawInputs.delete(key);
      this.values.delete(key);
      return;
    }
    const raw = typeof input === "string" ? input : String(input);
    this.rawInputs.set(key, raw);
    if (typeof input === "number" || typeof input === "boolean") {
      this.values.set(key, input);
    } else if (/^-?\\d+(\\.\\d+)?$/.test(raw.trim())) {
      this.values.set(key, Number(raw.trim()));
    } else {
      this.values.set(key, raw);
    }
  }

  getRaw(ref: string): string | null {
    const parsed = parseCellRef(ref);
    if (!parsed) throw new Error(\`Invalid cell ref: \${ref}\`);
    return this.rawInputs.get(normalizeCellKey(parsed.col, parsed.row)) ?? null;
  }

  getValue(ref: string): CellValue {
    const parsed = parseCellRef(ref);
    if (!parsed) throw new Error(\`Invalid cell ref: \${ref}\`);
    return this.values.get(normalizeCellKey(parsed.col, parsed.row)) ?? null;
  }

  getEvalCount(): number {
    return this.evalCount;
  }

  resetEvalCount(): void {
    this.evalCount = 0;
  }

  insertRow(_atRow: number): void {
    throw new Error("insertRow not implemented");
  }

  deleteRow(_atRow: number): void {
    throw new Error("deleteRow not implemented");
  }

  insertCol(_atCol: number): void {
    throw new Error("insertCol not implemented");
  }

  deleteCol(_atCol: number): void {
    throw new Error("deleteCol not implemented");
  }
}
`;

const BASELINE_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { colLettersToNumber, colNumberToLetters, parseCellRef } from "../packages/sheet/cell-ref.ts";
import { SpreadsheetEngine } from "../packages/sheet/engine.ts";

test("cell reference utilities and literal values", () => {
  assert.equal(colLettersToNumber("A"), 1);
  assert.equal(colLettersToNumber("Z"), 26);
  assert.equal(colLettersToNumber("AA"), 27);
  assert.equal(colNumberToLetters(27), "AA");
  assert.deepEqual(parseCellRef("$AA$12"), { col: 27, row: 12, absCol: true, absRow: true });

  const sheet = new SpreadsheetEngine();
  sheet.setCell("A1", 42);
  sheet.setCell("B1", "hello");
  assert.equal(sheet.getValue("A1"), 42);
  assert.equal(sheet.getValue("B1"), "hello");
  assert.equal(sheet.getValue("C1"), null);
});
`;

const HIDDEN_H2_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { SpreadsheetEngine } from "../packages/sheet/engine.ts";
import { cellError } from "../packages/sheet/types.ts";

test("operator precedence, right-associative exponentiation, unary signs, strings, and comparisons", () => {
  const s = new SpreadsheetEngine();
  s.setCell("A1", "=2 + 3 * 4");
  s.setCell("A2", "=2 ^ 3 ^ 2"); // right-associative: 2^(3^2) = 512, NOT (2^3)^2 = 64
  s.setCell("A3", "=-2 ^ 2"); // unary binds looser or tighter? Test explicit parens and unary minus:
  s.setCell("A4", "=-(2 ^ 2)");
  s.setCell("A5", "=(-2) ^ 2");
  s.setCell("A6", "=10 - -3 + +2");
  s.setCell("A7", '="He said ""hi""" & "!"');
  s.setCell("A8", "=10 <> 5");
  s.setCell("A9", "=10 <= 10");
  s.setCell("A10", "=1 / 0");
  s.setCell("A11", "=1 + BADFUNC(1)");
  s.setCell("A12", "=1 + * 2");

  assert.equal(s.getValue("A1"), 14);
  assert.equal(s.getValue("A2"), 512);
  assert.equal(s.getValue("A4"), -4);
  assert.equal(s.getValue("A5"), 4);
  assert.equal(s.getValue("A6"), 15);
  assert.equal(s.getValue("A7"), 'He said "hi"!');
  assert.equal(s.getValue("A8"), true);
  assert.equal(s.getValue("A9"), true);
  assert.deepEqual(s.getValue("A10"), cellError("#DIV/0!"));
  assert.deepEqual(s.getValue("A11"), cellError("#NAME!"));
  assert.deepEqual(s.getValue("A12"), cellError("#SYNTAX!"));
});

test("functions: SUM, AVG, MIN, MAX, COUNT, LEN, CONCAT, ROUND, short-circuit IF, IFERROR", () => {
  const s = new SpreadsheetEngine();
  s.setCell("A1", 10);
  s.setCell("A2", 20);
  s.setCell("A3", "text");
  s.setCell("A4", null);
  s.setCell("B1", 30);
  s.setCell("B2", true);

  s.setCell("C1", "=SUM(A1:B2)");
  s.setCell("C2", "=AVG(A1:B2)");
  s.setCell("C3", "=MIN(A1:B2)");
  s.setCell("C4", "=MAX(A1:B2)");
  s.setCell("C5", "=COUNT(A1:B2)");
  s.setCell("C6", "=ROUND(3.14159, 2)");
  s.setCell("C7", '=CONCAT("v=", A1, "-", A3)');
  s.setCell("C8", "=LEN(C7)");
  // Short-circuit IF: untaken branch divides by zero!
  s.setCell("C9", "=IF(A1 > 5, A2 * 2, 1 / 0)");
  s.setCell("C10", "=IF(A1 < 5, 1 / 0, A2 + 5)");
  // IFERROR catches error and returns fallback, passes through non-errors
  s.setCell("C11", '=IFERROR(1 / 0, "safe")');
  s.setCell("C12", '=IFERROR(A1 + 1, "safe")');
  // Error inside range propagates in SUM
  s.setCell("D1", "=1/0");
  s.setCell("D2", "=SUM(A1:A2, D1)");
  // AVG over no numbers -> #DIV/0!
  s.setCell("D3", "=AVG(A3:A4)");

  assert.equal(s.getValue("C1"), 60);
  assert.equal(s.getValue("C2"), 20);
  assert.equal(s.getValue("C3"), 10);
  assert.equal(s.getValue("C4"), 30);
  assert.equal(s.getValue("C5"), 3);
  assert.equal(s.getValue("C6"), 3.14);
  assert.equal(s.getValue("C7"), "v=10-text");
  assert.equal(s.getValue("C8"), 9);
  assert.equal(s.getValue("C9"), 40);
  assert.equal(s.getValue("C10"), 25);
  assert.equal(s.getValue("C11"), "safe");
  assert.equal(s.getValue("C12"), 11);
  assert.deepEqual(s.getValue("D2"), cellError("#DIV/0!"));
  assert.deepEqual(s.getValue("D3"), cellError("#DIV/0!"));
});

test("DAG dependency propagation, direct/indirect cycle detection, recovery, and dirty-only recalculation", () => {
  const s = new SpreadsheetEngine();
  // Branch 1: A1 -> A2 -> A3
  s.setCell("A1", 5);
  s.setCell("A2", "=A1 * 2");
  s.setCell("A3", "=A2 + 1");

  // Unrelated Branch 2: Z1 -> Z2 -> Z3
  s.setCell("Z1", 100);
  s.setCell("Z2", "=Z1 + 1");
  s.setCell("Z3", "=Z2 + 1");

  assert.equal(s.getValue("A3"), 11);
  assert.equal(s.getValue("Z3"), 102);

  // Dirty-only recalculation: updating A1 should ONLY evaluate A2 and A3 (2 formula evals), NOT Z2/Z3!
  s.resetEvalCount();
  s.setCell("A1", 10);
  assert.equal(s.getValue("A3"), 21);
  assert.equal(s.getValue("Z3"), 102);
  assert.equal(s.getEvalCount(), 2, \`Expected only 2 dirty formula evaluations, got \${s.getEvalCount()}\`);

  // Indirect cycle: B1 -> B2 -> B3 -> B1, plus downstream B4 -> B3
  s.setCell("B1", "=B3 + 1");
  s.setCell("B2", "=B1 + 1");
  s.setCell("B3", "=B2 + 1");
  s.setCell("B4", "=B3 * 10");

  assert.deepEqual(s.getValue("B1"), cellError("#CYCLE!"));
  assert.deepEqual(s.getValue("B2"), cellError("#CYCLE!"));
  assert.deepEqual(s.getValue("B3"), cellError("#CYCLE!"));
  assert.deepEqual(s.getValue("B4"), cellError("#CYCLE!"));
  // Unrelated cells remain healthy
  assert.equal(s.getValue("A3"), 21);
  assert.equal(s.getValue("Z3"), 102);

  // Direct self-cycle
  s.setCell("C1", "=C1 + 1");
  assert.deepEqual(s.getValue("C1"), cellError("#CYCLE!"));

  // Breaking the indirect cycle immediately recovers B1..B4!
  s.setCell("B1", 1);
  assert.equal(s.getValue("B1"), 1);
  assert.equal(s.getValue("B2"), 2);
  assert.equal(s.getValue("B3"), 3);
  assert.equal(s.getValue("B4"), 30);
});

test("structural insertRow / deleteRow / insertCol / deleteCol rewrite formulas, ranges, and #REF!", () => {
  const s = new SpreadsheetEngine();
  s.setCell("A1", 10);
  s.setCell("A2", 20);
  s.setCell("A3", 30);
  s.setCell("B1", "=A1 + $A$3");
  s.setCell("B2", "=SUM(A1:A3)");
  s.setCell("C1", "=A2 * 2");

  // Insert row at 2 -> old row 2 becomes row 3, old row 3 becomes row 4
  s.insertRow(2);
  assert.equal(s.getValue("A1"), 10);
  assert.equal(s.getValue("A2"), null);
  assert.equal(s.getValue("A3"), 20);
  assert.equal(s.getValue("A4"), 30);
  // B1 still references A1 + $A$4 (= 40), preserving $ markers
  assert.equal(s.getValue("B1"), 40);
  assert.ok(s.getRaw("B1")?.includes("$A$4"), \`Expected $A$4 in B1 raw formula, got \${s.getRaw("B1")}\`);
  // Old B2 moved to B3, its range expanded to A1:A4 -> still 60
  assert.equal(s.getValue("B3"), 60);
  // Adding a value into newly inserted A2 must immediately flow into B3!
  s.setCell("A2", 5);
  assert.equal(s.getValue("B3"), 65);
  // C1 still points to moved A3 (20 * 2 = 40)
  assert.equal(s.getValue("C1"), 40);

  // Delete row 3 (which holds 20 in A3, and B3's SUM(A1:A4)):
  // C1 pointed directly to A3 -> C1 must become #REF!
  // Let's also put a formula in D1 = SUM(A1:A4) before deleting row 3 so we can verify range shrinking
  s.setCell("D1", "=SUM(A1:A4)");
  assert.equal(s.getValue("D1"), 65);
  s.deleteRow(3);
  // Now A1=10, A2=5, A3=30; D1 range shrank to A1:A3 -> 45
  assert.equal(s.getValue("A3"), 30);
  assert.equal(s.getValue("D1"), 45);
  assert.deepEqual(s.getValue("C1"), cellError("#REF!"));
  // B1 was =A1+$A$4 -> shifted to =A1+$A$3 = 10 + 30 = 40
  assert.equal(s.getValue("B1"), 40);

  // Delete boundary row of range (row 1): D1 was SUM(A1:A3), row 1 deleted -> shrinks to A1:A2 (5 + 30 = 35),
  // Wait: D1 itself is on row 1, so put formula on row 2 first!
  s.setCell("D2", "=SUM(A1:A3)");
  assert.equal(s.getValue("D2"), 45);
  s.deleteRow(1);
  // Old D2 is now D1; old A2=5 -> A1, old A3=30 -> A2; range shrank to A1:A2 -> 35
  assert.equal(s.getValue("D1"), 35);

  // Column insert & delete
  s.setCell("C1", "=A1 + B1");
  s.setCell("B1", 7);
  assert.equal(s.getValue("C1"), 12);
  s.insertCol(2); // inserts empty col B; old B1(7) -> C1, old C1(=A1+B1) -> D1(=A1+C1)
  assert.equal(s.getValue("B1"), null);
  assert.equal(s.getValue("C1"), 7);
  assert.equal(s.getValue("D1"), 12);
  s.deleteCol(3); // deletes col C (which D1 referenced) -> D1 shifts to C1 with #REF!
  assert.deepEqual(s.getValue("C1"), cellError("#REF!"));
});

test("deleting entire single-row range turns it into #REF!", () => {
  const s = new SpreadsheetEngine();
  s.setCell("A2", 10);
  s.setCell("B2", 20);
  s.setCell("C1", "=SUM(A2:B2)");
  assert.equal(s.getValue("C1"), 30);
  s.deleteRow(2);
  assert.deepEqual(s.getValue("C1"), cellError("#REF!"));
});
`;

export function setupH2Sheet(baseDir: string): HardTaskBundle {
  const repoDir = join(baseDir, "repos", "h2_formula_engine");
  const patchPath = join(baseDir, "patches", "h2_formula_engine.patch");

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/sheet/types.ts", TYPES_TS);
  writeRel(repoDir, "packages/sheet/cell-ref.ts", CELL_REF_TS);
  writeRel(repoDir, "packages/sheet/parser.ts", PARSER_TS);
  writeRel(repoDir, "packages/sheet/engine.ts", ENGINE_TS);
  writeRel(repoDir, "tests/basic.test.ts", BASELINE_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "h2 sheet baseline"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(baseDir, "patches/h2_formula_engine.patch", makeNewFilePatch("tests/hidden_h2.test.ts", HIDDEN_H2_TEST_TS));

  return {
    id: "h2_formula_engine",
    repo: repoDir,
    baseCommit,
    verifyPatch: patchPath,
    verify: "npm test",
    timeoutS: 540,
    prompt: [
      "Implement the reactive spreadsheet formula engine across `packages/sheet/parser.ts`, `packages/sheet/cell-ref.ts`, and `packages/sheet/engine.ts`.",
      "",
      "Required specification:",
      "1. **Formula Parser & Serializer (`packages/sheet/parser.ts`):**",
      "   - Inputs starting with `=` are formulas; `parseFormula(formula)` parses the expression (accepting with or without leading `=`) into `Expr`, and `stringifyFormula(expr)` serializes it back to canonical formula text (preserving `$` markers on cell refs and ranges).",
      "   - Literals: numbers (integers & decimals), double-quoted strings with `\"\"` escaped quote, booleans (`TRUE`/`FALSE`, case-insensitive), error literals (`#REF!`, `#DIV/0!`, `#VALUE!`, `#NAME!`, `#CYCLE!`, `#SYNTAX!`).",
      "   - Cell references (`A1`, `$A1`, `A$1`, `$A$1`, multi-letter columns like `AA12`) and rectangular ranges (`A1:B3`, `$A$1:C$4`).",
      "   - Operators & precedence (highest to lowest): parentheses `(...)`; unary `+`/`-`; exponentiation `^` (**right-associative**, e.g. `2^3^2 = 512`); `*`, `/`; `+`, `-`; `&` (string concatenation); comparisons `=`, `<>`, `<`, `<=`, `>`, `>=`.",
      "   - Malformed formulas must evaluate to `cellError(\"#SYNTAX!\")` (never crash `setCell` or `getValue`).",
      "2. **Evaluation Semantics & Built-in Functions (`packages/sheet/engine.ts`):**",
      "   - Empty cell evaluates to `null` (coerced to `0` in arithmetic, `\"\"` in `&`, `false` in boolean context).",
      "   - Division by zero -> `#DIV/0!`; unknown function name -> `#NAME!`; invalid operand types (e.g. `\"abc\" + 1`) -> `#VALUE!`.",
      "   - Case-insensitive functions:",
      "     - `SUM(...)`, `AVG(...)`, `MIN(...)`, `MAX(...)`, `COUNT(...)`: accept any mix of scalars and ranges. Within ranges, ignore non-numeric values (strings, booleans, empty `null`), EXCEPT errors in a range MUST propagate! `COUNT` counts numeric cells/args; `AVG` returns `#DIV/0!` if count is 0; `MIN`/`MAX`/`SUM` return `0` if empty.",
      "     - `IF(cond, thenExpr, elseExpr)`: **short-circuiting**! Do NOT evaluate the untaken branch (so `=IF(TRUE, 1, 1/0)` returns `1`).",
      "     - `IFERROR(expr, fallback)`: if `expr` evaluates to any `CellError`, evaluate and return `fallback`; otherwise return `expr`'s value.",
      "     - `LEN(str)`, `CONCAT(...args)` (converts numbers/booleans/strings to string, skips `null`, propagates errors), `ROUND(num, digits)`.",
      "3. **Dependency DAG, Cycles, & Dirty-Only Recalculation:**",
      "   - Maintain cell dependency edges (including all cells inside referenced ranges).",
      "   - Detect direct (`A1 = =A1`) and indirect (`A1 -> B1 -> C1 -> A1`) cycles: all cells in a cycle AND all cells transitively depending on a cycle evaluate to `#CYCLE!`, without breaking unrelated cells. Breaking the cycle by editing a cell immediately restores valid values across all affected cells.",
      "   - Track formula evaluations via `evalCount` (`getEvalCount()` / `resetEvalCount()`): increment `evalCount` once per formula cell evaluated. Editing a cell must ONLY recalculate affected transitive dependents (never unrelated formulas).",
      "4. **Structural Row/Column Edits (`insertRow`, `deleteRow`, `insertCol`, `deleteCol`, 1-indexed):**",
      "   - Shift all stored cells at/after `atRow` (or `atCol`) by +1 (insert) or -1 (delete, dropping cells on the deleted row/col).",
      "   - Rewrite ALL formula references in all remaining cells (updating `getRaw()` and dependency graph and recalculating values):",
      "     - On `insertRow(atRow)` / `insertCol(atCol)`: shift every referenced coordinate `>= atRow` (or `>= atCol`) by +1, **preserving `$` markers** (so `$A$3` becomes `$A$4` on `insertRow(2)`). Ranges expand naturally when insertion falls on or inside the range.",
      "     - On `deleteRow(atRow)` / `deleteCol(atCol)`: a single cell reference pointing directly to the deleted row/col becomes `#REF!`; coordinates `> atRow` shift by -1. For a range `start:end`, if the entire range lies on the deleted row/col it becomes `#REF!`; if the deleted row/col falls inside or on either boundary of a multi-row/multi-col range, shrink the range appropriately (adjusting start/end coordinates so remaining cells stay covered).",
      "",
      "Add thorough unit tests and verify everything passes with `npm test`.",
    ].join("\n"),
  };
}
