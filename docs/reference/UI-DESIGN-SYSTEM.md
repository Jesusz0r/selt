# UI Design System — Mineral Precision

Canonical visual direction for Selt desktop UI panels (`apps/selt`). New panels and redesigns of existing panels should follow this reference so the app reads as one cohesive product across all four themes (`dark`, `light`, `high-contrast`, `atom`).

Canonical shipped reference implementation:
- Right-side pane: [`apps/selt/src/plan_board_view.rs`](../../apps/selt/src/plan_board_view.rs) (state/mutations in [`apps/selt/src/plan_board_panel.rs`](../../apps/selt/src/plan_board_panel.rs))
- Bottom Activity strip: [`apps/selt/src/activity_pane.rs`](../../apps/selt/src/activity_pane.rs) (`ActivityTab::Plan`)

---

## 1. Principles

1. **Quiet layered surfaces over box soup.** Avoid stacking `1px` borders around every row, pill, badge, and button. Group items using surface tone shifts (`bg` → `bg_panel` → `bg_raised`), subtle hairlines, and whitespace.
2. **Progressive disclosure.** Hide dormant or zero-state controls (e.g., show `Schedules` only when scheduled tasks exist; show `Dispatch Batch` as a primary accent CTA only on the `Tasks` tab when pending tasks exist). Keep secondary tools inside the tab that uses them.
3. **Clear surface roles.**
   - **Bottom Activity drawer (`activity_pane.rs`)**: read-only live pulse. Show what is actively working right now, concise recent activity/messages, honest counts, and a pinned right-side `<Pane> ↗` navigation link. Do not place mutation/toggle buttons in the drawer.
   - **Right-side panes (`*_view.rs` / `*_panel.rs`)**: full workspace for inspection, filtering, and actions. Use a single unified header and architectural underline sub-tabs whenever a pane covers multiple views.

---

## 2. Surfaces, Hairlines & Cards (`SeltPalette`)

Always read colors from `SeltPalette` (`crates/selt-editor/src/kit.rs`, re-exported via `apps/selt/src/theme.rs`). Never hardcode hex values in view code.

| Token | Role |
| --- | --- |
| `p.bg` | Pane canvas background and bottom drawer content ground |
| `p.bg_panel` | Headers, sub-tab bar, grouped hairline containers, rich cards |
| `p.bg_raised` | Soft borderless pills, active filter chips, secondary buttons |
| `p.bg_hover` | Interactive row/button hover fill |
| `p.border` | Outer pane shell, bottom border of sub-tab bar, text inputs |
| `p.border.alpha(0.55)` | Outer hairline of grouped containers and default rich cards |
| `p.border.alpha(0.45)` | Internal `1.0px` row dividers |

### Hairline lists vs. rich cards

- **Dense homogeneous lists** (sessions, tasks, messages, checks, file claims): wrap rows in a single clipped hairline container:
  ```rust
  col()
      .w_full()
      .min_w(0.0)
      .radius(radius::MD)
      .continuous_corners()
      .clip_rounded(radius::MD)
      .fill(p.bg_panel)
      .border(1.0, p.border.alpha(0.55))
  ```
  Separate rows with `el().w_full().h(1.0).fill(p.border.alpha(0.45))` sibling dividers when `idx > 0`.
- **Rich prose / contract / alert items** (shared notes, approvals, load errors): use individual clipped cards with generous padding (`px(14.0).py(12.0)`), `gap(10.0)` between cards (pane body `padding(16.0)`), and clean uniform hairline borders (`p.border.alpha(0.55)`, or semantic `alpha(0.35)` on alerts/blockers) without colored left border stripes.
- **Empty states**: calm rounded `p.bg_panel` card (`px(16.0).py(40.0)`, `gap(6.0)`) with `p.border.alpha(0.55)`, centered title (`13.0 / 500`, `p.text`), and concise muted guidance (`12.0 / 400`, `p.text_dim.alpha(0.65)`).

---

## 3. Semantic Color & Directional Accents

Reserve saturated color for state and meaning; keep chrome monochrome.

| Meaning | Accent / Text | Soft Fill | Subtle Wash / Border |
| --- | --- | --- | --- |
| Active / Working / Contract | `p.accent` | `p.accent.alpha(0.12..0.14)` | Row wash `p.accent.alpha(0.04..0.05)` |
| Done / Pass / Decision | `p.green` | `p.green.alpha(0.12)` | Uniform hairline `p.border.alpha(0.55)` |
| Review / Warning / Paused | `p.yellow` | `p.yellow.alpha(0.14)` | Row wash `p.yellow.alpha(0.04)`, alert border `p.yellow.alpha(0.35)` |
| Failed / Error / Blocker | `p.red` | `p.red.alpha(0.14)` | Outer border `p.red.alpha(0.35)` |
| Reviewer / Secondary peer | `p.purple` | `p.purple.alpha(0.14)` | — |
| Neutral / Status / Default | `p.text_dim` | `p.bg_raised` | `p.border` |

