/**
 * Hard Task H1: Symptom-driven multi-file debugging in an MVCC transactional store
 * with secondary indexes, savepoints, and WAL crash recovery.
 */

import { join } from "node:path";
import { gitIn, makeNewFilePatch, writeRel } from "../bench-phase4/fixture-helpers.ts";

export interface HardTaskBundle {
  readonly id: string;
  readonly repo: string;
  readonly baseCommit: string;
  readonly prompt: string;
  readonly verifyPatch: string;
  readonly verify: string;
  readonly timeoutS: number;
}

const PACKAGE_JSON = `{
  "name": "hard-bench-h1-mvcc",
  "private": true,
  "type": "module",
  "scripts": {
    "test": "node --experimental-strip-types --no-warnings --test tests/*.test.ts"
  }
}
`;

const TYPES_TS = `export type RecordValue = Record<string, unknown>;

export interface VersionedEntry {
  readonly version: number;
  readonly value: RecordValue | null; // null = tombstone (deleted)
}

export interface ScanOptions {
  readonly start?: string;
  readonly end?: string;
  readonly limit?: number;
}

export interface ScanItem {
  readonly key: string;
  readonly value: RecordValue;
}

export type WalRecord =
  | { readonly op: "BEGIN"; readonly txId: number }
  | { readonly op: "PUT"; readonly txId: number; readonly key: string; readonly value: RecordValue }
  | { readonly op: "DEL"; readonly txId: number; readonly key: string }
  | { readonly op: "COMMIT"; readonly txId: number; readonly version: number }
  | { readonly op: "ABORT"; readonly txId: number };

export class ConflictError extends Error {
  readonly key: string;
  constructor(key: string, message?: string) {
    super(message ?? \`Write-write conflict on key "\${key}"\`);
    this.name = "ConflictError";
    this.key = key;
  }
}

export class TransactionError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "TransactionError";
  }
}
`;

const WAL_TS = `import type { WalRecord } from "./types.ts";

export class WriteAheadLog {
  private readonly lines: string[] = [];

  append(record: WalRecord): void {
    this.lines.push(JSON.stringify(record));
  }

  serialize(): string {
    if (this.lines.length === 0) return "";
    return \`\${this.lines.join("\\n")}\\n\`;
  }

  static parse(raw: string): WalRecord[] {
    if (!raw.trim()) return [];
    const records: WalRecord[] = [];
    const lines = raw.split("\\n");
    for (const line of lines) {
      if (!line.trim()) continue;
      // BUG: throws on any truncated/corrupted trailing line instead of gracefully stopping
      // when an incomplete tail record is encountered after a crash.
      const parsed = JSON.parse(line) as WalRecord;
      records.push(parsed);
    }
    return records;
  }
}
`;

const MVCC_TS = `import type { RecordValue, ScanItem, ScanOptions, VersionedEntry } from "./types.ts";

export function cloneValue<T>(v: T): T {
  return structuredClone(v);
}

export class MvccStore {
  private readonly versions = new Map<string, VersionedEntry[]>();
  private currentVersion = 0;

  getCurrentVersion(): number {
    return this.currentVersion;
  }

  nextVersion(): number {
    this.currentVersion += 1;
    return this.currentVersion;
  }

  setCurrentVersion(v: number): void {
    if (v > this.currentVersion) {
      this.currentVersion = v;
    }
  }

  getLatestVersion(key: string): number {
    const chain = this.versions.get(key);
    if (!chain || chain.length === 0) return 0;
    return chain[chain.length - 1]!.version;
  }

  writeVersion(key: string, version: number, value: RecordValue | null): void {
    let chain = this.versions.get(key);
    if (!chain) {
      chain = [];
      this.versions.set(key, chain);
    }
    chain.push({ version, value: value === null ? null : cloneValue(value) });
  }

  getAt(key: string, snapshotVersion: number): RecordValue | null {
    const chain = this.versions.get(key);
    if (!chain) return null;
    for (let i = chain.length - 1; i >= 0; i--) {
      const entry = chain[i]!;
      if (entry.version <= snapshotVersion) {
        return entry.value === null ? null : cloneValue(entry.value);
      }
    }
    return null;
  }

  scanAt(snapshotVersion: number, opts: ScanOptions = {}): ScanItem[] {
    const keys = [...this.versions.keys()].sort();
    const out: ScanItem[] = [];
    let examined = 0;

    for (const key of keys) {
      if (opts.start !== undefined && key < opts.start) continue;
      // BUG: end bound is inclusive (>) instead of half-open [start, end) (>=).
      if (opts.end !== undefined && key > opts.end) break;

      // BUG: limit checked before filtering invisible/deleted keys.
      if (opts.limit !== undefined && examined >= opts.limit) break;
      examined += 1;

      const chain = this.versions.get(key)!;
      // BUG: reads latest version instead of snapshot-visible version!
      const latest = chain[chain.length - 1];
      if (!latest || latest.value === null) continue;
      out.push({ key, value: cloneValue(latest.value) });
    }
    return out;
  }

  allKeys(): string[] {
    return [...this.versions.keys()].sort();
  }
}
`;

