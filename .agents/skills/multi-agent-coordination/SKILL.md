---
name: multi-agent-coordination
description: Choose subagents vs interactive sessions/tabs, coordinate via Plan Board contracts, and safely close finished tabs.
---

# Multi-Agent Coordination

## Choosing the right tool

| Need | Tool | Key behavior |
| --- | --- | --- |
| Silent background subtask integrated into your current turn (read/search/audit or isolated file edits) | `spawn_subagent` | Max 4 concurrent; batch in one turn for parallel work. Use `read_only=true` for research/audits and `paths` for exclusive write claims. Results auto-deliver before settle; never poll. Non-interactive and cannot message siblings or post to the Plan Board. |
| Separate visible terminal tab, interactive user supervision, native Selt core agent (`target="agent"`, default), external CLI (`claude`, `codex`, `grok`, `gemini`/`agy`, `muse`), or peer/Plan Board coordination | `handoff` | Opens an interactive Selt tab. Defaults to Selt's native core agent (`target="agent"`), which supports live `sessions(action="send")` and Plan Board (`board_read`/`board_post`) coordination; external CLIs are non-messageable. Pass `focus=false` for parallel tabs. Defaults to `notify_parent=true` so the child reports back on completion. |
| Inspect, message, coordinate, or close existing sessions/tabs | `sessions` | `list`/`search`/`read`/`board_read` are `/plan`-safe. `send` and `board_post` coordinate live native Selt core agent tabs (`target="agent"`). `close` retires a finished tab. Does not spawn new tabs. |

## Coordinating parallel tabs

1. **Publish shared contracts on the Plan Board.** Use `sessions(action="board_post", topic="contract:METHOD /path", message="...")` to record API shapes, schemas, or ownership decisions. Named topics upsert case-insensitively; `general` appends.
2. **Read before integrating.** Workers call `sessions(action="board_read")` to stay aligned with sibling contracts before editing shared boundaries.
3. **Send targeted follow-ups directly.** Use `sessions(action="send", session_id="...", message="...")` (or `terminal_id`) for one-to-one redirects, review feedback, or follow-up fixes. Do not send empty acknowledgments.

## Tab closure lifecycle

- **Keep tabs open while reviewing or fixing.** Leave handed-off tabs open during code review, verification, and potential follow-up rounds so they retain warm context.
- **Close only after verification.** Call `sessions(action="close", terminal_id="..." | session_id="...")` only after the tab's work is verified and no follow-up fixes are needed. Agents may only close their own descendant sub-sessions (or orphaned sub-sessions from a primary session); primary sessions are user-owned and cannot be closed by agents.
- **Reserve `force=true` for cancellations.** Never pass `force=true` on a healthy running worker unless you are intentionally cancelling or aborting it.
- **Clean up obsolete notes when wrapping up.** Delete stale Plan Board notes with `sessions(action="board_delete")` when finishing a workflow (Selt also auto-cleans agent-authored notes once all sessions in the project finish).