- **Multi-peer badges**: rotate deterministically across `[p.accent, p.purple, p.green, p.orange]` (`peer_badge_color` in `plan_board_view.rs`) so sibling agents are visually distinguishable without manual configuration.
- **Badges & status pills**: use borderless soft tinted fills (`radius(999.0)` for status/count pills, `radius(4.0)` for kind/alias tags). Avoid bordered badge boxes.
- **No colored left borders on cards**: keep card borders uniform and quiet; convey semantic state through borderless tinted kind/status pills and subtle surface washes (`alpha(0.04..0.05)`). (The `1.0px` `p.border` vertical rail inside indented tree children is a hierarchy connector, not a card border.)

---

## 4. Chrome, Headers & Navigation

### Single unified pane header (`h(42.0)`)

- Never stack two header toolbars above the content.
- `px(16.0)`, `gap(10.0)`, `fill(p.bg_panel)`, bottom hairline `border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))`.
- **Left**: pane title (`TextStyle::new(13.0, 600.0)`, `p.text`) + `"·"` (`p.text_dim.alpha(0.55)`) + concise contextual subtitle (`12.0 / 400`, `p.text_dim`). Avoid noise like `(0/0) in-memory`.
- **Right**: optional borderless status toggle pill (e.g., `Collab`, `h(24.0).px(10.0)`, `12.0 / 500`), at most one contextual action button (`ButtonStyle::Primary` only when immediately actionable; otherwise `ButtonStyle::Secondary`), and `panel_close_btn`.

### Architectural underline sub-tabs (`h(36.0)`)

- Use underline tabs instead of bordered pill buttons for multi-view panes.
- `px(16.0)`, `gap(20.0)`, `fill(p.bg_panel)`, `border_sides([0.0, 0.0, 1.0, 0.0], p.border)`, `.scroll_x()`.
- Active tab: `p.text` (`12.0 / 600`), soft accent count pill (`11.0 / 500` `.mono()`, `p.accent.alpha(0.16)` / `p.accent`), and `border_sides([0.0, 0.0, 2.0, 0.0], p.accent)`.
- Inactive tab: `p.text_dim` (`12.0 / 500`), `p.bg_raised` count pill (`11.0 / 500` `.mono()`), transparent bottom border.
- **Smart auto-selection**: store `active_tab: Option<Tab>` so opening a pane picks the most relevant tab automatically until the user selects one explicitly.

### Terminal / Agent tab bar (`h(42.0)`)

- `pl(10.0).pr(8.0)`, `gap(6.0)`, `fill(p.bg_panel)`, bottom hairline `border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))`.
- Full-height underline tabs (`h_full()`, `gap(2.0)` between tabs, no boxed tab borders). Active or renaming tab gets `border_sides([0.0, 0.0, 2.0, 0.0], p.accent)` and `fill(p.accent.alpha(0.04))`; inactive uses transparent bottom border and `hover(p.bg_hover.alpha(0.55))`.
- Keep the tab body (`terminal-tab-{i}`, `.on_press`/`.on_drag`/`.on_secondary_press`) and close button (`terminal-tab-close-{i}`, `size(18.0, 18.0)`) as siblings inside `terminal-tab-wrap-{i}` (never nested `.on_press`).
- Inside each tab: solid `6.0×6.0` status dot, optional borderless shell badge (`h(16.0).px(5.0).radius(4.0).fill(p.bg_raised)`, `9.5 / 600` `.mono()`), and proportional title (`12.0`, `600` active / `500` inactive).
- Right-side controls (`+`, `‹`): quiet borderless `size(26.0, 26.0)`, `radius(6.0)`, `hover(p.bg_hover)`.

### Minimal terminal footer (`32px` Timeline strip)