const INDEX_MANAGER_TS = `import type { RecordValue } from "./types.ts";

export interface SecondaryIndexDef {
  readonly name: string;
  readonly field: string;
}

export class IndexManager {
  private readonly defs = new Map<string, SecondaryIndexDef>();
  // indexName -> fieldValueString -> Set<primaryKey>
  private readonly entries = new Map<string, Map<string, Set<string>>>();

  registerIndex(def: SecondaryIndexDef): void {
    this.defs.set(def.name, def);
    if (!this.entries.has(def.name)) {
      this.entries.set(def.name, new Map());
    }
  }

  hasIndex(name: string): boolean {
    return this.defs.has(name);
  }

  getDefinitions(): SecondaryIndexDef[] {
    return [...this.defs.values()];
  }

  private encodeField(val: unknown): string | null {
    if (val === undefined || val === null) return null;
    if (typeof val === "string" || typeof val === "number" || typeof val === "boolean") {
      return \`\${typeof val}:\${String(val)}\`;
    }
    return null;
  }

  onRecordChanged(key: string, prevValue: RecordValue | null, nextValue: RecordValue | null): void {
    for (const [name, def] of this.defs.entries()) {
      const bucketMap = this.entries.get(name)!;
      if (prevValue !== null) {
        const prevEncoded = this.encodeField(prevValue[def.field]);
        if (prevEncoded !== null) {
          const set = bucketMap.get(prevEncoded);
          if (set) {
            set.delete(key);
            if (set.size === 0) bucketMap.delete(prevEncoded);
          }
        }
      }
      if (nextValue !== null) {
        const nextEncoded = this.encodeField(nextValue[def.field]);
        if (nextEncoded !== null) {
          let set = bucketMap.get(nextEncoded);
          if (!set) {
            set = new Set();
            bucketMap.set(nextEncoded, set);
          }
          set.add(key);
        }
      }
    }
  }

  query(indexName: string, fieldValue: unknown): string[] {
    const bucketMap = this.entries.get(indexName);
    if (!bucketMap) {
      throw new Error(\`Unknown index "\${indexName}"\`);
    }
    const encoded = this.encodeField(fieldValue);
    if (encoded === null) return [];
    const set = bucketMap.get(encoded);
    if (!set) return [];
    return [...set].sort();
  }
}
`;

