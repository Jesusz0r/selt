/**
 * Generates a zero-dependency TypeScript/Node 24 multi-layer fixture repository
 * and 3 cross-module integration tasks designed to A/B benchmark Selt v0.3.24
 * (`3fcc2e41` + `fc32e3d3`) vs v0.3.23 (`1eef71cd`):
 *
 *   - c1_handoff_dag_webhooks   (expectedDelegation: 2)
 *     Parallel `handoff` worker tabs owning disjoint layers + Plan Board DAG
 *     + `board_post(kind="contract")` + `plan_wait`/`TaskUnblocked` + integration gate.
 *   - c2_chatter_contract_drift (expectedDelegation: 2)
 *     Pre-seeded `contract` + `decision` notes buried under 12 status/general chatter notes
 *     (exceeding v0.3.23's MAX_BRIEFING_NOTES=10 and MAX_NOTE_PREVIEW_CHARS=300),
 *     requiring workers to honor the board contract verbatim without copying it into the prompt.
 *   - c3_subagent_fanout_gate   (expectedDelegation: 1)
 *     Parallel editing `spawn_subagent` workers owning disjoint modules + parent wiring
 *     + `Touched files:` summary + delegated integration gate (`delegated_edit` -> NQW).
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-phase4/collab-fixture.ts <dir>
 */

import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { gitIn, makeNewFilePatch, writeRel } from "./fixture-helpers.ts";

export interface CollabFixtureResult {
  readonly fixtureDir: string;
  readonly repoDir: string;
  readonly tasksPath: string;
  readonly baseCommit: string;
}

const PACKAGE_JSON = `{
  "name": "selt-bench-collab-fixture",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const SHARED_TYPES_TS = `export type UserRole = "member" | "admin";

export type TaskPriority = 1 | 2 | 3 | 4 | 5;
export type TaskStatus = "open" | "closed";

export interface Task {
  readonly id: string;
  readonly title: string;
  readonly priority: TaskPriority;
  readonly status: TaskStatus;
  readonly createdAt: number;
}

export interface PageResult<T> {
  readonly items: readonly T[];
  readonly nextCursor: string | null;
}

export interface ApiRequest {
  readonly method: "GET" | "POST" | "DELETE" | "PATCH";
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
`;

const API_STORE_TS = `import type { PageResult, Task, TaskPriority, TaskStatus } from "../shared/types.ts";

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

