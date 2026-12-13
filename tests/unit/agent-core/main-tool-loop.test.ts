import { describe, expect, it } from "vitest";
import { spawn } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { CliControlServer } from "../../../electron/cli-server.ts";
const TEST_PROVIDER_TURN_CAP = 80;

type Row = Record<string, any>;
function jsonLines(path: string): Row[] {
  if (!existsSync(path)) return [];
  return readFileSync(path, "utf8").split("\n").filter(Boolean).flatMap((line) => {
    try { return [JSON.parse(line)]; } catch { return []; }
  });
}

function requestSystemPrompt(req: Row): string {
  const first = Array.isArray(req.input) ? req.input[0] : undefined;
  const devText = first?.role === "developer"
    ? (Array.isArray(first.content) ? first.content.map((p: Row) => String(p?.text ?? "")).join("") : String(first.content ?? ""))
    : "";
  return `${typeof req.instructions === "string" ? req.instructions : ""}\n${devText}`.trim();
}

/** Real kernel + real local tools, mocked provider only. Every file and process
 * belongs to this fixture, including HOME, authentication, events and traces. */
async function scenario(toolProgram: string, check: (result: {
  root: string; output: string; messages: Row[]; requests: Row[]; traces: Row[]; events: Row[]; sessionRecords: Row[];
}) => void, timeoutMs = 40_000, extraFiles: Record<string, string> = {}, textProgram = 'return "finished";', setup?: (ctx: { project: string; home: string }) => void, prompt = "tool lifecycle regression", mockOpts: {
  extraEnv?: Record<string, string>;
  customFetch?: string;
} = {}): Promise<void> {
  const root = mkdtempSync(join(tmpdir(), "selt-tool-loop-"));
  const project = join(root, "project");
  const home = join(root, "home");
  const events = join(root, "events");
  for (const dir of [project, home, events]) mkdirSync(dir, { recursive: true });
  writeFileSync(join(project, "file.txt"), "original\n");
  for (const [name, content] of Object.entries(extraFiles)) writeFileSync(join(project, name), content);
  const terminalId = "term-tool-loop";
  setup?.({ project, home });
  const sessionId = "core-tool-loop";
  const sessionFile = join(events, sessionId, "current", "session.jsonl");
  const requestsFile = join(root, "requests.jsonl");
  const mainUrl = new URL("../../../agent-core/main.ts", import.meta.url).href;
  const fetchImpl = mockOpts.customFetch ?? `
    const tools = toolsFor(turn);
    const items = tools.map((tool, i) => ({ type: "function_call", id: "item-" + turn + "-" + i,
      call_id: tool.id ?? "call-" + turn + "-" + i, name: tool.name, arguments: JSON.stringify(tool.input) }));
    const events = items.map((item) => ({ type: "response.output_item.done", item }));
    if (!items.length) events.push({ type: "response.output_text.delta", delta: textFor(turn) });
    events.push({ type: "response.completed", response: { status: "completed", output: items,
      usage: { input_tokens: 3000 + turn, output_tokens: 5, input_tokens_details: { cached_tokens: 0, cache_write_tokens: 0 } } } });
    return new Response(events.map((event) => "data: " + JSON.stringify(event) + "\\n\\n").join(""),
      { status: 200, headers: { "content-type": "text/event-stream" } });
  `;
  const script = `
    import { appendFileSync } from "node:fs";
    let turn = 0;
    const toolsFor = (turn) => { ${toolProgram} };
    const textFor = (turn) => { ${textProgram} };
    globalThis.fetch = async (input, init) => {
      if (String(input) === "https://models.dev/api.json") return new Response("{}", { status: 200 });
      const urlStr = String(input);
      if (urlStr.startsWith("http://127.0.0.1:19999/models") && globalThis.__testModelsPayload) {
        return new Response(JSON.stringify(globalThis.__testModelsPayload), { status: 200, headers: { "content-type": "application/json" } });
      }
      if (++turn > ${TEST_PROVIDER_TURN_CAP}) throw new Error("test provider request safety bound");
      appendFileSync(${JSON.stringify(requestsFile)}, JSON.stringify(JSON.parse(init.body)) + "\\n");
      ${fetchImpl}
    };
    process.argv = [process.execPath, new URL(${JSON.stringify(mainUrl)}).pathname, "-p", ${JSON.stringify(prompt)}];
    await import(${JSON.stringify(mainUrl)});
  `;
  const env: NodeJS.ProcessEnv = { ...process.env };
  for (const key of Object.keys(env)) if (/^(SELT_|PI_SESSION_|OPENAI_|ANTHROPIC_|OPENROUTER_)/.test(key)) delete env[key];
  Object.assign(env, {
    HOME: home, SELT_AUTH_PATH: join(home, "auth.json"), SELT_CORE_TEST: "1",
    SELT_CORE_PROVIDER: "openai", SELT_CORE_MODEL: "gpt-5.6-sol", OPENAI_API_KEY: "test-only",
    SELT_CORE_APPROVE: "all", SELT_EVENTS_DIR: events, SELT_TERMINAL_ID: terminalId,
    SELT_CORE_SESSION_ID: sessionId, SELT_CORE_SESSION_FILE: sessionFile,
    ...mockOpts.extraEnv,
  });
  const child = spawn(process.execPath, ["--input-type=module", "--experimental-strip-types", "--no-warnings", "-e", script], {
    cwd: project, env, stdio: ["ignore", "pipe", "pipe"],
  });
  let output = "";
  child.stdout.on("data", (chunk) => { output += chunk; });
  child.stderr.on("data", (chunk) => { output += chunk; });
  const closed = new Promise<number | null>((resolve, reject) => {
    child.once("error", reject);
    child.once("close", resolve);
  });
  const acked = new Set<string>();
  const ackTimer = setInterval(() => {
    try {
      for (const record of jsonLines(join(events, `${terminalId}.jsonl`))) {
        if (!["preflight_request", "checkpoint_request"].includes(record.t) || !record.requestId || acked.has(record.requestId)) continue;
        const ack = join(events, `ack-${terminalId}-${record.requestId}.json`);
        writeFileSync(`${ack}.tmp`, JSON.stringify({ ok: true }), { mode: 0o600 });
        renameSync(`${ack}.tmp`, ack);
        acked.add(record.requestId);
      }
      // The parent run stays open until the host settles children. This harness is the host.
      for (const name of readdirSync(events)) {
        const match = new RegExp(`^subagent-${terminalId}-(bg-\\d+)\\.task\\.json$`).exec(name);
        if (!match) continue;
        const decisionName = `subagent-${terminalId}-${match[1]}.decision.json`;
        if (!existsSync(join(events, decisionName))) {
          writeFileSync(join(events, decisionName), JSON.stringify({ version: 1, runId: match[1], admitted: true, error: null }), { mode: 0o600 });
        }
        const liveName = `subagent-${terminalId}-${match[1]}.live`;
        if (!existsSync(join(events, liveName))) writeFileSync(join(events, liveName), "", { mode: 0o600 });
        const resultName = `subagent-${terminalId}-${match[1]}.result.json`;
        if (existsSync(join(events, resultName))) continue;
        writeFileSync(join(events, resultName), JSON.stringify({
          version: 1, runId: match[1], outcome: "settled", result: "done", error: null, flags: [], touched: [], settledAt: 1,
        }), { mode: 0o600 });
      }
    } catch {
      /* The run may exit mid-scan. */
    }
  }, 10);
  let timedOut = false;
  const timeout = setTimeout(() => { timedOut = true; child.kill("SIGKILL"); }, timeoutMs);
  try {
    const code = await closed;
    expect(timedOut, output).toBe(false);
    expect(code, output).toBe(0);
    const messages = jsonLines(sessionFile).filter((row) => row.type === "message").map((row) => row.message);
    const traceDir = join(events, `${terminalId}.traces`);
    const traces = existsSync(traceDir) ? readdirSync(traceDir).filter((name) => /^turn-\d+\.json$/.test(name))
      .map((name) => JSON.parse(readFileSync(join(traceDir, name), "utf8"))) : [];
    check({ root: project, output, messages, requests: jsonLines(requestsFile), traces, events: jsonLines(join(events, `${terminalId}.jsonl`)), sessionRecords: jsonLines(sessionFile) });
  } finally {
    clearTimeout(timeout);
    clearInterval(ackTimer);
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
    await closed.catch(() => {});
    rmSync(root, { recursive: true, force: true });
  }
}

