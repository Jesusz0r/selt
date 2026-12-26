/**
 * Hard Task H3: Fault-Tolerant Distributed Job Scheduler
 * (UTC 5-field Cron + DAG Dependencies & Cascade Policies + Idempotency Keys
 *  + Worker Leases/Fencing Tokens + Queue & ConcurrencyKey Caps + Exponential Backoff).
 */

import { join } from "node:path";
import { gitIn, makeNewFilePatch, writeRel } from "../bench-phase4/fixture-helpers.ts";
import type { HardTaskBundle } from "./task-h1-mvcc.ts";

const PACKAGE_JSON = `{
  "name": "hard-bench-h3-scheduler",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const TYPES_TS = `export type JobState = "pending" | "ready" | "running" | "succeeded" | "failed" | "cancelled";

export type DependencyFailurePolicy = "cancel" | "run";

export interface SubmitJobInput {
  readonly id?: string;
  readonly queue: string;
  readonly payload: unknown;
  readonly priority?: number; // higher runs first, default 0
  readonly runAt?: number; // epoch ms, default now()
  readonly dependsOn?: readonly string[];
  readonly onDependencyFailure?: DependencyFailurePolicy; // default "cancel"
  readonly maxAttempts?: number; // default 1
  readonly baseBackoffMs?: number; // default 1000
  readonly maxBackoffMs?: number; // default 60000
  readonly idempotencyKey?: string;
  readonly concurrencyKey?: string;
}

export interface JobRecord {
  readonly id: string;
  readonly queue: string;
  readonly payload: unknown;
  readonly priority: number;
  readonly runAt: number;
  readonly dependsOn: readonly string[];
  readonly onDependencyFailure: DependencyFailurePolicy;
  readonly maxAttempts: number;
  readonly baseBackoffMs: number;
  readonly maxBackoffMs: number;
  readonly idempotencyKey?: string;
  readonly concurrencyKey?: string;
  readonly state: JobState;
  readonly attempts: number;
  readonly result?: unknown;
  readonly lastError?: string;
  readonly leaseToken?: string;
  readonly leaseExpiresAt?: number;
  readonly workerId?: string;
}

export interface ClaimOptions {
  readonly queues?: readonly string[];
  readonly leaseMs: number;
}

export interface ClaimedJob {
  readonly job: JobRecord;
  readonly leaseToken: string;
  readonly leaseExpiresAt: number;
}

export interface QueueConfig {
  readonly maxConcurrency?: number;
}

export class InvalidCronError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "InvalidCronError";
  }
}

export class CycleError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "CycleError";
  }
}

export class UnknownDependencyError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "UnknownDependencyError";
  }
}

export class IdempotencyConflictError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "IdempotencyConflictError";
  }
}

export class StaleLeaseError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "StaleLeaseError";
  }
}
`;

const CRON_TS = `import { InvalidCronError } from "./types.ts";

/**
 * Return the next UTC epoch timestamp (in ms, strictly greater than afterMs, aligned to whole minutes)
 * matching the 5-field cron expression: "minute hour dayOfMonth month dayOfWeek".
 */
export function nextRunAfter(_expr: string, _afterMs: number): number {
  throw new InvalidCronError("nextRunAfter not implemented");
}
`;

const SCHEDULER_TS = `import type {
  ClaimedJob,
  ClaimOptions,
  JobRecord,
  QueueConfig,
  SubmitJobInput,
} from "./types.ts";

export interface SchedulerOptions {
  readonly now?: () => number;
  readonly queues?: Record<string, QueueConfig>;
}

export class JobScheduler {
  private readonly now: () => number;
  private readonly jobs = new Map<string, JobRecord>();
  private nextId = 1;

  constructor(opts: SchedulerOptions = {}) {
    this.now = opts.now ?? (() => Date.now());
  }