const ENGINE_TS = `import { IndexManager, type SecondaryIndexDef } from "./index-manager.ts";
import { cloneValue, MvccStore } from "./mvcc.ts";
import {
  ConflictError,
  TransactionError,
  type RecordValue,
  type ScanItem,
  type ScanOptions,
} from "./types.ts";
import { WriteAheadLog } from "./wal.ts";

interface SavepointFrame {
  readonly name: string;
  readonly writesSnapshot: Map<string, RecordValue | null>;
}

export class Transaction {
  readonly id: number;
  readonly snapshotVersion: number;
  private readonly engine: StorageEngine;
  private readonly writes = new Map<string, RecordValue | null>();
  private readonly savepoints: SavepointFrame[] = [];
  private closed = false;

  constructor(id: number, snapshotVersion: number, engine: StorageEngine) {
    this.id = id;
    this.snapshotVersion = snapshotVersion;
    this.engine = engine;
  }

  private assertOpen(): void {
    if (this.closed) {
      throw new TransactionError(\`Transaction \${this.id} is already closed\`);
    }
  }

  get(key: string): RecordValue | null {
    this.assertOpen();
    if (this.writes.has(key)) {
      const staged = this.writes.get(key) ?? null;
      return staged === null ? null : cloneValue(staged);
    }
    return this.engine._getAt(key, this.snapshotVersion);
  }

  put(key: string, value: RecordValue): void {
    this.assertOpen();
    const prev = this.get(key);
    const cloned = cloneValue(value);
    this.writes.set(key, cloned);
    // BUG: mutates the global secondary index eagerly BEFORE commit and never reverts on rollbackTo/abort!
    this.engine._indexChanged(key, prev, cloned);
    this.engine._walAppend({ op: "PUT", txId: this.id, key, value: cloned });
  }

  delete(key: string): void {
    this.assertOpen();
    const prev = this.get(key);
    this.writes.set(key, null);
    // BUG: eager global index mutation before commit.
    this.engine._indexChanged(key, prev, null);
    this.engine._walAppend({ op: "DEL", txId: this.id, key });
  }

  savepoint(name: string): void {
    this.assertOpen();
    const snap = new Map<string, RecordValue | null>();
    for (const [k, v] of this.writes.entries()) {
      snap.set(k, v === null ? null : cloneValue(v));
    }
    this.savepoints.push({ name, writesSnapshot: snap });
  }

  rollbackTo(name: string): void {
    this.assertOpen();
    let idx = -1;
    for (let i = this.savepoints.length - 1; i >= 0; i--) {
      if (this.savepoints[i]!.name === name) {
        idx = i;
        break;
      }
    }
    if (idx === -1) {
      throw new TransactionError(\`Unknown savepoint "\${name}"\`);
    }
    const frame = this.savepoints[idx]!;
    this.writes.clear();
    for (const [k, v] of frame.writesSnapshot.entries()) {
      this.writes.set(k, v === null ? null : cloneValue(v));
    }
    // Keep the named savepoint itself active, discard nested ones created after it.
    this.savepoints.length = idx + 1;
  }

  scan(opts: ScanOptions = {}): ScanItem[] {
    this.assertOpen();
    const baseItems = this.engine._scanAt(this.snapshotVersion, opts);
    const merged = new Map<string, RecordValue>();
    for (const item of baseItems) {
      merged.set(item.key, item.value);
    }
    for (const [key, val] of this.writes.entries()) {
      if (opts.start !== undefined && key < opts.start) continue;
      if (opts.end !== undefined && key >= opts.end) continue;
      if (val === null) {
        merged.delete(key);
      } else {
        merged.set(key, cloneValue(val));
      }
    }
    const sorted = [...merged.entries()]
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([key, value]) => ({ key, value }));
    return opts.limit !== undefined ? sorted.slice(0, opts.limit) : sorted;
  }

  queryByIndex(indexName: string, fieldValue: unknown): ScanItem[] {
    this.assertOpen();
    const keys = this.engine._queryIndexRaw(indexName, fieldValue);
    const out: ScanItem[] = [];
    for (const key of keys) {
      const val = this.get(key);
      if (val !== null) {
        out.push({ key, value: val });
      }
    }
    return out;
  }

  commit(): number {
    this.assertOpen();
    const commitVersion = this.engine._commitWrites(this.id, this.snapshotVersion, this.writes);
    this.closed = true;
    return commitVersion;
  }

  abort(): void {
    this.assertOpen();
    this.engine._walAppend({ op: "ABORT", txId: this.id });
    this.closed = true;
  }
}

export class StorageEngine {
  private readonly store = new MvccStore();
  private readonly indexes = new IndexManager();
  private readonly wal = new WriteAheadLog();
  private nextTxId = 1;

  createIndex(def: SecondaryIndexDef): void {
    this.indexes.registerIndex(def);
    // Backfill existing committed values.
    const latest = this.store.getCurrentVersion();
    for (const key of this.store.allKeys()) {
      const val = this.store.getAt(key, latest);
      if (val !== null) {
        this.indexes.onRecordChanged(key, null, val);
      }
    }
  }

  begin(): Transaction {
    const txId = this.nextTxId++;
    const snapshotVersion = this.store.getCurrentVersion();
    this.wal.append({ op: "BEGIN", txId });
    return new Transaction(txId, snapshotVersion, this);
  }

  exportWal(): string {
    return this.wal.serialize();
  }

  static recover(walText: string, indexDefs: readonly SecondaryIndexDef[] = []): StorageEngine {
    const engine = new StorageEngine();
    for (const def of indexDefs) {
      engine.indexes.registerIndex(def);
    }
    const records = WriteAheadLog.parse(walText);
    // BUG: applies PUT/DEL immediately without waiting for COMMIT, ignores ABORT,
    // and never advances store version counter properly!
    for (const rec of records) {
      if (rec.op === "PUT") {
        const prev = engine.store.getAt(rec.key, engine.store.getCurrentVersion());
        engine.store.writeVersion(rec.key, engine.store.getCurrentVersion(), rec.value);
        engine.indexes.onRecordChanged(rec.key, prev, rec.value);
      } else if (rec.op === "DEL") {
        const prev = engine.store.getAt(rec.key, engine.store.getCurrentVersion());
        engine.store.writeVersion(rec.key, engine.store.getCurrentVersion(), null);
        engine.indexes.onRecordChanged(rec.key, prev, null);
      }
    }
    return engine;
  }

  _getAt(key: string, snapshotVersion: number): RecordValue | null {
    return this.store.getAt(key, snapshotVersion);
  }

  _scanAt(snapshotVersion: number, opts: ScanOptions): ScanItem[] {
    return this.store.scanAt(snapshotVersion, opts);
  }

  _indexChanged(key: string, prev: RecordValue | null, next: RecordValue | null): void {
    this.indexes.onRecordChanged(key, prev, next);
  }

  _queryIndexRaw(indexName: string, fieldValue: unknown): string[] {
    return this.indexes.query(indexName, fieldValue);
  }

  _walAppend(rec: Parameters<WriteAheadLog["append"]>[0]): void {
    this.wal.append(rec);
  }

  _commitWrites(
    txId: number,
    _snapshotVersion: number,
    writes: Map<string, RecordValue | null>,
  ): number {
    // BUG: never checks for write-write conflicts against versions committed after snapshotVersion!
    const commitVersion = this.store.nextVersion();
    for (const [key, value] of writes.entries()) {
      this.store.writeVersion(key, commitVersion, value);
    }
    this.wal.append({ op: "COMMIT", txId, version: commitVersion });
    return commitVersion;
  }
}

export { ConflictError, TransactionError };
`;

