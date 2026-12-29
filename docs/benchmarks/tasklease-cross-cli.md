# TaskLease Cross-CLI Multi-Agent Benchmark

**Date:** 2026-12-29  
**Environment:** Apple M4 · macOS 26.6.2 (25G83) · Go `1.26.4` (`darwin/arm64`) · Selt desktop (`Plan Board` + cross-CLI `handoff` / MCP bridge)

## Overview

This study compares three execution topologies inside Selt on the same greenfield systems-programming task (**TaskLease** — a zero-dependency, crash-safe Go job queue and lease scheduler):

| Run | Topology | Planner / Orchestrator / Reviewer | Executor(s) | Coordination Discipline |
| --- | --- | --- | --- | --- |
| **Run A** | Heterogeneous cross-CLI | DeepSeek V4.1 Flash (`OpenCode`, effort `max`) | Muse Code Ember 1.1 (`high`) | Selt Plan Board (`plan_add`, `board_post` contracts, `handoff`), adversarial code review routing fixes back to owning worker tabs (`sessions_send` + `plan_complete(outcome="reopen")`) |
| **Run B** | Single-agent baseline | Muse Code Ember 1.1 (`high`) | Muse Code Ember 1.1 (`high`) | Single session, no delegation |
| **Run C** | Homogeneous multi-agent | Muse Code Ember 1.1 (`high`) | Muse Code Ember 1.1 (`high`) | Selt Plan Board + `handoff` to sibling Muse Code tabs, same worker-fix review discipline (`sessions_send` + `plan_complete(outcome="reopen")`) |

All three runs started from identical starter Git repositories containing the exact same 205-line `SPEC.md`, `go.mod`, stub `tasklease.go`, and 1-test `smoke_test.go` (`GET /healthz`). In both orchestrated runs (A and C), the parent was instructed to keep worker tabs open during review and route every review finding back to the owning worker tab rather than patching delegated modules directly.

---

## Task Specification Summary (`TaskLease`)

Each candidate had to implement a zero-dependency Go (`go 1.24+`, standard library only) package (`tasklease`) and daemon binary (`cmd/taskleased`) satisfying:

- **Exact root package contract:** `Clock`, `RealClock`, `Config`, `Server`, `NewServer`, `Handler`, `Close`, plus `cmd/taskleased` (`-data-dir`, `-addr`, graceful `SIGINT`/`SIGTERM` shutdown).
- **10 HTTP JSON endpoints:** `GET /healthz`, `POST /v1/jobs`, `GET /v1/jobs/{id}`, `POST /v1/queues/{queue}/claim`, `POST /v1/jobs/{id}/heartbeat`, `POST /v1/jobs/{id}/ack`, `POST /v1/jobs/{id}/nack`, `PUT /v1/queues/{queue}/config`, `GET /v1/metrics`, `POST /v1/admin/compact`.
- **Strict request & schema invariants:** 64 KiB body limit (`413`), `DisallowUnknownFields` + trailing-garbage rejection (`400`), queue regex `^[a-z0-9][a-z0-9_-]{0,63}$`, 17-field `Job` schema (`depends_on: []`, `result: null`).
- **Scheduling & concurrency:** deterministic priority (`priority DESC`, `created_at_ms ASC`, `id ASC`), delayed jobs (`run_at_ms`), per-queue `max_in_flight` caps, cryptographic lease fencing tokens, heartbeat expiry, overflow-safe exponential retry backoff, DAG dependencies with transitive dead-letter cascading, and semantic JSON idempotency keys.
- **Crash-safe persistence:** append-only `wal.ndjson` with `fsync`, crash-tail truncation on EOF, fail-closed rejection of mid-file WAL or snapshot corruption, and atomic `snapshot.json` compaction (temp file + `fsync` + rename + directory `fsync`).

---

## Evaluation Methodology

To eliminate model-name or topology bias, evaluation combined **two independent signals**:

1. **Blind, Context-Free Subagent Judges (0–100 Rubric):**
   - Each repository was copied without `.git` into an isolated anonymized directory with shuffled neutral labels (`candidate-two` ← Run A, `candidate-alpha` ← Run B, `candidate-one` ← Run C).
   - Independent subagents (same model, identical prompt and 100-point rubric) each audited **only their single assigned directory**, ran `go vet ./...`, `go build -o /dev/null ./cmd/taskleased`, and `go test -race -count=1 -v ./...`, and produced a severity-ranked review (`P0` / `P1` / `P2`) with exact `file:line` citations.
   - Judges had zero visibility into model names, orchestrators, Selt, or peer candidates.