- The terminal footer no longer hosts `Checks`, `Plan`, `Worldlines`, or `Modified` tabs — those live solely in the `38px` vertical right rail (`Review` carries a numeric modified-file badge and `Review · N modified` tooltip).
- When there are no timeline events, no modified files, and no pending subagent approval, the footer renders at `0px` (`None`).
- **Pending subagent approval banner** (`activity-subagent-approval`): renders directly above the Timeline strip whenever a subagent requires approval.
- **Single-line Timeline bar** (`apps/selt/src/timeline_bar.rs`, `h(32.0)`, `fill(p.bg)`, top hairline `p.border.alpha(0.55)`):
  - Left step/replay controls (`‹` / `▶` / `›`, `size(22.0, 22.0)`, `radius(5.0)`).
  - Scrollable turn-grouped scrub track (`T1`, `T2`, … pills in `p.bg_raised.alpha(0.70)`, `p.accent.alpha(0.08)` for the active turn) with `5×5` start/settled dots, `2.5×7` read/bash ticks, and `3×12` snapshot/error ticks.
  - Right telemetry: `#seq` + truncated event label (`11.0 / 400 .mono()`), compact edit count (`4 ed`), and `Review N ↗` tinted pill when modified files exist.

### TUI composer ("chat box")

- In `crates/selt-agent/src/tui/render.rs`, use a flat top-hairline composer (`───` in `DIM`, or bash tint for `!`), amber `› ` prompt lead on the first row (no rounded `╭─╮ / ╰─╯` box or blank spacer row), and a steady underline `_` cursor (`\x1b[4 q`, restored to `\x1b[0 q` on exit).

### Topbar & Vertical Right Rail (`38px`)

- **Topbar (`h(42.0)`)**: keep strictly global — left cluster (`Explorer` toggle + project/branch pill), center (`Omnibar`), right cluster (`Attention` pill only). Do not place `Editor`, `Preview`, `Schedules`, or `Settings` icon toggles in the topbar (`Settings` lives in the native app menu + `⌘,` + Command Palette).
- **Right Rail (`apps/selt/src/right_rail.rs`, `w(38.0)`)**: symmetrical outer shell (`fill(p.bg)`, `border(1.0, p.border)`, `radius::LG`) hosting the mutually exclusive right-side workspace modes in two groups separated by a `20.0 × 1.0` `p.border.alpha(0.55)` hairline:
  - **Workspace:** `Editor`, `Browser` (`RightPane::Preview`), `Terminal` (`RightPane::Shell`, native non-agent shell tabs via `selt-terminal` with `"shell-"` key prefix; `+` and `Cmd+T` in both Agents and Terminals reuse the unified two-section `New Session` chooser, ordering `Terminals` first when opened from Terminals and `Agents` first when opened from Agents).
  - **Agent & Repo Tools:** `Plan Board`, `Review`, `Checks`, `Worldlines`, `Schedules`.
- Each rail button is `size(28.0, 28.0)`, `radius(7.0)`, `p.accent.alpha(0.14)` / `p.accent` when active, transparent / `p.text_dim` when inactive, with optional `5.5×5.5` semantic status dots. Clicking the active icon collapses the right pane back to `RightPane::None`.
- **Borderless semantic pill badges (`h(18.0).px(6.0).radius(999.0)`, `11.0 / 500`)**:
  - `Plan`: solid `6.0×6.0` `p.accent` lead dot when work is active + `Plan` + optional `N working` tinted pill (`p.accent.alpha(0.14)` / `p.accent`) + secondary count pill (`1/3` `.mono()`, `N notes`, or `N sessions`).
  - `Checks`: `Checks` + optional tinted status pill (`verify_tint.alpha(0.14)` / `verify_tint`).
  - `Timeline`, `Worldlines`, `Modified`: parentheseless `.mono()` count pill (`p.accent.alpha(0.16)` / `p.accent` when active, `p.bg_raised` / `p.text_dim` when inactive).
  - `Close`: quiet faint ghost button (`h(24.0)`, `px(8.0)`, `p.text_dim.alpha(0.65)`).
- Never repeat the tab label as a summary toolbar directly underneath it.
- **Read-only `ACTIVE` strip**: `px(12.0).py(8.0)`, `fill(p.bg)`, top hairline `p.border.alpha(0.55)`, uppercase `ACTIVE` (`11.0 / 500`, `p.text_dim.alpha(0.65)`), `h(24.0).px(10.0)` chips inside `row().grow(1.0).min_w(0.0).center_y().gap(8.0).scroll_x()`, and a pinned right-side ghost `<Pane> ↗` link (`h(24.0).px(8.0)`, `12.0 / 500`).
- **Compact message rows**: `py(4.0)` container (`fill(p.bg)`, top hairline `p.border.alpha(0.55)`), `px(12.0).py(6.0)` rows with `gap(12.0)` and no dividers between rows. Fixed `104.0px` route column with `px(6.0).py(2.0)` `radius(4.0)` `11.0px` `.mono()` badges (`peer_badge_color` for sender, `bg_raised` for recipient) so proportional `12.0px` message prose gets ~75–80% of the width, with `11.0px` `.mono()` elapsed time (`2m`) right-aligned.

---

## 5. Typography, Hierarchy & Interaction

