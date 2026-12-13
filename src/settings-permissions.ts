import {
  sanitizePermissionMode,
  type AgentPermissionMode,
  type PermissionRuleKind,
  type ProjectPermissionsSnapshot,
} from "../shared/types";

interface PermissionsRuleEntry {
  kind: PermissionRuleKind;
  value: string;
}

/**
 * Renders the Agent Permissions controls in Settings -> General:
 * default launch permission mode plus live inspection/revocation of
 * saved per-project allow rules.
 */
export class PermissionsSettingsPane {
  private snapshot: ProjectPermissionsSnapshot | null = null;
  private loading = false;
  private error: string | null = null;
  private container: HTMLElement | null = null;
  private currentMode: AgentPermissionMode = "ask";
  private onModeChange: ((mode: AgentPermissionMode) => void) | null = null;
  private loadSeq = 0;

  resetAndLoad(): void {
    const seq = ++this.loadSeq;
    this.loading = true;
    this.error = null;
    void window.selt.getProjectPermissions().then(
      (snap) => {
        if (seq !== this.loadSeq) return;
        this.loading = false;
        this.snapshot = snap;
        this.repaint();
      },
      (err) => {
        if (seq !== this.loadSeq) return;
        this.loading = false;
        this.error = err instanceof Error ? err.message : "Could not load project permission rules.";
        this.repaint();
      },
    );
  }

  render(
    mode: AgentPermissionMode,
    onModeChange: (mode: AgentPermissionMode) => void,
  ): HTMLElement {
    this.currentMode = mode;
    this.onModeChange = onModeChange;
    const wrap = document.createElement("div");
    wrap.className = "settings-permissions";
    this.container = wrap;
    this.repaint();
    return wrap;
  }

  private entries(snapshot: ProjectPermissionsSnapshot): PermissionsRuleEntry[] {
    return [
      ...snapshot.rules.bashAllow.map((value) => ({ kind: "bash" as const, value })),
      ...snapshot.rules.mcpAllow.map((value) => ({ kind: "mcp" as const, value })),
      ...snapshot.rules.previewOrigins.map((value) => ({ kind: "preview" as const, value })),
    ];
  }

  private repaint(): void {
    const wrap = this.container;
    if (!wrap) return;
    wrap.replaceChildren();

    const modeRow = document.createElement("div");
    modeRow.className = "settings-inline-control settings-font-family";
    const modeLabel = document.createElement("label");
    modeLabel.htmlFor = "settings-default-permissions";
    modeLabel.textContent = "Default policy";
    const modeSelect = document.createElement("select");
    modeSelect.id = "settings-default-permissions";
    for (const opt of [
      { value: "ask", label: "Always ask (bash, MCP writes, sensitive files)" },
      { value: "dangerous", label: "Ask on dangerous (auto-approve safe local commands)" },
      { value: "always", label: "Always approve (skip bash & MCP prompts)" },
    ] as const) {
      const option = document.createElement("option");
      option.value = opt.value;
      option.textContent = opt.label;
      option.selected = this.currentMode === opt.value;
      modeSelect.appendChild(option);
    }
    modeSelect.addEventListener("change", () => {
      this.currentMode = sanitizePermissionMode(modeSelect.value, "ask");
      this.onModeChange?.(this.currentMode);
    });
    modeRow.append(modeLabel, modeSelect);
    wrap.appendChild(modeRow);

    const rulesBlock = document.createElement("div");
    rulesBlock.className = "settings-permissions-rules";

    const header = document.createElement("div");
    header.className = "settings-permissions-header";
    const title = document.createElement("span");
    const projectLabel = this.snapshot?.projectName ? `Saved rules for ${this.snapshot.projectName}` : "Saved project rules";
    title.textContent = projectLabel;
    header.appendChild(title);

    const items = this.snapshot ? this.entries(this.snapshot) : [];
    if (items.length > 0) {
      const clearBtn = document.createElement("button");
      clearBtn.type = "button";
      clearBtn.className = "settings-companion-btn";
      clearBtn.textContent = "Clear all";
      clearBtn.addEventListener("click", () => {
        void window.selt.clearProjectPermissions().then((snap) => {
          this.snapshot = snap;
          this.repaint();
        });
      });
      header.appendChild(clearBtn);
    }
    rulesBlock.appendChild(header);

    if (this.loading && !this.snapshot) {
      const status = document.createElement("div");
      status.className = "settings-permissions-empty";
      status.textContent = "Loading saved permission rules…";
      rulesBlock.appendChild(status);
    } else if (this.error) {
      const status = document.createElement("div");
      status.className = "settings-permissions-empty";
      status.textContent = this.error;
      rulesBlock.appendChild(status);
    } else if (!this.snapshot?.projectName) {
      const status = document.createElement("div");
      status.className = "settings-permissions-empty";
      status.textContent = "Open a project to inspect or clear saved rules.";
      rulesBlock.appendChild(status);
    } else if (items.length === 0) {
      const status = document.createElement("div");
      status.className = "settings-permissions-empty";
      status.textContent = "No saved bash prefixes, MCP rules, or preview origins yet.";
      rulesBlock.appendChild(status);
    } else {
      const list = document.createElement("div");
      list.className = "settings-permissions-list";
      for (const entry of items) {
        const row = document.createElement("div");
        row.className = "settings-permissions-item";

        const badge = document.createElement("span");
        badge.className = "settings-permissions-badge";
        badge.textContent = entry.kind;

        const value = document.createElement("code");
        value.className = "settings-permissions-value";
        value.textContent = entry.kind === "bash" ? `${entry.value} *` : entry.value;

        const removeBtn = document.createElement("button");
        removeBtn.type = "button";
        removeBtn.className = "settings-permissions-remove";
        removeBtn.textContent = "Remove";
        removeBtn.addEventListener("click", () => {
          void window.selt.removeProjectPermission(entry.kind, entry.value).then((snap) => {
            this.snapshot = snap;
            this.repaint();
          });
        });

        row.append(badge, value, removeBtn);
        list.appendChild(row);
      }
      rulesBlock.appendChild(list);
    }

    wrap.appendChild(rulesBlock);
  }
}