const BASELINE_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { StorageEngine } from "../packages/storage/engine.ts";

test("basic put, get, commit, and index lookup", () => {
  const engine = new StorageEngine();
  engine.createIndex({ name: "by_role", field: "role" });

  const tx = engine.begin();
  tx.put("user:1", { name: "Alice", role: "admin" });
  tx.put("user:2", { name: "Bob", role: "member" });
  assert.deepEqual(tx.get("user:1"), { name: "Alice", role: "admin" });
  tx.commit();

  const readTx = engine.begin();
  assert.deepEqual(readTx.get("user:1"), { name: "Alice", role: "admin" });
  assert.deepEqual(readTx.get("user:2"), { name: "Bob", role: "member" });
  const admins = readTx.queryByIndex("by_role", "admin");
  assert.deepEqual(admins.map((i) => i.key), ["user:1"]);
  readTx.abort();
});
`;

const HIDDEN_H1_TEST_TS = `import assert from "node:assert/strict";
import test from "node:test";
import { ConflictError, StorageEngine, TransactionError } from "../packages/storage/engine.ts";

test("snapshot isolation on scan() and get() with concurrent commits and deletes", () => {
  const engine = new StorageEngine();
  const seed = engine.begin();
  seed.put("k1", { v: 1 });
  seed.put("k2", { v: 2 });
  seed.put("k3", { v: 3 });
  seed.commit();

  const t1 = engine.begin();
  const t2 = engine.begin();

  t2.put("k2", { v: 200 });
  t2.delete("k3");
  t2.put("k4", { v: 400 });
  t2.commit();

  // t1 must still see its original snapshot on both get() and scan()
  assert.deepEqual(t1.get("k2"), { v: 2 });
  assert.deepEqual(t1.get("k3"), { v: 3 });
  assert.equal(t1.get("k4"), null);
  assert.deepEqual(t1.scan(), [
    { key: "k1", value: { v: 1 } },
    { key: "k2", value: { v: 2 } },
    { key: "k3", value: { v: 3 } },
  ]);

  // t1's own uncommitted writes overlay its snapshot in scan()
  t1.put("k2", { v: 22 });
  t1.put("k0", { v: 0 });
  t1.delete("k1");
  assert.deepEqual(t1.scan(), [
    { key: "k0", value: { v: 0 } },
    { key: "k2", value: { v: 22 } },
    { key: "k3", value: { v: 3 } },
  ]);
  t1.abort();

  // New transaction sees t2's committed state
  const t3 = engine.begin();
  assert.deepEqual(t3.scan(), [
    { key: "k1", value: { v: 1 } },
    { key: "k2", value: { v: 200 } },
    { key: "k4", value: { v: 400 } },
  ]);
  t3.abort();
});