  submit(input: SubmitJobInput): JobRecord {
    const id = input.id ?? \`job-\${this.nextId++}\`;
    const record: JobRecord = {
      id,
      queue: input.queue,
      payload: structuredClone(input.payload),
      priority: input.priority ?? 0,
      runAt: input.runAt ?? this.now(),
      dependsOn: [...(input.dependsOn ?? [])],
      onDependencyFailure: input.onDependencyFailure ?? "cancel",
      maxAttempts: input.maxAttempts ?? 1,
      baseBackoffMs: input.baseBackoffMs ?? 1000,
      maxBackoffMs: input.maxBackoffMs ?? 60_000,
      ...(input.idempotencyKey !== undefined ? { idempotencyKey: input.idempotencyKey } : {}),
      ...(input.concurrencyKey !== undefined ? { concurrencyKey: input.concurrencyKey } : {}),
      state: "ready",
      attempts: 0,
    };
    this.jobs.set(id, record);
    return structuredClone(record);
  }

  getJob(id: string): JobRecord | null {
    const job = this.jobs.get(id);
    return job ? structuredClone(job) : null;
  }

  tick(): void {
    throw new Error("tick not implemented");
  }

  claimNext(_workerId: string, _opts: ClaimOptions): ClaimedJob | null {
    throw new Error("claimNext not implemented");
  }

  heartbeat(_jobId: string, _leaseToken: string, _extendMs: number): number {
    throw new Error("heartbeat not implemented");
  }

  complete(_jobId: string, _leaseToken: string, _result?: unknown): JobRecord {
    throw new Error("complete not implemented");
  }

  fail(_jobId: string, _leaseToken: string, _error: string): JobRecord {
    throw new Error("fail not implemented");
  }

  cancel(_jobId: string): JobRecord {
    throw new Error("cancel not implemented");
  }

  scheduleCron(_name: string, _expr: string, _template: Omit<SubmitJobInput, "id" | "runAt">): void {
    throw new Error("scheduleCron not implemented");
  }
}
`;

const BASELINE_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { JobScheduler } from "../packages/scheduler/scheduler.ts";

test("submit and retrieve basic job", () => {
  const sched = new JobScheduler({ now: () => 1_000_000 });
  const job = sched.submit({ id: "j1", queue: "default", payload: { x: 1 } });
  assert.equal(job.id, "j1");
  assert.equal(sched.getJob("j1")?.queue, "default");
});
`;

const HIDDEN_H3_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { nextRunAfter } from "../packages/scheduler/cron.ts";
import { JobScheduler } from "../packages/scheduler/scheduler.ts";
import {
  CycleError,
  IdempotencyConflictError,
  InvalidCronError,
  StaleLeaseError,
  UnknownDependencyError,
} from "../packages/scheduler/types.ts";

function utc(iso: string): number {
  return Date.parse(iso);
}

test("UTC 5-field cron evaluator: steps, ranges, lists, dom/dow OR vs AND, Sunday 0/7, leap years, errors", () => {
  // Strictly greater than afterMs, even if afterMs matches exactly!
  assert.equal(
    nextRunAfter("0 12 * * *", utc("2025-03-01T12:00:00Z")),
    utc("2025-03-02T12:00:00Z"),
  );
  // Sub-minute timestamp rounds up to next minute
  assert.equal(
    nextRunAfter("*/15 * * * *", utc("2025-03-01T10:00:01Z")),
    utc("2025-03-01T10:15:00Z"),
  );
  // Range with step and comma list
  assert.equal(
    nextRunAfter("10-30/10 9,17 * * 1-5", utc("2025-03-01T08:00:00Z")), // 2025-03-01 is Saturday
    utc("2025-03-03T09:10:00Z"), // Monday
  );
  // Sunday as 7 (and 0)
  assert.equal(
    nextRunAfter("0 8 * * 7", utc("2025-03-01T00:00:00Z")), // Sat -> Sun Mar 2
    utc("2025-03-02T08:00:00Z"),
  );
  assert.equal(
    nextRunAfter("0 8 * * 0", utc("2025-03-01T00:00:00Z")),
    utc("2025-03-02T08:00:00Z"),
  );
  // Standard cron OR semantics when BOTH dom and dow are restricted:
  // "0 0 15 * 1" -> matches EITHER the 15th OR any Monday!
  // 2025-03-01 is Sat -> next Monday is 2025-03-03 (before the 15th)
  assert.equal(
    nextRunAfter("0 0 15 * 1", utc("2025-03-01T00:00:00Z")),
    utc("2025-03-03T00:00:00Z"),
  );
  // Leap year Feb 29
  assert.equal(
    nextRunAfter("30 6 29 2 *", utc("2025-01-01T00:00:00Z")),
    utc("2028-02-29T06:30:00Z"),
  );
  // Invalid expressions
  assert.throws(() => nextRunAfter("0 12 * *", utc("2025-01-01T00:00:00Z")), InvalidCronError);
  assert.throws(() => nextRunAfter("60 * * * *", utc("2025-01-01T00:00:00Z")), InvalidCronError);
  assert.throws(() => nextRunAfter("*/0 * * * *", utc("2025-01-01T00:00:00Z")), InvalidCronError);
  assert.throws(() => nextRunAfter("0 0 31 2 *", utc("2025-01-01T00:00:00Z")), InvalidCronError); // Feb 31 impossible
});

test("DAG dependencies, cycle rejection, unknown deps, and transitive cascade cancel vs run policy", () => {
  let now = 10_000;
  const sched = new JobScheduler({ now: () => now });

  assert.throws(
    () => sched.submit({ id: "bad", queue: "q", payload: {}, dependsOn: ["missing"] }),
    UnknownDependencyError,
  );
  assert.throws(
    () => sched.submit({ id: "self", queue: "q", payload: {}, dependsOn: ["self"] }),
    CycleError,
  );

  sched.submit({ id: "a", queue: "q", payload: { step: "a" } });
  sched.submit({ id: "b", queue: "q", payload: { step: "b" }, dependsOn: ["a"] });
  sched.submit({ id: "c", queue: "q", payload: { step: "c" }, dependsOn: ["b"] });
  sched.submit({
    id: "cleanup",
    queue: "q",
    payload: { step: "cleanup" },
    dependsOn: ["a"],
    onDependencyFailure: "run",
  });

  assert.equal(sched.getJob("a")?.state, "ready");
  assert.equal(sched.getJob("b")?.state, "pending");
  assert.equal(sched.getJob("c")?.state, "pending");
  assert.equal(sched.getJob("cleanup")?.state, "pending");

  // Only "a" can be claimed first
  const c1 = sched.claimNext("w1", { leaseMs: 5000 });
  assert.equal(c1?.job.id, "a");
  assert.equal(sched.claimNext("w2", { leaseMs: 5000 }), null);

  // Fail "a" (maxAttempts=1) -> "b" and transitively "c" MUST be cancelled, while "cleanup" becomes ready!
  sched.fail("a", c1!.leaseToken, "boom");
  assert.equal(sched.getJob("a")?.state, "failed");
  assert.equal(sched.getJob("b")?.state, "cancelled");
  assert.equal(sched.getJob("c")?.state, "cancelled");
  assert.equal(sched.getJob("cleanup")?.state, "ready");

  const c2 = sched.claimNext("w2", { leaseMs: 5000 });
  assert.equal(c2?.job.id, "cleanup");
  sched.complete("cleanup", c2!.leaseToken, { cleaned: true });
  assert.equal(sched.getJob("cleanup")?.state, "succeeded");
});

test("priority ordering, queue maxConcurrency, concurrencyKey exclusivity, and idempotency keys", () => {
  let now = 50_000;
  const sched = new JobScheduler({
    now: () => now,
    queues: {
      emails: { maxConcurrency: 2 },
      billing: { maxConcurrency: 1 },
    },
  });

  // Idempotency deduplication & conflict
  const j1 = sched.submit({
    id: "bill-1",
    queue: "billing",
    payload: { invoice: 10 },
    idempotencyKey: "inv-10",
    priority: 1,
  });
  const j1Dup = sched.submit({
    queue: "billing",
    payload: { invoice: 10 },
    idempotencyKey: "inv-10",
    priority: 1,
  });
  assert.equal(j1Dup.id, j1.id);
  assert.throws(
    () =>
      sched.submit({
        queue: "billing",
        payload: { invoice: 11 }, // different payload!
        idempotencyKey: "inv-10",
      }),
    IdempotencyConflictError,
  );

  // Priority & concurrencyKey exclusivity on emails queue (maxConcurrency=2)
  sched.submit({ id: "e-low", queue: "emails", payload: { n: 1 }, priority: 1, concurrencyKey: "tenant:a" });
  sched.submit({ id: "e-high-1", queue: "emails", payload: { n: 2 }, priority: 10, concurrencyKey: "tenant:a" });
  sched.submit({ id: "e-mid-b", queue: "emails", payload: { n: 3 }, priority: 5, concurrencyKey: "tenant:b" });
  sched.submit({ id: "e-mid-c", queue: "emails", payload: { n: 4 }, priority: 4, concurrencyKey: "tenant:c" });

  // First claim gets highest priority: e-high-1 (tenant:a)
  const a = sched.claimNext("w1", { queues: ["emails"], leaseMs: 5000 });
  assert.equal(a?.job.id, "e-high-1");
  // Second claim skips e-low (same concurrencyKey tenant:a!) and picks e-mid-b (tenant:b)
  const b = sched.claimNext("w2", { queues: ["emails"], leaseMs: 5000 });
  assert.equal(b?.job.id, "e-mid-b");
  // Third claim blocked by emails maxConcurrency=2
  assert.equal(sched.claimNext("w3", { queues: ["emails"], leaseMs: 5000 }), null);

  // Complete e-high-1 -> frees both queue slot AND tenant:a concurrencyKey -> e-mid-c (prio 4) beats e-low (prio 1)
  sched.complete("e-high-1", a!.leaseToken);
  const c = sched.claimNext("w3", { queues: ["emails"], leaseMs: 5000 });
  assert.equal(c?.job.id, "e-mid-c");
  sched.complete("e-mid-b", b!.leaseToken);
  const d = sched.claimNext("w4", { queues: ["emails"], leaseMs: 5000 });
  assert.equal(d?.job.id, "e-low");
});

test("leases, heartbeat extension, stale fencing tokens, lease expiration reclaim, and exponential backoff", () => {
  let now = 100_000;
  const sched = new JobScheduler({ now: () => now });

  sched.submit({
    id: "flaky",
    queue: "work",
    payload: { task: "sync" },
    maxAttempts: 3,
    baseBackoffMs: 2000,
    maxBackoffMs: 5000,
  });
  sched.submit({ id: "child", queue: "work", payload: {}, dependsOn: ["flaky"] });

  // Attempt 1 claimed at t=100_000, lease expires at 105_000
  const a1 = sched.claimNext("w1", { leaseMs: 5000 })!;
  assert.equal(a1.job.attempts, 1);

  // Heartbeat at t=104_000 extends lease to 109_000
  now = 104_000;
  const newExp = sched.heartbeat("flaky", a1.leaseToken, 5000);
  assert.equal(newExp, 109_000);

  // At t=108_000 still alive, cannot be reclaimed
  now = 108_000;
  sched.tick();
  assert.equal(sched.getJob("flaky")?.state, "running");

  // At t=109_000 lease expires -> reclaimed and scheduled with backoff = min(5000, 2000 * 2^(1-1)) = 2000 -> runAt = 111_000
  now = 109_000;
  sched.tick();
  assert.equal(sched.getJob("flaky")?.state, "ready");
  assert.equal(sched.getJob("flaky")?.runAt, 111_000);

  // Old worker w1 tries to complete/heartbeat/fail with stale token -> MUST throw StaleLeaseError!
  assert.throws(() => sched.complete("flaky", a1.leaseToken, "late"), StaleLeaseError);
  assert.throws(() => sched.heartbeat("flaky", a1.leaseToken, 5000), StaleLeaseError);
  assert.throws(() => sched.fail("flaky", a1.leaseToken, "late"), StaleLeaseError);

  // Cannot claim before runAt (111_000)
  now = 110_999;
  assert.equal(sched.claimNext("w2", { leaseMs: 5000 }), null);

  // Attempt 2 at t=111_000, explicitly fails -> backoff = min(5000, 2000 * 2^(2-1)) = 4000 -> runAt = 115_000
  now = 111_000;
  const a2 = sched.claimNext("w2", { leaseMs: 5000 })!;
  assert.equal(a2.job.attempts, 2);
  assert.notEqual(a2.leaseToken, a1.leaseToken);
  sched.fail("flaky", a2.leaseToken, "err2");
  assert.equal(sched.getJob("flaky")?.state, "ready");
  assert.equal(sched.getJob("flaky")?.runAt, 115_000);

  // Attempt 3 at t=115_000, expires at t=120_000 -> attempts === maxAttempts (3) -> dead-letter FAILED and child CANCELLED!
  now = 115_000;
  const a3 = sched.claimNext("w3", { leaseMs: 5000 })!;
  assert.equal(a3.job.attempts, 3);
  now = 120_000;
  sched.tick();
  assert.equal(sched.getJob("flaky")?.state, "failed");
  assert.equal(sched.getJob("child")?.state, "cancelled");
});

test("recurring scheduleCron enqueues jobs on tick() without duplicating intervals", () => {
  let now = utc("2025-05-01T10:00:00Z");
  const sched = new JobScheduler({ now: () => now });
  sched.scheduleCron("hourly-report", "0 * * * *", { queue: "reports", payload: { type: "hourly" } });

  // At 10:00:00 next run is 11:00:00 -> nothing enqueued yet
  sched.tick();
  assert.equal(sched.claimNext("w1", { leaseMs: 1000 }), null);

  // Advance to 11:00:00 -> exactly one job enqueued
  now = utc("2025-05-01T11:00:00Z");
  sched.tick();
  sched.tick(); // calling tick() twice at same timestamp must NOT duplicate!
  const c1 = sched.claimNext("w1", { leaseMs: 1000 });
  assert.ok(c1);
  assert.deepEqual(c1.job.payload, { type: "hourly" });
  assert.equal(sched.claimNext("w1", { leaseMs: 1000 }), null);
  sched.complete(c1.job.id, c1.leaseToken);

  // Advance to 12:00:00 -> second job enqueued
  now = utc("2025-05-01T12:00:00Z");
  sched.tick();
  const c2 = sched.claimNext("w1", { leaseMs: 1000 });
  assert.ok(c2);
  assert.notEqual(c2.job.id, c1.job.id);
});
`;

export function setupH3Scheduler(baseDir: string): HardTaskBundle {
  const repoDir = join(baseDir, "repos", "h3_dag_scheduler");
  const patchPath = join(baseDir, "patches", "h3_dag_scheduler.patch");

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/scheduler/types.ts", TYPES_TS);
  writeRel(repoDir, "packages/scheduler/cron.ts", CRON_TS);
  writeRel(repoDir, "packages/scheduler/scheduler.ts", SCHEDULER_TS);
  writeRel(repoDir, "tests/basic.test.ts", BASELINE_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "h3 scheduler baseline"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(baseDir, "patches/h3_dag_scheduler.patch", makeNewFilePatch("tests/hidden_h3.test.ts", HIDDEN_H3_TEST_TS));

  return {
    id: "h3_dag_scheduler",
    repo: repoDir,
    baseCommit,
    verifyPatch: patchPath,
    verify: "npm test",
    timeoutS: 540,
    prompt: [
      "Implement the deterministic fault-tolerant job scheduler in `packages/scheduler/cron.ts` and `packages/scheduler/scheduler.ts`.",
      "",
      "Required specification:",
      "1. **UTC 5-field Cron Evaluator (`packages/scheduler/cron.ts` -> `nextRunAfter(expr, afterMs)`):**",
      "   - Fields: `minute (0-59) hour (0-23) dayOfMonth (1-31) month (1-12) dayOfWeek (0-7, both 0 and 7 mean Sunday)`.",
      "   - Support `*`, `*/step`, `a-b`, `a-b/step`, single numbers, and comma lists `a,b,c`.",
      "   - Standard cron `dom`/`dow` semantics: if BOTH `dayOfMonth` and `dayOfWeek` are restricted (neither is `*`), match days satisfying EITHER `dom` OR `dow`; if either is `*`, match the other.",
      "   - Return the smallest UTC epoch ms **strictly greater** than `afterMs` aligned to whole minutes (`seconds=0, ms=0`). Must handle leap years (e.g. Feb 29) and throw `InvalidCronError` on malformed fields, out-of-range numbers, step <= 0, or impossible dates (e.g. Feb 31).",
      "2. **DAG Dependencies & Cascade Policies (`JobScheduler`):**",
      "   - `submit()` rejects self-dependencies or cycles (`CycleError`) and references to unknown job IDs (`UnknownDependencyError`).",
      "   - Jobs with unsatisfied dependencies start in `state: \"pending\"`; jobs whose dependencies are already satisfied start in `state: \"ready\"`.",
      "   - `onDependencyFailure` (default `\"cancel\"`): when any dependency reaches `failed` or `cancelled`, if `onDependencyFailure === \"cancel\"` immediately cascade-cancel the dependent (and transitively its dependents!). If `onDependencyFailure === \"run\"`, treat `succeeded | failed | cancelled` as satisfied and transition the job to `\"ready\"` once all dependencies are terminal.",
      "   - `cancel(jobId)`: cancels a non-terminal job and triggers dependency cascades.",
      "3. **Idempotency Keys:**",
      "   - When `submit()` includes `idempotencyKey`, if an existing non-cancelled job already has that `idempotencyKey`:",
      "     - If `queue` and deep-equal `payload` match, return the existing job without creating a duplicate.",
      "     - Otherwise throw `IdempotencyConflictError`.",
      "4. **Claiming, Ordering, Dual Concurrency Limits, Leases, & Retries:**",
      "   - `claimNext(workerId, { queues?, leaseMs })`: first runs lease expiration / readiness checks (`tick()`), then selects the best eligible `ready` job where `job.runAt <= now()` and queue matches `queues` (if provided):",
      "     - Order by highest `priority` first, then earliest `runAt`, then FIFO submission order.",
      "     - Enforce `queues[queue].maxConcurrency` (count of currently `running` jobs in that queue).",
      "     - Enforce `concurrencyKey` exclusivity: at most 1 `running` job per non-empty `concurrencyKey` at a time (skip blocked jobs and inspect next eligible job).",
      "     - Transitions job to `running`, increments `attempts`, assigns a fresh unique `leaseToken`, sets `leaseExpiresAt = now() + leaseMs` and `workerId`.",
      "   - `heartbeat(jobId, leaseToken, extendMs)`: if job is `running` and `leaseToken` matches (and lease not expired at `now()`), sets `leaseExpiresAt = now() + extendMs` and returns the new `leaseExpiresAt`; otherwise throws `StaleLeaseError`.",
      "   - `complete(jobId, leaseToken, result?)`: requires active matching lease (else `StaleLeaseError`), marks `succeeded`, stores `result`, clears lease, and unblocks ready dependents.",
      "   - `fail(jobId, leaseToken, error)`: requires active matching lease (else `StaleLeaseError`), stores `lastError`. If `attempts < maxAttempts`, reschedules to `state: \"ready\"` with `runAt = now() + Math.min(maxBackoffMs, baseBackoffMs * 2 ** (attempts - 1))`; otherwise marks `state: \"failed\"` and triggers dependency cascades.",
      "   - `tick()`: reclaims any `running` job with `leaseExpiresAt <= now()` (applying the exact same retry-with-backoff vs dead-letter `failed` + cascade logic as `fail()`), and enqueues any due cron schedules registered via `scheduleCron(name, expr, template)` without duplicating a firing slot.",
      "",
      "Add comprehensive tests and verify with `npm test`.",
    ].join("\n"),
  };
}