- **Proportional UI font** (`TextStyle::new(size, weight)`):
  - Pane titles: `13.0 / 600`
  - Item/session titles: `12.5–13.0 / 500`
  - Prose, message text, note bodies, task descriptions: `12.0–12.5 / 400`, `p.text.alpha(0.92)`
  - Uppercase micro section headers: `10.0–10.5 / 600`, `p.text_dim.alpha(0.65..0.7)`
- **Monospace (`.mono()`)** strictly for:
  - Topics/slugs, file paths, code commands, revisions (`v2`)
  - Short route aliases (`A`, `C`, `Root`), tab/filter counts, and relative timestamps (`2m` in compact bottom strips, `2m ago` in right-side panes)
- **Two-level metadata on rich cards**:
  - Row 1: primary slug (`12.5 / 600` `.mono()`) + soft kind badge (`px(6.0).py(2.0)`, `12.0 / 500`) + optional `vN` (`12.0 / 400` `.mono()`) + `spacer()` + timestamp (`12.0 / 400`, `p.text_dim.alpha(0.65)`) + quiet ghost actions (`Copy`, `×` at `12.0 / 400`).
  - Row 2: muted author/source (`pt(2.0)`, `12.0 / 400`, `p.text_dim.alpha(0.65)`).
  - Row 3: body (`pt(8.0)`, `12.5 / 400`, `.wrap_anywhere()`; preview truncated at `175` chars or `4` lines).
  - Row 4 (when truncated or expanded): explicit interactive link (`Read full note ▾` / `Show less ▴`, `12.0 / 500`, `p.accent`, `pt(8.0)`). Never hide expansion behind unlabeled clickable body text.
- **No internal plumbing in UI**: never display raw `term-N` IDs, lease names, sidecar paths, or internal protocol strings.
- **Trees & file lists**: represent parent→child relationships with an indented `1.0px` vertical guide rail (`pl(20.0)` child block + `pl(14.0).border_sides([0.0, 0.0, 0.0, 1.0], p.border)`). Collapse path arrays behind an expandable `N file(s) ▾` sibling chip showing short basenames when collapsed and full paths when expanded.

---

## 6. Rune Implementation Rules

- Round and clip containers with `.continuous_corners().clip_rounded(r)` (Rune has no `.clip()` method).
- **Never nest interactive buttons**: do not attach `.on_press(...)` to a parent container that wraps another clickable chip/button (e.g., session focus row vs. `N files ▾` toggle). Place them as siblings inside a layout `row()`.
- Guard narrow panes with `.min_w(0.0)` on flexible text/input children, `.shrink_by(0.0)` on fixed badges/buttons, and `.scroll_x()` on horizontal tab and filter chip strips.
- Render live status dots as solid `6.0×6.0` `p.accent` circles (no continuous CSS-style pulse loop so event-driven Rune stays idle between updates).
- When a panel's view code grows large, separate state/mutations (`*_panel.rs`) from pure Rune rendering (`*_view.rs`). Keep zero blocking FS/git/network I/O inside `view()`.
- Prefer `format_elapsed_short` / `format_elapsed_ago` (relative age) and `short_session_label` from `plan_board_panel.rs` plus `peer_badge_color` from `plan_board_view.rs` rather than inventing parallel helpers.

---

## 7. Panel Migration Checklist

When redesigning an existing panel (`Checks`, `Worldlines`, `Schedules`, `Review`, `Settings`, or remaining `Activity` tabs):

- [ ] Collapse stacked headers into a single `42px` header (`Title · contextual subtitle`, right status pill, max 1 contextual CTA, close button).
- [ ] Replace bordered pill tabs/filters with underline sub-tabs (`36px`) or borderless `bg_raised` filter chips.
- [ ] Replace stacked bordered row cards with a single hairline container and `1.0px` `p.border.alpha(0.45)` dividers (keeping individual clipped cards only for rich prose/alerts).
- [ ] Indicate active, review, warning, blocker, and decision state with borderless tinted pills and subtle row washes (`alpha(0.04..0.05)`) — no colored left border stripes on cards.
- [ ] Move prose and titles to proportional UI font; keep `.mono()` strictly for paths, slugs, counts, aliases, and timestamps.
- [ ] Hide zero-state/dormant controls and remove raw internal IDs (`term-N`, etc.).
- [ ] Verify no nested `.on_press` handlers and add `.min_w(0.0)` / `.scroll_x()` so narrow panes never clip actions.
- [ ] Keep any corresponding bottom Activity tab read-only with a pinned `<Pane> ↗` link.
- [ ] Verify across `dark`, `light`, `high-contrast`, and `atom` themes using `SeltPalette` tokens only.