test("scan() half-open [start, end) bounds and limit after filtering tombstones/future keys/local writes", () => {
  const engine = new StorageEngine();
  const t0 = engine.begin();
  t0.put("a", { n: 1 });
  t0.put("b", { n: 2 });
  t0.put("c", { n: 3 });
  t0.put("d", { n: 4 });
  t0.put("e", { n: 5 });
  t0.commit();

  const tDel = engine.begin();
  tDel.delete("a");
  tDel.delete("b");
  tDel.commit();

  const reader = engine.begin();
  // Future transaction adds keys before c that reader shouldn't see
  const future = engine.begin();
  future.put("aa", { n: 99 });
  future.put("ab", { n: 98 });
  future.commit();

  // Half-open [c, e) must include c, d and EXCLUDE e
  assert.deepEqual(
    reader.scan({ start: "c", end: "e" }).map((x) => x.key),
    ["c", "d"],
  );

  // limit: 2 starting at "a" must skip tombstones "a", "b" and future keys "aa", "ab" and return ["c", "d"]
  assert.deepEqual(
    reader.scan({ start: "a", limit: 2 }).map((x) => x.key),
    ["c", "d"],
  );

  // If reader locally deletes "c", limit: 2 must still return ["d", "e"]
  reader.delete("c");
  assert.deepEqual(
    reader.scan({ start: "a", limit: 2 }).map((x) => x.key),
    ["d", "e"],
  );
  reader.abort();
});

