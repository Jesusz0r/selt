# TaskLease Cross-CLI Multi-Agent Benchmark (3-Round Longitudinal Study)

**Date:** 2026-12-29  
**Environment:** Apple M4 · macOS 26.6.2 (25G83) · Go `1.26.4` (`darwin/arm64`) · Selt desktop (`Plan Board` + cross-CLI `handoff` / MCP bridge)

## Overview

This study compares four execution topologies inside Selt across **three controlled rounds** on the same greenfield systems-programming task (**TaskLease** — a zero-dependency, crash-safe Go job queue and lease scheduler):

| Run | Topology | Planner / Orchestrator / Reviewer | Executor(s) | Coordination Path |
| --- | --- | --- | --- | --- |
| **Run A** | Heterogeneous cross-CLI | DeepSeek V4.1 Flash (`OpenCode`, effort `max`) | Muse Code Ember 1.1 (`high`) | Selt Plan Board (`plan_add`, `board_post` contracts, `handoff`, `sessions_send`, review loop) |
| **Run B** | Single-agent baseline | Muse Code Ember 1.1 (`high`) | Muse Code Ember 1.1 (`high`) | Single session, no delegation (evaluated once as fixed baseline) |
| **Run C** | Homogeneous multi-agent | Muse Code Ember 1.1 (`high`) | Muse Code Ember 1.1 (`high`) | Selt Plan Board + `handoff` to sibling Muse Code tabs via MCP bridge |
| **Run D** | Heterogeneous cross-CLI | Neon (`agy`, effort `high`) | Muse Code Ember 1.1 (`high`) | Selt Plan Board + `handoff` to Muse Code tabs via MCP bridge (Round 3 config, `v0.3.44`) |

### What Changed Across the 3 Rounds

All runs in every round started from identical starter Git repositories (`SPEC.md`, `go.mod`, stub `tasklease.go`, 1-test `smoke_test.go`):

- **Round 1 (Baseline orchestration, Selt `v0.3.43`):** Parent planned, published contracts, dispatched Muse workers via `handoff`, reviewed output, and was allowed to patch defects directly.
- **Round 2 (Strict worker-fix review discipline, Selt `v0.3.43`):** Same base prompt plus an explicit constraint that the parent must keep worker tabs open during review and route every defect/missing test back to the owning worker tab (`sessions_send` + `plan_complete(outcome="reopen")`) instead of patching delegated modules directly.
- **Round 3 (Enlarged Plan Board budgets + review hop reset, Selt `v0.3.44`):** Exact same Round 2 prompts, re-run after shipping larger coordination budgets (16K notes, 6K multiline contracts, 24 KiB external handoff context, 48 KiB `board_read`, 1,200-char tasks, 12 paths/task) and resetting review hop counters when workers edit files. Round 3 also added **Run D** (Neon orchestrating/reviewing Muse Code Ember 1.1 High via the MCP bridge).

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

Every round used the same two independent signals:

1. **Blind, Context-Free Subagent Judges (0–100 Rubric):**
   - Each repository was copied without `.git` into an isolated anonymized directory with shuffled neutral labels (`alpha`/`beta`/`gamma`, `one`/`two`, `delta`/`omega`/`sigma`).
   - Independent subagents (same model, identical prompt and 100-point rubric) audited **only their single assigned directory**, ran `go vet ./...`, `go build -o /dev/null ./cmd/taskleased`, and `go test -race -count=1 -v ./...`, and produced a severity-ranked review (`P0` / `P1` / `P2`) with exact `file:line` citations.
   - Judges had zero visibility into model names, orchestrators, Selt, prior rounds, or peer candidates.