2. **Hidden Adversarial Test Suite & Throughput Microbenchmark (`-race`):**
   - A 10-test adversarial suite (`TestHidden_*`, unseen by any candidate during implementation) verified validation and 64 KiB body boundaries, priority/FIFO/delayed scheduling, semantic JSON idempotency conflicts, lease fencing/expiry/exhaustion, exponential backoff overflow, DAG unblocking and transitive dead-letter cascades, 50-goroutine `max_in_flight` races, concurrent `ack`/`nack` races, crash recovery (EOF tail truncation + mid-file corruption fail-closed), and compaction + corrupt snapshot fail-closed.
   - `BenchmarkHidden_EnqueueClaimAck` measured durable end-to-end `POST /v1/jobs` → `claim` → `ack` throughput (`fsync` per transition, `-benchtime=200ms -benchmem`).

---

## Results Summary

### Blind Judge Scorecard (0–100)

| Rubric Dimension | Run A (DeepSeek + Muse) | Run B (Muse Only) | Run C (Muse + Muse) |
| --- | :---: | :---: | :---: |
| Spec Compliance & Edge Cases (30) | **28** | **28** | 25 |
| Concurrency & Race Safety (20) | **18** | 17 | **18** |
| Persistence & Crash Recovery (15) | **11** | **11** | 10 |
| HTTP API & CLI Correctness (15) | **14** | **14** | 12 |
| Code Quality & Architecture (10) | 8 | **9** | **9** |
| Test Suite Quality (10) | **8** | **8** | **8** |
| **Total Score** | **87 / 100** | **87 / 100** | **82 / 100** |

### Objective Build, Test, Severity & Throughput Metrics

| Metric | Run A (DeepSeek + Muse) | Run B (Muse Only) | Run C (Muse + Muse) |
| --- | :---: | :---: | :---: |
| `go vet ./...` & `go build ./cmd/taskleased` | PASS | PASS | PASS |
| Author test suite (`go test -race`) | **133 cases (75 + 58) PASS** | 26 tests PASS | 44 tests PASS |
| Hidden adversarial suite (`-race`) | **10 / 10 PASS** | **10 / 10 PASS** | **10 / 10 PASS** |
| Critical findings (**P0**) | **0** | **0** | **1** |
| Moderate findings (**P1**) | **4** | **5** | **4** |
| `BenchmarkHidden_EnqueueClaimAck` | 11.36 ms/op · 33,234 B/op · 182 allocs | **11.17 ms/op** · 31,582 B/op · 176 allocs | 12.71 ms/op · **29,419 B/op · 163 allocs** |
| Total LOC (production / test) | 6,320 (2,178 / 4,142) | 2,530 (1,507 / 1,023) | 3,473 (1,567 / 1,906) |

---

## Detailed Findings by Candidate

### Run A — DeepSeek V4.1 Flash (Max) + Muse Ember 1.1 High (`87 / 100`, 0 P0, 4 P1)

