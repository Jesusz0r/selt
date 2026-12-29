---
name: multi-agent-coordination
description: Choose subagents vs interactive sessions/tabs, coordinate via Plan Board contracts, enforce worker review loops, and safely close finished tabs.
---

# Multi-Agent Coordination

> **Tool parity:** Examples below use Selt Agent syntax (`sessions(action=...)` + `handoff`). External CLIs (Claude Code, Codex, Muse Code, Grok, Gemini/`agy`) use the matching `selt` MCP tools (`plan_add`, `plan_claim_next`, `plan_wait`, `plan_submit_review`, `plan_complete`, `plan_dispatch`, `board_read`, `board_post`, `board_delete`, `claims_*`, `sessions_*`, `inbox_read`, `handoff`) or `selt` CLI equivalents (run `selt tools`).

## Level 0 → 1 → 2 Escalation Ladder

| Level | When to use | Tool | Key behavior |
| --- | --- | --- | --- |
| **Level 0 — Do it directly** | Trivial 1–2 file lookups/greps, small local edits, or tightly coupled single-file steps | Built-in tools | Keep trivial work direct without delegation overhead. |
| **Level 1 — Silent background subagent** | Proactively when work splits into 2+ independent subtasks (parallel research, security/code audits, benchmarks/tests, disjoint file edits) or broad exploration that would clutter main context | `spawn_subagent` | Batch independent calls in one turn. Results auto-deliver before settle (never poll). Use `read_only=true` for research/audits (also supported in `/plan`) and `paths` for exclusive write claims. Cannot message siblings or post to the Plan Board. |
| **Level 2 — Interactive worker tabs + Plan Board** | Proactively for multi-layer features with 2+ independent branches, long-running streams that benefit from visible tabs/sibling coordination, external CLIs (`claude`, `codex`, `grok`, `gemini`/`agy`, `muse`), or when the user asks for separate sessions | `handoff` + `sessions` (or MCP `plan_dispatch`) | Opens visible Selt tabs. Supports live `sessions(action="send")`, Plan Board DAG tasks (`plan_add`, `plan_claim_next`, `plan_wait`, `plan_submit_review`, `plan_complete`), and notes (`board_read`/`board_post`). Pass `focus=false` for parallel workers and optional `paths` for upfront file claims. |

## Worker Sizing & Model Diversity

- Compute `parallel_width` = maximum number of independent, non-overlapping branches that can execute concurrently (disjoint write paths, no unmet `depends_on`).
- If a task starts with one quick scoping decision followed by 2+ independent tracks (e.g. safety audit + benchmark, or backend + frontend), settle that decision briefly and fan out right away instead of serializing the whole task.
- Use `spawn_subagent` for silent parallel fan-out; use Plan Board + `handoff(focus=false, paths=[...])` (or MCP `plan_dispatch`) up to `parallel_width` tabs when branches need visible tabs or cross-session coordination.
- **Prefer model/CLI diversity between executor and reviewer when available:** Using a different model or CLI for adversarial review than for implementation catches blind spots (concurrency, crash recovery, security/DoS) that homogeneous self-review misses.

## Contract-First & Shared-Package Hygiene

1. Before launching parallel tabs (`handoff`) or editing subagents (`spawn_subagent`) that touch shared APIs, types, routes, or schemas, publish the exact shared contracts on the Plan Board with `sessions(action="board_post", kind="contract", topic="contract:<area>", message="...")` (or include exact signatures verbatim in each subagent brief).
2. Workers must follow published contracts verbatim — never invent duplicate local types or conflicting payload shapes. `plan_claim_next`, `plan_claim`, and `TaskUnblocked` automatically attach published contracts and decisions.
3. **Avoid compile/symbol collisions in shared packages:** Contracts for parallel workers sharing one package/crate must specify exact file ownership, shared exported symbols, and distinct test-helper prefixes (e.g. per-module prefixes) so parallel workers do not redeclare identical helpers or break sibling builds.
4. **Never edit a sibling's files when blocked:** If a worker's compile/test run is temporarily blocked by a sibling's in-flight edit outside its owned `paths`, do not touch the sibling's files — verify scoped packages/files or enter `plan_wait` on the blocking `task_id` and notify the peer if needed.
5. **Control Plan Board noise:** Use `kind="contract"` / `kind="decision"` for durable specs (pinned in peer briefings), use `kind="status"` with `broadcast=false` for passive progress updates so active workers are not interrupted mid-turn, and use `notify_terminals=[...]` for targeted notices.

