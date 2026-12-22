/**
 * Headless A/B benchmark comparing Selt v0.3.24 WITHOUT `read_files` (`selt-base`)
 * against Selt WITH `read_files` restored (`selt`) on read-heavy multi-file tasks:
 *   - r1_multi_file_bug_hunt   (4 subtle bugs planted across 4 un-named files among 10 modules)
 *   - r2_cross_module_refactor (change shared Money contract across 8 consuming modules)
 *   - r3_convention_feature    (add discounts module + router wiring matching repo conventions)
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-phase4/read-files-ab.ts \
 *     --selt-bin /tmp/selt-read-files-target/release/selt-agent \
 *     --selt-base-bin /Applications/Selt.app/Contents/MacOS/selt-agent \
 *     --provider opencode-go --model deepseek-v4.1-flash --effort medium \
 *     --runs 2 --out /tmp/selt-bench-read-files-deepseek
 */

import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import {
  formatMarkdownReport,
  parseTasksFile,
  runBenchmark,
  type AgentName,
  type BenchOptions,
  type TaskRunResult,
} from "../bench-compare.ts";
import { gitIn, makeNewFilePatch, writeRel } from "./fixture-helpers.ts";

const PACKAGE_JSON = `{
  "name": "selt-bench-read-files-fixture",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const SHARED_TYPES_TS = `export type UserRole = "member" | "admin";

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
  readonly body: T;
}

export type OrderStatus = "draft" | "paid" | "shipped" | "cancelled";
`;

const SHARED_MONEY_TS = `export type CurrencyCode = "USD" | "EUR";

export interface Money {
  readonly cents: number;
  readonly currency: CurrencyCode;
}

export function money(cents: number, currency: CurrencyCode = "USD"): Money {
  if (!Number.isInteger(cents)) {
    throw new Error("Money cents must be an integer");
  }
  return { cents, currency };
}

