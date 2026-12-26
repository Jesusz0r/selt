/**
 * Hard Task H4: In-Memory SQL Query Engine
 * (Parser + 3-Valued NULL Logic + INNER/LEFT/RIGHT JOINs & Ambiguity Detection
 *  + GROUP BY / Aggregates / HAVING + Empty-Table Aggregate Semantics
 *  + ORDER BY NULLS FIRST/LAST + CTEs + IN & Scalar Subqueries).
 */

import { join } from "node:path";
import { gitIn, makeNewFilePatch, writeRel } from "../bench-phase4/fixture-helpers.ts";
import type { HardTaskBundle } from "./task-h1-mvcc.ts";

const PACKAGE_JSON = `{
  "name": "hard-bench-h4-sql",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const TYPES_TS = `export type SqlPrimitive = number | string | boolean | null;
export type SqlRow = Record<string, SqlPrimitive>;
export type TableSet = Record<string, readonly SqlRow[]>;

export class SqlSyntaxError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "SqlSyntaxError";
  }
}

export class AmbiguousColumnError extends Error {
  readonly column: string;
  constructor(column: string) {
    super(\`Ambiguous column reference: "\${column}"\`);
    this.name = "AmbiguousColumnError";
    this.column = column;
  }
}

export class SqlRuntimeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "SqlRuntimeError";
  }
}
`;

const EXECUTOR_TS = `import { AmbiguousColumnError, SqlRuntimeError, SqlSyntaxError, type SqlRow, type TableSet } from "./types.ts";

/**
 * Execute a SQL SELECT (with optional WITH CTEs) against an in-memory map of tables.
 */
export function executeSql(_sql: string, _tables: TableSet): SqlRow[] {
  throw new SqlRuntimeError("executeSql not implemented");
}

export { AmbiguousColumnError, SqlRuntimeError, SqlSyntaxError };
`;

const BASELINE_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { AmbiguousColumnError, SqlSyntaxError } from "../packages/query/types.ts";

test("error classes are constructible", () => {
  const err = new AmbiguousColumnError("id");
  assert.equal(err.column, "id");
  assert.ok(new SqlSyntaxError("bad") instanceof Error);
});
`;

const HIDDEN_H4_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { AmbiguousColumnError, executeSql, SqlSyntaxError } from "../packages/query/executor.ts";
import type { TableSet } from "../packages/query/types.ts";

const SAMPLE_TABLES: TableSet = {
  users: [
    { id: 1, name: "Alice", dept_id: 10, score: 90 },
    { id: 2, name: "Bob", dept_id: 10, score: null },
    { id: 3, name: "Cara", dept_id: 20, score: 75 },
    { id: 4, name: "Dan", dept_id: null, score: 85 },
    { id: 5, name: "Eve", dept_id: 30, score: 90 },
  ],
  depts: [
    { id: 10, name: "Eng", budget: 500 },
    { id: 20, name: "Sales", budget: 300 },
    { id: 40, name: "Legal", budget: 200 },
  ],
  orders: [
    { id: 101, user_id: 1, amount: 100, status: "paid" },
    { id: 102, user_id: 1, amount: 250, status: "paid" },
    { id: 103, user_id: 2, amount: 50, status: "refunded" },
    { id: 104, user_id: 3, amount: null, status: "paid" },
    { id: 105, user_id: 3, amount: 200, status: "paid" },
  ],
};

test("3-valued NULL logic: comparisons, AND/OR/NOT truth tables, NOT IN with NULL, COALESCE, NULLIF, LIKE/ILIKE, BETWEEN", () => {
  // NULL = NULL is UNKNOWN (filtered out), IS NULL matches
  const nullEq = executeSql("SELECT name FROM users WHERE score = NULL", SAMPLE_TABLES);
  assert.deepEqual(nullEq, []);

  const isNull = executeSql("SELECT name FROM users WHERE score IS NULL", SAMPLE_TABLES);
  assert.deepEqual(isNull, [{ name: "Bob" }]);

  // TRUE OR UNKNOWN => TRUE (Bob has score=NULL -> score > 80 is UNKNOWN, id=2 is TRUE -> kept!)
  const orTruth = executeSql(
    "SELECT name FROM users WHERE score > 80 OR id = 2 ORDER BY id ASC",
    SAMPLE_TABLES,
  );
  assert.deepEqual(orTruth.map((r) => r.name), ["Alice", "Bob", "Dan", "Eve"]);

  // NOT (UNKNOWN) => UNKNOWN (Bob NOT included in NOT (score = 90)!)
  const notUnknown = executeSql(
    "SELECT name FROM users WHERE NOT (score = 90) ORDER BY id ASC",
    SAMPLE_TABLES,
  );
  assert.deepEqual(notUnknown.map((r) => r.name), ["Cara", "Dan"]);

  // SQL NOT IN with NULL in list MUST yield UNKNOWN -> empty result!
  const notInWithNull = executeSql(
    "SELECT name FROM users WHERE dept_id NOT IN (10, NULL)",
    SAMPLE_TABLES,
  );
  assert.deepEqual(notInWithNull, []);

  // SQL IN with NULL in list still returns TRUE when matching non-null value
  const inWithNull = executeSql(
    "SELECT name FROM users WHERE dept_id IN (10, NULL) ORDER BY id ASC",
    SAMPLE_TABLES,
  );
  assert.deepEqual(inWithNull.map((r) => r.name), ["Alice", "Bob"]);

  // COALESCE, NULLIF, BETWEEN, LIKE, ILIKE
  const funcs = executeSql(
    "SELECT name, COALESCE(score, 0) AS s, NULLIF(score, 90) AS non90 FROM users WHERE name ILIKE 'a%' OR name LIKE '_a_' ORDER BY id",
    SAMPLE_TABLES,
  );
  assert.deepEqual(funcs, [
    { name: "Alice", s: 90, non90: null },
    { name: "Dan", s: 85, non90: 85 },
  ]);

  const between = executeSql(
    "SELECT name FROM users WHERE score BETWEEN 75 AND 85 ORDER BY score DESC",
    SAMPLE_TABLES,
  );
  assert.deepEqual(between, [{ name: "Dan" }, { name: "Cara" }]);
});

test("INNER, LEFT, and RIGHT JOINs with aliases, qualified columns, and AmbiguousColumnError", () => {
  // Unqualified 'id' exists in both users and depts -> MUST throw AmbiguousColumnError!
  assert.throws(
    () => executeSql("SELECT id FROM users u INNER JOIN depts d ON u.dept_id = d.id", SAMPLE_TABLES),
    AmbiguousColumnError,
  );

  // LEFT JOIN keeps unmatched users with NULL dept columns
  const left = executeSql(
    "SELECT u.name AS uname, d.name AS dname FROM users u LEFT JOIN depts d ON u.dept_id = d.id ORDER BY u.id ASC",
    SAMPLE_TABLES,
  );
  assert.deepEqual(left, [
    { uname: "Alice", dname: "Eng" },
    { uname: "Bob", dname: "Eng" },
    { uname: "Cara", dname: "Sales" },
    { uname: "Dan", dname: null },
    { uname: "Eve", dname: null },
  ]);

  // RIGHT JOIN keeps Legal dept with NULL user
  const right = executeSql(
    "SELECT u.name AS uname, d.name AS dname FROM users u RIGHT JOIN depts d ON u.dept_id = d.id ORDER BY d.id ASC, u.id ASC",
    SAMPLE_TABLES,
  );
  assert.deepEqual(right, [
    { uname: "Alice", dname: "Eng" },
    { uname: "Bob", dname: "Eng" },
    { uname: "Cara", dname: "Sales" },
    { uname: null, dname: "Legal" },
  ]);

  // Multi-way chained JOIN
  const multi = executeSql(
    "SELECT u.name AS uname, d.name AS dname, o.amount FROM orders o INNER JOIN users u ON o.user_id = u.id INNER JOIN depts d ON u.dept_id = d.id WHERE o.status = 'paid' AND o.amount IS NOT NULL ORDER BY o.id ASC",
    SAMPLE_TABLES,
  );
  assert.deepEqual(multi, [
    { uname: "Alice", dname: "Eng", amount: 100 },
    { uname: "Alice", dname: "Eng", amount: 250 },
    { uname: "Cara", dname: "Sales", amount: 200 },
  ]);
});

test("GROUP BY, HAVING, COUNT(*)/COUNT(col)/COUNT(DISTINCT col), empty-table aggregates, ORDER BY NULLS FIRST/LAST, DISTINCT, LIMIT/OFFSET", () => {
  const grouped = executeSql(
    "SELECT u.dept_id, COUNT(*) AS cnt, COUNT(u.score) AS scored, COUNT(DISTINCT u.score) AS distinct_scores, SUM(u.score) AS total_score FROM users u GROUP BY u.dept_id HAVING COUNT(*) >= 1 ORDER BY u.dept_id ASC NULLS LAST",
    SAMPLE_TABLES,
  );
  assert.deepEqual(grouped, [
    { dept_id: 10, cnt: 2, scored: 1, distinct_scores: 1, total_score: 90 },
    { dept_id: 20, cnt: 1, scored: 1, distinct_scores: 1, total_score: 75 },
    { dept_id: 30, cnt: 1, scored: 1, distinct_scores: 1, total_score: 90 },
    { dept_id: null, cnt: 1, scored: 1, distinct_scores: 1, total_score: 85 },
  ]);

  // Aggregate-only query on EMPTY result set MUST return 1 row (COUNT=0, SUM/AVG/MIN/MAX=null)!
  const emptyAgg = executeSql(
    "SELECT COUNT(*) AS c, SUM(amount) AS s, AVG(amount) AS a, MIN(amount) AS mn, MAX(amount) AS mx FROM orders WHERE amount > 99999",
    SAMPLE_TABLES,
  );
  assert.deepEqual(emptyAgg, [{ c: 0, s: null, a: null, mn: null, mx: null }]);

  // GROUP BY on EMPTY result set MUST return 0 rows!
  const emptyGrouped = executeSql(
    "SELECT status, COUNT(*) AS c FROM orders WHERE amount > 99999 GROUP BY status",
    SAMPLE_TABLES,
  );
  assert.deepEqual(emptyGrouped, []);

  // ORDER BY NULLS FIRST + DISTINCT + LIMIT/OFFSET
  const distinctScores = executeSql(
    "SELECT DISTINCT score FROM users ORDER BY score DESC NULLS FIRST LIMIT 2 OFFSET 1",
    SAMPLE_TABLES,
  );
  assert.deepEqual(distinctScores, [{ score: 90 }, { score: 85 }]);
});

test("Chained CTEs (WITH ...), IN subqueries, scalar subqueries, and syntax errors", () => {
  const cteResult = executeSql(
    \`
    WITH paid_orders AS (
      SELECT user_id, SUM(amount) AS total_paid
      FROM orders
      WHERE status = 'paid'
      GROUP BY user_id
    ),
    rich_users AS (
      SELECT u.name, p.total_paid
      FROM users u
      INNER JOIN paid_orders p ON u.id = p.user_id
      WHERE p.total_paid >= 200
    )
    SELECT name, total_paid FROM rich_users ORDER BY total_paid DESC
    \`,
    SAMPLE_TABLES,
  );
  assert.deepEqual(cteResult, [
    { name: "Alice", total_paid: 350 },
    { name: "Cara", total_paid: 200 },
  ]);

  // IN subquery + scalar subquery
  const subq = executeSql(
    \`
    SELECT name, score
    FROM users
    WHERE id IN (SELECT user_id FROM orders WHERE status = 'paid')
      AND score >= (SELECT AVG(score) FROM users)
    ORDER BY name ASC
    \`,
    SAMPLE_TABLES,
  );
  // AVG(score) over (90, 75, 85, 90) = 85; paid user_ids = (1, 3); Alice(90) >= 85, Cara(75) < 85
  assert.deepEqual(subq, [{ name: "Alice", score: 90 }]);

  assert.throws(() => executeSql("SELECT FROM WHERE", SAMPLE_TABLES), SqlSyntaxError);
});
`;

export function setupH4Sql(baseDir: string): HardTaskBundle {
  const repoDir = join(baseDir, "repos", "h4_mini_sql_engine");
  const patchPath = join(baseDir, "patches", "h4_mini_sql_engine.patch");

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/query/types.ts", TYPES_TS);
  writeRel(repoDir, "packages/query/executor.ts", EXECUTOR_TS);
  writeRel(repoDir, "tests/basic.test.ts", BASELINE_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "h4 sql baseline"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(baseDir, "patches/h4_mini_sql_engine.patch", makeNewFilePatch("tests/hidden_h4.test.ts", HIDDEN_H4_TEST_TS));

  return {
    id: "h4_mini_sql_engine",
    repo: repoDir,
    baseCommit,
    verifyPatch: patchPath,
    verify: "npm test",
    timeoutS: 540,
    prompt: [
      "Implement a zero-dependency in-memory SQL query engine exported as `executeSql(sql: string, tables: TableSet): SqlRow[]` from `packages/query/executor.ts` (you may add helper modules like `lexer.ts` / `parser.ts` under `packages/query/`).",
      "",
      "Required SQL features & exact semantics:",
      "1. **Query Clauses & Evaluation Order:**",
      "   - `WITH cte1 AS (SELECT ...), cte2 AS (SELECT ...) SELECT [DISTINCT] <items> FROM <table> [[AS] alias] [JOIN ...] [WHERE <expr>] [GROUP BY <exprs>] [HAVING <expr>] [ORDER BY <expr> [ASC|DESC] [NULLS FIRST|NULLS LAST], ...] [LIMIT <n>] [OFFSET <n>]` (case-insensitive keywords; optional trailing semicolon).",
      "   - Output column names: explicit `AS alias` if given, else column leaf name (for `u.name` -> `name`), else expression text. Support `SELECT *` and `SELECT alias.*`.",
      "   - Invalid SQL must throw `SqlSyntaxError`.",
      "2. **JOINs & Column Resolution:**",
      "   - Support chained `INNER JOIN` (or bare `JOIN`), `LEFT [OUTER] JOIN`, and `RIGHT [OUTER] JOIN` with `ON <expr>`.",
      "   - Support qualified `tableOrAlias.col` and unqualified `col`. If an unqualified `col` exists in more than one joined table in scope, throw `AmbiguousColumnError(col)`.",
      "3. **Strict SQL 3-Valued NULL Logic (`TRUE`, `FALSE`, `UNKNOWN`):**",
      "   - Comparisons (`=`, `<>`, `!=`, `<`, `<=`, `>`, `>=`) with `NULL` on either side yield `UNKNOWN` (`null`), NOT `true`/`false`.",
      "   - `AND` / `OR` / `NOT` truth tables: `FALSE AND UNKNOWN => FALSE`, `TRUE OR UNKNOWN => TRUE`, `NOT UNKNOWN => UNKNOWN`.",
      "   - `WHERE` and `HAVING` keep a row/group ONLY when the predicate evaluates to `TRUE` (both `FALSE` and `UNKNOWN` are excluded).",
      "   - `IS NULL`, `IS NOT NULL`, `COALESCE(a, b, ...)`, `NULLIF(a, b)`.",
      "   - `x [NOT] IN (v1, v2, ...)` and `x [NOT] IN (SELECT ...)`: follow SQL 3-valued NULL semantics! Specifically, `1 IN (1, NULL)` is `TRUE`, `1 IN (2, NULL)` is `UNKNOWN`, and `1 NOT IN (2, NULL)` is `UNKNOWN` (NOT `TRUE`!).",
      "   - `x [NOT] BETWEEN a AND b` (inclusive; equivalent to `x >= a AND x <= b` under 3-valued logic).",
      "   - `s [NOT] LIKE pattern` (case-sensitive `%` and `_` wildcards) and `s [NOT] ILIKE pattern` (case-insensitive).",
      "   - Arithmetic `+`, `-`, `*`, `/` (NULL propagates), string literals `'...'` (with `''` escaped quote), numeric & boolean literals.",
      "4. **Aggregates, `GROUP BY`, & `HAVING`:**",
      "   - `COUNT(*)`, `COUNT(expr)` (ignores NULLs), `COUNT(DISTINCT expr)` (ignores NULLs), `SUM(expr)`, `AVG(expr)`, `MIN(expr)`, `MAX(expr)` (all ignore NULLs; return `null` on empty/all-NULL set; `COUNT` returns `0`).",
      "   - When grouping, NULL values for a `GROUP BY` key group together into one NULL group.",
      "   - **Empty-table aggregate rule:** An aggregate query with NO `GROUP BY` over 0 input rows MUST return 1 row (e.g., `COUNT(*) = 0`, `SUM(x) = null`). A query WITH `GROUP BY` over 0 input rows MUST return 0 rows.",
      "5. **CTEs, Subqueries, & `ORDER BY`:**",
      "   - Chained non-recursive CTEs (`cte2` can query `cte1`).",
      "   - `IN (SELECT ...)` and scalar subqueries `(SELECT ...)` returning a single scalar value (or `null` if empty).",
      "   - `ORDER BY` supports `ASC` (default), `DESC`, `NULLS FIRST`, `NULLS LAST` (default: `NULLS LAST` for `ASC`, `NULLS FIRST` for `DESC`, matching PostgreSQL).",
      "",
      "Write thorough tests covering all SQL semantics and verify with `npm test`.",
    ].join("\n"),
  };
}