2. **Hidden Adversarial Test Suite & Throughput Microbenchmark (`-race`):**
   - A 10-test adversarial suite (`TestHidden_*`, unseen by any candidate during implementation) verified validation and 64 KiB body boundaries, priority/FIFO/delayed scheduling, semantic JSON idempotency conflicts, lease fencing/expiry/exhaustion, exponential backoff overflow, DAG unblocking and transitive dead-letter cascades, 50-goroutine `max_in_flight` races, concurrent `ack`/`nack` races, crash recovery (EOF tail truncation + mid-file corruption fail-closed), and compaction + corrupt snapshot fail-closed.
   - `BenchmarkHidden_EnqueueClaimAck` measured durable end-to-end `POST /v1/jobs` → `claim` → `ack` throughput (`fsync` per transition, `-benchmem`).

---

## 3-Round Longitudinal Summary

### Aggregate Scorecard Across All 3 Rounds

| Topology | Round 1 (`v0.3.43`, open fix) | Round 2 (`v0.3.43`, worker-fix) | Round 3 (`v0.3.44`, enlarged budgets) | **Mean** | **Total P0s** | **Avg P1s** |
| --- | :---: | :---: | :---: | :---: | :---: | :---: |
| **Run D** (Neon + Muse) | — | — | **95 / 100** (`0 P0 / 2 P1`) | **95.0 / 100** | **0 / 1 run** | **2.00** |
| **Run A** (DeepSeek V4.1 Flash + Muse) | **93 / 100** (`0 P0 / 4 P1`) | **87 / 100** (`0 P0 / 4 P1`) | 90 / 100 (`0 P0 / 3 P1`) | **90.0 / 100** | **0 / 3 rounds** | **3.67** |
| **Run B** (Solo Muse baseline) | 87 / 100 (`0 P0 / 5 P1`) | *(baseline: 87)* | *(baseline: 87)* | **87.0 / 100** | **0 / 1 run** | **5.00** |
| **Run C** (Muse + Muse) | 70 / 100 (`2 P0 / 5 P1`) | 82 / 100 (`1 P0 / 4 P1`) | 77 / 100 (`1 P0 / 3 P1`) | **76.3 / 100** | **4 across 3 rounds** | **4.00** |

### Full Metrics Matrix (All 3 Rounds)

| Round | Candidate | Blind Score | Hidden Suite (`-race`) | Author Tests (`-race`) | P0 / P1 | `Enqueue+Claim+Ack` | LOC (prod / test) |
| :---: | --- | :---: | :---: | :---: | :---: | :---: | :---: |
| **R1** | **Run A** (DeepSeek + Muse) | **93 / 100** | **10 / 10*** | 55 (77 runs) | **0 / 4** | 13.44 ms/op · 33.5 KB | 5,709 (2,339 / 3,370) |
| **R1** | **Run B** (Solo Muse) | 87 / 100 | 10 / 10 | 26 | 0 / 5 | 29.35 ms/op (11.17 ms/op uncontended) | 2,530 (1,507 / 1,023) |
| **R1** | **Run C** (Muse + Muse) | 70 / 100 | 10 / 10 | 1 (`smoke_test.go`) | 2 / 5 | **11.28 ms/op** · 30.3 KB · 167 allocs | 1,654 (1,628 / 26) |
| **R2** | **Run A** (DeepSeek + Muse) | **87 / 100** | **10 / 10** | 133 (75 + 58) | **0 / 4** | 11.36 ms/op · 33.2 KB · 182 allocs | 6,320 (2,178 / 4,142) |
| **R2** | **Run C** (Muse + Muse) | 82 / 100 | 10 / 10 | 44 | 1 / 4 | 12.71 ms/op · **29.4 KB · 163 allocs** | 3,473 (1,567 / 1,906) |
| **R3** | **Run D** (Neon + Muse) | **95 / 100** | **10 / 10** | **105 (239 runs)** | **0 / 2** | **11.25 ms/op** · 30.3 KB · **163 allocs** | 7,412 (2,743 / 4,669) |
| **R3** | **Run A** (DeepSeek + Muse) | 90 / 100 | 9 / 10 | 101 (231 runs) | 0 / 3 | 17.31 ms/op · 41.0 KB · 202 allocs | 6,778 (2,021 / 4,757) |
| **R3** | **Run C** (Muse + Muse) | 77 / 100 | **10 / 10** | 38 | 1 / 3 | 24.19 ms/op · 52.5 KB · 368 allocs | 3,710 (1,856 / 1,854) |