## Required Worker Brief (`handoff`)

Every delegated worker brief must include:
- Exact `task_id`, owned `paths`, and explicit boundary not to edit files outside those paths.
- Exact Plan Board `contract:*` topic(s) to read and follow verbatim.
- Concrete **test & verification deliverable** (unit + edge-case + race/concurrency tests for its owned subsystem, exit code 0 — never settle for only a pre-existing smoke test).
- Explicit hand-back rule: call `plan_submit_review` (not `plan_complete(outcome="done")`) when ready, and remain idle for review feedback.

## Standard Multi-Worker Loop

1. **Orchestrator seeds tasks:** Call `sessions(action="plan_add", tasks=[{ id, text, paths, depends_on, model? }], replace=...)`.
2. **Orchestrator launches workers:** Spawn up to `parallel_width` tabs with `handoff(target=..., focus=false, paths=[...], prompt="...")` (or MCP `plan_dispatch`).
3. **Worker claims task:** Call `sessions(action="plan_claim_next")` (or `plan_claim`) to atomically claim an unblocked task and acquire its file claims.
4. **Worker reads contracts:** Call `sessions(action="board_read")` before editing shared boundaries.
5. **Worker implements & tests:** Make scoped edits within claimed paths, write thorough tests for the owned subsystem, and run relevant checks.
6. **Worker publishes any new contracts:** Call `sessions(action="board_post", kind="contract", topic="contract:<area>", message="...", notify_terminals=[...])`. Named topics upsert case-insensitively; `general` appends.
7. **Worker submits for review (never self-approves):** Call `sessions(action="plan_submit_review", task_id="...", reviewer_terminal_id="...", summary="...")` — this releases file claims and notifies the reviewer. Only the coordinator/reviewer marks `plan_complete(outcome="done" | "reopen")` after auditing.

## StandBy Protocol (`plan_wait`)

When a worker or orchestrator cannot proceed until specific Plan Board tasks finish:

1. Call `sessions(action="plan_wait", task_ids=["..."], reason="...")` to register an explicit wait dependency.
2. Notify the blocking peer directly if action is needed via `sessions(action="send", terminal_id="..." | session_id="...", message="...")` (no empty acknowledgments).
3. Conclude your turn cleanly (idle turn — never poll in a loop).
4. Resume automatically when the host delivers the `TaskUnblocked` wakeup.

## Coordinator Review & Integration Gate

- **Audit actual code and tests, not just summaries.** When workers submit for review, inspect both `Touched files` / check summaries **and** read the modified production and test files on disk line by line against the spec and published contracts. Do not approve a task merely because it compiles or passes a smoke test — verify edge cases, concurrency/races, error/crash paths, and that every worker wrote real tests for its owned subsystem.
- **Run full integration verification.** Review cross-module imports, exports, and contract shapes, and run the full build, lint/vet, and test suite (exit 0) in the coordinator session.
- **Route fixes back to the owning worker tab.** Keep worker tabs open and send every review finding or failing check (`file:line`, expected vs. actual behavior, and required test) back to the owning open tab (`sessions(action="send", terminal_id=..., notify_on_done=true, message=...)` + `sessions(action="plan_complete", task_id=..., outcome="reopen", message=...)`) so the worker holding warm context implements the fix and re-verifies. Only patch directly in the coordinator for small cross-module glue outside any worker's owned paths or if the owning tab is already closed/dead.
- **Cap review-fix rounds (max 2–3 per worker):** Repeat review + verification until zero P0/P1 issues remain. If the same P0/P1 defect persists after 2 fix rounds on one tab, stop ping-ponging — respawn a fresh worker (ideally with a different model/CLI) or surface the exact blocker.

## Tab Closure Lifecycle

- **Keep tabs open while reviewing or fixing.** Leave handed-off tabs open during code review, verification, and follow-up rounds so they retain warm context.
- **Close only after verification.** Call `sessions(action="close", terminal_id="..." | session_id="...")` only after the task is marked `done` and full integration checks pass. Agents may only close their own descendant sub-sessions (or orphaned sub-sessions from a primary session); primary sessions are user-owned and cannot be closed by agents.
- **Reserve `force=true` for cancellations.** Never pass `force=true` on a healthy running worker unless you are intentionally cancelling or aborting it.
- **Clean up obsolete notes when wrapping up.** Delete stale Plan Board notes with `sessions(action="board_delete")` when finishing a workflow (Selt also auto-cleans agent-authored notes once all sessions in the project finish).
