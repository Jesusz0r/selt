---
name: multi-agent-coordination
description: Choose subagents vs interactive sessions/tabs, coordinate via Plan Board contracts, and safely close finished tabs.
---

# Multi-Agent Coordination

## Level 0 → 1 → 2 Escalation Ladder

| Level | When to use | Tool | Key behavior |
| --- | --- | --- | --- |
| **Level 0 — Do it directly** | Trivial 1–2 file lookups/greps, small local edits, or tightly coupled single-file steps | Built-in tools | Keep trivial work direct without delegation overhead. |
| **Level 1 — Silent background subagent** | Proactively when work splits into 2+ independent subtasks (parallel research, security/code audits, benchmarks/tests, disjoint file edits) or broad exploration that would clutter main context | `spawn_subagent` | Batch independent calls in one turn. Results auto-deliver before settle (never poll). Use `read_only=true` for research/audits (also supported in `/plan`) and `paths` for exclusive write claims. Cannot message siblings or post to the Plan Board. |
| **Level 2 — Interactive worker tabs + Plan Board** | Proactively for multi-layer features with 2+ independent branches, long-running streams that benefit from visible tabs/sibling coordination, external CLIs (`claude`, `codex`, `grok`, `gemini`/`agy`, `muse`), or when the user asks for separate sessions | `handoff` + `sessions` | Opens visible Selt tabs. Default `target="agent"` supports live `sessions(action="send")`, Plan Board tasks (`plan_add`, `plan_claim_next`, `plan_wait`, `plan_complete`), and notes (`board_read`/`board_post`). Pass `focus=false` for parallel workers and optional `paths` for upfront file claims. |

## Worker Sizing Rule

- Compute `parallel_width` = maximum number of independent, non-overlapping branches that can execute concurrently (disjoint write paths, no unmet `depends_on`).
- If a task starts with one quick scoping decision followed by 2+ independent tracks (e.g. safety audit + benchmark, or backend + frontend), settle that decision briefly and fan out right away instead of serializing the whole task.
- Use `spawn_subagent` for silent parallel fan-out; use Plan Board + `handoff(focus=false, paths=[...])` (up to `parallel_width` tabs) when parallel branches need visible tabs or cross-session coordination.

## Contract-First Before Parallel Fan-Out

1. Before launching parallel tabs (`handoff`) or editing subagents (`spawn_subagent`) that touch shared APIs, types, routes, or schemas, publish the exact shared contracts on the Plan Board with `sessions(action="board_post", kind="contract", topic="contract:<area>", message="...")` (or include exact signatures verbatim in each subagent brief).
2. Workers must follow published contracts verbatim — never invent duplicate local types or conflicting payload shapes. `plan_claim_next`, `plan_claim`, and `TaskUnblocked` automatically attach published contracts and decisions.
3. Contract and decision notes stay pinned ahead of general/status chatter in spawned peer briefings.

## Standard Multi-Worker Loop

1. **Orchestrator seeds tasks:** Call `sessions(action="plan_add", tasks=[{ id, text, paths, depends_on, model? }], replace=...)`.
2. **Orchestrator launches workers:** Spawn `parallel_width` tabs with `handoff(target="agent", focus=false, paths=[...], prompt="...")`.
3. **Worker claims next ready task:** Call `sessions(action="plan_claim_next")` to atomically claim an unblocked task.
4. **Worker reads contracts:** Call `sessions(action="board_read")` before editing shared boundaries to stay aligned with sibling contracts.
5. **Implement & verify:** Make scoped edits within claimed paths and run relevant checks.
6. **Publish shared contracts:** Call `sessions(action="board_post", kind="contract", topic="contract:METHOD /path", message="...", notify_terminals=[...])` to record API shapes, schemas, or ownership decisions. Named topics upsert case-insensitively; `general` appends.
7. **Complete or loop:** Call `sessions(action="plan_complete", task_id="...", outcome="done")` (or `task_index`/`task_text`). Repeat from step 3 while ready tasks remain.

## StandBy Protocol (`plan_wait`)

When a worker or orchestrator cannot proceed until specific Plan Board tasks finish:

1. Call `sessions(action="plan_wait", task_ids=["..."], reason="...")` to register an explicit wait dependency.
2. Notify the blocking peer directly if action is needed via `sessions(action="send", terminal_id="..." | session_id="...", message="...")` (no empty acknowledgments).
3. Conclude your turn cleanly (idle turn — never poll in a loop).
4. Resume automatically when the host delivers the `TaskUnblocked` wakeup.

## Coordinator Integration Gate

- When all handed-off siblings or editing subagents complete, inspect the verified `Touched files` and child shell-check summaries before responding or closing tabs.
- Review cross-module imports, exports, and contract shapes, and run a full integration build/typecheck/test check (exit 0) in the coordinator session.
- If an integration check fails, send targeted fixes to the owning open tab (`sessions(action="send", ...)`) or fix directly, then re-run the integration check before closing tabs.

## Tab closure lifecycle

- **Keep tabs open while reviewing or fixing.** Leave handed-off tabs open during code review, verification, and potential follow-up rounds so they retain warm context.
- **Close only after verification.** Call `sessions(action="close", terminal_id="..." | session_id="...")` only after the tab's work is verified and no follow-up fixes are needed. Agents may only close their own descendant sub-sessions (or orphaned sub-sessions from a primary session); primary sessions are user-owned and cannot be closed by agents.
- **Reserve `force=true` for cancellations.** Never pass `force=true` on a healthy running worker unless you are intentionally cancelling or aborting it.
- **Clean up obsolete notes when wrapping up.** Delete stale Plan Board notes with `sessions(action="board_delete")` when finishing a workflow (Selt also auto-cleans agent-authored notes once all sessions in the project finish).