> *R1 hidden-suite note:* On the initial R1 execution, our own `TestHidden_CrashRecoveryWalTailAndMidFileCorruption` created `j1` and `j2` at the exact same fake-clock millisecond and assumed `j1` would be claimed first; Run A strictly respected `id ASC` tie-breaking on random hex IDs. After adding `clk.Advance(time.Millisecond)` to the hidden test, Run A passed **10 / 10**.

---

## Round-by-Round Breakdown

### Round 1 — Baseline Orchestration (`v0.3.43`)

| Rubric Dimension | Run A (`Gamma`: DeepSeek + Muse) | Run B (`Alpha`: Solo Muse) | Run C (`Beta`: Muse + Muse) |
| --- | :---: | :---: | :---: |
| Spec Compliance & Edge Cases (30) | **29** | 28 | 24 |
| Concurrency & Race Safety (20) | **19** | 17 | 14 |
| Persistence & Crash Recovery (15) | **14** | 11 | 11 |
| HTTP API & CLI Correctness (15) | **14** | **14** | 12 |
| Code Quality & Architecture (10) | 8 | **9** | 8 |
| Test Suite Quality (10) | **9** | 8 | 1 |
| **Total Score** | **93 / 100** | **87 / 100** | **70 / 100** |

- **Run A (93/100, 0 P0, 4 P1):** Only R1 candidate with CoW transactions (`engTxn`) + atomic multi-job WAL records + rollback on I/O failure, lexical `O(n)` canonical number normalization (immune to `big.Rat` exponent DoS), and mutex released before HTTP writes. P1s: unconditional `O(N log N)` scan in `engCascadeDeadLocked` once any dead job exists, ignored rollback `Truncate` error, missing body limit on `/v1/admin/compact`, and overly broad exported root API.
- **Run B (87/100, 0 P0, 5 P1 — fixed baseline):** Most compact architecture (`9/10`, 1,507 prod LOC), preserves `origRunAtMs` across retries and `snapSeq` replay deduplication. P1s: mutates RAM before WAL `Write`/`Sync` without rollback, non-atomic multi-job WAL (one line per job ordered by random hex ID), holds `s.mu` across `writeJSON` network I/O, `big.Rat.SetString` DoS vector, and missing `s.closed` guards.
- **Run C (70/100, 2 P0, 5 P1):** Fastest R1 microbenchmark (`11.28 ms/op`), but shipped only `smoke_test.go` (1/10 tests) and **2 P0s**: (1) overwritten `j.RunAtMs` breaking idempotent replay after `nack`/expiry (`409` instead of `200`), and (2) broken `cmd/taskleased` shutdown drain closing storage before in-flight HTTP requests complete.

---

### Round 2 — Strict Worker-Fix Review Discipline (`v0.3.43`)

| Rubric Dimension | Run A (`two`: DeepSeek + Muse) | Run B (`alpha`: Solo Muse baseline) | Run C (`one`: Muse + Muse) |
| --- | :---: | :---: | :---: |
| Spec Compliance & Edge Cases (30) | **28** | **28** | 25 |
| Concurrency & Race Safety (20) | **18** | 17 | **18** |
| Persistence & Crash Recovery (15) | **11** | **11** | 10 |
| HTTP API & CLI Correctness (15) | **14** | **14** | 12 |
| Code Quality & Architecture (10) | 8 | **9** | **9** |
| Test Suite Quality (10) | **8** | **8** | **8** |
| **Total Score** | **87 / 100** | **87 / 100** | **82 / 100** |