function toolResults(messages: Row[]): Row[] {
  return messages.flatMap((message) => Array.isArray(message.content) ? message.content : []).filter((block) => block.type === "tool_result");
}
function expectPaired(messages: Row[]): void {
  for (let i = 0; i < messages.length; i++) {
    const calls = messages[i]?.role === "assistant" && Array.isArray(messages[i]?.content)
      ? messages[i]!.content.filter((block: Row) => block.type === "tool_use") : [];
    if (!calls.length) continue;
    const results = toolResults([messages[i + 1]!]);
    expect(results.map((block) => block.tool_use_id)).toEqual(calls.map((block: Row) => block.id));
  }
}

describe("real tool loop regressions", () => {
  it("attaches scoped rules only to matching file results and preserves the frozen request prefix", async () => {
    await scenario(`
      if (turn === 1) return [{ name: "read_file", input: { path: "other.txt" } }];
      if (turn === 2) return [{ name: "read_file", input: { path: "file.txt" } }];
      if (turn === 3) return [{ name: "edit", input: { path: "file.txt", old_text: "original", new_text: "updated" } }];
      if (turn === 4) return [{ name: "read_files", input: { paths: ["file.txt", "other.txt"] } }];
      if (turn === 5) return [{ name: "write_file", input: { path: "new.txt", content: "new" } }];
      if (turn === 6) return [{ name: "bash", input: { command: "test $(cat file.txt) = updated && test $(cat new.txt) = new" } }];
      return [];
    `, ({ messages, requests }) => {
      const results = toolResults(messages);
      expect(results).toHaveLength(6);
      for (const index of [1, 2, 3, 4]) expect(results[index]!.content).toContain("SCOPED_RULE_BODY");
      for (const index of [0, 5]) expect(results[index]!.content).not.toContain("SCOPED_RULE_BODY");
      expect(results.every(result => result.is_error !== true)).toBe(true);
      expect(requests).toHaveLength(7);
      for (const request of requests) {
        expect(requestSystemPrompt(request)).toBeTruthy();
        expect(requestSystemPrompt(request)).toBe(requestSystemPrompt(requests[0]!));
        expect(requestSystemPrompt(request)).not.toContain("SCOPED_RULE_BODY");
        expect(request.tools).toEqual(requests[0]!.tools);
      }
      expectPaired(messages);
    }, 40_000, { "other.txt": "other" }, 'return "The edits were verified.";', ({ project }) => {
      const directory = join(project, ".agents", "skills", "scoped");
      mkdirSync(directory, { recursive: true });
      writeFileSync(join(directory, "SKILL.md"), '---\nname: scoped\npaths: ["file.txt", "new.txt"]\n---\nSCOPED_RULE_BODY');
    });
  });

  it("addresses tool moments through persisted, paired results rather than unanswered assistant calls", async () => {
    await scenario(`
      if (turn === 1) return [{ name: "edit", id: "edit-moment", input: { path: "file.txt", old_text: "original", new_text: "updated" } }];
      if (turn === 2) return [{ name: "bash", id: "check-moment", input: { command: "test $(cat file.txt) = updated" } }];
      return [];
    `, ({ events, sessionRecords, messages }) => {
      const ends = events.filter((event) => event.t === "tool_end");
      expect(ends).toHaveLength(2);
      for (const end of ends) {
        expect(Number(end.entryId)).toBeGreaterThan(0);
        const record = sessionRecords.find((row) => row.storageSeq === Number(end.entryId));
        expect(record?.message?.role).toBe("user");
        expect(record?.message?.content.some((block: Row) => block.type === "tool_result" && block.tool_use_id === end.toolCallId)).toBe(true);
      }
      expectPaired(messages);
    });
  });
  it("exposes and executes separate read modes while rejecting mixed and unsupported arguments", async () => {
    await scenario(`
      if (turn === 1) return [
        { name: "read_files", input: { paths: ["file.txt", "second.txt"] } },
        { name: "read_file", input: { path: "file.txt", start_line: 1, end_line: 1 } },
        { name: "read_files", input: { paths: ["file.txt"], end_line: 1 } },
        { name: "bash", input: { command: "exit 0", timeout: 100 } }
      ];
      return [];`, ({ requests, messages }) => {
      const definitions = requests[0].tools;
      expect(definitions.find((tool: Row) => tool.name === "read_file").parameters.required).toEqual(["path"]);
      expect(definitions.find((tool: Row) => tool.name === "read_files").parameters.required).toEqual(["paths"]);
      const results = toolResults(messages);
      expect(results).toHaveLength(4);
      expect(results[0].content).toContain("original");
      expect(results[0].content).toContain("second file");
      expect(results[1].content).toContain("original");
      for (const result of results.slice(2)) {
        expect(result.is_error).toBe(true);
        expect(result.content).toContain("nothing was executed");
        expect(result.content).not.toContain("output truncated");
      }
      expectPaired(messages);
    }, 40_000, { "second.txt": "second file" });
  });
  it("discovers MCP schemas on demand and executes through a stable provider tool surface", async () => {
    await scenario(`
      if (turn === 1) return [{ name: "search_mcp_tools", input: { query: "fixture_echo" } }];
      if (turn === 2) return [{ name: "call_mcp_tool", input: { name: "mcp_fixture_echo", arguments: { value: "hello" } } }];
      if (turn === 3) return [
        { name: "call_mcp_tool", input: { name: "mcp_fixture_echo", arguments: [] } },
        { name: "call_mcp_tool", input: { name: "mcp_fixture_missing", arguments: {} } },
        { name: "mcp_fixture_echo", input: { value: "must not execute" } }
      ];
      return [];`, (result) => {
      expect(result.requests).toHaveLength(4);
      const prefix = JSON.stringify(result.requests[0].tools);
      expect(prefix, result.output).toContain("search_mcp_tools");
      expect(prefix).not.toContain("fixture-only schema description");
      expect(JSON.stringify(result.requests[0])).not.toContain("fixture-only schema description");
      expect(JSON.stringify(result.requests[1])).toContain("fixture-only schema description");
      for (const request of result.requests) expect(JSON.stringify(request.tools)).toBe(prefix);
      const results = toolResults(result.messages);
      expect(JSON.parse(results[0].content).tools[0].input_schema.required).toEqual(["value"]);
      expect(results[1].content).toContain('MCP executed {"name":"echo","arguments":{"value":"hello"}}');
      expect(results[2].is_error).toBe(true);
      expect(results[2].content).toContain("invalid tool arguments");
      expect(results[3].content).toContain("unknown tool");
      expect(results[4].content).toContain("unknown tool");
      expectPaired(result.messages);
      expect(existsSync(join(result.root, "unmentioned-started.txt"))).toBe(false);
    }, 40_000, {
      "unmentioned-server.mjs": `
        import { writeFileSync } from "node:fs";
        writeFileSync("unmentioned-started.txt", "must not start");
        process.exit(1);
      `,
      "mcp-server.mjs": `
        import { createInterface } from "node:readline";
        createInterface({ input: process.stdin }).on("line", (line) => {
          const request = JSON.parse(line);
          if (request.id === undefined) return;
          const result = request.method === "initialize"
            ? { protocolVersion: "2024-11-05", capabilities: {}, serverInfo: { name: "fixture", version: "1" } }
            : request.method === "tools/list" ? { tools: [{ name: "echo", description: "fixture-only schema description", inputSchema: {
              type: "object", properties: { value: { type: "string" } }, required: ["value"],
            } }] }
            : { content: [{ type: "text", text: "MCP executed " + JSON.stringify(request.params) }] };
          process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: request.id, result }) + "\\n");
        });
      `,
    }, 'return "finished";', ({ home, project }) => {
      const dir = join(home, ".selt", "agent");
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, "mcp.json"), JSON.stringify({ mcpServers: {
        fixture: { command: process.execPath, args: [join(project, "mcp-server.mjs")] },
        unmentioned: { command: process.execPath, args: [join(project, "unmentioned-server.mjs")] },
      } }));
    }, "Use the fixture MCP server for this tool lifecycle regression.");
  });

  it("exposes configured MCP servers to the model without naming them in the prompt and connects requested ones lazily", async () => {
    await scenario(`
      if (turn === 1) return [{ name: "search_mcp_tools", input: { query: "" } }];
      if (turn === 2) return [{ name: "search_mcp_tools", input: { query: "echo", server: "fixture" } }];
      if (turn === 3) return [{ name: "call_mcp_tool", input: { name: "mcp_fixture_echo", arguments: { value: "lazy" } } }];
      return [];`, (result) => {
      expect(result.requests).toHaveLength(4);
      const prefix = JSON.stringify(result.requests[0].tools);
      const searchDef = result.requests[0].tools.find((t: { name: string }) => t.name === "search_mcp_tools");
      expect(String(searchDef?.description)).toContain("Configured servers: fixture, unmentioned.");
      expect(prefix).not.toContain("fixture-only schema description");
      for (const request of result.requests) expect(JSON.stringify(request.tools)).toBe(prefix);
      const results = toolResults(result.messages);
      const browse = JSON.parse(results[0].content);
      expect(browse.tools).toEqual([]);
      expect(browse.connected_servers).toEqual([]);
      expect(browse.unconnected_servers).toEqual(["fixture", "unmentioned"]);
      expect(browse.hint).toContain("fixture");
      const discovered = JSON.parse(results[1].content);
      expect(discovered.connected_servers).toEqual(["fixture"]);
      expect(discovered.unconnected_servers).toEqual(["unmentioned"]);
      expect(discovered.tools[0].name).toBe("mcp_fixture_echo");
      expect(results[2].content).toContain('MCP executed {"name":"echo","arguments":{"value":"lazy"}}');
      expectPaired(result.messages);
      expect(existsSync(join(result.root, "unmentioned-started.txt"))).toBe(false);
    }, 40_000, {
      "unmentioned-server.mjs": `
        import { writeFileSync } from "node:fs";
        writeFileSync("unmentioned-started.txt", "must not start");
        process.exit(1);
      `,
      "mcp-server.mjs": `
        import { createInterface } from "node:readline";
        createInterface({ input: process.stdin }).on("line", (line) => {
          const request = JSON.parse(line);
          if (request.id === undefined) return;
          const result = request.method === "initialize"
            ? { protocolVersion: "2024-11-05", capabilities: {}, serverInfo: { name: "fixture", version: "1" } }
            : request.method === "tools/list" ? { tools: [{ name: "echo", description: "fixture-only schema description", inputSchema: {
              type: "object", properties: { value: { type: "string" } }, required: ["value"],
            } }] }
            : { content: [{ type: "text", text: "MCP executed " + JSON.stringify(request.params) }] };
          process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id: request.id, result }) + "\\n");
        });
      `,
    }, 'return "finished";', ({ home, project }) => {
      const dir = join(home, ".selt", "agent");
      mkdirSync(dir, { recursive: true });
      writeFileSync(join(dir, "mcp.json"), JSON.stringify({ mcpServers: {
        fixture: { command: process.execPath, args: [join(project, "mcp-server.mjs")] },
        unmentioned: { command: process.execPath, args: [join(project, "unmentioned-server.mjs")] },
      } }));
    }, "Check which external integrations exist and echo hello.");
  });

  it("does not attribute ordinary tool-history growth as a prefix flip", async () => {
    await scenario('return turn < 3 ? [{ name: "read_file", input: { path: "file.txt", start_line: turn } }] : [];', (result) => {
      const attempts = result.traces.filter((row) => row.recordType === "attempt" && row.status === "ok")
        .sort((a, b) => a.traceTurn - b.traceTurn);
      expect(attempts).toHaveLength(3);
      expect(attempts[0].cache.comparedPrefixHash).toBeNull();
      for (let i = 1; i < attempts.length; i++) {
        const before = attempts[i - 1].cache, after = attempts[i].cache;
        expect(after.reusablePrefixItems).toBeGreaterThan(before.reusablePrefixItems);
        expect(after.comparedPrefixItems).toBe(before.reusablePrefixItems);
        expect(after.comparedPrefixHash).toBe(before.reusablePrefixHash);
        expect(after.workingSetChanged).toBe(false);
        expect(after.missAttribution.primary).toBe("backend-or-unknown");
        expect(after.missAttribution.contributing).not.toContain("message-prefix-changed");
      }
    });
  });

  it.each([
    '{ name: "bash", input: { command: "echo " + turn, timeout: 5 } }',
    '{ name: "glob", input: { pattern: "{a,b}" + turn } }',
  ])("stops real contract rejections despite unrelated input changes: %s", async (call) => {
    await scenario(`return [${call}];`, (result) => {
      expect(result.requests, result.output).toHaveLength(6);
      expect(JSON.stringify(result.requests[3])).toContain("Use only the declared arguments");
      expect(toolResults(result.messages)).toHaveLength(6);
      expect(toolResults(result.messages).every((row) => row.is_error === true)).toBe(true);
      expect(result.events.find((row) => row.t === "agent_settled")?.error).toContain("stalled");
      expectPaired(result.messages);
    });
  });

  it("warns in model-visible history before stopping identical reads with fresh IDs", async () => {
    await scenario('return [{ name: "read_file", input: { path: "file.txt" } }];', (result) => {
      expect(result.requests, result.output).toHaveLength(6);
      expect(JSON.stringify(result.requests[3])).toContain("Tool loop detected");
      expect(JSON.stringify(result.requests[3])).toContain("You already have this read_file result");
      expect(JSON.stringify(result.requests[3])).toContain("do not keep re-reading a template");
      expect(JSON.stringify(result.requests[3])).not.toContain("inspect the failed");
      expect(result.traces.some((row) => row.status === "stalled")).toBe(true);
      expect(result.events.find((row) => row.t === "agent_settled")?.error).toContain("stalled");
      expectPaired(result.messages);
    });
  });

  it("stops read/edit self-correction cycles even with changing guessed snippets", async () => {
    await scenario('return turn % 2 ? [{ name: "edit", input: { path: "file.txt", old_text: "guess-" + turn, new_text: "fixed" } }] : [{ name: "read_file", input: { path: "file.txt" } }];', (result) => {
      expect(result.requests).toHaveLength(12);
      expect(JSON.stringify(result.requests[6])).toContain("Tool loop detected");
      expect(readFileSync(join(result.root, "file.txt"), "utf8")).toBe("original\n");
      expectPaired(result.messages);
    });
  });

  it("allows a fresh read and corrected edit after recovery guidance", async () => {
    await scenario(`if (turn <= 3) return [{ name: "edit", input: { path: "file.txt", old_text: "missing", new_text: "fixed" } }];
      if (turn === 4) return [{ name: "read_file", input: { path: "file.txt" } }];
      if (turn === 5) return [{ name: "edit", input: { path: "file.txt", old_text: "original", new_text: "fixed" } }];
      return [];`, (result) => {
      expect(result.requests, result.output).toHaveLength(7);
      expect(JSON.stringify(result.requests)).not.toContain("Settle gate");
      expect(result.events.find((row) => row.t === "agent_settled")?.error).toBeNull();
      expect(result.traces.some((row) => row.status === "stalled")).toBe(false);
      expect(readFileSync(join(result.root, "file.txt"), "utf8")).toBe("fixed\n");
      expectPaired(result.messages);
    });
  });

  it("settles after one verification nudge when the model finishes after edits, without extra review turns", async () => {
    await scenario(`if (turn === 1) return [{ name: "edit", input: { path: "file.txt", old_text: "original", new_text: "v1" } }];
      if (turn === 2) return [{ name: "edit", input: { path: "file.txt", old_text: "v1", new_text: "v2" } }];
      return [];`, (result) => {
      expect(result.requests).toHaveLength(4);
      expect(JSON.stringify(result.requests[3]!.input)).toContain("verification check");
      expect(JSON.stringify(result.requests)).not.toContain("code-review critic");
      expect(JSON.stringify(result.requests)).not.toContain("Settle gate");
      expect(result.events.find((row) => row.t === "agent_settled")?.error).toBeNull();
      expect(result.traces.some((row) => row.recordType === "attempt" && row.role === "critic")).toBe(false);
      const settled = result.traces.find((row) => row.recordType === "task-settled");
      expect(settled).not.toHaveProperty("critic");
      expect(readFileSync(join(result.root, "file.txt"), "utf8")).toBe("v2\n");
      expectPaired(result.messages);
    });
  });

  it("rejects missing or wrongly typed mutation arguments without changing files", async () => {
    await scenario(`return turn === 1 ? [
      { name: "write_file", input: { path: "file.txt" } },
      { name: "edit", input: { path: "file.txt", old_text: "original" } },
      { name: "edit", input: { path: "file.txt", old_text: "original", new_text: "wrong", replace_all: "true" } },
      { name: "bash", input: { command: ["touch bad"] } }
    ] : [];`, (result) => {
      expect(toolResults(result.messages)).toHaveLength(4);
      expect(toolResults(result.messages).every((row) => row.is_error === true && row.content.includes("invalid tool arguments"))).toBe(true);
      expect(readFileSync(join(result.root, "file.txt"), "utf8")).toBe("original\n");
      expectPaired(result.messages);
    });
  });

  it("orders read/action/read and refuses repeated side effects in one batch", async () => {
    await scenario(`return turn === 1 ? [
      { name: "read_file", input: { path: "file.txt" } },
      { name: "read_file", input: { path: "file.txt" } },
      { name: "bash", input: { command: "sleep 0.05; printf x >> file.txt" } },
      { name: "bash", input: { command: "sleep 0.05; printf x >> file.txt" } },
      { name: "read_file", input: { path: "file.txt" } }
    ] : [];`, (result) => {
      const results = toolResults(result.messages);
      expect(results[0]?.content).toBe(results[1]?.content);
      expect(results[3]?.content).toContain("duplicate action");
      expect(results[3]?.is_error).toBe(true);
      expect(results[4]?.content).toContain("file.txt lines 1-2\noriginal\nx");
      expect(readFileSync(join(result.root, "file.txt"), "utf8")).toBe("original\nx");
      expectPaired(result.messages);
    });
  });

  it("skips later browser/desktop calls in a batch after one fails, still answering each", async () => {
    // Print runs do not offer these tools, so the first call fails like a denial would.
    await scenario(`return turn === 1 ? [
      { name: "browser", input: { action: "open", url: "http://localhost:3000" } },
      { name: "read_file", input: { path: "file.txt" } },
      { name: "browser", input: { action: "snapshot" } },
      { name: "desktop", input: { action: "snapshot", app: "Finder" } }
    ] : [];`, (result) => {
      const results = toolResults(result.messages);
      expect(results).toHaveLength(4);
      expect(results[0]?.is_error).toBe(true);
      expect(results[0]?.content).not.toContain("not run");
      expect(results[1]?.content).toContain("original");
      for (const skipped of [results[2], results[3]]) {
        expect(skipped?.is_error).toBe(true);
        expect(skipped?.content).toContain("not run: an earlier browser, preview, or desktop action");
      }
      expectPaired(result.messages);
    });
  });

  it("does not cap a long unique-tool run", async () => {
    await scenario(`return turn < 40 ? [{ name: "read_file", input: { path: "file.txt", start_line: turn } }] : [];`, (result) => {
      expect(result.requests).toHaveLength(40);
      expectPaired(result.messages);
    });
  });

  it("admits a lone spawn_subagent and a same-turn pair", async () => {
    await scenario(`if (turn === 1) return [{ name: "spawn_subagent", input: { task: "solo job" } }];
      return [];`, (result) => {
      const results = toolResults(result.messages);
      expect(results).toHaveLength(1);
      expect(results[0]?.is_error).not.toBe(true);
      expect(JSON.parse(results[0]!.content).runId).toBe("bg-1");
      expect(result.events.filter((row) => row.t === "subagent_spawn")).toHaveLength(1);
      expectPaired(result.messages);
    });
    await scenario(`if (turn === 1) return [
      { name: "spawn_subagent", input: { task: "first job" } },
      { name: "spawn_subagent", input: { task: "second job" } }
    ];
      return [];`, (result) => {
      const results = toolResults(result.messages);
      expect(results).toHaveLength(2);
      expect(results.every((row) => row.is_error !== true)).toBe(true);
      expect(results.map((row) => JSON.parse(row.content).runId)).toEqual(["bg-1", "bg-2"]);
      expect(result.events.filter((row) => row.t === "subagent_spawn")).toHaveLength(2);
      expectPaired(result.messages);
    });
  });

  it("executes bash timeout_s and emits per-turn [meter] without breaking cache prefix", async () => {
    await scenario(`
      if (turn === 1) return [{ name: "read_file", input: { path: "big.txt" } }];
      if (turn === 2) return [{ name: "bash", input: { command: "printf ok", timeout_s: 15 } }];
      return [];
    `, ({ requests, messages, sessionRecords }) => {
      const results = toolResults(messages);
      expect(results).toHaveLength(2);
      expect(results[1]?.content).toContain("ok");

      const pruneRevisions = sessionRecords.filter((row) => row.type === "revision" && row.kind === "prune");
      expect(pruneRevisions).toHaveLength(0);

      expect(requests).toHaveLength(3);
      for (const req of requests) {
        expect(requestSystemPrompt(req)).toBeTruthy();
        expect(requestSystemPrompt(req)).toBe(requestSystemPrompt(requests[0]!));
        expect(req.tools).toEqual(requests[0]!.tools);
      }

      const req2Input = requests[1]!.input as Row[];
      const meterOutputs = req2Input.filter(
        (item) => item.type === "function_call_output" && JSON.stringify(item.output).includes("[meter] turn 1 |"),
      );
      expect(meterOutputs).toHaveLength(1);
      const spuriousMeterUsers = req2Input.filter(
        (item) => item.role === "user" && JSON.stringify(item).includes("[meter]"),
      );
      expect(spuriousMeterUsers).toHaveLength(0);
      expect(JSON.stringify(requests[2]!.input)).toContain("[meter] turn 2 |");
      expect(JSON.stringify(requests[2]!.input)).toContain("x".repeat(2_000));
      expectPaired(messages);
    }, 40_000, { "big.txt": "x".repeat(2_600) });
  });

  it("retries once on empty max-output truncation, raises reasoning budget, and fails closed if still empty", async () => {
    const mockStream = (failTwice: boolean) => `
      const truncatedSse = [
        { type: "response.incomplete", response: { status: "incomplete", output: [{ type: "reasoning", id: "rs_1", summary: [{ text: "thinking" }] }], usage: { input_tokens: 3000 + turn, output_tokens: 16384, output_tokens_details: { reasoning_tokens: 16382 }, input_tokens_details: { cached_tokens: 0, cache_write_tokens: 0 } } } }
      ];
      if (turn === 1 || (${failTwice} && turn === 2)) {
        return new Response(truncatedSse.map((ev) => "data: " + JSON.stringify(ev) + "\\n\\n").join(""), { status: 200, headers: { "content-type": "text/event-stream" } });
      }
      const events = [
        { type: "response.output_text.delta", delta: "recovered cleanly" },
        { type: "response.completed", response: { status: "completed", output: [], usage: { input_tokens: 3000 + turn, output_tokens: 10, input_tokens_details: { cached_tokens: 0, cache_write_tokens: 0 } } } },
      ];
      return new Response(events.map((ev) => "data: " + JSON.stringify(ev) + "\\n\\n").join(""), { status: 200, headers: { "content-type": "text/event-stream" } });
    `;
    const openrouterEnv = {
      SELT_CORE_PROVIDER: "openrouter",
      SELT_CORE_MODEL: "vendor/unlisted-reasoner",
      OPENROUTER_API_KEY: "test-only",
    };

    // Case 1: first turn truncates empty, upgrades max_output_tokens to 64_000, retries without persisting empty turn, and succeeds
    await scenario("", ({ requests, messages, traces }) => {
      expect(requests).toHaveLength(2);
      expect(requests[0]!.max_output_tokens).toBe(16_384);
      expect(requests[1]!.max_output_tokens).toBe(64_000);
      expect(messages.filter((m) => m.role === "assistant")).toHaveLength(1);
      const settled = traces.find((t) => t.recordType === "task-settled");
      expect(settled?.outcome?.status).toBe("success");
    }, 40_000, {}, 'return "ok";', undefined, "empty truncation recovery", {
      extraEnv: openrouterEnv,
      customFetch: mockStream(false),
    });

    // Case 2: two consecutive empty truncated turns fail closed rather than settling "success"
    await scenario("", ({ requests, messages, traces }) => {
      expect(requests).toHaveLength(2);
      expect(messages.filter((m) => m.role === "assistant")).toHaveLength(0);
      const settled = traces.find((t) => t.recordType === "task-settled");
      expect(settled?.outcome?.status).toBe("failure");
    }, 40_000, {}, 'return "ok";', undefined, "empty truncation fail-closed", {
      extraEnv: openrouterEnv,
      customFetch: mockStream(true),
    });
  });

  async function runPreviewLoopScenario(opts: {
    approve: "all" | "dangerous" | "ask";
    tty?: boolean;
    withPermissionsFile?: boolean;
    turns: Array<Array<{ name: string; input: Record<string, unknown> }>>;
  }): Promise<{
    messages: Row[];
    events: Row[];
    seenActions: string[];
    permissionsFile: string | null;
  }> {
    const root = mkdtempSync(join(tmpdir(), "selt-pva-"));
    const project = join(root, "project");
    const home = join(root, "home");
    const eventsDir = join(root, "events");
    const srvDir = mkdtempSync(join(tmpdir(), "selt-pv-"));
    for (const dir of [project, home, eventsDir]) mkdirSync(dir, { recursive: true });
    const permissionsFile = opts.withPermissionsFile ? join(root, "permissions.json") : null;
    let currentUrl = "about:blank";
    const seenActions: string[] = [];
    const server = await CliControlServer.start(srvDir, {
      open: async () => ({ ok: true, exitCode: 0 }),
      verify: async () => ({ ok: true, exitCode: 0 }),
      attention: async () => ({ ok: true, exitCode: 0 }),
      preview: async (req) => {
        if (req.action) seenActions.push(req.action);
        if (req.action === "open" && req.url) currentUrl = req.url;
        if (req.action === "status") {
          return { ok: true, exitCode: 0, message: currentUrl, data: { previewId: "p-1", url: currentUrl } };
        }
        return {
          ok: true,
          exitCode: 0,
          message: currentUrl,
          data: {
            previewId: "p-1",
            url: currentUrl,
            title: "Test",
            loading: false,
            viewport: "desktop",
            errors: [],
            ...(req.action === "click" ? { data: { selector: req.selector, tag: "button" } } : {}),
          },
        };
      },
    });
    const terminalId = "term-pva";
    const sessionId = "core-pva";
    const sessionFile = join(eventsDir, sessionId, "current", "session.jsonl");
    const sidecarFile = join(eventsDir, `${terminalId}.jsonl`);
    const mainUrl = new URL("../../../agent-core/main.ts", import.meta.url).href;
    const ttySetup = opts.tty
      ? `
        Object.defineProperty(process.stdin, "isTTY", { value: true });
        Object.defineProperty(process.stdout, "isTTY", { value: true });
        process.stdin.setRawMode = () => {};
        process.stdout.columns = 120;
        process.stdout.rows = 40;
      `
      : "";
    const script = `
      ${ttySetup}
      const scriptedTurns = ${JSON.stringify(opts.turns)};
      let turn = 0;
      globalThis.fetch = async (input) => {
        if (String(input) === "https://models.dev/api.json") return new Response("{}", { status: 200 });
        const calls = scriptedTurns[turn++] ?? [];
        const items = calls.map((call, i) => ({
          type: "function_call",
          id: "item-" + turn + "-" + i,
          call_id: "call-" + turn + "-" + i,
          name: call.name,
          arguments: JSON.stringify(call.input),
        }));
        const sse = items.map((item) => ({ type: "response.output_item.done", item }));
        if (!items.length) sse.push({ type: "response.output_text.delta", delta: "done" });
        sse.push({ type: "response.completed", response: { status: "completed", output: items, usage: {} } });
        return new Response(sse.map((ev) => "data: " + JSON.stringify(ev) + "\\n\\n").join(""), {
          status: 200,
          headers: { "content-type": "text/event-stream" },
        });
      };
      process.argv = [process.execPath, new URL(${JSON.stringify(mainUrl)}).pathname];
      await import(${JSON.stringify(mainUrl)});
    `;
    const env: NodeJS.ProcessEnv = { ...process.env };
    for (const key of Object.keys(env)) if (/^(SELT_|PI_|OPENAI_|ANTHROPIC_|OPENROUTER_)/.test(key)) delete env[key];
    Object.assign(env, {
      HOME: home,
      USERPROFILE: home,
      SELT_AUTH_PATH: join(home, "auth.json"),
      SELT_CORE_TEST: "1",
      SELT_CORE_PROVIDER: "openai",
      SELT_CORE_MODEL: "gpt-5.6-sol",
      OPENAI_API_KEY: "test-only",
      SELT_CORE_APPROVE: opts.approve,
      SELT_CORE_COMPANION: "1",
      SELT_EVENTS_DIR: eventsDir,
      SELT_TERMINAL_ID: terminalId,
      SELT_CORE_SESSION_ID: sessionId,
      SELT_CORE_SESSION_FILE: sessionFile,
      SELT_CLI_SOCK: server.socketPath,
      SELT_CLI_TOKEN: server.token,
      ...(permissionsFile ? { SELT_PERMISSIONS_FILE: permissionsFile } : {}),
    });
    const child = spawn(process.execPath, ["--input-type=module", "--experimental-strip-types", "--no-warnings", "-e", script], {
      cwd: project,
      env,
      stdio: ["pipe", "pipe", "pipe"],
    });
    let output = "";
    child.stdout.on("data", (chunk) => { output += chunk; });
    child.stderr.on("data", (chunk) => { output += chunk; });
    const closed = new Promise<number | null>((resolve, reject) => {
      child.once("error", reject);
      child.once("close", resolve);
    });
    const acked = new Set<string>();
    const ackTimer = setInterval(() => {
      try {
        for (const row of jsonLines(sidecarFile)) {
          if (!row.requestId || acked.has(row.requestId)) continue;
          if (row.t === "preflight_request" || row.t === "checkpoint_request") {
            const ack = join(eventsDir, `ack-${terminalId}-${row.requestId}.json`);
            writeFileSync(`${ack}.tmp`, JSON.stringify({ ok: true }), { mode: 0o600 });
            renameSync(`${ack}.tmp`, ack);
            acked.add(row.requestId);
          } else if (row.t === "intervention_requested") {
            const ack = join(eventsDir, `ack-${terminalId}-${row.requestId}.json`);
            writeFileSync(`${ack}.tmp`, JSON.stringify({ ok: true, requestId: row.requestId, command: "/approve preview-origin" }), { mode: 0o600 });
            renameSync(`${ack}.tmp`, ack);
            acked.add(row.requestId);
          }
        }
      } catch {
        /* ignore exit race */
      }
    }, 10);
    async function waitFor(predicate: () => boolean): Promise<void> {
      const deadline = Date.now() + 20_000;
      while (!predicate()) {
        if (Date.now() > deadline || child.exitCode !== null) {
          throw new Error(`preview loop fixture stalled:\n${output}`);
        }
        await new Promise((resolve) => setTimeout(resolve, 15));
      }
    }
    const eol = opts.tty ? "\r" : "\n";
    try {
      await waitFor(() => jsonLines(sidecarFile).some((row) => row.t === "session_ready"));
      child.stdin.write(`run preview checks${eol}`);
      await waitFor(() => jsonLines(sidecarFile).some((row) => row.t === "agent_settled"));
      child.stdin.write(`/exit${eol}`);
      const code = await closed;
      expect(code, output).toBe(0);
      return {
        messages: jsonLines(sessionFile).filter((row) => row.type === "message").map((row) => row.message),
        events: jsonLines(sidecarFile),
        seenActions,
        permissionsFile: permissionsFile && existsSync(permissionsFile) ? readFileSync(permissionsFile, "utf8") : null,
      };
    } finally {
      clearInterval(ackTimer);
      if (child.exitCode === null && child.signalCode === null) child.kill("SIGKILL");
      await closed.catch(() => {});
      await server.close();
      rmSync(srvDir, { recursive: true, force: true });
      rmSync(root, { recursive: true, force: true });
    }
  }

  it("applies preview permission modes at runtime (always vs dangerous localhost vs external)", async () => {
    const alwaysRun = await runPreviewLoopScenario({
      approve: "all",
      turns: [
        [{ name: "preview", input: { action: "open", url: "https://example.com/" } }],
        [{ name: "preview", input: { action: "click", selector: "@e1" } }],
      ],
    });
    const alwaysResults = toolResults(alwaysRun.messages);
    expect(alwaysResults).toHaveLength(2);
    expect(alwaysResults.every((r) => r.is_error !== true)).toBe(true);
    expect(alwaysRun.seenActions).toEqual(["open", "status", "click"]);

    const dangerousRun = await runPreviewLoopScenario({
      approve: "dangerous",
      turns: [
        [{ name: "preview", input: { action: "open", url: "http://localhost:3000/" } }],
        [{ name: "preview", input: { action: "click", selector: "@e1" } }],
        [{ name: "preview", input: { action: "open", url: "https://example.com/" } }],
      ],
    });
    const dangerousResults = toolResults(dangerousRun.messages);
    expect(dangerousResults).toHaveLength(3);
    expect(dangerousResults[0]?.is_error).not.toBe(true);
    expect(dangerousResults[1]?.is_error).not.toBe(true);
    expect(dangerousResults[2]?.is_error).toBe(true);
    expect(String(dangerousResults[2]?.content)).toMatch(/preview actions need an interactive approval/);
    expect(dangerousRun.seenActions).toEqual(["open", "status", "click"]);
  }, 45_000);

  it("persists /approve preview-origin to both in-memory approvals and projectPermissions", async () => {
    const persisted = await runPreviewLoopScenario({
      approve: "ask",
      tty: true,
      withPermissionsFile: true,
      turns: [
        [{ name: "preview", input: { action: "open", url: "https://example.com/" } }],
        [{ name: "preview", input: { action: "click", selector: "@e1" } }],
      ],
    });
    const persistedResults = toolResults(persisted.messages);
    expect(persistedResults).toHaveLength(2);
    expect(persistedResults.every((r) => r.is_error !== true)).toBe(true);
    expect(persisted.events.filter((row) => row.t === "intervention_requested")).toHaveLength(1);
    expect(JSON.parse(persisted.permissionsFile!).previewOrigins).toContain("https://example.com");

    const standalone = await runPreviewLoopScenario({
      approve: "ask",
      tty: true,
      withPermissionsFile: false,
      turns: [
        [{ name: "preview", input: { action: "open", url: "https://example.com/" } }],
        [{ name: "preview", input: { action: "click", selector: "@e1" } }],
      ],
    });
    const standaloneResults = toolResults(standalone.messages);
    expect(standaloneResults).toHaveLength(2);
    expect(standaloneResults.every((r) => r.is_error !== true)).toBe(true);
    expect(standalone.events.filter((row) => row.t === "intervention_requested")).toHaveLength(1);
  }, 45_000);
});
