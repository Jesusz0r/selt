import type {
  McpActionResult,
  McpOverview,
  McpPresetInfo,
  McpServerView,
  McpTestResult,
} from "../shared/types";

function parseCommandArgs(raw: string): { ok: true; args: string[] } | { ok: false; error: string } {
  const args: string[] = [];
  let index = 0;
  while (index < raw.length) {
    while (index < raw.length && /\s/.test(raw[index] ?? "")) index += 1;
    if (index >= raw.length) break;
    const quote = raw[index] === "\"" || raw[index] === "'" ? raw[index] : "";
    let current = "";
    if (quote) {
      index += 1;
      while (index < raw.length && raw[index] !== quote) {
        if (raw[index] === "\\") {
          index += 1;
          if (index >= raw.length) return { ok: false, error: "Unterminated escape in args" };
        }
        current += raw[index];
        index += 1;
      }
      if (index >= raw.length) return { ok: false, error: "Unterminated quote in args" };
      index += 1;
    } else {
      while (index < raw.length && !/\s/.test(raw[index] ?? "")) {
        current += raw[index];
        index += 1;
      }
    }
    args.push(current);
  }
  return { ok: true, args };
}

function parseEnvLines(raw: string): { ok: true; env: Record<string, string> } | { ok: false; error: string } {
  const env: Record<string, string> = {};
  for (const rawLine of raw.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    const eq = line.indexOf("=");
    if (eq <= 0) return { ok: false, error: `Invalid env line "${line}" (expected KEY=VALUE)` };
    const key = line.slice(0, eq).trim();
    const val = line.slice(eq + 1);
    if (!key || /[\s]/.test(key)) return { ok: false, error: `Invalid env key "${key}"` };
    env[key] = val;
  }
  return { ok: true, env };
}

function authBadgeText(auth: McpServerView["auth"]): string {
  if (auth === "oauth") return "OAuth";
  if (auth === "header") return "Token";
  if (auth === "env") return "Env";
  return "No auth";
}

export class McpSettingsPane {
  private container: HTMLElement | null = null;
  private overview: McpOverview | null = null;
  private loading = false;
  private busy = false;
  private authPendingFor: string | null = null;
  private notice: { tone: "ok" | "error" | "warn"; text: string } | null = null;
  private tokenEditorTarget: string | null = null;
  private presetTokenTarget: string | null = null;
  private customOpen = false;
  private customMode: "http" | "stdio" = "http";
  private customHttpAuth: "oauth" | "token" | "none" = "oauth";
  private testResults = new Map<string, McpTestResult>();
  private generation = 0;

  mount(content: HTMLElement): void {
    this.container = content;
    this.render();
    void this.refresh();
  }

  dispose(): void {
    this.generation += 1;
    this.container = null;
    if (this.authPendingFor) {
      this.authPendingFor = null;
      this.busy = false;
      void window.selt?.mcpAuthCancel?.();
    }
  }

  private async refresh(): Promise<void> {
    const api = typeof window !== "undefined" ? window.selt : undefined;
    if (!api?.mcpList) return;
    const gen = ++this.generation;
    this.loading = this.overview === null;
    this.render();
    try {
      const next = await api.mcpList();
      if (gen !== this.generation || !this.container) return;
      this.overview = next;
    } catch (err) {
      if (gen !== this.generation || !this.container) return;
      this.notice = { tone: "error", text: err instanceof Error ? err.message : String(err) };
    } finally {
      if (gen === this.generation && this.container) {
        this.loading = false;
        this.render();
      }
    }
  }

  private applyActionResult(res: McpActionResult, okMessage?: string): void {
    if (res.overview) this.overview = res.overview;
    if (res.ok) {
      this.notice = okMessage ? { tone: "ok", text: okMessage } : null;
    } else if (res.cancelled) {
      this.notice = { tone: "warn", text: "OAuth sign-in cancelled." };
    } else {
      this.notice = { tone: "error", text: res.error ?? "MCP action failed" };
    }
  }