test("first-committer-wins write-write conflict detection across updates, deletes, and concurrent inserts", () => {
  const engine = new StorageEngine();
  const init = engine.begin();
  init.put("acct:1", { balance: 100 });
  init.put("acct:2", { balance: 50 });
  init.commit();

  // Update vs Update conflict
  const t1 = engine.begin();
  const t2 = engine.begin();
  t1.put("acct:1", { balance: 120 });
  t1.commit();
  t2.put("acct:1", { balance: 80 });
  t2.put("acct:99", { balance: 1 }); // atomic: must NOT be persisted when conflict occurs
  assert.throws(() => t2.commit(), (err: unknown) => err instanceof ConflictError && err.key === "acct:1");

  const check = engine.begin();
  assert.deepEqual(check.get("acct:1"), { balance: 120 });
  assert.equal(check.get("acct:99"), null);
  check.abort();

  // Delete vs Update conflict
  const t3 = engine.begin();
  const t4 = engine.begin();
  t3.delete("acct:2");
  t3.commit();
  t4.put("acct:2", { balance: 999 });
  assert.throws(() => t4.commit(), ConflictError);

  // Concurrent insert of brand-new key conflicts
  const t5 = engine.begin();
  const t6 = engine.begin();
  t5.put("new:key", { owner: "t5" });
  t5.commit();
  t6.put("new:key", { owner: "t6" });
  assert.throws(() => t6.commit(), ConflictError);

  // Disjoint keys commit cleanly without conflict
  const t7 = engine.begin();
  const t8 = engine.begin();
  t7.put("disjoint:a", { ok: true });
  t7.commit();
  t8.put("disjoint:b", { ok: true });
  t8.commit();
  const v = engine.begin();
  assert.deepEqual(v.get("disjoint:a"), { ok: true });
  assert.deepEqual(v.get("disjoint:b"), { ok: true });
  v.abort();
});

test("secondary index isolation, savepoint rollback, nested savepoints, and abort cleanliness", () => {
  const engine = new StorageEngine();
  engine.createIndex({ name: "by_status", field: "status" });

  const seed = engine.begin();
  seed.put("o:1", { status: "open" });
  seed.put("o:2", { status: "open" });
  seed.commit();

  const reader = engine.begin();

  // Uncommitted writes must NOT leak into reader's index queries!
  const writer = engine.begin();
  writer.put("o:1", { status: "closed" });
  writer.put("o:3", { status: "pending" });
  assert.deepEqual(reader.queryByIndex("by_status", "open").map((x) => x.key), ["o:1", "o:2"]);
  assert.deepEqual(reader.queryByIndex("by_status", "pending").map((x) => x.key), []);
  // Writer itself DOES see its own uncommitted index changes
  assert.deepEqual(writer.queryByIndex("by_status", "closed").map((x) => x.key), ["o:1"]);
  assert.deepEqual(writer.queryByIndex("by_status", "pending").map((x) => x.key), ["o:3"]);

  // Savepoint + nested savepoint rollback
  writer.savepoint("sp1");
  writer.put("o:2", { status: "archived" });
  writer.put("o:4", { status: "pending" });
  writer.savepoint("sp2");
  writer.delete("o:1");
  writer.put("o:5", { status: "pending" });

  assert.deepEqual(writer.queryByIndex("by_status", "pending").map((x) => x.key), ["o:3", "o:4", "o:5"]);
  assert.deepEqual(writer.queryByIndex("by_status", "closed").map((x) => x.key), []);

  // Roll back to sp1 -> must undo sp2 and sp1 changes, and sp2 must no longer exist
  writer.rollbackTo("sp1");
  assert.throws(() => writer.rollbackTo("sp2"), TransactionError);
  assert.deepEqual(writer.queryByIndex("by_status", "closed").map((x) => x.key), ["o:1"]);
  assert.deepEqual(writer.queryByIndex("by_status", "open").map((x) => x.key), ["o:2"]);
  assert.deepEqual(writer.queryByIndex("by_status", "archived").map((x) => x.key), []);
  assert.deepEqual(writer.queryByIndex("by_status", "pending").map((x) => x.key), ["o:3"]);
  writer.commit();

  // Reader STILL sees its pre-commit snapshot via queryByIndex!
  assert.deepEqual(reader.queryByIndex("by_status", "open").map((x) => x.key), ["o:1", "o:2"]);
  assert.deepEqual(reader.queryByIndex("by_status", "pending").map((x) => x.key), []);
  reader.abort();

  // Aborted tx leaves zero trace in index
  const aborter = engine.begin();
  aborter.put("o:9", { status: "ghost" });
  aborter.delete("o:2");
  aborter.abort();

  const post = engine.begin();
  assert.deepEqual(post.queryByIndex("by_status", "ghost").map((x) => x.key), []);
  assert.deepEqual(post.queryByIndex("by_status", "open").map((x) => x.key), ["o:2"]);
  assert.deepEqual(post.queryByIndex("by_status", "closed").map((x) => x.key), ["o:1"]);
  assert.deepEqual(post.queryByIndex("by_status", "pending").map((x) => x.key), ["o:3"]);
  post.abort();
});