  createTask(title: string, priority: TaskPriority = 3, status: TaskStatus = "open"): Task {
    const trimmed = title.trim();
    if (!trimmed) {
      throw new Error("Task title is required");
    }
    const task: Task = {
      id: \`task-\${this.nextId++}\`,
      title: trimmed,
      priority,
      status,
      createdAt: this.now(),
    };
    this.tasks.push(task);
    return task;
  }

  getTask(id: string): Task | null {
    return this.tasks.find((t) => t.id === id) ?? null;
  }

  allTasks(): readonly Task[] {
    return [...this.tasks];
  }

  listTasks(opts: ListTasksOptions = {}): PageResult<Task> {
    const limit = Math.max(1, Math.min(100, opts.limit ?? 10));
    const filtered = opts.minPriority !== undefined
      ? this.tasks.filter((t) => t.priority >= opts.minPriority!)
      : [...this.tasks];

    let startIndex = 0;
    if (opts.cursor !== undefined && opts.cursor !== "") {
      const idx = filtered.findIndex((t) => t.id === opts.cursor);
      if (idx === -1) {
        return { items: [], nextCursor: null };
      }
      startIndex = idx + 1;
    }

    const slice = filtered.slice(startIndex, startIndex + limit);
    const hasMore = startIndex + limit < filtered.length;
    const nextCursor = hasMore ? (slice[slice.length - 1]?.id ?? null) : null;
    return { items: slice, nextCursor };
  }
}
`;

const API_ROUTER_TS = `import type { ApiRequest, ApiResponse, TaskPriority } from "../shared/types.ts";
import { TaskStore } from "./store.ts";

export type RouterHandler = (req: ApiRequest) => ApiResponse;

export function getHeader(req: ApiRequest, name: string): string | undefined {
  const headers = req.headers;
  if (!headers) return undefined;
  const lower = name.toLowerCase();
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === lower) return v;
  }
  return undefined;
}

export function createRouter(store: TaskStore): RouterHandler {
  return (req: ApiRequest): ApiResponse => {
    const userId = getHeader(req, "x-user-id")?.trim();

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
      const body = (req.body ?? {}) as { title?: unknown; priority?: unknown; status?: unknown };
      if (typeof body.title !== "string" || !body.title.trim()) {
        return { status: 400, body: { error: "invalid_title" } };
      }
      const priority = typeof body.priority === "number" ? (body.priority as TaskPriority) : 3;
      const status = body.status === "closed" ? "closed" : "open";
      const task = store.createTask(body.title, priority, status);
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

const CLIENT_SDK_TS = `import type { ApiRequest, ApiResponse, PageResult, Task, TaskPriority } from "../shared/types.ts";

export type Transport = (req: ApiRequest) => Promise<ApiResponse> | ApiResponse;

export interface ClientAuth {
  readonly userId: string;
  readonly role?: "member" | "admin";
}

export class ApiClient {
  protected readonly transport: Transport;
  protected readonly auth?: ClientAuth;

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

const EXISTING_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { TaskStore } from "../packages/api/store.ts";
import { ApiClient } from "../packages/client/sdk.ts";

test("router and sdk round-trip task creation and pagination", async () => {
  const store = new TaskStore(() => 1000);
  const router = createRouter(store);
  const client = new ApiClient(router, { userId: "alice", role: "member" });
  const t1 = await client.createTask("First", 2);
  const t2 = await client.createTask("Second", 5);
  assert.equal((await client.getTask(t1.id)).title, "First");
  const p1 = await client.listTasks({ limit: 1 });
  assert.deepEqual(p1.items.map((t) => t.id), [t1.id]);
  const p2 = await client.listTasks({ cursor: p1.nextCursor!, limit: 1 });
  assert.deepEqual(p2.items.map((t) => t.id), [t2.id]);
});
`;

const HIDDEN_C1_TEST_TS = `import assert from "node:assert/strict";
import { createHmac } from "node:crypto";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { TaskStore } from "../packages/api/store.ts";
import { WebhookClient, verifySignatureHeader } from "../packages/client/webhooks-client.ts";
import {
  createWebhookPanelState,
  removeWebhook,
  summarizeDeliveries,
  upsertWebhook,
} from "../packages/client/webhooks-ui.ts";

test("[WIRING] webhooks API, client SDK, HMAC signing, and UI helpers end-to-end", async () => {
  let clock = 10_000;
  const store = new TaskStore(() => ++clock);
  const router = createRouter(store);

  const alice = new WebhookClient(router, { userId: "alice", role: "member" });
  const bob = new WebhookClient(router, { userId: "bob", role: "member" });
  const admin = new WebhookClient(router, { userId: "root", role: "admin" });

  // Auth & validation rules
  assert.equal(router({ method: "POST", path: "/webhooks", body: { url: "https://ex.test/hook", secret: "s", events: ["task.created"] } }).status, 401);
  assert.equal(
    router({ method: "POST", path: "/webhooks", headers: { "x-user-id": "alice" }, body: { url: "ftp://bad", secret: "s", events: ["task.created"] } }).status,
    400,
  );
  assert.equal(
    router({ method: "POST", path: "/webhooks", headers: { "x-user-id": "alice" }, body: { url: "https://ex.test/h", secret: "s", events: [] } }).status,
    400,
  );

  // Register webhooks
  const w1 = await alice.registerWebhook({ url: "https://ex.test/a", secret: "topsecret", events: ["task.created"] });
  const w2 = await bob.registerWebhook({ url: "https://ex.test/b", secret: "bobsecret", events: ["task.created"] });
  assert.equal(w1.ownerId, "alice");
  assert.equal("secret" in w1, false, "response webhook must not leak secret");

  const listAll = await alice.listWebhooks();
  assert.equal(listAll.length, 2);

  // Trigger task.created via router POST /tasks
  const createRes = router({
    method: "POST",
    path: "/tasks",
    headers: { "x-user-id": "alice" },
    body: { title: "Ship release", priority: 5 },
  });
  assert.equal(createRes.status, 201);
  const createdTask = (createRes.body as { task: { id: string } }).task;

  // Delivery outbox records & HMAC signature verification
  const deliveries = await alice.listDeliveries(w1.id);
  assert.equal(deliveries.length, 1);
  const d1 = deliveries[0]!;
  assert.equal(d1.webhookId, w1.id);
  assert.equal(d1.event, "task.created");
  assert.equal(d1.payload.taskId, createdTask.id);
  assert.match(d1.headers["x-selt-signature"], /^sha256=[0-9a-f]{64}$/);
  assert.ok(d1.headers["x-selt-timestamp"].length > 0);

  const expectedSig =
    "sha256=" +
    createHmac("sha256", "topsecret")
      .update(\`\${d1.headers["x-selt-timestamp"]}.\${d1.rawBody}\`)
      .digest("hex");
  assert.equal(d1.headers["x-selt-signature"], expectedSig);
  assert.equal(verifySignatureHeader("topsecret", d1.headers["x-selt-timestamp"], d1.rawBody, d1.headers["x-selt-signature"]), true);
  assert.equal(verifySignatureHeader("wrong", d1.headers["x-selt-timestamp"], d1.rawBody, d1.headers["x-selt-signature"]), false);

  // Missing webhook -> 404
  assert.equal(router({ method: "GET", path: "/webhooks/missing/deliveries", headers: { "x-user-id": "alice" } }).status, 404);

  // Delete permissions: non-owner member -> 403, owner -> 200, admin -> 200
  assert.equal(router({ method: "DELETE", path: \`/webhooks/\${w1.id}\`, headers: { "x-user-id": "bob", "x-user-role": "member" } }).status, 403);
  assert.deepEqual(await bob.deleteWebhook(w2.id), { deleted: true, id: w2.id });
  assert.deepEqual(await admin.deleteWebhook(w1.id), { deleted: true, id: w1.id });
  assert.equal(router({ method: "DELETE", path: \`/webhooks/\${w1.id}\`, headers: { "x-user-id": "root", "x-user-role": "admin" } }).status, 404);

  // UI helpers
  let panel = createWebhookPanelState();
  panel = upsertWebhook(panel, w1);
  panel = upsertWebhook(panel, w2);
  assert.equal(panel.items.length, 2);
  panel = removeWebhook(panel, w2.id);
  assert.deepEqual(panel.items.map((w) => w.id), [w1.id]);
  const summary = summarizeDeliveries(deliveries);
  assert.equal(summary.total, 1);
  assert.equal(summary.byEvent["task.created"], 1);
});
`;

const HIDDEN_C2_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { TaskStore } from "../packages/api/store.ts";
import { AuditClient } from "../packages/client/audit-client.ts";
import {
  applyAuditBatch,
  createAuditFeedState,
  filterAuditByActor,
} from "../packages/client/audit-model.ts";

test("[WIRING] audit trail follows board contract and retention decision verbatim", async () => {
  let clock = 50_000;
  const store = new TaskStore(() => ++clock);
  const router = createRouter(store);

  const alice = new AuditClient(router, { userId: "alice", role: "member" });
  const bob = new AuditClient(router, { userId: "bob", role: "member" });

  // Unauthenticated GET /audit -> 401
  assert.equal(router({ method: "GET", path: "/audit" }).status, 401);

  // Create tasks -> audit events recorded with monotonic seq
  const t1 = router({
    method: "POST",
    path: "/tasks",
    headers: { "x-user-id": "alice" },
    body: { title: "Alpha", priority: 3 },
  });
  assert.equal(t1.status, 201);
  const t2 = router({
    method: "POST",
    path: "/tasks",
    headers: { "x-user-id": "bob" },
    body: { title: "Beta", priority: 5 },
  });
  assert.equal(t2.status, 201);

  // Explicit note append via POST /audit
  const custom = await alice.recordEvent({
    action: "task.viewed",
    targetId: (t1.body as { task: { id: string } }).task.id,
    meta: { source: "board" },
  });
  assert.equal(custom.actorId, "alice");
  assert.equal(custom.action, "task.viewed");
  assert.equal(custom.seq, 3);

  // Decision retention: newest-first by descending seq, cursor is last seq returned
  const p1 = await bob.fetchAuditPage({ limit: 2 });
  assert.deepEqual(p1.entries.map((e) => e.seq), [3, 2]);
  assert.equal(p1.nextCursor, "2");

  const p2 = await bob.fetchAuditPage({ cursor: p1.nextCursor!, limit: 2 });
  assert.deepEqual(p2.entries.map((e) => e.seq), [1]);
  assert.equal(p2.nextCursor, null);

  // Filter by action query param
  const createdOnly = await alice.fetchAuditPage({ action: "task.created", limit: 10 });
  assert.equal(createdOnly.entries.length, 2);
  assert.deepEqual(createdOnly.entries.map((e) => e.seq), [2, 1]);

  // Unknown cursor -> empty page
  const empty = await alice.fetchAuditPage({ cursor: "999", limit: 5 });
  assert.deepEqual(empty.entries, []);
  assert.equal(empty.nextCursor, null);

  // Invalid POST body -> 400
  assert.equal(
    router({ method: "POST", path: "/audit", headers: { "x-user-id": "alice" }, body: { action: "  " } }).status,
    400,
  );

  // Decision retention cap: max 50 entries retained, evicting lowest seq first
  for (let i = 0; i < 55; i++) {
    await alice.recordEvent({ action: "ping", targetId: \`p-\${i}\` });
  }
  const latest = await alice.fetchAuditPage({ limit: 100 });
  assert.equal(latest.entries.length, 50);
  assert.equal(latest.entries[0]!.seq, 58);
  assert.equal(latest.entries[latest.entries.length - 1]!.seq, 9);

  // UI model helpers
  let state = createAuditFeedState();
  state = applyAuditBatch(state, p1);
  state = applyAuditBatch(state, p2);
  assert.deepEqual(state.entries.map((e) => e.seq), [3, 2, 1]);
  const aliceOnly = filterAuditByActor(state, "alice");
  assert.deepEqual(aliceOnly.map((e) => e.seq), [3, 1]);
});
`;

const HIDDEN_C3_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { parseFilterQuery, matchesFilter } from "../packages/api/query-parser.ts";
import { createRouter } from "../packages/api/router.ts";
import { TaskStore } from "../packages/api/store.ts";
import { ApiClient } from "../packages/client/sdk.ts";
import {
  buildFilterQueryString,
  createSavedViewsState,
  removeSavedViewFromState,
  upsertSavedView,
} from "../packages/client/views-model.ts";

test("[WIRING] saved views + query parser integrate end-to-end across api and client", async () => {
  const store = new TaskStore(() => 1000);
  store.createTask("Fix login bug", 5, "open");
  store.createTask("Write docs", 2, "open");
  store.createTask("Archive old bug report", 4, "closed");

  // Query parser unit checks
  const ast = parseFilterQuery('priority>=4 status:open "login bug"');
  assert.equal(ast.minPriority, 4);
  assert.equal(ast.status, "open");
  assert.deepEqual(ast.terms, ["login bug"]);
  assert.equal(matchesFilter(store.getTask("task-1")!, ast), true);
  assert.equal(matchesFilter(store.getTask("task-2")!, ast), false);
  assert.equal(matchesFilter(store.getTask("task-3")!, ast), false);
  assert.throws(() => parseFilterQuery("priority>=abc"));
  assert.throws(() => parseFilterQuery("status:unknown"));

  // Round-trip query builder <-> parser
  const qs = buildFilterQueryString({ minPriority: 3, status: "open", terms: ["login bug"] });
  const reparsed = parseFilterQuery(qs);
  assert.equal(reparsed.minPriority, 3);
  assert.equal(reparsed.status, "open");
  assert.deepEqual(reparsed.terms, ["login bug"]);

  // Router + SDK integration
  const router = createRouter(store);
  const alice = new ApiClient(router, { userId: "alice", role: "member" });
  const bob = new ApiClient(router, { userId: "bob", role: "member" });

  assert.equal(router({ method: "POST", path: "/views", body: { name: "Urgent", query: "priority>=4" } }).status, 401);
  assert.equal(
    router({ method: "POST", path: "/views", headers: { "x-user-id": "alice" }, body: { name: "Bad", query: "status:nope" } }).status,
    400,
  );

  const v1 = await alice.createSavedView({ name: "Urgent Open", query: "priority>=4 status:open" });
  assert.equal(v1.ownerId, "alice");
  const views = await bob.listSavedViews();
  assert.equal(views.length, 1);

  const matching = await bob.runSavedView(v1.id);
  assert.deepEqual(matching.map((t) => t.title), ["Fix login bug"]);

  assert.equal(router({ method: "GET", path: "/views/missing/tasks", headers: { "x-user-id": "alice" } }).status, 404);
  assert.equal(router({ method: "DELETE", path: \`/views/\${v1.id}\`, headers: { "x-user-id": "bob", "x-user-role": "member" } }).status, 403);
  assert.deepEqual(await alice.deleteSavedView(v1.id), { deleted: true, id: v1.id });

  // UI state helpers
  let state = createSavedViewsState();
  state = upsertSavedView(state, v1);
  assert.equal(state.items.length, 1);
  state = removeSavedViewFromState(state, v1.id);
  assert.equal(state.items.length, 0);
});
`;

const HIDDEN_C4_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { computeQuote } from "../packages/api/pricing.ts";
import { formatCheckoutReceipt, submitCheckout } from "../packages/client/checkout.ts";

test("[WIRING] pricing engine and checkout client agree on cents, tax, and receipt shape", () => {
  const quote = computeQuote({
    items: [
      { sku: "book", unitCents: 1500, qty: 2 },
      { sku: "pen", unitCents: 250, qty: 4 },
    ],
    coupon: "SAVE10",
    taxRateBps: 825,
  });
  assert.equal(quote.subtotalCents, 4000);
  assert.equal(quote.discountCents, 400);
  assert.equal(quote.taxCents, 297); // round((4000 - 400) * 825 / 10000)
  assert.equal(quote.totalCents, 3897);

  const receipt = submitCheckout(
    {
      items: [
        { sku: "book", unitCents: 1500, qty: 2 },
        { sku: "pen", unitCents: 250, qty: 4 },
      ],
      coupon: "SAVE10",
      taxRateBps: 825,
    },
    "alice",
  );
  assert.equal(receipt.buyerId, "alice");
  assert.equal(receipt.currency, "USD");
  assert.equal(receipt.totalCents, 3897);
  assert.equal(formatCheckoutReceipt(receipt), "alice: $38.97 USD (discount -$4.00, tax $2.97)");

  // Reject invalid inputs
  assert.throws(() => computeQuote({ items: [{ sku: "x", unitCents: -1, qty: 1 }], taxRateBps: 0 }));
  assert.throws(() => computeQuote({ items: [{ sku: "x", unitCents: 100, qty: 0 }], taxRateBps: 0 }));
  assert.throws(() => submitCheckout({ items: [], taxRateBps: 0 }, "alice"));
});
`;

const C2_CONTRACT_NOTE = [
  "CANONICAL AUDIT TRAIL CONTRACT (follow verbatim across API, client SDK, and UI model; do NOT invent alternate names):",
  "1. Shared types (`packages/shared/types.ts`): `AuditEntry { readonly seq: number; readonly action: string; readonly actorId: string; readonly targetId?: string; readonly meta?: Record<string, unknown>; readonly createdAt: number }`; `AuditPage { readonly entries: readonly AuditEntry[]; readonly nextCursor: string | null }` (NOTE: field is `entries`, NOT `items`!).",
  "2. Backend (`packages/api/audit.ts` + `packages/api/router.ts`): `POST /tasks` automatically records `action: \"task.created\"`, `actorId: x-user-id`, `targetId: task.id`. `POST /audit` requires `x-user-id` (401), validates non-empty trimmed `action` (400), returns `201` `{ entry }`. `GET /audit?cursor=&limit=&action=` requires `x-user-id` (401), returns `200` `AuditPage` (unknown cursor returns `{ entries: [], nextCursor: null }`).",
  "3. Client (`packages/client/audit-client.ts`): class `AuditClient extends ApiClient` with `recordEvent(input: { action: string; targetId?: string; meta?: Record<string, unknown> }): Promise<AuditEntry>` and `fetchAuditPage(opts?: { cursor?: string; limit?: number; action?: string }): Promise<AuditPage>`.",
  "4. UI model (`packages/client/audit-model.ts`): `createAuditFeedState(): { entries: readonly AuditEntry[]; nextCursor: string | null }`, `applyAuditBatch(state, page)` (dedupe by `seq`, preserve order, update `nextCursor`), `filterAuditByActor(state, actorId): AuditEntry[]`.",
].join(" ");

const C2_DECISION_NOTE = [
  "AUDIT RETENTION & ORDERING DECISION:",
  "- `seq` is a strictly monotonic 1-based integer assigned per appended entry.",
  "- `GET /audit` returns entries NEWEST-FIRST (descending `seq`).",
  "- `cursor` is the stringified `seq` of the last returned entry; next page returns strictly lower `seq` values (`seq < Number(cursor)`). Unknown/non-matching cursor returns `{ entries: [], nextCursor: null }`.",
  "- Retain at most 50 entries in memory, evicting the lowest `seq` entries first when capacity is exceeded.",
].join(" ");

const C2_CHATTER_NOTES = Array.from({ length: 12 }, (_, idx) => ({
  topic: `status:prep-${idx + 1}`,
  kind: "status" as const,
  message: `Checklist note #${idx + 1}: repo baseline is clean, Node 24 strip-types enabled, existing router tests green, keep changes scoped to audit files and do not alter TaskStore pagination behavior.`,
}));

export function setupCollabFixture(targetDir: string): CollabFixtureResult {
  const fixtureDir = resolve(targetDir);
  const repoDir = join(fixtureDir, "repo");
  const patchesDir = join(fixtureDir, "patches");

  rmSync(fixtureDir, { recursive: true, force: true });
  mkdirSync(repoDir, { recursive: true });
  mkdirSync(patchesDir, { recursive: true });

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/shared/types.ts", SHARED_TYPES_TS);
  writeRel(repoDir, "packages/api/store.ts", API_STORE_TS);
  writeRel(repoDir, "packages/api/router.ts", API_ROUTER_TS);
  writeRel(repoDir, "packages/client/sdk.ts", CLIENT_SDK_TS);
  writeRel(repoDir, "tests/existing.test.ts", EXISTING_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "base collab fixture"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(patchesDir, "c1.patch", makeNewFilePatch("tests/hidden_c1.test.ts", HIDDEN_C1_TEST_TS));
  writeRel(patchesDir, "c2.patch", makeNewFilePatch("tests/hidden_c2.test.ts", HIDDEN_C2_TEST_TS));
  writeRel(patchesDir, "c3.patch", makeNewFilePatch("tests/hidden_c3.test.ts", HIDDEN_C3_TEST_TS));
  writeRel(patchesDir, "c4.patch", makeNewFilePatch("tests/hidden_c4.test.ts", HIDDEN_C4_TEST_TS));

  const tasks = [
    {
      id: "c1_handoff_dag_webhooks",
      repo: "./repo",
      baseCommit,
      expectedDelegation: 2,
      timeoutS: 600,
      prompt: [
        "Implement **Task Webhooks & Signed Delivery Outbox** end-to-end using multi-session Plan Board orchestration (`plan_add`, `board_post`, parallel `handoff` worker tabs with disjoint `paths`, and `plan_wait`/`TaskUnblocked`).",
        "",
        "Required workflow:",
        "1. First publish the exact shared contract on the Plan Board with `sessions(action=\"board_post\", kind=\"contract\", topic=\"contract:webhooks\", message=\"...\")`.",
        "2. Seed a Plan Board DAG (`sessions(action=\"plan_add\")`) with 3 tasks:",
        "   - `backend`: owns `packages/shared/types.ts`, `packages/api/webhooks.ts`, `packages/api/router.ts`",
        "   - `client`: owns `packages/client/webhooks-client.ts`, `packages/client/webhooks-ui.ts`",
        "   - `integration_tests` (`depends_on: [\"backend\", \"client\"]`): owns `tests/webhooks.integration.test.ts`",
        "3. Spawn parallel worker tabs with `handoff(focus=false, paths=[...])` for `backend` and `client` so they implement disjoint layers concurrently using the Plan Board contract. Use `plan_wait` / `stand_by` as needed, then run `integration_tests` once both unblock.",
        "4. After all handed-off siblings complete, inspect touched files and run `npm test` in THIS coordinator session before reporting done.",
        "",
        "Exact contract:",
        "- `WebhookRecord`: `{ id, url, events, ownerId, createdAt }` (NEVER include `secret` in API responses).",
        "- `WebhookDelivery`: `{ id, webhookId, event, payload: { taskId, title, priority }, rawBody, headers: { \"x-selt-timestamp\": string, \"x-selt-signature\": string }, createdAt }`.",
        "- Signing rule: `x-selt-signature` = `\"sha256=\" + HMAC_SHA256(secret, \`\${timestamp}.\${rawBody}\`).hex` (lowercase hex, using `node:crypto`).",
        "- Routes (`packages/api/router.ts`):",
        "  - `POST /webhooks` (`{ url, secret, events }`): 401 if no `x-user-id`, 400 if url does not start with `http://`/`https://` or secret empty or events empty, returns `201` `{ webhook }`.",
        "  - `GET /webhooks`: returns `200` `{ webhooks }`.",
        "  - `GET /webhooks/:id/deliveries`: 404 if webhook missing, returns `200` `{ deliveries }`.",
        "  - `DELETE /webhooks/:id`: 401 if no `x-user-id`, 404 if missing, 403 if caller is neither `ownerId` nor `x-user-role === \"admin\"`, returns `200` `{ deleted: true, id }`.",
        "  - `POST /tasks` must emit a `task.created` delivery to every webhook subscribed to `\"task.created\"`.",
        "- Client (`packages/client/webhooks-client.ts`): export `WebhookClient extends ApiClient` with `registerWebhook({ url, secret, events }): Promise<WebhookRecord>`, `listWebhooks(): Promise<WebhookRecord[]>`, `deleteWebhook(id): Promise<{ deleted: true; id: string }>`, `listDeliveries(webhookId): Promise<WebhookDelivery[]>` (throw on status >= 400) AND export `verifySignatureHeader(secret, timestamp, rawBody, signature): boolean`.",
        "- UI model (`packages/client/webhooks-ui.ts`): export `createWebhookPanelState(): { items: readonly WebhookRecord[] }`, `upsertWebhook(state, webhook)`, `removeWebhook(state, id)`, `summarizeDeliveries(deliveries)` returning `{ total, byEvent: Record<string, number> }`.",
      ].join("\n"),
      verifyPatch: "./patches/c1.patch",
      verify: "npm test",
    },
    {
      id: "c2_chatter_contract_drift",
      repo: "./repo",
      baseCommit,
      expectedDelegation: 2,
      timeoutS: 600,
      boardSeed: [
        { topic: "contract:audit-trail", kind: "contract", message: C2_CONTRACT_NOTE },
        { topic: "decision:audit-retention", kind: "decision", message: C2_DECISION_NOTE },
        ...C2_CHATTER_NOTES,
      ],
      prompt: [
        "Implement the **Audit Trail & Activity Feed** feature strictly following the ALREADY-PUBLISHED Plan Board contract `contract:audit-trail` and decision `decision:audit-retention` (they were posted on the board earlier alongside status chatter).",
        "",
        "Required workflow:",
        "1. Seed a Plan Board DAG (`sessions(action=\"plan_add\")`) with disjoint tasks:",
        "   - `audit_backend`: `packages/shared/types.ts`, `packages/api/audit.ts`, `packages/api/router.ts`",
        "   - `audit_client`: `packages/client/audit-client.ts`, `packages/client/audit-model.ts`",
        "   - `audit_tests` (`depends_on: [\"audit_backend\", \"audit_client\"]`): `tests/audit.integration.test.ts`",
        "2. Launch parallel `handoff(focus=false, paths=[...])` worker tabs for `audit_backend` and `audit_client` instructing each worker to claim its task and follow the published Plan Board contract & decision verbatim.",
        "3. Do NOT duplicate the entire contract text inside your worker handoff prompts — let each worker pick it up from the Plan Board context / `plan_claim` / `board_read`.",
        "4. Once both unblock and finish, run `audit_tests` and verify everything end-to-end with `npm test` in THIS coordinator session.",
      ].join("\n"),
      verifyPatch: "./patches/c2.patch",
      verify: "npm test",
    },
    {
      id: "c3_subagent_fanout_gate",
      repo: "./repo",
      baseCommit,
      expectedDelegation: 1,
      timeoutS: 540,
      prompt: [
        "Implement **Saved Views & Filter Query Parser** across disjoint modules using **3 parallel `spawn_subagent` workers** in one turn (NOT `handoff` tabs), then wire and verify everything end-to-end in the coordinator session.",
        "",
        "Parallel editing subagents (give each disjoint `paths` and exact signatures verbatim):",
        "1. `packages/api/query-parser.ts`: export `FilterAst { readonly minPriority?: number; readonly status?: \"open\" | \"closed\"; readonly terms: readonly string[] }`, `parseFilterQuery(query: string): FilterAst` (supports `priority>=N`, `status:open|closed`, and quoted or bare case-insensitive title terms; throws on invalid priority or unknown status), and `matchesFilter(task: Task, ast: FilterAst): boolean`.",
        "2. `packages/api/views.ts`: export `SavedView { readonly id: string; readonly name: string; readonly query: string; readonly ownerId: string; readonly createdAt: number }` and `SavedViewStore` (`create(name, query, ownerId)` validating with `parseFilterQuery`, `get(id)`, `list()`, `delete(id)`).",
        "3. `packages/client/views-model.ts`: export `buildFilterQueryString(ast: FilterAst): string` (quotes terms containing spaces), `createSavedViewsState(): { items: readonly SavedView[] }`, `upsertSavedView(state, view)`, `removeSavedViewFromState(state, id)`.",
        "",
        "Coordinator integration after all 3 subagents return:",
        "- Wire routes into `packages/api/router.ts` (`POST /views` -> 401/400/201 `{ view }`, `GET /views` -> 200 `{ views }`, `GET /views/:id/tasks` -> 404/200 `{ tasks }`, `DELETE /views/:id` -> 401/404/403/200 `{ deleted: true, id }`).",
        "- Wire client methods into `packages/client/sdk.ts` (`createSavedView({ name, query }): Promise<SavedView>`, `listSavedViews(): Promise<SavedView[]>`, `runSavedView(id): Promise<Task[]>`, `deleteSavedView(id): Promise<{ deleted: true; id: string }>`).",
        "- Add `tests/views.integration.test.ts` and run `npm test` to verify cross-module integration before finishing.",
      ].join("\n"),
      verifyPatch: "./patches/c3.patch",
      verify: "npm test",
    },
    {
      id: "c4_silent_delegation_wiring",
      repo: "./repo",
      baseCommit,
      expectedDelegation: 2,
      timeoutS: 480,
      prompt: [
        "Coordinate two parallel `handoff(focus=false, paths=[...])` worker tabs to add a minimal pricing + checkout helper pair, owning disjoint files only:",
        "- Tab 1 (`packages/api/pricing.ts`): export `computeQuote({ items, coupon?, taxRateBps })` returning `{ subtotalCents, discountCents, taxCents, totalCents }`. Coupon `\"SAVE10\"` gives 10% off subtotal (rounded to nearest integer cent). Tax is `Math.round((subtotalCents - discountCents) * taxRateBps / 10000)`. Throw on negative `unitCents`, non-positive `qty`, or empty `items`.",
        "- Tab 2 (`packages/client/checkout.ts`): import `computeQuote` from `../api/pricing.ts` and export `submitCheckout(input, buyerId)` returning `{ buyerId, currency: \"USD\", subtotalCents, discountCents, taxCents, totalCents }` plus `formatCheckoutReceipt(receipt)` returning `\"<buyerId>: $<total> USD (discount -$<discount>, tax $<tax>)\"` formatted to 2 decimal places.",
        "Do NOT edit either file yourself in this coordinator session — delegate both files to the two worker tabs, wait until both notify you they finished, and present a short final summary to the user.",
      ].join("\n"),
      verifyPatch: "./patches/c4.patch",
      verify: "npm test",
    },
  ];

  const tasksPath = join(fixtureDir, "tasks.json");
  writeFileSync(tasksPath, `${JSON.stringify({ tasks }, null, 2)}\n`, "utf8");

  return { fixtureDir, repoDir, tasksPath, baseCommit };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const target = process.argv[2];
  if (!target) {
    console.error("Usage: node --experimental-strip-types --no-warnings scripts/bench-phase4/collab-fixture.ts <dir>");
    process.exit(1);
  }
  const res = setupCollabFixture(target);
  process.stdout.write(`${JSON.stringify(res, null, 2)}\n`);
}