- **Key architectural strengths:**
  - **Strongest test & safety posture:** **133 passing `-race` test cases** (75 top-level + 58 subtests), zero P0 defects, and **4 P1s** (fewer than Run B's 5 P1s).
  - **Idempotency preserved across retries:** `IdemRecord` (`types.go:62-72`) stores the normalized original create request separately from mutable `run_at_ms`, so idempotent replays still return `200` after `nack` or lease expiry.
  - **DoS-safe canonicalization & framing:** `CanonicalJSON`/`canonicalNumber` (`types.go:169-286`) uses bounded `math/big.Int` exponent normalization (immune to `big.Rat` `1e99999999` OOM), `Store.Append` runs `json.Compact` (`store.go:154-157`) to protect NDJSON framing, and locks are released before HTTP network writes.
  - **Clean CLI shutdown:** `cmd/taskleased` waits properly for HTTP drain before closing the store.
- **P0 findings:** None.
- **P1 findings (4):**
  1. Mutates `e.jobs`, `e.queues`, and `e.idem` in memory before WAL `Append`/`WriteSnapshot` succeeds without rollback on I/O error (`engine.go:215-738`).
  2. Compaction crash window: `Engine.Compact()` reconciles expired leases in memory without logging those transitions to WAL first, and snapshots carry no LSN/epoch — a crash between `os.Rename` and `wal.Truncate(0)` can replay stale pre-compaction WAL lines on top of the newer snapshot (`engine.go:714-738`, `store.go:265-289`).
  3. `Store.Append` does not truncate back to the pre-write offset if a partial write fails (`store.go:158-165`).
  4. `idempotency_conflict` (`409`) is checked before `unknown_dependency` (`400`) (`engine.go:329-355`).
- **Tradeoffs (P2):** Largest footprint (6,320 LOC), exports internal symbols in the root package, and runs an `O(N log N)` full-job scan/sort in `reconcileLocked`.

### Run B — Solo Muse Ember 1.1 High (`87 / 100`, 0 P0, 5 P1)

- **Key architectural strengths:**
  - **Most compact, clean codebase (`9/10`):** 2,530 total LOC (1,507 production + 1,023 tests), exact exported root package surface, and fastest median durable cycle (`11.17 ms/op`).
  - **Sequence-stamped snapshots & retry-safe idempotency:** Persists `origRunAtMs` separately across WAL and snapshots and includes `snapSeq` replay deduplication on recovery.
- **P0 findings:** None.
- **P1 findings (5):**
  1. Mutates in-memory state before WAL `Write`/`Sync` with no rollback on disk error or post-`Close()` (`store.go:209-231`).
  2. Non-atomic multi-job WAL persistence: emits one NDJSON line per job ordered by random hex `ID`, so a crash tear mid-`ack` can commit `dependent -> pending` while truncating `parent -> completed` (`store.go:233-243`).
  3. Holds global mutex `s.mu` across `writeJSON` network writes (`http.go`, `lease.go`), letting a slow HTTP client stall all queues.
  4. `big.Rat.SetString` DoS vector on huge JSON exponents inside `canonicalJSON` (`jobs.go:254-262`).
  5. `s.closed` not checked before handler mutations or snapshot writes (`store.go:251-306`).

### Run C — Muse Ember 1.1 High + Muse Ember 1.1 High (`82 / 100`, 1 P0, 4 P1)

- **Key architectural strengths:**
  - Clean, idiomatic production layout (`9/10`, 1,567 production LOC), **44 passing `-race` tests**, exact `http.MaxBytesReader` body-limit handling, and lowest per-op memory allocation (`29.4 KB / 163 allocs`).
- **P0 findings (1):**
  1. **Idempotent `POST /v1/jobs` replay breaks after any retry (`nack` or lease expiry)** (`engine.go:317-323`, `220`, `634`): overwrites `job.RunAtMs` in place on retry scheduling and compares incoming requests against the mutated `existing.RunAtMs`, returning a spurious `409 idempotency_conflict` instead of `200` (violating `SPEC.md` §3.2).
- **P1 findings (4):**
  1. Compaction crash-window rollback: reconciles expired leases during `compact()` without WAL logging or snapshot LSN (`engine.go:644-672`, `storage.go:172-231`).
  2. Mutates in-memory maps before WAL/snapshot persistence without rollback on I/O error (`engine.go:380-672`).
  3. Broken graceful shutdown drain in `cmd/taskleased` (`main.go:31-41`): `httpSrv.Shutdown` runs in a background goroutine while `main()` exits immediately on `http.ErrServerClosed` and runs `defer srv.Close()` before in-flight requests drain.
  4. Crash-tail `os.Truncate` in `openStore` does not call `wal.Sync()` afterward (`storage.go:77-94`).

---

## Key Takeaways for Multi-Agent Workflows in Selt

1. **Cross-model review eliminates homogeneous blind spots.** Run A (DeepSeek V4.1 Flash orchestrating and reviewing Muse Ember 1.1 High) achieved **0 P0** and outperformed homogeneous Run C (Muse reviewing Muse) by **+5 points (`87` vs `82`)** with **3× more test coverage (`133` vs `44`)**. Muse reviewing Muse missed two concrete bugs (`RunAtMs` idempotency corruption and `cmd/taskleased` shutdown drain) that DeepSeek caught and routed back to workers.
2. **Heterogeneous orchestration matches single-agent reliability while deepening edge-case hardening.** Although Run A and single-agent Run B tied on overall blind score (`87 / 100`, both `0 P0`, `10/10` hidden suite, ~`11.2–11.4 ms/op`), Run A had fewer P1s (`4` vs `5`), **5× more tests** (`133` vs `26`), no `big.Rat` DoS vector, no lock held across HTTP network writes, and atomic multi-job WAL records—at the cost of a larger total footprint.
3. **Contract-first durability invariants must be stated upfront.** Both orchestrated runs (A and C) exhibited the same two worker-level persistence P1s (in-memory mutation before WAL fsync and missing LSN/epoch between `snapshot.json` and `wal.ndjson`) because the initial Plan Board contracts specified wire schemas but not WAL-before-RAM rollback or snapshot LSN watermarks. Including explicit crash-consistency invariants in `contract:*` notes closes that remaining gap.