  private async runAction(
    fn: () => Promise<McpActionResult>,
    opts: { okMessage?: string; authName?: string; closeTokenEditor?: boolean; closeCustom?: boolean } = {},
  ): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    this.notice = null;
    if (opts.authName) this.authPendingFor = opts.authName;
    this.render();
    try {
      const res = await fn();
      if (!this.container) return;
      this.applyActionResult(res, opts.okMessage);
      if (res.ok && opts.closeTokenEditor) this.tokenEditorTarget = null;
      if (res.ok && opts.closeCustom) this.customOpen = false;
      if (res.ok) this.presetTokenTarget = null;
    } catch (err) {
      if (!this.container) return;
      this.notice = { tone: "error", text: err instanceof Error ? err.message : String(err) };
    } finally {
      this.authPendingFor = null;
      this.busy = false;
      this.render();
    }
  }

  private render(): void {
    const content = this.container;
    if (!content) return;
    content.replaceChildren();

    const heading = document.createElement("div");
    heading.className = "settings-section-heading settings-mcp-heading";
    const titleWrap = document.createElement("div");
    const title = document.createElement("h3");
    title.textContent = "MCP servers";
    const desc = document.createElement("p");
    desc.textContent = "Servers connect automatically when named in a prompt, or via /mcp reconnect in a terminal.";
    titleWrap.append(title, desc);
    heading.appendChild(titleWrap);

    if (this.overview) {
      const enabledCount = this.overview.servers.filter((s) => !s.disabled && s.transport !== "invalid").length;
      const counter = document.createElement("span");
      counter.className = "settings-mcp-counter";
      counter.textContent = `${enabledCount} / ${this.overview.maxServers} enabled`;
      heading.appendChild(counter);
    }
    content.appendChild(heading);

    if (this.authPendingFor) {
      const banner = document.createElement("div");
      banner.className = "settings-mcp-banner warn";
      const text = document.createElement("span");
      text.textContent = `Waiting for browser OAuth sign-in for ${this.authPendingFor}…`;
      const cancel = document.createElement("button");
      cancel.type = "button";
      cancel.className = "settings-companion-btn";
      cancel.textContent = "Cancel";
      cancel.addEventListener("click", () => {
        void window.selt?.mcpAuthCancel?.();
      });
      banner.append(text, cancel);
      content.appendChild(banner);
    } else if (this.notice) {
      const banner = document.createElement("div");
      banner.className = `settings-mcp-banner ${this.notice.tone}`;
      banner.setAttribute("role", "status");
      banner.textContent = this.notice.text;
      content.appendChild(banner);
    }

    if (this.loading && !this.overview) {
      const empty = document.createElement("p");
      empty.className = "settings-mcp-empty";
      empty.textContent = "Loading MCP configuration…";
      content.appendChild(empty);
      return;
    }

    const overview = this.overview;
    if (!overview) return;

    if (!overview.ok && overview.error) {
      const errBanner = document.createElement("div");
      errBanner.className = "settings-mcp-banner error";
      errBanner.textContent = `Could not read ${overview.configPath}: ${overview.error}`;
      content.appendChild(errBanner);
    }

    if (overview.servers.length > 0) {
      content.appendChild(this.renderConfiguredGroup(overview.servers, overview.presets));
    }

    content.appendChild(this.renderPresetsGroup(overview.presets, overview.servers));
    content.appendChild(this.renderCustomGroup());
  }

  private renderConfiguredGroup(servers: McpServerView[], presets: McpPresetInfo[]): HTMLElement {
    const group = this.group("Configured");
    const list = document.createElement("div");
    list.className = "settings-mcp-list";

    for (const server of servers) {
      const row = document.createElement("div");
      row.className = `settings-mcp-row${server.disabled ? " is-disabled" : ""}`;

      const top = document.createElement("div");
      top.className = "settings-mcp-row-main";

      const info = document.createElement("div");
      info.className = "settings-mcp-row-info";
      const titleLine = document.createElement("div");
      titleLine.className = "settings-mcp-row-title";
      const nameEl = document.createElement("strong");
      nameEl.textContent = server.name;
      const authPill = document.createElement("span");
      authPill.className = `settings-mcp-pill auth-${server.auth}`;
      authPill.textContent = authBadgeText(server.auth);
      titleLine.append(nameEl, authPill);

      if (server.disabled) {
        const disabledPill = document.createElement("span");
        disabledPill.className = "settings-mcp-pill is-muted";
        disabledPill.textContent = "Disabled";
        titleLine.appendChild(disabledPill);
      }

      const tested = this.testResults.get(server.name);
      if (tested) {
        const testPill = document.createElement("span");
        testPill.className = `settings-mcp-pill ${tested.ok ? "is-ok" : tested.state === "needs-authentication" ? "is-warn" : "is-error"}`;
        testPill.textContent = tested.ok
          ? `Connected · ${tested.tools} tools`
          : tested.state === "needs-authentication"
            ? "Needs sign-in"
            : tested.error || tested.errorCode || "Failed";
        titleLine.appendChild(testPill);
      }

      const meta = document.createElement("small");
      meta.className = "settings-mcp-meta";
      meta.textContent = server.problem
        ? `${server.transport} · ${server.problem}`
        : `${server.transport} · ${server.target}`;
      info.append(titleLine, meta);

      const actions = document.createElement("div");
      actions.className = "settings-mcp-row-actions";

      if (server.transport === "http" && server.url) {
        const preset = presets.find((p) => p.id === server.name.toLowerCase());
        if (preset?.auth === "bearer") {
          if (preset.id === "github" && server.auth === "none") {
            actions.appendChild(this.btn("Use gh CLI", () => {
              void this.runAction(() => window.selt.mcpAddPreset("github", { authMode: "gh" }), {
                okMessage: "GitHub configured from gh CLI.",
              });
            }, { primary: true }));
          }
          actions.appendChild(this.btn(server.auth === "none" ? "Set token" : "Token", () => {
            this.tokenEditorTarget = this.tokenEditorTarget === server.name ? null : server.name;
            this.render();
          }, { primary: server.auth === "none" && preset.id !== "github" }));
        } else {
          if (server.auth === "oauth") {
            if (tested?.state === "needs-authentication") {
              actions.appendChild(this.btn("Sign in", () => {
                void this.runAction(() => window.selt.mcpAuth(server.name), {
                  okMessage: `Signed in to ${server.name}.`,
                  authName: server.name,
                });
              }, { primary: true }));
            }
            actions.appendChild(this.btn("Sign out", () => {
              void this.runAction(() => window.selt.mcpLogout(server.name), { okMessage: `Signed out of ${server.name}.` });
            }));
          } else {
            actions.appendChild(this.btn(server.auth === "header" ? "OAuth" : "Sign in", () => {
              void this.runAction(() => window.selt.mcpAuth(server.name), {
                okMessage: `Signed in to ${server.name}.`,
                authName: server.name,
              });
            }));
          }
          actions.appendChild(this.btn("Token", () => {
            this.tokenEditorTarget = this.tokenEditorTarget === server.name ? null : server.name;
            this.render();
          }));
        }
      }

      if (!server.disabled && server.transport !== "invalid") {
        actions.appendChild(this.btn("Test", () => {
          void this.testServer(server.name);
        }));
      }

      actions.appendChild(this.btn(server.disabled ? "Enable" : "Disable", () => {
        void this.runAction(() => window.selt.mcpToggle(server.name, server.disabled));
      }));

      actions.appendChild(this.btn("Remove", () => {
        this.testResults.delete(server.name);
        void this.runAction(() => window.selt.mcpRemove(server.name), { okMessage: `Removed ${server.name}.` });
      }, { danger: true }));

      top.append(info, actions);
      row.appendChild(top);

      if (this.tokenEditorTarget === server.name) {
        row.appendChild(this.renderTokenInlineEditor("Enter Bearer token / API key", (token) => {
          void this.runAction(() => window.selt.mcpSetToken(server.name, token), {
            okMessage: `Saved token for ${server.name}.`,
            closeTokenEditor: true,
          });
        }, () => {
          this.tokenEditorTarget = null;
          this.render();
        }));
      }

      list.appendChild(row);
    }

    group.appendChild(list);
    return group;
  }

  private async testServer(name: string): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    this.notice = { tone: "warn", text: `Testing ${name}…` };
    this.render();
    try {
      const result = await window.selt.mcpTest(name);
      if (!this.container) return;
      this.testResults.set(name, result);
      this.notice = result.ok
        ? { tone: "ok", text: `${name} connected (${result.tools} tools discovered).` }
        : { tone: "error", text: `${name}: ${result.error ?? result.errorCode ?? result.state}` };
    } catch (err) {
      if (!this.container) return;
      this.notice = { tone: "error", text: err instanceof Error ? err.message : String(err) };
    } finally {
      this.busy = false;
      this.render();
    }
  }

  private renderPresetsGroup(presets: McpPresetInfo[], configured: McpServerView[]): HTMLElement {
    const group = this.group("Popular Dev MCPs");
    const grid = document.createElement("div");
    grid.className = "settings-mcp-preset-grid";
    const byName = new Map(configured.map((s) => [s.name.toLowerCase(), s]));

    for (const preset of presets) {
      const existing = byName.get(preset.id);
      const card = document.createElement("div");
      card.className = `settings-mcp-preset-card${existing ? " is-added" : ""}`;

      const head = document.createElement("div");
      head.className = "settings-mcp-preset-head";
      const label = document.createElement("strong");
      label.textContent = preset.label;
      const badge = document.createElement("span");
      badge.className = `settings-mcp-pill${existing ? " is-ok" : " is-muted"}`;
      badge.textContent = existing
        ? "Added"
        : preset.auth === "oauth"
          ? "OAuth"
          : preset.auth === "bearer"
            ? "Token"
            : preset.auth === "none"
              ? "No auth"
              : "OAuth / Token";
      head.append(label, badge);

      const desc = document.createElement("p");
      desc.textContent = preset.description;

      const actions = document.createElement("div");
      actions.className = "settings-mcp-preset-actions";

      if (!existing) {
        if (preset.auth === "bearer") {
          if (preset.id === "github") {
            actions.appendChild(this.btn("Use gh CLI", () => {
              void this.runAction(() => window.selt.mcpAddPreset("github", { authMode: "gh" }), {
                okMessage: "GitHub added from gh CLI.",
              });
            }, { primary: true }));
            actions.appendChild(this.btn("Use token", () => {
              this.presetTokenTarget = this.presetTokenTarget === preset.id ? null : preset.id;
              this.render();
            }));
          } else {
            actions.appendChild(this.btn("Use token", () => {
              this.presetTokenTarget = this.presetTokenTarget === preset.id ? null : preset.id;
              this.render();
            }, { primary: true }));
          }
        } else if (preset.auth === "none") {
          actions.appendChild(this.btn("Add", () => {
            void this.runAction(() => window.selt.mcpAddPreset(preset.id), {
              okMessage: `${preset.label} added.`,
            });
          }, { primary: true }));
        } else {
          actions.appendChild(this.btn("Connect", () => {
            void this.runAction(() => window.selt.mcpAddPreset(preset.id, { authMode: "oauth" }), {
              okMessage: `${preset.label} added and authorized.`,
              authName: preset.label,
            });
          }, { primary: true }));

          if (preset.auth === "oauth-or-bearer") {
            actions.appendChild(this.btn("Use token", () => {
              this.presetTokenTarget = this.presetTokenTarget === preset.id ? null : preset.id;
              this.render();
            }));
          }
        }
      } else if (existing.auth === "none") {
        if (preset.auth === "bearer") {
          if (preset.id === "github") {
            actions.appendChild(this.btn("Use gh CLI", () => {
              void this.runAction(() => window.selt.mcpAddPreset("github", { authMode: "gh" }), {
                okMessage: "GitHub configured from gh CLI.",
              });
            }, { primary: true }));
            actions.appendChild(this.btn("Use token", () => {
              this.presetTokenTarget = this.presetTokenTarget === preset.id ? null : preset.id;
              this.render();
            }));
          } else {
            actions.appendChild(this.btn("Set token", () => {
              this.presetTokenTarget = this.presetTokenTarget === preset.id ? null : preset.id;
              this.render();
            }, { primary: true }));
          }
        } else {
          actions.appendChild(this.btn("Sign in", () => {
            void this.runAction(() => window.selt.mcpAuth(existing.name), {
              okMessage: `Signed in to ${preset.label}.`,
              authName: preset.label,
            });
          }, { primary: true }));
        }
      } else {
        const addedHost = document.createElement("small");
        addedHost.className = "settings-mcp-meta";
        addedHost.textContent = `Configured as ${existing.name}`;
        actions.appendChild(addedHost);
      }

      card.append(head, desc, actions);

      if (this.presetTokenTarget === preset.id && (!existing || (existing.auth === "none" && preset.auth === "bearer"))) {
        const placeholder = preset.tokenLabel ? `Paste ${preset.tokenLabel}` : "Paste Bearer token";
        card.appendChild(this.renderTokenInlineEditor(placeholder, (token) => {
          if (existing) {
            void this.runAction(() => window.selt.mcpSetToken(existing.name, token), {
              okMessage: `Saved token for ${preset.label}.`,
            });
          } else {
            void this.runAction(() => window.selt.mcpAddPreset(preset.id, { authMode: "token", token }), {
              okMessage: `${preset.label} added.`,
            });
          }
        }, () => {
          this.presetTokenTarget = null;
          this.render();
        }));
      }

      grid.appendChild(card);
    }

    group.appendChild(grid);
    return group;
  }

  private renderCustomGroup(): HTMLElement {
    const group = this.group("Custom Server");
    const toggle = document.createElement("button");
    toggle.type = "button";
    toggle.className = "settings-companion-btn";
    toggle.textContent = this.customOpen ? "Hide custom server form" : "+ Add custom HTTP or stdio server";
    toggle.disabled = this.busy;
    toggle.addEventListener("click", () => {
      this.customOpen = !this.customOpen;
      this.render();
    });
    group.appendChild(toggle);

    if (!this.customOpen) return group;

    const form = document.createElement("form");
    form.className = "settings-mcp-custom-form";

    const modeTabs = document.createElement("div");
    modeTabs.className = "settings-mcp-mode-tabs";
    for (const mode of ["http", "stdio"] as const) {
      const tab = document.createElement("button");
      tab.type = "button";
      tab.className = `settings-mcp-mode-tab${this.customMode === mode ? " active" : ""}`;
      tab.textContent = mode === "http" ? "Remote HTTP" : "Local stdio";
      tab.addEventListener("click", () => {
        this.customMode = mode;
        this.render();
      });
      modeTabs.appendChild(tab);
    }
    form.appendChild(modeTabs);

    const nameInput = this.inputField("Server name", "my-server", "text");
    form.appendChild(nameInput.wrap);

    if (this.customMode === "http") {
      const urlInput = this.inputField("HTTPS URL", "https://example.com/mcp", "url");
      const authWrap = document.createElement("label");
      authWrap.className = "settings-mcp-field";
      const authLabel = document.createElement("span");
      authLabel.textContent = "Authentication";
      const authSelect = document.createElement("select");
      for (const opt of [
        { value: "oauth", label: "OAuth 2.1 in browser" },
        { value: "token", label: "Bearer token" },
        { value: "none", label: "None" },
      ] as const) {
        const option = document.createElement("option");
        option.value = opt.value;
        option.textContent = opt.label;
        option.selected = this.customHttpAuth === opt.value;
        authSelect.appendChild(option);
      }
      authSelect.addEventListener("change", () => {
        this.customHttpAuth = authSelect.value as "oauth" | "token" | "none";
        this.render();
      });
      authWrap.append(authLabel, authSelect);
      form.append(urlInput.wrap, authWrap);

      const tokenInput = this.customHttpAuth === "token" ? this.inputField("Bearer token", "Paste token or API key", "password") : null;
      if (tokenInput) form.appendChild(tokenInput.wrap);

      form.addEventListener("submit", (event) => {
        event.preventDefault();
        const name = nameInput.input.value.trim();
        const url = urlInput.input.value.trim();
        const token = tokenInput?.input.value;
        void this.runAction(
          () => window.selt.mcpAddCustom({
            mode: "http",
            name,
            url,
            authMode: this.customHttpAuth,
            ...(this.customHttpAuth === "token" && token ? { token } : {}),
          }),
          {
            okMessage: `Added ${name || "MCP server"}.`,
            authName: this.customHttpAuth === "oauth" ? name : undefined,
            closeCustom: true,
          },
        );
      });
    } else {
      const cmdInput = this.inputField("Command", "npx", "text");
      const argsInput = this.inputField("Arguments", "-y @modelcontextprotocol/server-postgres postgresql://...", "text");
      const envWrap = document.createElement("label");
      envWrap.className = "settings-mcp-field";
      const envLabel = document.createElement("span");
      envLabel.textContent = "Environment variables (optional, one KEY=VALUE per line)";
      const envArea = document.createElement("textarea");
      envArea.rows = 2;
      envArea.placeholder = "API_KEY=...";
      envArea.spellcheck = false;
      envWrap.append(envLabel, envArea);
      form.append(cmdInput.wrap, argsInput.wrap, envWrap);

      form.addEventListener("submit", (event) => {
        event.preventDefault();
        const parsedArgs = parseCommandArgs(argsInput.input.value);
        if (!parsedArgs.ok) {
          this.notice = { tone: "error", text: parsedArgs.error };
          this.render();
          return;
        }
        const parsedEnv = parseEnvLines(envArea.value);
        if (!parsedEnv.ok) {
          this.notice = { tone: "error", text: parsedEnv.error };
          this.render();
          return;
        }
        const name = nameInput.input.value.trim();
        void this.runAction(
          () => window.selt.mcpAddCustom({
            mode: "stdio",
            name,
            command: cmdInput.input.value.trim(),
            args: parsedArgs.args,
            ...(Object.keys(parsedEnv.env).length > 0 ? { env: parsedEnv.env } : {}),
          }),
          { okMessage: `Added ${name || "stdio MCP server"}.`, closeCustom: true },
        );
      });
    }

    const submit = document.createElement("button");
    submit.type = "submit";
    submit.className = "settings-mcp-btn primary";
    submit.disabled = this.busy;
    submit.textContent = this.customMode === "http" && this.customHttpAuth === "oauth" ? "Add & Sign in" : "Add server";
    form.appendChild(submit);
    group.appendChild(form);
    return group;
  }

  private renderTokenInlineEditor(
    placeholder: string,
    onSave: (token: string) => void,
    onCancel: () => void,
  ): HTMLElement {
    const form = document.createElement("form");
    form.className = "settings-mcp-inline-token";
    const input = document.createElement("input");
    input.type = "password";
    input.placeholder = placeholder;
    input.autocomplete = "off";
    input.spellcheck = false;
    input.disabled = this.busy;

    const save = document.createElement("button");
    save.type = "submit";
    save.className = "settings-mcp-btn primary";
    save.textContent = "Save";
    save.disabled = this.busy;

    const cancel = document.createElement("button");
    cancel.type = "button";
    cancel.className = "settings-mcp-btn";
    cancel.textContent = "Cancel";
    cancel.disabled = this.busy;
    cancel.addEventListener("click", onCancel);

    form.addEventListener("submit", (event) => {
      event.preventDefault();
      onSave(input.value);
    });
    form.append(input, save, cancel);
    return form;
  }

  private inputField(label: string, placeholder: string, type: "text" | "url" | "password"): { wrap: HTMLElement; input: HTMLInputElement } {
    const wrap = document.createElement("label");
    wrap.className = "settings-mcp-field";
    const span = document.createElement("span");
    span.textContent = label;
    const input = document.createElement("input");
    input.type = type;
    input.placeholder = placeholder;
    input.spellcheck = false;
    input.autocomplete = "off";
    input.disabled = this.busy;
    wrap.append(span, input);
    return { wrap, input };
  }

  private btn(
    text: string,
    onClick: () => void,
    opts?: { primary?: boolean; danger?: boolean },
  ): HTMLButtonElement {
    const button = document.createElement("button");
    button.type = "button";
    button.className = `settings-mcp-btn${opts?.primary ? " primary" : ""}${opts?.danger ? " danger" : ""}`;
    button.textContent = text;
    button.disabled = this.busy;
    button.addEventListener("click", onClick);
    return button;
  }

  private group(label: string): HTMLElement {
    const group = document.createElement("section");
    group.className = "settings-group";
    const labelEl = document.createElement("h4");
    labelEl.textContent = label;
    group.appendChild(labelEl);
    return group;
  }
}