test("WAL crash recovery skips uncommitted/aborted/rolled-back-savepoint writes, handles truncated tail, and advances version", () => {
  const engine = new StorageEngine();
  const defs = [{ name: "by_tag", field: "tag" }];
  engine.createIndex(defs[0]!);

  // Tx 1: commits with savepoint rollback inside
  const t1 = engine.begin();
  t1.put("doc:1", { tag: "alpha", rev: 1 });
  t1.savepoint("s1");
  t1.put("doc:1", { tag: "wrong", rev: 99 });
  t1.put("doc:ghost", { tag: "ghost" });
  t1.rollbackTo("s1");
  t1.put("doc:2", { tag: "beta", rev: 1 });
  t1.commit();

  // Tx 2: explicitly aborted
  const t2 = engine.begin();
  t2.put("doc:1", { tag: "aborted", rev: 2 });
  t2.put("doc:aborted", { tag: "aborted" });
  t2.abort();

  // Tx 3: commits update & delete
  const t3 = engine.begin();
  t3.put("doc:1", { tag: "alpha2", rev: 2 });
  t3.delete("doc:2");
  t3.commit();

  // Tx 4: crashes before commit (uncommitted in WAL)
  const t4 = engine.begin();
  t4.put("doc:uncommitted", { tag: "crash" });
  t4.delete("doc:1");

  // Simulate partial/truncated JSON tail record at crash time
  const corruptedWal = engine.exportWal() + '{"op":"PUT","txId":999,"key":"trun';

  const recovered = StorageEngine.recover(corruptedWal, defs);
  const r1 = recovered.begin();
  assert.deepEqual(r1.get("doc:1"), { tag: "alpha2", rev: 2 });
  assert.equal(r1.get("doc:2"), null);
  assert.equal(r1.get("doc:ghost"), null);
  assert.equal(r1.get("doc:aborted"), null);
  assert.equal(r1.get("doc:uncommitted"), null);
  assert.deepEqual(r1.queryByIndex("by_tag", "alpha2").map((x) => x.key), ["doc:1"]);
  assert.deepEqual(r1.queryByIndex("by_tag", "alpha"), []);
  assert.deepEqual(r1.queryByIndex("by_tag", "ghost"), []);
  assert.deepEqual(r1.queryByIndex("by_tag", "aborted"), []);
  assert.deepEqual(r1.queryByIndex("by_tag", "crash"), []);

  // Post-recovery concurrent conflict detection & snapshot isolation must still work!
  const r2 = recovered.begin();
  r2.put("doc:1", { tag: "post", rev: 3 });
  r2.commit();

  // r1 started before r2 committed -> r1 must still see rev 2 AND conflict if it tries to update doc:1!
  assert.deepEqual(r1.get("doc:1"), { tag: "alpha2", rev: 2 });
  r1.put("doc:1", { tag: "conflict", rev: 4 });
  assert.throws(() => r1.commit(), ConflictError);
});
`;

export function setupH1Mvcc(baseDir: string): HardTaskBundle {
  const repoDir = join(baseDir, "repos", "h1_mvcc_tx_bugs");
  const patchPath = join(baseDir, "patches", "h1_mvcc_tx_bugs.patch");

  writeRel(repoDir, "package.json", PACKAGE_JSON);
  writeRel(repoDir, "packages/storage/types.ts", TYPES_TS);
  writeRel(repoDir, "packages/storage/wal.ts", WAL_TS);
  writeRel(repoDir, "packages/storage/mvcc.ts", MVCC_TS);
  writeRel(repoDir, "packages/storage/index-manager.ts", INDEX_MANAGER_TS);
  writeRel(repoDir, "packages/storage/engine.ts", ENGINE_TS);
  writeRel(repoDir, "tests/basic.test.ts", BASELINE_TEST_TS);

  gitIn(repoDir, ["init", "-q"]);
  gitIn(repoDir, ["add", "-A"]);
  gitIn(repoDir, ["commit", "-qm", "h1 mvcc baseline"]);
  const baseCommit = gitIn(repoDir, ["rev-parse", "HEAD"]);

  writeRel(baseDir, "patches/h1_mvcc_tx_bugs.patch", makeNewFilePatch("tests/hidden_h1.test.ts", HIDDEN_H1_TEST_TS));

  return {
    id: "h1_mvcc_tx_bugs",
    repo: repoDir,
    baseCommit,
    verifyPatch: patchPath,
    verify: "npm test",
    timeoutS: 480,
    prompt: [
      "Our in-memory MVCC transactional storage engine (`packages/storage/`) has several production bugs reported by users. Investigate the codebase, identify the root causes across all modules, fix them cleanly, and add thorough tests covering every scenario.",
      "",
      "Reported symptoms & required invariants:",
      "1. **Snapshot isolation leaks on `scan()` and `queryByIndex()`:**",
      "   - A transaction opened at `snapshotVersion` must observe a consistent point-in-time snapshot across `get()`, `scan()`, and `queryByIndex()`, overlaid with its own uncommitted writes.",
      "   - Concurrent transactions that commit (or abort) after `tx` started must NOT become visible to `tx` on `get()`, `scan()`, or `queryByIndex()`.",
      "   - Uncommitted writes of one transaction must NEVER leak into another transaction's `queryByIndex()` results.",
      "2. **Range scan bounds and limit bugs (`scan({ start, end, limit })`):**",
      "   - Range bounds must be half-open `[start, end)` (`key >= start` and `key < end`).",
      "   - `limit` must count only visible, non-deleted keys returned to the caller (after applying snapshot visibility, tombstones, and the transaction's own staged puts/deletes), never raw storage keys.",
      "3. **Lost updates (missing First-Committer-Wins write-write conflict detection):**",
      "   - On `commit()`, if ANY key written (put or deleted) by `tx` has been committed by another transaction at a version `> tx.snapshotVersion`, `commit()` must throw `ConflictError(key)` atomically (persisting zero writes from `tx` and leaving indexes untouched).",
      "   - This applies to update-vs-update, update-vs-delete, delete-vs-update, and concurrent inserts of the same new key. Disjoint keys must commit cleanly.",
      "4. **Savepoint rollback & abort corrupting secondary indexes and WAL:**",
      "   - `tx.savepoint(name)` / `tx.rollbackTo(name)` (including nested savepoints, where rolling back to an outer savepoint invalidates inner savepoints created after it, while keeping the target savepoint active) must restore both KV visibility and `tx.queryByIndex(...)` accurately.",
      "   - Rolled-back savepoint mutations and aborted transactions must NEVER affect committed state, secondary indexes, or WAL crash recovery.",
      "5. **WAL crash recovery bugs (`StorageEngine.recover(walText, indexDefs)`):**",
      "   - Recovery must replay ONLY committed transactions (ignoring uncommitted transactions, aborted transactions, and mutations undone by `rollbackTo()`), preserving exact commit order and rebuilding secondary indexes accurately.",
      "   - Recovery must tolerate a truncated/corrupted trailing WAL line (crash mid-write) by cleanly ignoring the incomplete tail record while recovering all prior committed transactions.",
      "   - Recovery must restore/advance the MVCC version counter so post-recovery transactions have strictly increasing versions and full snapshot isolation + conflict detection against recovered keys.",
      "",
      "Keep all existing exported names and signatures intact. Run `npm test` to verify.",
    ].join("\n"),
  };
}