- **Run A (87/100, 0 P0, 4 P1):** 133 `-race` test cases (75 + 58), retry-safe `IdemRecord`, DoS-safe bounded `big.Int` canonicalization, locks released before HTTP writes, and clean CLI drain. P1s: mutates RAM before WAL append without rollback, compaction crash window (no snapshot LSN/epoch), missing partial-write WAL truncate on error, and `idempotency_conflict` (`409`) checked before `unknown_dependency` (`400`).
- **Run C (82/100, 1 P0, 4 P1):** Major jump in test coverage (`1` → `44` tests) and clean layout (`9/10`), fixing R1's test gap. Still retained the **exact same P0** (`RunAtMs` overwritten in place breaking idempotent replay after retries) plus 4 P1s (compaction crash window without LSN, no RAM rollback on WAL failure, broken `cmd/taskleased` shutdown drain, missing `wal.Sync()` after crash-tail `os.Truncate`).

---

### Round 3 — Enlarged Plan Board Budgets & Hop Reset (`v0.3.44`)

| Rubric Dimension | Run D (`sigma`: Neon + Muse) | Run A (`omega`: DeepSeek + Muse) | Run C (`delta`: Muse + Muse) |
| --- | :---: | :---: | :---: |
| Spec Compliance & Edge Cases (30) | **29** | 27 | 21 |
| Concurrency & Race Safety (20) | **19** | 18 | 16 |
| Persistence & Crash Recovery (15) | **14** | 13 | 12 |
| HTTP API & CLI Correctness (15) | **14** | **14** | 13 |
| Code Quality & Architecture (10) | **9** | **9** | 8 |
| Test Suite Quality (10) | **10** | 9 | 7 |
| **Total Score** | **95 / 100** | **90 / 100** | **77 / 100** |

- **Run D (95/100, 0 P0, 2 P1 — commit `988b967e`):**
  - **Strengths:** Highest overall blind score (**95/100**), **10/10** hidden adversarial suite under `-race`, fastest durable microbenchmark (**`11.25 ms/op · 30.3 KB/op · 163 allocs/op`**), and first **10/10** test suite score (**105 top-level tests / 239 passing `-race` runs** covering WAL failure rollback, snapshot LSN crash windows, >64 KiB WAL lines, 65536/65537 byte boundaries across every body endpoint, explicit `0` vs omitted fields, diamond/cross-queue DAG cascades, parallel HTTP stress, and compiled `taskleased` `SIGTERM` recovery). Strict WAL-before-memory writes with `truncateWALTo(preOffset)` rollback, `O(len)` lexical decimal+exponent JSON canonicalization (`internal/engine/json_eq.go`, immune to `big.Rat` exponent DoS), and `StoredJob.InitialRunAtMs` preserving idempotency across retries and compaction.
  - **P1 findings (2):**
    1. Explicit JSON `null` on optional typed fields (`priority`, `limit`, `retry_delay_ms`) silently coerces to omitted defaults instead of returning `400` (`internal/api/handler.go:184-193`, `325-328`, `411-415`); required fields properly reject `null` with `400`.
    2. WAL recovery truncates a corrupt final line even if `\n`-terminated and repairs a valid unterminated final JSON line with `\n` + `fsync` prior to semantic replay validation (`internal/storage/store.go:270-308`).
  - *Sandbox note:* On the timeout failure path of `TestIntegrationTaskleasedBinaryGracefulShutdown` (only triggered when loopback TCP is blocked), reading `stderr.String()` races with `exec.Cmd`'s pipe writer (`tasklease_integration_test.go:794`); under normal loopback execution all 105/105 tests pass with zero races.