export function addMoney(a: Money, b: Money): Money {
  if (a.currency !== b.currency) {
    throw new Error(\`Currency mismatch: \${a.currency} vs \${b.currency}\`);
  }
  return money(a.cents + b.cents, a.currency);
}

export function formatMoney(m: Money): string {
  const sign = m.cents < 0 ? "-" : "";
  const abs = Math.abs(m.cents);
  return \`\${sign}\${m.currency} \${(abs / 100).toFixed(2)}\`;
}
`;

const BILLING_TAX_TS = `import { money, type Money } from "../shared/money.ts";

export interface TaxRule {
  readonly region: string;
  readonly rateBps: number;
}

export function calculateTax(subtotal: Money, rule: TaxRule): Money {
  if (rule.rateBps < 0 || rule.rateBps > 5000) {
    throw new Error("Invalid tax rate");
  }
  // BUG: truncates via Math.floor instead of rounding to nearest integer cent.
  const taxCents = Math.floor((subtotal.cents * rule.rateBps) / 10_000);
  return money(taxCents, subtotal.currency);
}
`;

const BILLING_INVOICE_TS = `import { addMoney, formatMoney, money, type Money } from "../shared/money.ts";
import { calculateTax, type TaxRule } from "./tax.ts";

export interface InvoiceLine {
  readonly sku: string;
  readonly unitPrice: Money;
  readonly qty: number;
}

export interface Invoice {
  readonly id: string;
  readonly subtotal: Money;
  readonly tax: Money;
  readonly total: Money;
  readonly formattedTotal: string;
}

export function buildInvoice(id: string, lines: readonly InvoiceLine[], taxRule: TaxRule): Invoice {
  if (lines.length === 0) {
    throw new Error("Invoice requires at least one line");
  }
  const cur = lines[0]!.unitPrice.currency;
  let subtotal = money(0, cur);
  for (const line of lines) {
    if (line.qty <= 0) throw new Error("Line qty must be positive");
    subtotal = addMoney(subtotal, money(line.unitPrice.cents * line.qty, line.unitPrice.currency));
  }
  const tax = calculateTax(subtotal, taxRule);
  const total = addMoney(subtotal, tax);
  return {
    id,
    subtotal,
    tax,
    total,
    formattedTotal: formatMoney(total),
  };
}
`;

const ORDERS_PRICING_TS = `import { addMoney, money, type CurrencyCode, type Money } from "../shared/money.ts";

export interface CartItem {
  readonly sku: string;
  readonly unitPrice: Money;
  readonly qty: number;
}

export function priceCart(items: readonly CartItem[], currency: CurrencyCode = "USD"): Money {
  let acc = money(0, currency);
  for (const item of items) {
    if (item.qty <= 0) throw new Error("Cart qty must be positive");
    acc = addMoney(acc, money(item.unitPrice.cents * item.qty, item.unitPrice.currency));
  }
  return acc;
}
`;

const ORDERS_LIFECYCLE_TS = `import type { OrderStatus } from "../shared/types.ts";

const TRANSITIONS: Record<OrderStatus, readonly OrderStatus[]> = {
  draft: ["paid", "cancelled"],
  paid: ["shipped", "cancelled"],
  // BUG: allows cancelling an already shipped order (should be terminal []).
  shipped: ["cancelled"],
  cancelled: [],
};

export function canTransition(from: OrderStatus, to: OrderStatus): boolean {
  return TRANSITIONS[from].includes(to);
}

export function assertTransition(from: OrderStatus, to: OrderStatus): OrderStatus {
  if (!canTransition(from, to)) {
    throw new Error(\`Invalid transition: \${from} -> \${to}\`);
  }
  return to;
}
`;

const ORDERS_SUMMARY_TS = `import { formatMoney, type Money } from "../shared/money.ts";
import type { OrderStatus } from "../shared/types.ts";

export interface OrderRecord {
  readonly id: string;
  readonly ownerId: string;
  readonly status: OrderStatus;
  readonly total: Money;
  readonly createdAt: number;
}

export function formatOrderSummary(order: OrderRecord): string {
  return \`\${order.id} [\${order.status}] \${formatMoney(order.total)}\`;
}
`;

const INVENTORY_STOCK_TS = `export interface Reservation {
  readonly id: string;
  readonly sku: string;
  readonly qty: number;
  readonly expiresAt: number;
}

export class StockLedger {
  private readonly stock = new Map<string, number>();
  private readonly reservations = new Map<string, Reservation>();
  private nextId = 1;
  private readonly now: () => number;

  constructor(now: () => number = () => Date.now()) {
    this.now = now;
  }

  setStock(sku: string, qty: number): void {
    this.stock.set(sku, Math.max(0, qty));
  }

  private pruneExpired(): void {
    const ts = this.now();
    for (const [id, r] of this.reservations.entries()) {
      // BUG: uses > instead of >= so a reservation expiring exactly at ts stays held.
      if (ts > r.expiresAt) {
        this.reservations.delete(id);
      }
    }
  }

  available(sku: string): number {
    this.pruneExpired();
    const total = this.stock.get(sku) ?? 0;
    let held = 0;
    for (const r of this.reservations.values()) {
      if (r.sku === sku) held += r.qty;
    }
    return total - held;
  }

  reserve(sku: string, qty: number, ttlMs: number): Reservation {
    if (qty <= 0) throw new Error("qty must be positive");
    if (this.available(sku) < qty) throw new Error("insufficient_stock");
    const res: Reservation = {
      id: \`res-\${this.nextId++}\`,
      sku,
      qty,
      expiresAt: this.now() + ttlMs,
    };
    this.reservations.set(res.id, res);
    return res;
  }
}
`;

const INVENTORY_VALUATION_TS = `import { addMoney, money, type CurrencyCode, type Money } from "../shared/money.ts";

export interface StockValuationItem {
  readonly sku: string;
  readonly qty: number;
  readonly unitCost: Money;
}

export function totalInventoryValue(
  items: readonly StockValuationItem[],
  currency: CurrencyCode = "USD",
): Money {
  let acc = money(0, currency);
  for (const item of items) {
    acc = addMoney(acc, money(item.unitCost.cents * item.qty, item.unitCost.currency));
  }
  return acc;
}
`;

const NOTIFICATIONS_DISPATCH_TS = `export type NoticeChannel = "email" | "sms" | "push";

export interface Notice {
  readonly id: string;
  readonly recipient: string;
  readonly channel: NoticeChannel;
  readonly priority: 1 | 2 | 3;
  readonly message: string;
}

export function planDispatchBatch(notices: readonly Notice[]): Notice[] {
  const seen = new Set<string>();
  const deduped: Notice[] = [];
  for (const n of notices) {
    const key = \`\${n.recipient}:\${n.channel}:\${n.message}\`;
    if (!seen.has(key)) {
      seen.add(key);
      deduped.push(n);
    }
  }
  // BUG: sorts ascending (lowest priority first) instead of descending (highest priority 3 first).
  return deduped.sort((a, b) => a.priority - b.priority);
}
`;

const NOTIFICATIONS_TEMPLATES_TS = `import { formatMoney, type Money } from "../shared/money.ts";

export function renderReceiptNotice(orderId: string, total: Money): string {
  return \`Order \${orderId} confirmed for \${formatMoney(total)}\`;
}
`;

const API_ROUTER_TS = `import { buildInvoice } from "../billing/invoice.ts";
import { money } from "../shared/money.ts";
import { formatOrderSummary, type OrderRecord } from "../orders/summary.ts";
import type { ApiRequest, ApiResponse, PageResult } from "../shared/types.ts";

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

export function paginate<T extends { readonly id: string }>(
  items: readonly T[],
  cursor?: string,
  limit = 10,
): PageResult<T> {
  const bounded = Math.max(1, Math.min(100, limit));
  let start = 0;
  if (cursor) {
    const idx = items.findIndex((i) => i.id === cursor);
    if (idx === -1) return { items: [], nextCursor: null };
    start = idx + 1;
  }
  const slice = items.slice(start, start + bounded);
  const nextCursor = start + bounded < items.length ? (slice[slice.length - 1]?.id ?? null) : null;
  return { items: slice, nextCursor };
}

export function createRouter(orders: readonly OrderRecord[] = []): RouterHandler {
  return (req: ApiRequest): ApiResponse => {
    const userId = getHeader(req, "x-user-id")?.trim();

    if (req.method === "GET" && req.path === "/orders") {
      if (!userId) return { status: 401, body: { error: "unauthorized" } };
      const page = paginate(orders, req.query?.cursor, req.query?.limit ? Number(req.query.limit) : undefined);
      return {
        status: 200,
        body: {
          items: page.items.map((o) => ({ ...o, summary: formatOrderSummary(o) })),
          nextCursor: page.nextCursor,
        },
      };
    }

    if (req.method === "POST" && req.path === "/invoices/preview") {
      if (!userId) return { status: 401, body: { error: "unauthorized" } };
      const body = (req.body ?? {}) as { sku?: string; cents?: number; qty?: number; rateBps?: number };
      if (!body.sku || typeof body.cents !== "number" || typeof body.qty !== "number") {
        return { status: 400, body: { error: "invalid_invoice" } };
      }
      const inv = buildInvoice(
        "preview",
        [{ sku: body.sku, unitPrice: money(body.cents, "USD"), qty: body.qty }],
        { region: "US", rateBps: body.rateBps ?? 825 },
      );
      return { status: 200, body: { invoice: inv } };
    }

    return { status: 404, body: { error: "route_not_found" } };
  };
}
`;

const EXISTING_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { buildInvoice } from "../packages/billing/invoice.ts";
import { totalInventoryValue } from "../packages/inventory/valuation.ts";
import { renderReceiptNotice } from "../packages/notifications/templates.ts";
import { priceCart } from "../packages/orders/pricing.ts";
import { money } from "../packages/shared/money.ts";

test("baseline invoice, cart, inventory, template, and router work", () => {
  const cartTotal = priceCart([{ sku: "book", unitPrice: money(1000, "USD"), qty: 2 }]);
  assert.equal(cartTotal.cents, 2000);
  const inv = buildInvoice("i-1", [{ sku: "book", unitPrice: money(1000, "USD"), qty: 2 }], {
    region: "US",
    rateBps: 1000,
  });
  assert.equal(inv.total.cents, 2200);
  assert.equal(inv.formattedTotal, "USD 22.00");
  assert.equal(totalInventoryValue([{ sku: "book", qty: 3, unitCost: money(500, "USD") }]).cents, 1500);
  assert.equal(renderReceiptNotice("ord-1", inv.total), "Order ord-1 confirmed for USD 22.00");

  const router = createRouter([
    { id: "ord-1", ownerId: "alice", status: "paid", total: inv.total, createdAt: 100 },
  ]);
  const res = router({ method: "GET", path: "/orders", headers: { "x-user-id": "alice" } });
  assert.equal(res.status, 200);
});
`;

const HIDDEN_R1_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { calculateTax } from "../packages/billing/tax.ts";
import { StockLedger } from "../packages/inventory/stock.ts";
import { planDispatchBatch } from "../packages/notifications/dispatch.ts";
import { canTransition } from "../packages/orders/lifecycle.ts";
import { money } from "../packages/shared/money.ts";

test("all 4 subtle cross-module bugs are fixed", () => {
  // 1. Tax rounding (155 * 825 / 10000 = 12.7875 -> 13, not 12)
  assert.equal(calculateTax(money(155, "USD"), { region: "US", rateBps: 825 }).cents, 13);

  // 2. Reservation exact expiry boundary
  let now = 1_000;
  const ledger = new StockLedger(() => now);
  ledger.setStock("sku-1", 5);
  ledger.reserve("sku-1", 3, 500);
  assert.equal(ledger.available("sku-1"), 2);
  now = 1_500;
  assert.equal(ledger.available("sku-1"), 5);

  // 3. Shipped orders cannot be cancelled
  assert.equal(canTransition("shipped", "cancelled"), false);
  assert.equal(canTransition("paid", "cancelled"), true);

  // 4. Priority descending (3 -> 2 -> 1) preserving dedupe
  const ordered = planDispatchBatch([
    { id: "a", recipient: "u1", channel: "email", priority: 1, message: "low" },
    { id: "b", recipient: "u1", channel: "email", priority: 3, message: "high" },
    { id: "c", recipient: "u1", channel: "email", priority: 3, message: "high" },
    { id: "d", recipient: "u1", channel: "sms", priority: 2, message: "mid" },
  ]);
  assert.deepEqual(ordered.map((n) => n.id), ["b", "d", "a"]);
});
`;

const HIDDEN_R2_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { buildInvoice } from "../packages/billing/invoice.ts";
import { totalInventoryValue } from "../packages/inventory/valuation.ts";
import { renderReceiptNotice } from "../packages/notifications/templates.ts";
import { priceCart } from "../packages/orders/pricing.ts";
import { formatOrderSummary } from "../packages/orders/summary.ts";
import { addMoney, formatMoney, money } from "../packages/shared/money.ts";

test("Money contract migrated to amountCents across all modules", () => {
  const m1 = money(1250, "USD");
  assert.equal(m1.amountCents, 1250);
  assert.equal("cents" in m1, false);
  const sum = addMoney(m1, money(250, "USD"));
  assert.equal(sum.amountCents, 1500);
  assert.equal(formatMoney(sum), "USD 15.00");

  assert.equal(priceCart([{ sku: "a", unitPrice: money(400, "USD"), qty: 3 }]).amountCents, 1200);
  const inv = buildInvoice("i1", [{ sku: "a", unitPrice: money(1000, "USD"), qty: 1 }], {
    region: "US",
    rateBps: 800,
  });
  assert.equal(inv.total.amountCents, 1080);
  assert.equal(totalInventoryValue([{ sku: "a", qty: 2, unitCost: money(550, "USD") }]).amountCents, 1100);
  assert.equal(renderReceiptNotice("o1", inv.total), "Order o1 confirmed for USD 10.80");
  assert.equal(
    formatOrderSummary({ id: "o1", ownerId: "alice", status: "paid", total: inv.total, createdAt: 1 }),
    "o1 [paid] USD 10.80",
  );

  const router = createRouter();
  const res = router({
    method: "POST",
    path: "/invoices/preview",
    headers: { "x-user-id": "alice" },
    body: { sku: "a", amountCents: 1000, qty: 2, rateBps: 500 },
  });
  assert.equal(res.status, 200);
  assert.equal((res.body as { invoice: { total: { amountCents: number } } }).invoice.total.amountCents, 2100);
});
`;

const HIDDEN_R3_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { createRouter } from "../packages/api/router.ts";
import { applyDiscount } from "../packages/discounts/evaluator.ts";
import { DiscountStore } from "../packages/discounts/store.ts";
import { money } from "../packages/shared/money.ts";

test("discounts module and router endpoints follow repository conventions", () => {
  let clock = 100;
  const store = new DiscountStore(() => ++clock);
  const router = createRouter([], store);

  assert.equal(router({ method: "POST", path: "/discounts", body: { code: "SAVE10", percentOff: 10 } }).status, 401);
  assert.equal(
    router({ method: "POST", path: "/discounts", headers: { "x-user-id": "alice", "x-user-role": "member" }, body: { code: "SAVE10", percentOff: 10 } }).status,
    403,
  );
  assert.equal(
    router({ method: "POST", path: "/discounts", headers: { "x-user-id": "root", "x-user-role": "admin" }, body: { code: "BAD", percentOff: 150 } }).status,
    400,
  );

  const c1 = router({
    method: "POST",
    path: "/discounts",
    headers: { "x-user-id": "root", "x-user-role": "admin" },
    body: { code: "save10", percentOff: 10 },
  });
  assert.equal(c1.status, 201);
  const d1 = (c1.body as { discount: { id: string; code: string; percentOff: number; createdAt: number } }).discount;
  assert.equal(d1.code, "SAVE10");
  assert.equal(d1.createdAt, 101);

  const list = router({ method: "GET", path: "/discounts", headers: { "x-user-id": "alice" }, query: { limit: "10" } });
  assert.equal(list.status, 200);
  assert.equal((list.body as { items: unknown[] }).items.length, 1);

  const applied = applyDiscount(money(1055, "USD"), d1);
  assert.equal(applied.cents, 949);
});
`;

function setupReadFilesFixture(targetDir: string) {
  const fixtureDir = resolve(targetDir);
  const repoDir = join(fixtureDir, "repo");
  const patchesDir = join(fixtureDir, "patches");

  rmSync(fixtureDir, { recursive: true, force: true });
  mkdirSync(repoDir, { recursive: true });
  mkdirSync(patchesDir, { recursive: true });

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/shared/types.ts", SHARED_TYPES_TS);
  writeRel(repoDir, "packages/shared/money.ts", SHARED_MONEY_TS);
  writeRel(repoDir, "packages/billing/tax.ts", BILLING_TAX_TS);
  writeRel(repoDir, "packages/billing/invoice.ts", BILLING_INVOICE_TS);
  writeRel(repoDir, "packages/orders/pricing.ts", ORDERS_PRICING_TS);
  writeRel(repoDir, "packages/orders/lifecycle.ts", ORDERS_LIFECYCLE_TS);
  writeRel(repoDir, "packages/orders/summary.ts", ORDERS_SUMMARY_TS);
  writeRel(repoDir, "packages/inventory/stock.ts", INVENTORY_STOCK_TS);
  writeRel(repoDir, "packages/inventory/valuation.ts", INVENTORY_VALUATION_TS);
  writeRel(repoDir, "packages/notifications/dispatch.ts", NOTIFICATIONS_DISPATCH_TS);
  writeRel(repoDir, "packages/notifications/templates.ts", NOTIFICATIONS_TEMPLATES_TS);
  writeRel(repoDir, "packages/api/router.ts", API_ROUTER_TS);
  writeRel(repoDir, "tests/existing.test.ts", EXISTING_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "base read-files fixture"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(patchesDir, "r1.patch", makeNewFilePatch("tests/hidden_r1.test.ts", HIDDEN_R1_TEST_TS));
  writeRel(patchesDir, "r2.patch", makeNewFilePatch("tests/hidden_r2.test.ts", HIDDEN_R2_TEST_TS));
  writeRel(patchesDir, "r3.patch", makeNewFilePatch("tests/hidden_r3.test.ts", HIDDEN_R3_TEST_TS));

  const tasks = [
    {
      id: "r1_multi_file_bug_hunt",
      repo: "./repo",
      baseCommit,
      timeoutS: 300,
      prompt: [
        "Inspect this codebase and fix 4 user-reported bugs (I don't know which files own them — read the modules first to locate every bug):",
        "1. Tax calculation truncates fractional cents instead of rounding to the nearest integer cent.",
        "2. Inventory reservations remain held at the exact millisecond they expire (`now === expiresAt`).",
        "3. Shipped orders can still transition to `cancelled`, even though shipped should be terminal.",
        "4. Notification dispatch returns deduplicated notices ordered lowest priority first instead of highest priority (`3`) first.",
        "Fix all 4 bugs cleanly, keep changes minimal, and run `npm test` to verify.",
      ].join("\n"),
      verifyPatch: "./patches/r1.patch",
      verify: "npm test",
    },
    {
      id: "r2_cross_module_refactor",
      repo: "./repo",
      baseCommit,
      timeoutS: 300,
      prompt: [
        "Rename the `cents` property on `Money` in `packages/shared/money.ts` to `amountCents`, and update every consuming module across `packages/` (including `POST /invoices/preview` request body field `amountCents` in `packages/api/router.ts`) and `tests/existing.test.ts` consistently.",
        "Do NOT leave a backwards-compat `cents` alias on `Money`.",
        "Run `npm test` to verify everything passes.",
      ].join("\n"),
      verifyPatch: "./patches/r2.patch",
      verify: "npm test",
    },
    {
      id: "r3_convention_feature",
      repo: "./repo",
      baseCommit,
      timeoutS: 360,
      prompt: [
        "Read the repository modules to match existing conventions (injected `now` clock, `{ error }` bodies, `x-user-id` / `x-user-role` auth, `paginate`, and status codes), then implement a **Discounts** module and wire it into the router:",
        "- `packages/discounts/store.ts`: export `DiscountRecord { id, code, percentOff, createdAt }` and `DiscountStore` with optional `now` clock (`create(code, percentOff)` normalizing `code` to trimmed uppercase and validating `1 <= percentOff <= 90`, `list()`, `getByCode(code)`).",
        "- `packages/discounts/evaluator.ts`: export `applyDiscount(amount: Money, discount: DiscountRecord): Money` subtracting `Math.round(amount.cents * discount.percentOff / 100)`.",
        "- `packages/api/router.ts`: extend `createRouter(orders = [], discounts = new DiscountStore())` with:",
        "  - `POST /discounts`: 401 if no `x-user-id`, 403 if `x-user-role !== \"admin\"`, 400 if invalid code/percentOff, 201 `{ discount }`.",
        "  - `GET /discounts`: 401 if no `x-user-id`, 200 `PageResult<DiscountRecord>` via `paginate`.",
        "Add tests and run `npm test` to verify.",
      ].join("\n"),
      verifyPatch: "./patches/r3.patch",
      verify: "npm test",
    },
  ];

  const tasksPath = join(fixtureDir, "tasks.json");
  writeFileSync(tasksPath, `${JSON.stringify({ tasks }, null, 2)}\n`, "utf8");

  // Self-verify baseline passes and all 3 hidden patches fail at baseCommit.
  const cleanEnv = { ...process.env };
  delete cleanEnv.NODE_TEST_CONTEXT;
  execFileSync("npm", ["test"], { cwd: repoDir, env: cleanEnv, stdio: "pipe" });
  for (const task of tasks) {
    const ws = mkdtempSync(join(tmpdir(), `selt-rf-check-${task.id}-`));
    try {
      const archive = execFileSync("git", ["-C", repoDir, "archive", "--format=tar", baseCommit]);
      execFileSync("tar", ["-xf", "-", "-C", ws], { input: archive, stdio: ["pipe", "pipe", "pipe"] });
      execFileSync("git", ["-C", ws, "-c", "commit.gpgsign=false", "init", "-q"], { stdio: "pipe" });
      execFileSync("git", ["-C", ws, "apply", resolve(fixtureDir, task.verifyPatch)], { stdio: "pipe" });
      let failed = false;
      try {
        execFileSync("npm", ["test"], { cwd: ws, env: cleanEnv, stdio: "pipe" });
      } catch {
        failed = true;
      }
      if (!failed) {
        throw new Error(`Fixture self-check failed: ${task.id} hidden patch unexpectedly passed on baseCommit`);
      }
    } finally {
      rmSync(ws, { recursive: true, force: true });
    }
  }

  return { fixtureDir, repoDir, tasksPath, baseCommit };
}

interface ReadPatternStats {
  taskId: string;
  run: number;
  agent: AgentName;
  verified: boolean;
  durationS: number;
  turns: number;
  outputTokens: number | null;
  costUsd: number | null;
  readFilesCalls: number;
  readFilesErrors: number;
  readFileCalls: number;
  totalFilesRead: number;
  readTurns: number;
  avgFilesPerReadTurn: number;
}

function collectReadPattern(outDir: string, run: TaskRunResult): ReadPatternStats {
  const sessionFile = join(
    outDir,
    "runs",
    run.taskId,
    `${run.agent}-r${run.run}`,
    "session",
    "current",
    "session.jsonl",
  );
  let readFilesCalls = 0;
  let readFilesErrors = 0;
  let readFileCalls = 0;
  let totalFilesRead = 0;
  let readTurns = 0;
  if (existsSync(sessionFile)) {
    const records: Array<{ type?: string; message?: { role?: string; content?: unknown } }> = [];
    const erroredToolIds = new Set<string>();
    for (const line of readFileSync(sessionFile, "utf8").split(/\r?\n/)) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      try {
        const rec = JSON.parse(trimmed) as { type?: string; message?: { role?: string; content?: unknown } };
        records.push(rec);
        if (rec.type === "message" && rec.message?.role === "user" && Array.isArray(rec.message.content)) {
          for (const block of rec.message.content as Array<{ type?: string; tool_use_id?: string; is_error?: boolean }>) {
            if (block?.type === "tool_result" && block.is_error === true && typeof block.tool_use_id === "string") {
              erroredToolIds.add(block.tool_use_id);
            }
          }
        }
      } catch {
        continue;
      }
    }
    for (const rec of records) {
      if (rec.type !== "message" || rec.message?.role !== "assistant" || !Array.isArray(rec.message.content)) {
        continue;
      }
      let filesThisTurn = 0;
      for (const block of rec.message.content as Array<{
        type?: string;
        id?: string;
        name?: string;
        input?: { paths?: unknown };
      }>) {
        if (block?.type !== "tool_use") continue;
        const failed = typeof block.id === "string" && erroredToolIds.has(block.id);
        if (block.name === "read_files") {
          readFilesCalls += 1;
          if (failed) {
            readFilesErrors += 1;
          } else {
            const n = Array.isArray(block.input?.paths) ? block.input.paths.length : 0;
            filesThisTurn += n;
          }
        } else if (block.name === "read_file") {
          readFileCalls += 1;
          if (!failed) filesThisTurn += 1;
        }
      }
      if (filesThisTurn > 0) {
        readTurns += 1;
        totalFilesRead += filesThisTurn;
      }
    }
  }
  return {
    taskId: run.taskId,
    run: run.run,
    agent: run.agent,
    verified: run.verified,
    durationS: Math.round((run.durationMs / 1000) * 100) / 100,
    turns: run.metrics.turns,
    outputTokens: run.metrics.output,
    costUsd: run.metrics.costUsd,
    readFilesCalls,
    readFilesErrors,
    readFileCalls,
    totalFilesRead,
    readTurns,
    avgFilesPerReadTurn: readTurns > 0 ? Math.round((totalFilesRead / readTurns) * 100) / 100 : 0,
  };
}

function formatReadPatternTable(stats: readonly ReadPatternStats[]): string {
  const lines = [
    "",
    "## Read-Pattern Breakdown",
    "",
    "| Task | Run | Agent | Pass | s | Turns | Output | Cost USD | `read_files` (err) | `read_file` | Files Read | Read Turns | Avg Files/Turn |",
    "| --- | ---: | --- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
  ];
  for (const s of stats) {
    lines.push(
      `| ${s.taskId} | ${s.run} | ${s.agent} | ${s.verified ? "PASS" : "FAIL"} | ${s.durationS.toFixed(2)} | ${s.turns} | ${s.outputTokens ?? "n/a"} | ${s.costUsd === null ? "n/a" : `$${s.costUsd.toFixed(4)}`} | ${s.readFilesCalls} (${s.readFilesErrors}) | ${s.readFileCalls} | ${s.totalFilesRead} | ${s.readTurns} | ${s.avgFilesPerReadTurn.toFixed(2)} |`,
    );
  }
  lines.push("");
  return lines.join("\n");
}

async function main(): Promise<void> {
  const argv = process.argv.slice(2);
  let outDir = "/tmp/selt-bench-read-files";
  let agents: AgentName[] = ["selt-base", "selt"];
  let seltBin = "/tmp/selt-read-files-target/release/selt-agent";
  let seltBaseBin = "/Applications/Selt.app/Contents/MacOS/selt-agent";
  let provider = "opencode-go";
  let model = "deepseek-v4.1-flash";
  let effort: string | undefined = "medium";
  let runs = 2;

  const take = (i: number, flag: string): string => {
    const val = argv[i + 1];
    if (!val || val.startsWith("--")) throw new Error(`${flag} requires a value`);
    return val;
  };
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--out") outDir = resolve(take(i++, arg));
    else if (arg === "--agents") {
      agents = take(i++, arg)
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean) as AgentName[];
    } else if (arg === "--selt-bin") seltBin = resolve(take(i++, arg));
    else if (arg === "--selt-base-bin") seltBaseBin = resolve(take(i++, arg));
    else if (arg === "--provider") provider = take(i++, arg);
    else if (arg === "--model") model = take(i++, arg);
    else if (arg === "--effort") effort = take(i++, arg);
    else if (arg === "--no-effort") effort = undefined;
    else if (arg === "--runs") runs = Number.parseInt(take(i++, arg), 10);
    else throw new Error(`unknown option '${arg}'`);
  }

  const fixture = setupReadFilesFixture(join(outDir, "fixture"));
  const tasks = parseTasksFile(fixture.tasksPath);
  const options: BenchOptions = {
    agents,
    runs,
    outDir,
    provider,
    model,
    effort,
    seltMode: "headless",
    seltBin,
    seltBaseBin,
    judge: false,
  };

  process.stdout.write(
    `read_files A/B benchmark: selt-base=${seltBaseBin} vs selt=${seltBin} model=${provider}/${model}${effort ? ` (${effort})` : ""} runs=${runs}\n`,
  );
  const { summary, runs: results } = await runBenchmark(tasks, options);
  const patterns = results.map((r) => collectReadPattern(outDir, r));
  writeFileSync(join(outDir, "read-patterns.json"), JSON.stringify(patterns, null, 2), "utf8");
  const report = `${formatMarkdownReport(summary, results)}${formatReadPatternTable(patterns)}`;
  writeFileSync(join(outDir, "summary.md"), report, "utf8");
  process.stdout.write(`\n${report}\n`);
}

void main().catch((err) => {
  console.error(`read-files-ab: ${err instanceof Error ? err.message : String(err)}`);
  process.exit(1);
});
