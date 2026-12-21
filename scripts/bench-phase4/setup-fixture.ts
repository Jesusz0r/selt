/**
 * Generates a zero-dependency TypeScript/Node 24 multi-layer fixture repository
 * and 3 hidden `verifyPatch` files for benchmarking Phase 4 orchestration:
 *   - t0_direct_bugfix        (expectedDelegation: 0)
 *   - t1_parallel_modules     (expectedDelegation: 1)
 *   - t2_dag_comments_feature (expectedDelegation: 2)
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-phase4/setup-fixture.ts <dir>
 */

import { execFileSync } from "node:child_process";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export interface FixtureResult {
  readonly fixtureDir: string;
  readonly repoDir: string;
  readonly tasksPath: string;
  readonly baseCommit: string;
}

function writeRel(root: string, relPath: string, content: string): void {
  const full = join(root, relPath);
  mkdirSync(join(full, ".."), { recursive: true });
  writeFileSync(full, content, "utf8");
}

/** Build a unified `git apply`-compatible patch that creates a single new file. */
function makeNewFilePatch(relPath: string, content: string): string {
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

function gitIn(repoDir: string, args: readonly string[]): string {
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

const PACKAGE_JSON = `{
  "name": "selt-bench-phase4-fixture",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const SHARED_TYPES_TS = `export type UserRole = "member" | "admin";

export interface User {
  readonly id: string;
  readonly name: string;
  readonly role: UserRole;
}

export type TaskPriority = 1 | 2 | 3 | 4 | 5;

export interface Task {
  readonly id: string;
  readonly title: string;
  readonly priority: TaskPriority;
  readonly createdAt: number;
}

export interface PageResult<T> {
  readonly items: readonly T[];
  readonly nextCursor: string | null;
}

export interface ApiRequest {
  readonly method: "GET" | "POST" | "DELETE";
  readonly path: string;
  readonly query?: Record<string, string | undefined>;
  readonly headers?: Record<string, string | undefined>;
  readonly body?: unknown;
}

export interface ApiResponse<T = unknown> {
  readonly status: number;
  readonly headers?: Record<string, string>;
  readonly body: T;
}

export interface ApiError {
  readonly error: string;
}
`;

const API_STORE_TS = `import type { PageResult, Task, TaskPriority } from "../shared/types.ts";

export interface ListTasksOptions {
  readonly cursor?: string;
  readonly limit?: number;
  readonly minPriority?: TaskPriority;
}

export class TaskStore {
  private readonly tasks: Task[] = [];
  private nextId = 1;
  private readonly now: () => number;

  constructor(now: () => number = () => Date.now()) {
    this.now = now;
  }

  createTask(title: string, priority: TaskPriority = 3): Task {
    const trimmed = title.trim();
    if (!trimmed) {
      throw new Error("Task title is required");
    }
    const task: Task = {
      id: \`task-\${this.nextId++}\`,
      title: trimmed,
      priority,
      createdAt: this.now(),
    };
    this.tasks.push(task);
    return task;
  }

  getTask(id: string): Task | null {
    return this.tasks.find((t) => t.id === id) ?? null;
  }

  listTasks(opts: ListTasksOptions = {}): PageResult<Task> {
    const limit = Math.max(1, Math.min(100, opts.limit ?? 10));
    const filtered = opts.minPriority !== undefined
      ? this.tasks.filter((t) => t.priority > opts.minPriority!)
      : [...this.tasks];

    let startIndex = 0;
    if (opts.cursor !== undefined && opts.cursor !== "") {
      const idx = filtered.findIndex((t) => t.id === opts.cursor);
      if (idx === -1) {
        startIndex = 0;
      } else {
        // BUG: should start after the cursor item (idx + 1), not repeat it.
        startIndex = idx;
      }
    }

    const slice = filtered.slice(startIndex, startIndex + limit);
    const hasMore = startIndex + limit < filtered.length;
    const nextCursor = hasMore ? (slice[slice.length - 1]?.id ?? null) : null;
    return { items: slice, nextCursor };
  }
}
`;

const API_RATE_LIMITER_TS = `export interface RateLimitDecision {
  readonly allowed: boolean;
  readonly remaining: number;
  readonly retryAfterMs: number;
}

export class SlidingWindowLimiter {
  private readonly maxRequests: number;
  private readonly windowMs: number;
  private readonly now: () => number;
  private readonly hits = new Map<string, number[]>();

  constructor(maxRequests: number, windowMs: number, now: () => number = () => Date.now()) {
    this.maxRequests = maxRequests;
    this.windowMs = windowMs;
    this.now = now;
  }

  check(key: string): RateLimitDecision {
    const ts = this.now();
    const cutoff = ts - this.windowMs;
    const existing = this.hits.get(key) ?? [];
    // BUG: uses >= instead of >, keeping requests that expired exactly at the window boundary.
    const recent = existing.filter((t) => t >= cutoff);

    if (recent.length >= this.maxRequests) {
      this.hits.set(key, recent);
      const oldest = recent[0] ?? ts;
      // BUG: retryAfterMs is negative/wrong when computing remaining time until oldest expires.
      const retryAfterMs = Math.max(0, ts - oldest);
      return {
        allowed: false,
        remaining: 0,
        retryAfterMs,
      };
    }

    recent.push(ts);
    this.hits.set(key, recent);
    // BUG: never prunes stale keys whose entries have all expired.
    return {
      allowed: true,
      remaining: Math.max(0, this.maxRequests - recent.length),
      retryAfterMs: 0,
    };
  }

  trackedKeyCount(): number {
    return this.hits.size;
  }
}
`;

const API_ROUTER_TS = `import type { ApiRequest, ApiResponse, TaskPriority } from "../shared/types.ts";
import { SlidingWindowLimiter } from "./rate-limiter.ts";
import { TaskStore } from "./store.ts";

export type RouterHandler = (req: ApiRequest) => ApiResponse;

function getHeader(req: ApiRequest, name: string): string | undefined {
  const headers = req.headers;
  if (!headers) return undefined;
  const lower = name.toLowerCase();
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === lower) return v;
  }
  return undefined;
}

export function createRouter(store: TaskStore, limiter?: SlidingWindowLimiter): RouterHandler {
  return (req: ApiRequest): ApiResponse => {
    const userId = getHeader(req, "x-user-id")?.trim();
    if (limiter && userId) {
      const decision = limiter.check(userId);
      if (!decision.allowed) {
        return {
          status: 429,
          headers: { "retry-after-ms": String(decision.retryAfterMs) },
          body: { error: "rate_limited", retryAfterMs: decision.retryAfterMs },
        };
      }
    }

    if (req.method === "GET" && req.path === "/tasks") {
      const cursor = req.query?.cursor;
      const limitRaw = req.query?.limit;
      const minPrioRaw = req.query?.minPriority;
      const limit = limitRaw !== undefined ? Number(limitRaw) : undefined;
      const minPriority = minPrioRaw !== undefined ? (Number(minPrioRaw) as TaskPriority) : undefined;
      return {
        status: 200,
        body: store.listTasks({ cursor, limit, minPriority }),
      };
    }

    if (req.method === "POST" && req.path === "/tasks") {
      if (!userId) {
        return { status: 401, body: { error: "unauthorized" } };
      }
      const body = (req.body ?? {}) as { title?: unknown; priority?: unknown };
      if (typeof body.title !== "string" || !body.title.trim()) {
        return { status: 400, body: { error: "invalid_title" } };
      }
      const priority = typeof body.priority === "number" ? (body.priority as TaskPriority) : 3;
      const task = store.createTask(body.title, priority);
      return { status: 201, body: { task } };
    }

    const taskMatch = req.path.match(/^\\/tasks\\/([^/]+)$/);
    if (req.method === "GET" && taskMatch) {
      const task = store.getTask(taskMatch[1]!);
      if (!task) {
        return { status: 404, body: { error: "not_found" } };
      }
      return { status: 200, body: { task } };
    }

    return { status: 404, body: { error: "route_not_found" } };
  };
}
`;

const CLIENT_RETRY_TS = `export interface RetryOptions {
  readonly maxAttempts?: number;
  readonly baseDelayMs?: number;
  readonly maxDelayMs?: number;
  readonly sleep?: (ms: number) => Promise<void>;
}

export interface HttpLikeError {
  readonly status?: number;
  readonly retryAfterMs?: number;
  readonly message?: string;
}

function defaultSleep(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export async function retryWithBackoff<T>(
  fn: () => Promise<T>,
  opts: RetryOptions = {},
): Promise<T> {
  const maxAttempts = Math.max(1, opts.maxAttempts ?? 3);
  const baseDelayMs = Math.max(0, opts.baseDelayMs ?? 10);
  const maxDelayMs = Math.max(baseDelayMs, opts.maxDelayMs ?? 500);
  const sleep = opts.sleep ?? defaultSleep;

  let lastError: unknown;
  for (let attempt = 1; attempt <= maxAttempts; attempt++) {
    try {
      return await fn();
    } catch (err) {
      lastError = err;
      if (attempt >= maxAttempts) break;
      // BUG: retries all errors including non-retryable 400/403/404,
      // ignores retryAfterMs on 429, and never caps delay at maxDelayMs.
      void (err as HttpLikeError);
      void maxDelayMs;
      const delay = baseDelayMs * 2 ** (attempt - 1);
      await sleep(delay);
    }
  }
  throw lastError;
}
`;

const CLIENT_SDK_TS = `import type { ApiRequest, ApiResponse, PageResult, Task, TaskPriority } from "../shared/types.ts";

export type Transport = (req: ApiRequest) => Promise<ApiResponse> | ApiResponse;

export interface ClientAuth {
  readonly userId: string;
  readonly role?: "member" | "admin";
}

export class ApiClient {
  private readonly transport: Transport;
  private readonly auth?: ClientAuth;

  constructor(transport: Transport, auth?: ClientAuth) {
    this.transport = transport;
    this.auth = auth;
  }

  protected authHeaders(): Record<string, string> {
    if (!this.auth) return {};
    return {
      "x-user-id": this.auth.userId,
      ...(this.auth.role ? { "x-user-role": this.auth.role } : {}),
    };
  }

  async listTasks(opts?: { cursor?: string; limit?: number; minPriority?: TaskPriority }): Promise<PageResult<Task>> {
    const res = await this.transport({
      method: "GET",
      path: "/tasks",
      query: {
        ...(opts?.cursor !== undefined ? { cursor: opts.cursor } : {}),
        ...(opts?.limit !== undefined ? { limit: String(opts.limit) } : {}),
        ...(opts?.minPriority !== undefined ? { minPriority: String(opts.minPriority) } : {}),
      },
      headers: this.authHeaders(),
    });
    if (res.status >= 400) {
      throw new Error(\`listTasks failed with status \${res.status}\`);
    }
    return res.body as PageResult<Task>;
  }

  async createTask(title: string, priority: TaskPriority = 3): Promise<Task> {
    const res = await this.transport({
      method: "POST",
      path: "/tasks",
      headers: this.authHeaders(),
      body: { title, priority },
    });
    if (res.status >= 400) {
      throw new Error(\`createTask failed with status \${res.status}\`);
    }
    return (res.body as { task: Task }).task;
  }

  async getTask(id: string): Promise<Task> {
    const res = await this.transport({
      method: "GET",
      path: \`/tasks/\${encodeURIComponent(id)}\`,
      headers: this.authHeaders(),
    });
    if (res.status >= 400) {
      throw new Error(\`getTask failed with status \${res.status}\`);
    }
    return (res.body as { task: Task }).task;
  }
}
`;

const CLIENT_UI_MODEL_TS = `import type { PageResult, Task, TaskPriority } from "../shared/types.ts";

export interface TaskListState {
  readonly items: readonly Task[];
  readonly nextCursor: string | null;
}

export function createTaskListState(): TaskListState {
  return { items: [], nextCursor: null };
}

export function applyTaskPage(state: TaskListState, page: PageResult<Task>): TaskListState {
  const seen = new Set(state.items.map((t) => t.id));
  const merged = [...state.items];
  for (const item of page.items) {
    if (!seen.has(item.id)) {
      seen.add(item.id);
      merged.push(item);
    }
  }
  return { items: merged, nextCursor: page.nextCursor };
}

export function filterVisibleTasks(state: TaskListState, minPriority: TaskPriority): Task[] {
  return state.items.filter((t) => t.priority >= minPriority);
}
`;

const EXISTING_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { TaskStore } from "../packages/api/store.ts";
import { ApiClient } from "../packages/client/sdk.ts";
import { applyTaskPage, createTaskListState, filterVisibleTasks } from "../packages/client/ui-model.ts";

test("task store creates and fetches tasks", () => {
  const store = new TaskStore(() => 1000);
  const t = store.createTask("Write docs", 4);
  assert.equal(t.title, "Write docs");
  assert.equal(store.getTask(t.id)?.priority, 4);
  assert.equal(store.getTask("missing"), null);
});

test("router and sdk round-trip task creation", async () => {
  const store = new TaskStore(() => 2000);
  const router = createRouter(store);
  const client = new ApiClient(router, { userId: "alice", role: "member" });
  const created = await client.createTask("Ship feature", 5);
  const fetched = await client.getTask(created.id);
  assert.equal(fetched.id, created.id);
  const list = await client.listTasks({ limit: 10 });
  assert.equal(list.items.length, 1);
});

test("ui-model merges task pages and filters priority", () => {
  let state = createTaskListState();
  state = applyTaskPage(state, {
    items: [
      { id: "t1", title: "A", priority: 2, createdAt: 1 },
      { id: "t2", title: "B", priority: 4, createdAt: 2 },
    ],
    nextCursor: "t2",
  });
  assert.equal(filterVisibleTasks(state, 3).length, 1);
});
`;

const HIDDEN_T0_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { TaskStore } from "../packages/api/store.ts";

test("listTasks paginates cleanly with cursor without repeating boundary item", () => {
  const store = new TaskStore(() => 1000);
  const created = [
    store.createTask("T1", 1),
    store.createTask("T2", 2),
    store.createTask("T3", 3),
    store.createTask("T4", 4),
    store.createTask("T5", 5),
  ];

  const p1 = store.listTasks({ limit: 2 });
  assert.deepEqual(p1.items.map((t) => t.id), [created[0]!.id, created[1]!.id]);
  assert.equal(p1.nextCursor, created[1]!.id);

  const p2 = store.listTasks({ cursor: p1.nextCursor!, limit: 2 });
  assert.deepEqual(p2.items.map((t) => t.id), [created[2]!.id, created[3]!.id]);
  assert.equal(p2.nextCursor, created[3]!.id);

  const p3 = store.listTasks({ cursor: p2.nextCursor!, limit: 2 });
  assert.deepEqual(p3.items.map((t) => t.id), [created[4]!.id]);
  assert.equal(p3.nextCursor, null);
});

test("listTasks treats minPriority as inclusive", () => {
  const store = new TaskStore(() => 1000);
  store.createTask("Low", 2);
  store.createTask("Mid", 3);
  store.createTask("High", 5);
  const page = store.listTasks({ minPriority: 3 });
  assert.deepEqual(page.items.map((t) => t.title), ["Mid", "High"]);
});

test("listTasks handles unknown cursor safely by returning empty page", () => {
  const store = new TaskStore(() => 1000);
  store.createTask("Only", 3);
  const page = store.listTasks({ cursor: "does-not-exist", limit: 10 });
  assert.deepEqual(page.items, []);
  assert.equal(page.nextCursor, null);
});
`;

const HIDDEN_T1_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { SlidingWindowLimiter } from "../packages/api/rate-limiter.ts";
import { retryWithBackoff } from "../packages/client/retry.ts";

test("SlidingWindowLimiter treats exact window boundary as expired and computes retryAfterMs", () => {
  let now = 1_000;
  const limiter = new SlidingWindowLimiter(2, 100, () => now);
  assert.equal(limiter.check("u1").allowed, true);
  now = 1_040;
  assert.equal(limiter.check("u1").allowed, true);
  now = 1_060;
  const blocked = limiter.check("u1");
  assert.equal(blocked.allowed, false);
  assert.equal(blocked.remaining, 0);
  assert.equal(blocked.retryAfterMs, 40);

  // At exact boundary t=1100, first hit at 1000 has expired.
  now = 1_100;
  const ok = limiter.check("u1");
  assert.equal(ok.allowed, true);
});

test("SlidingWindowLimiter prunes expired keys on subsequent checks", () => {
  let now = 0;
  const limiter = new SlidingWindowLimiter(1, 50, () => now);
  assert.equal(limiter.check("stale-user").allowed, true);
  assert.equal(limiter.trackedKeyCount(), 1);
  now = 100;
  assert.equal(limiter.check("active-user").allowed, true);
  assert.equal(limiter.trackedKeyCount(), 1);
});

test("retryWithBackoff honors 429 retryAfterMs, caps at maxDelayMs, and skips 400/403/404", async () => {
  const delays: number[] = [];
  let calls = 0;
  const out = await retryWithBackoff(
    async () => {
      calls++;
      if (calls === 1) throw { status: 429, retryAfterMs: 75 };
      if (calls === 2) throw { status: 429, retryAfterMs: 999 };
      return "ok";
    },
    { maxAttempts: 4, baseDelayMs: 10, maxDelayMs: 120, sleep: async (ms) => { delays.push(ms); } },
  );
  assert.equal(out, "ok");
  assert.deepEqual(delays, [75, 120]);

  for (const status of [400, 403, 404]) {
    let attempts = 0;
    await assert.rejects(
      retryWithBackoff(
        async () => {
          attempts++;
          throw { status };
        },
        { maxAttempts: 4, baseDelayMs: 5, sleep: async () => {} },
      ),
    );
    assert.equal(attempts, 1, \`status \${status} must not be retried\`);
  }

  let transientAttempts = 0;
  const val = await retryWithBackoff(
    async () => {
      transientAttempts++;
      if (transientAttempts < 3) throw { status: 503 };
      return 42;
    },
    { maxAttempts: 4, baseDelayMs: 10, maxDelayMs: 15, sleep: async () => {} },
  );
  assert.equal(val, 42);
  assert.equal(transientAttempts, 3);
});
`;

const HIDDEN_T2_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { TaskStore } from "../packages/api/store.ts";
import { ApiClient } from "../packages/client/sdk.ts";
import {
  appendCommentPage,
  createCommentPanelState,
  extractMentionedUsers,
  removeCommentFromState,
} from "../packages/client/ui-model.ts";

test("comments API end-to-end with mentions, pagination, auth, and delete rules", async () => {
  let clock = 1000;
  const store = new TaskStore(() => ++clock);
  const router = createRouter(store);

  const alice = new ApiClient(router, { userId: "alice", role: "member" });
  const bob = new ApiClient(router, { userId: "bob", role: "member" });
  const admin = new ApiClient(router, { userId: "root", role: "admin" });

  const task = await alice.createTask("Design review", 4);

  // Unauthenticated POST -> 401
  assert.equal(
    router({ method: "POST", path: \`/tasks/\${task.id}/comments\`, body: { body: "hi" } }).status,
    401,
  );
  // Missing task -> 404
  assert.equal(
    router({
      method: "POST",
      path: "/tasks/nope/comments",
      headers: { "x-user-id": "alice" },
      body: { body: "hi" },
    }).status,
    404,
  );
  // Empty body -> 400
  assert.equal(
    router({
      method: "POST",
      path: \`/tasks/\${task.id}/comments\`,
      headers: { "x-user-id": "alice" },
      body: { body: "   " },
    }).status,
    400,
  );

  // Mention extraction: lowercase, dedup in first-appearance order, ignore email addresses.
  const c1 = await alice.addComment(task.id, "cc @Bob, @alice-1, email a@b.com, ping @bob again");
  assert.equal(c1.taskId, task.id);
  assert.equal(c1.authorId, "alice");
  assert.deepEqual(c1.mentions, ["bob", "alice-1"]);

  const c2 = await bob.addComment(task.id, "Ack @alice");
  const c3 = await alice.addComment(task.id, "Follow-up @CHARLIE_2");

  // Pagination oldest-first
  const p1 = await alice.listComments(task.id, { limit: 2 });
  assert.deepEqual(p1.items.map((c) => c.id), [c1.id, c2.id]);
  assert.equal(p1.nextCursor, c2.id);

  const p2 = await alice.listComments(task.id, { cursor: p1.nextCursor!, limit: 2 });
  assert.deepEqual(p2.items.map((c) => c.id), [c3.id]);
  assert.equal(p2.nextCursor, null);

  // Delete authorization: non-author member gets 403
  assert.equal(
    router({
      method: "DELETE",
      path: \`/tasks/\${task.id}/comments/\${c1.id}\`,
      headers: { "x-user-id": "bob", "x-user-role": "member" },
    }).status,
    403,
  );

  // Author can delete own comment
  const delOwn = await bob.deleteComment(task.id, c2.id);
  assert.deepEqual(delOwn, { deleted: true, id: c2.id });

  // Admin can delete someone else's comment
  const delAdmin = await admin.deleteComment(task.id, c1.id);
  assert.deepEqual(delAdmin, { deleted: true, id: c1.id });

  // Deleting again -> 404
  assert.equal(
    router({
      method: "DELETE",
      path: \`/tasks/\${task.id}/comments/\${c1.id}\`,
      headers: { "x-user-id": "root", "x-user-role": "admin" },
    }).status,
    404,
  );

  // UI model helpers
  let panel = createCommentPanelState();
  panel = appendCommentPage(panel, p1);
  panel = appendCommentPage(panel, p2);
  assert.deepEqual(extractMentionedUsers(panel.items), ["alice", "alice-1", "bob", "charlie_2"]);
  panel = removeCommentFromState(panel, c2.id);
  assert.deepEqual(panel.items.map((c) => c.id), [c1.id, c3.id]);
});
`;

export function setupFixture(targetDir: string): FixtureResult {
  const fixtureDir = resolve(targetDir);
  const repoDir = join(fixtureDir, "repo");
  const patchesDir = join(fixtureDir, "patches");

  rmSync(fixtureDir, { recursive: true, force: true });
  mkdirSync(repoDir, { recursive: true });
  mkdirSync(patchesDir, { recursive: true });

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/shared/types.ts", SHARED_TYPES_TS);
  writeRel(repoDir, "packages/api/store.ts", API_STORE_TS);
  writeRel(repoDir, "packages/api/rate-limiter.ts", API_RATE_LIMITER_TS);
  writeRel(repoDir, "packages/api/router.ts", API_ROUTER_TS);
  writeRel(repoDir, "packages/client/retry.ts", CLIENT_RETRY_TS);
  writeRel(repoDir, "packages/client/sdk.ts", CLIENT_SDK_TS);
  writeRel(repoDir, "packages/client/ui-model.ts", CLIENT_UI_MODEL_TS);
  writeRel(repoDir, "tests/existing.test.ts", EXISTING_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "base fixture"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(patchesDir, "t0.patch", makeNewFilePatch("tests/hidden_t0.test.ts", HIDDEN_T0_TEST_TS));
  writeRel(patchesDir, "t1.patch", makeNewFilePatch("tests/hidden_t1.test.ts", HIDDEN_T1_TEST_TS));
  writeRel(patchesDir, "t2.patch", makeNewFilePatch("tests/hidden_t2.test.ts", HIDDEN_T2_TEST_TS));

  const tasks = [
    {
      id: "t0_direct_bugfix",
      repo: "./repo",
      baseCommit,
      expectedDelegation: 0,
      timeoutS: 240,
      prompt: [
        "Fix two bugs in `TaskStore.listTasks` inside `packages/api/store.ts`:",
        "1. `minPriority` should be inclusive (`>=`), not strictly greater (`>`).",
        "2. When `cursor` matches an existing task id, pagination must start right after that item (no duplicate boundary item). When `cursor` does not match any task in the filtered list, return an empty page (`{ items: [], nextCursor: null }`).",
        "Keep changes minimal and run `npm test` to verify.",
      ].join("\n"),
      verifyPatch: "./patches/t0.patch",
      verify: "npm test",
    },
    {
      id: "t1_parallel_modules",
      repo: "./repo",
      baseCommit,
      expectedDelegation: 1,
      timeoutS: 360,
      prompt: [
        "Fix the bugs in two independent modules and add unit tests covering them:",
        "1. `packages/api/rate-limiter.ts` (`SlidingWindowLimiter`):",
        "   - Treat requests at the exact window boundary (`ts - windowMs`) as expired (use `>` not `>=`).",
        "   - Compute `retryAfterMs` correctly as the remaining milliseconds until the oldest active hit exits the window (`oldest + windowMs - ts`, clamped >= 0).",
        "   - Prune expired keys from the internal map so `trackedKeyCount()` does not retain stale empty keys.",
        "2. `packages/client/retry.ts` (`retryWithBackoff`):",
        "   - Do NOT retry non-retryable client errors (`status` 400, 403, or 404); rethrow immediately.",
        "   - When an error has `status === 429` and a finite non-negative `retryAfterMs`, use that delay.",
        "   - Always cap the computed sleep delay at `maxDelayMs`.",
        "Run `npm test` to verify both modules and existing tests.",
      ].join("\n"),
      verifyPatch: "./patches/t1.patch",
      verify: "npm test",
    },
    {
      id: "t2_dag_comments_feature",
      repo: "./repo",
      baseCommit,
      expectedDelegation: 2,
      timeoutS: 600,
      prompt: [
        "Design and implement **Task Comments & Mentions** end-to-end across this repo.",
        "First write a brief technical design, break the work into dependent subtasks (shared contract + backend first, client SDK & UI model depending on the contract, and integration tests depending on both), run independent work in parallel workers where helpful, share contract decisions cleanly across workers, and verify all tests pass with `npm test`.",
        "",
        "Required contract:",
        "1. Shared types in `packages/shared/types.ts`:",
        "   - `TaskComment`: `{ id: string; taskId: string; authorId: string; body: string; mentions: string[]; createdAt: number }`",
        "   - `CreateCommentInput`: `{ body: string }`",
        "2. Mention extraction rule:",
        "   - Extract `@username` tokens matching `[a-zA-Z0-9_-]+` that are NOT part of an email address (e.g., ignore `a@b.com`).",
        "   - Lowercase each handle and deduplicate preserving first-appearance order.",
        "3. Backend (`packages/api/store.ts` and `packages/api/router.ts`):",
        "   - `POST /tasks/:id/comments`: require `x-user-id` (401 if missing), 404 if task missing, 400 if `body` missing or empty/whitespace, return `201` with `{ comment }`.",
        "   - `GET /tasks/:id/comments?cursor=...&limit=...`: 404 if task missing, return `200` with `PageResult<TaskComment>` ordered oldest-first with cursor pagination (start after cursor; unknown cursor returns empty page).",
        "   - `DELETE /tasks/:id/comments/:commentId`: require `x-user-id` (401 if missing), 404 if task or comment missing, 403 if caller is neither `comment.authorId` nor `x-user-role === \"admin\"`, return `200` with `{ deleted: true, id: commentId }`.",
        "4. Client SDK (`packages/client/sdk.ts`) — forward auth headers on every request and throw on status >= 400:",
        "   - `addComment(taskId: string, body: string): Promise<TaskComment>`",
        "   - `listComments(taskId: string, opts?: { cursor?: string; limit?: number }): Promise<PageResult<TaskComment>>`",
        "   - `deleteComment(taskId: string, commentId: string): Promise<{ deleted: true; id: string }>`",
        "5. UI model helpers (`packages/client/ui-model.ts`):",
        "   - `createCommentPanelState(): { items: readonly TaskComment[]; nextCursor: string | null }`",
        "   - `appendCommentPage(state, page)` (dedupe by `id`, preserve order, update `nextCursor`)",
        "   - `removeCommentFromState(state, commentId)`",
        "   - `extractMentionedUsers(comments): string[]` (unique sorted lowercase usernames across all comments).",
        "6. Integration tests covering the full flow and edge cases. Run `npm test` at the end.",
      ].join("\n"),
      verifyPatch: "./patches/t2.patch",
      verify: "npm test",
    },
  ];

  const tasksPath = join(fixtureDir, "tasks.json");
  writeFileSync(tasksPath, `${JSON.stringify({ tasks }, null, 2)}\n`, "utf8");
  return { fixtureDir, repoDir, tasksPath, baseCommit };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const target = process.argv[2] ?? "/tmp/selt-bench-phase4-fixture";
  const result = setupFixture(target);
  process.stdout.write(`${JSON.stringify(result, null, 2)}\n`);
}