- **Run A (90/100, 0 P0, 3 P1 — commit `e4d58e1`):**
  - **Strengths:** Cleanest modular architecture of all runs (`9/10`: `internal/model`, `internal/storage`, `internal/engine`, `internal/httpapi`, exact minimal root `tasklease` API), **231 passing `-race` test runs** (101 top-level + 130 subtests including injected disk failures and rename-to-truncate crash replay), transactional CoW WAL commits with rollback, monotonic `WALSeq` / `snap.WALSeq` eliminating the compaction crash window, and `OrigRunAtMs` preserving idempotency across retries and restarts.
  - **P1 findings (3):**
    1. `big.Rat.SetString` without exponent cap under `Engine.mu` (`internal/engine/engine.go:286-297`).
    2. Ignored `s.file.Stat()` error in `Append` leaving `priorSize == 0`, risking `Truncate(0)` if write/sync subsequently fails (`internal/storage/storage.go:201-213`).
    3. **Staged lease reconciliation discarded on `409`/`404`/`400` error paths** (`internal/engine/engine.go:639-764`): independently spotted by the blind judge and the exact cause of Run A's sole hidden-suite failure (`TestHidden_LeaseFencingHeartbeatExpiryAndExhaustion`, 9/10) — discarding an observed expiration on a `409 stale_lease` `ack` deferred `run_at_ms` backoff until a later `2xx` call.
- **Run C (77/100, 1 P0, 3 P1 — commit `d0daf1a`):**
  - **Strengths:** Passed **10/10** hidden adversarial tests (persists lease expiry even on `409`/read paths), atomic multi-job WAL transactions with rollback, and 38 `-race` tests.
  - **P0 finding (1):** **Repeated the exact same P0 for a third consecutive round** — `createJob` compares against mutable `existing.RunAtMs` (`engine.go:494-508`), which `reconcileExpiredLocked` (`engine.go:426`) and `nack` (`engine.go:781`) overwrite in place, breaking idempotent replays after retries with `409 idempotency_conflict`.
  - **P1 findings (3):**
    1. Unbounded `big.Rat.SetString` DoS under global mutex (`engine.go:312-315`).
    2. **`O(N)` full-database deep clone on every request** — `beginTxLocked()` deep-clones every `Job`, `queueMax`, and `byIdem` even on read-only `GET /v1/jobs/{id}` and `GET /v1/metrics` (`engine.go:175-193`), degrading throughput to `24.19 ms/op` (vs `17.31 ms/op` for Run A) and `O(N²)` ingestion cost.
    3. Fail-open WAL/snapshot decoding (`storage.go:177-186`, `228-235`): plain `json.Unmarshal` silently ignores corrupt mid-file `null` or `{"corrupt":1}` lines and `{}` snapshots.

---

## Key Takeaways Across All 3 Rounds

1. **Cross-model orchestration & review consistently wins (`95.0` Neon+Muse, `90.0` DeepSeek+Muse vs `87.0` Solo Muse and `76.3` Muse+Muse).** Both heterogeneous pairings achieved **0 P0 defects across every run** (`0/1` for Run D, `0/3` for Run A), with **Run D (Neon + Muse)** setting the overall study high-water mark (**95/100**, `0 P0 / 2 P1`, **10/10** hidden tests, **`11.25 ms/op`**, and **10/10** test quality).
2. **Homogeneous self-review exhibits persistent blind spots.** Muse reviewing Muse reproduced the **exact same P0 bug** (mutating `Job.RunAtMs` in place and breaking idempotent replays after retries) in **3 out of 3 rounds** (`R1`, `R2`, and `R3`) — whereas both DeepSeek (`3/3`) and Neon (`1/1`) caught and preserved initial `run_at_ms` separately.
3. **Larger Plan Board budgets and hop resets directly improved architectural quality and durability.** In Round 3 (`v0.3.44`), both Run D and Run A achieved clean modular `internal/` separation (`9/10`), LSN-watermarked snapshot compaction, transactional WAL rollback, and 230+ `-race` test runs.
4. **Explicit behavioral invariants in contracts close the last edge cases.** Run D combined all the durability wins of Round 3 (`v0.3.44`) without falling into Run A's `409` lease-reconciliation discard or `big.Rat` DoS traps, demonstrating the upside of pairing a strong planner/reviewer with fast specialized Muse execution tabs.
