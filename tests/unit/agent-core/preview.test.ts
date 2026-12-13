import { afterEach, describe, expect, it } from "vitest";
import { existsSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { CliControlServer } from "../../../electron/cli-server.ts";
import {
  PREVIEW_TOOL_NAME,
  PreviewApprovalState,
  clearPreviewHandoff,
  extractPreviewIdFromOutput,
  parsePreviewRequest,
  previewApprovalPrompt,
  previewRequestLabel,
  previewRequestNeedsApproval,
  previewToolAvailable,
  previewToolDefinition,
  queryPreviewLiveOrigin,
  runPreviewRequest,
} from "../../../agent-core/main/preview.ts";
import {
  googleGenerateBody,
  supportsToolResultImages,
  toCompletionsMessages,
  toResponsesInput,
} from "../../../agent-core/openai-compat.ts";
import { projectRequest } from "../../../agent-core/request-projection.ts";
import { toolInputError } from "../../../agent-core/tool-dispatch.ts";
import { toolResultContent } from "../../../agent-core/tool-output.ts";
import type { CliCommandRequest } from "../../../shared/cli-protocol.ts";

const tempDirs: string[] = [];
const servers: CliControlServer[] = [];

function tempDir(): string {
  const dir = mkdtempSync(join(tmpdir(), "selt-preview-tool-"));
  tempDirs.push(dir);
  return dir;
}

afterEach(async () => {
  for (const s of servers.splice(0)) await s.close();
  for (const d of tempDirs.splice(0)) rmSync(d, { recursive: true, force: true });
});

describe("Agent Core preview tool", () => {
  it("enforces availability, external https:// + localhost URLs, and strict per-action schemas", () => {
    expect(previewToolAvailable({})).toBe(false);
    expect(previewToolAvailable({ SELT_CLI_SOCK: "/tmp/s.sock", SELT_CLI_TOKEN: "tok" })).toBe(true);

    const def = previewToolDefinition() as { name: string; input_schema: Record<string, unknown> };
    expect(def.name).toBe(PREVIEW_TOOL_NAME);
    expect(toolInputError({ name: PREVIEW_TOOL_NAME, input: { action: "open", url: "https://example.com" } }, [def])).toBeNull();
    expect(toolInputError({ name: PREVIEW_TOOL_NAME, input: { action: "fill", selector: "@e1", text: "hi" } }, [def])).toBeNull();
    expect(toolInputError({ name: PREVIEW_TOOL_NAME, input: { action: "open", url: "http://localhost:3000", extra: 1 } }, [def])).toMatch(/not a supported argument/);

    expect(parsePreviewRequest({ action: "open", url: "http://localhost:5173" })).toEqual({
      ok: true,
      request: { action: "open", url: "http://localhost:5173/" },
    });
    expect(parsePreviewRequest({ action: "open", url: "https://example.com/signup" })).toEqual({
      ok: true,
      request: { action: "open", url: "https://example.com/signup" },
    });
    expect(parsePreviewRequest({ action: "open", url: "http://example.com" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "open", url: "https://169.254.169.254/" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "open" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "viewport", viewport: "mobile" })).toEqual({
      ok: true,
      request: { action: "viewport", viewport: "mobile" },
    });
    expect(parsePreviewRequest({ action: "viewport", viewport: "watch" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "status", url: "http://localhost:3000" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "snapshot", urls: true })).toEqual({
      ok: true,
      request: { action: "snapshot", interactive: true, compact: true, urls: true },
    });
    expect(parsePreviewRequest({ action: "click", selector: "@e1" })).toEqual({
      ok: true,
      request: { action: "click", selector: "@e1" },
    });
    expect(parsePreviewRequest({ action: "fill", selector: "@e2", text: "" })).toEqual({
      ok: true,
      request: { action: "fill", selector: "@e2", text: "" },
    });
    expect(parsePreviewRequest({ action: "press", key: "Meta+v" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "wait", ms: 100 })).toEqual({
      ok: true,
      request: { action: "wait", ms: 100 },
    });
    expect(parsePreviewRequest({ action: "wait", ms: 100, text: "done" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "get", property: "text", selector: "h1" })).toEqual({
      ok: true,
      request: { action: "get", property: "text", selector: "h1" },
    });
    expect(parsePreviewRequest({ action: "get", property: "value" }).ok).toBe(false);

    expect(previewRequestLabel({ action: "open", url: "http://localhost:3000/" })).toBe("open http://localhost:3000/");
    expect(previewRequestLabel({ action: "click", selector: "@e1" })).toBe("click @e1");
    expect(previewRequestLabel({ action: "screenshot" })).toBe("screenshot");
  });

  it("gates external open and click/fill/type/press on per-origin approval", () => {
    expect(previewRequestNeedsApproval({ action: "open", url: "http://localhost:3000/" })).toBe(false);
    expect(previewRequestNeedsApproval({ action: "open", url: "https://example.com/" })).toBe(true);
    expect(previewRequestNeedsApproval({ action: "snapshot", interactive: true, compact: true, urls: false })).toBe(false);
    expect(previewRequestNeedsApproval({ action: "screenshot" })).toBe(false);
    expect(previewRequestNeedsApproval({ action: "click", selector: "@e1" })).toBe(true);
    expect(previewRequestNeedsApproval({ action: "fill", selector: "@e2", text: "hi" })).toBe(true);

    const state = new PreviewApprovalState();
    state.updateRefs([{ ref: "@e1", label: "Create account" }]);
    expect(previewApprovalPrompt({ action: "open", url: "https://example.com/signup" }, null, null))
      .toContain("https://example.com");
    expect(previewApprovalPrompt({ action: "click", selector: "@e1" }, "https://example.com", state.refLabel("@e1")))
      .toContain('"Create account"');

    state.approveOrigin("https://example.com");
    expect(state.isOriginApproved("https://example.com")).toBe(true);
    state.reset();
    expect(state.isOriginApproved("https://example.com")).toBe(false);
    expect(state.refLabel("@e1")).toBeNull();
  });

  it("executes Level 1 + Level 2 actions and screenshot projection over CliControlServer", async () => {
    const dir = tempDir();
    const sessionFile = join(dir, "session.jsonl");
    const shotPath = join(dir, "selt-preview-shot-host.png");
    const fakePng = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x01, 0x02]);
    const seen: Array<Extract<CliCommandRequest, { type: "preview" }>> = [];

    const server = await CliControlServer.start(dir, {
      open: async () => ({ ok: true, exitCode: 0 }),
      verify: async () => ({ ok: true, exitCode: 0 }),
      attention: async () => ({ ok: true, exitCode: 0 }),
      preview: async (req) => {
        seen.push(req);
        if (req.action === "screenshot") {
          writeFileSync(shotPath, fakePng, { mode: 0o600 });
          return {
            ok: true,
            exitCode: 0,
            message: "https://example.com/",
            data: {
              previewId: "p-1",
              url: "https://example.com/",
              title: "My App\u001b[31m",
              loading: false,
              viewport: "mobile",
              width: 390,
              height: 844,
              bytes: fakePng.length,
              mediaType: "image/png",
              imagePath: shotPath,
              errors: ["[console] error one"],
            },
          };
        }
        if (req.action === "snapshot") {
          return {
            ok: true,
            exitCode: 0,
            message: "https://example.com/",
            data: {
              previewId: "p-1",
              url: "https://example.com/",
              title: "Signup",
              loading: false,
              viewport: "desktop",
              errors: [],
              data: {
                snapshot: '[h1] Join\n@e1 [input:email] "Email"\n@e2 [button] "Submit"',
                count: 2,
                truncated: false,
                refs: [
                  { ref: "@e1", label: "Email" },
                  { ref: "@e2", label: "Submit" },
                ],
              },
            },
          };
        }
        if (req.action === "click" || req.action === "fill") {
          return {
            ok: true,
            exitCode: 0,
            message: "https://example.com/",
            data: {
              previewId: "p-1",
              url: "https://example.com/",
              title: "Signup",
              loading: false,
              viewport: "desktop",
              errors: [],
              data: { selector: req.selector, tag: req.action === "click" ? "button" : "input:email" },
            },
          };
        }
        if (req.action === "close") {
          return { ok: true, exitCode: 0, message: "Preview closed", data: { previewId: "p-1", closed: true } };
        }
        return {
          ok: true,
          exitCode: 0,
          message: "https://example.com/",
          data: {
            previewId: "p-1",
            url: req.url ?? "https://example.com/",
            title: "Signup",
            loading: false,
            viewport: req.viewport ?? "desktop",
            visible: true,
            errors: [],
          },
        };
      },
    });
    servers.push(server);

    const env = { SELT_CLI_SOCK: server.socketPath, SELT_CLI_TOKEN: server.token };
    const approvalState = new PreviewApprovalState();

    const openOut = await runPreviewRequest(
      { action: "open", url: "https://example.com/" },
      { env, cwd: "/work", terminalId: "term-1", sessionFile, allowToolResultImages: true, approvalState },
    );
    expect(openOut.isError).toBe(false);
    expect(openOut.content).toContain("[Web Preview — untrusted page data]");

    expect(await queryPreviewLiveOrigin({ env, cwd: "/work", terminalId: "term-1" })).toEqual({
      ok: true,
      origin: "https://example.com",
      url: "https://example.com/",
    });

    const snapOut = await runPreviewRequest(
      { action: "snapshot", interactive: true, compact: true, urls: false },
      { env, cwd: "/work", terminalId: "term-1", sessionFile, allowToolResultImages: true, approvalState },
    );
    expect(snapOut.isError).toBe(false);
    expect(snapOut.content).toContain('@e1 [input:email] "Email"');
    expect(approvalState.refLabel("@e2")).toBe("Submit");

    const clickOut = await runPreviewRequest(
      { action: "click", selector: "@e2" },
      { env, cwd: "/work", terminalId: "term-1", sessionFile, allowToolResultImages: true, expectedOrigin: "https://example.com", approvalState },
    );
    expect(clickOut.isError).toBe(false);

    const shotOut = await runPreviewRequest(
      { action: "screenshot" },
      { env, cwd: "/work", terminalId: "term-1", sessionFile, allowToolResultImages: true, approvalState },
    );
    expect(shotOut.isError).toBe(false);
    expect(shotOut.image).toBeDefined();
    expect(shotOut.content).not.toContain("\u001b");
    expect(existsSync(shotPath)).toBe(false);

    const imageName = shotOut.image!.name;
    expect(existsSync(join(dirname(sessionFile), imageName))).toBe(true);

    const resultBlock = {
      type: "tool_result",
      tool_use_id: "call-preview-1",
      content: toolResultContent(shotOut),
    };
    const projected = projectRequest({
      messages: [
        { role: "user" as const, content: "check the page", sseq: 1 },
        { role: "assistant" as const, content: [{ type: "tool_use", id: "call-preview-1", name: "preview", input: { action: "screenshot" } }], sseq: 2 },
        { role: "user" as const, content: [resultBlock], sseq: 3 },
      ],
      imageRoots: [dirname(sessionFile)],
      allowToolResultImages: true,
    });
    expect(projected.ok).toBe(true);
    if (!projected.ok) throw new Error(projected.error);
    expect(JSON.stringify(toResponsesInput(projected.messages as any, "openai"))).toContain("data:image/png;base64,");

    const noImgOut = await runPreviewRequest(
      { action: "screenshot" },
      { env, cwd: "/work", terminalId: "term-1", sessionFile, allowToolResultImages: false, approvalState },
    );
    expect(noImgOut.isError).toBe(false);
    expect(noImgOut.image).toBeUndefined();
    expect(readdirSync(dir).filter((f) => f.endsWith(".png"))).toEqual([imageName]);

    const closeOut = await runPreviewRequest(
      { action: "close" },
      { env, cwd: "/work", terminalId: "term-1", sessionFile, allowToolResultImages: true, approvalState },
    );
    expect(closeOut.isError).toBe(false);
    expect(approvalState.refLabel("@e2")).toBeNull();
    expect(seen.find((c) => c.action === "click")?.expectedOrigin).toBe("https://example.com");
    expect(seen.every((c) => c.noFocus === true)).toBe(true);
    expect(seen.map((c) => c.action)).toEqual(["open", "status", "snapshot", "click", "screenshot", "screenshot", "close"]);
  });

  it("clears stale refs on URL change, isolates refs per previewId, gives wait(20s) client headroom, and reports blocked target=_blank", async () => {
    const state = new PreviewApprovalState();
    state.updateRefs([{ ref: "@e1", label: "Tab A Button" }], "p-1", "https://example.com/a");
    state.updateRefs([{ ref: "@e1", label: "Tab B Button" }], "p-2", "https://example.com/b");
    expect(state.refLabel("@e1", "p-1")).toBe("Tab A Button");
    expect(state.refLabel("@e1", "p-2")).toBe("Tab B Button");

    state.noteUrl("https://example.com/after-click", "p-1");
    expect(state.refLabel("@e1", "p-1")).toBeNull();
    expect(state.refLabel("@e1", "p-2")).toBe("Tab B Button");

    let observedTimeout: number | undefined;
    const waitOut = await runPreviewRequest(
      { action: "wait", ms: 20_000, previewId: "p-2" },
      {
        env: { SELT_CLI_SOCK: "/tmp/unused.sock", SELT_CLI_TOKEN: "tok" },
        cwd: "/work",
        sessionFile: null,
        allowToolResultImages: false,
        approvalState: state,
        send: async (_target, command, opts) => {
          observedTimeout = opts?.timeoutMs;
          return {
            ok: true,
            exitCode: 0,
            data: {
              previewId: command.type === "preview" ? command.previewId : undefined,
              url: "https://example.com/b",
              loading: false,
              viewport: "desktop",
              errors: [],
              data: { waitedMs: 20_000 },
            },
          };
        },
      },
    );
    expect(waitOut.isError).toBe(false);
    expect(observedTimeout).toBeGreaterThan(25_000);

    const blankOut = await runPreviewRequest(
      { action: "click", selector: "@e1", previewId: "p-2" },
      {
        env: { SELT_CLI_SOCK: "/tmp/unused.sock", SELT_CLI_TOKEN: "tok" },
        cwd: "/work",
        sessionFile: null,
        allowToolResultImages: false,
        approvalState: state,
        send: async () => ({
          ok: true,
          exitCode: 0,
          data: {
            previewId: "p-2",
            url: "https://example.com/b",
            loading: false,
            viewport: "desktop",
            errors: [],
            data: { tag: "a", selector: "@e1", newTabBlocked: true, href: "https://example.com/docs" },
          },
        }),
      },
    );
    expect(blankOut.isError).toBe(false);
    expect(blankOut.content).toContain("newTabBlocked: true");
    expect(blankOut.content).toContain("href: https://example.com/docs");
  });

  it("parses, labels, formats, and runs scroll, hover, back/forward, logs, and element screenshot without extra approvals", async () => {
    expect(parsePreviewRequest({ action: "scroll", direction: "down", amount: 500 })).toEqual({
      ok: true,
      request: { action: "scroll", direction: "down", amount: 500 },
    });
    expect(parsePreviewRequest({ action: "scroll", selector: "#cta" })).toEqual({
      ok: true,
      request: { action: "scroll", selector: "#cta" },
    });
    expect(parsePreviewRequest({ action: "scroll" }).ok).toBe(false);
    expect(parsePreviewRequest({ action: "hover", selector: "@e3" })).toEqual({
      ok: true,
      request: { action: "hover", selector: "@e3" },
    });
    expect(parsePreviewRequest({ action: "back" })).toEqual({ ok: true, request: { action: "back" } });
    expect(parsePreviewRequest({ action: "forward" })).toEqual({ ok: true, request: { action: "forward" } });
    expect(parsePreviewRequest({ action: "logs", kind: "network", clear: true })).toEqual({
      ok: true,
      request: { action: "logs", kind: "network", clear: true },
    });
    expect(parsePreviewRequest({ action: "screenshot", selector: "@e1" })).toEqual({
      ok: true,
      request: { action: "screenshot", selector: "@e1" },
    });

    expect(previewRequestLabel({ action: "scroll", direction: "bottom" })).toBe("scroll bottom");
    expect(previewRequestLabel({ action: "hover", selector: "@e3" })).toBe("hover @e3");
    expect(previewRequestLabel({ action: "logs", kind: "all", clear: false })).toBe("logs all");
    expect(previewRequestLabel({ action: "screenshot", selector: "@e1" })).toBe("screenshot @e1");

    expect(previewRequestNeedsApproval({ action: "scroll", direction: "down" })).toBe(false);
    expect(previewRequestNeedsApproval({ action: "hover", selector: "@e3" })).toBe(false);
    expect(previewRequestNeedsApproval({ action: "back" })).toBe(false);
    expect(previewRequestNeedsApproval({ action: "forward" })).toBe(false);
    expect(previewRequestNeedsApproval({ action: "logs", kind: "all", clear: false })).toBe(false);

    const state = new PreviewApprovalState();
    state.updateRefs([{ ref: "@e1", label: "Next" }], "p-1", "https://example.com/step1");

    const logsOut = await runPreviewRequest(
      { action: "logs", kind: "all", clear: false, previewId: "p-1" },
      {
        env: { SELT_CLI_SOCK: "/tmp/unused.sock", SELT_CLI_TOKEN: "tok" },
        cwd: "/work",
        sessionFile: null,
        allowToolResultImages: false,
        approvalState: state,
        send: async () => ({
          ok: true,
          exitCode: 0,
          data: {
            previewId: "p-1",
            url: "https://example.com/step1",
            loading: false,
            viewport: "desktop",
            console: ["[info] mounted"],
            network: ["[GET 200] (xhr) https://example.com/api 12ms"],
            errors: [],
          },
        }),
      },
    );
    expect(logsOut.isError).toBe(false);
    expect(logsOut.content).toContain("console (1):\n- [info] mounted");
    expect(logsOut.content).toContain("network (1):\n- [GET 200] (xhr) https://example.com/api 12ms");

    const backOut = await runPreviewRequest(
      { action: "back", previewId: "p-1" },
      {
        env: { SELT_CLI_SOCK: "/tmp/unused.sock", SELT_CLI_TOKEN: "tok" },
        cwd: "/work",
        sessionFile: null,
        allowToolResultImages: false,
        approvalState: state,
        send: async () => ({
          ok: true,
          exitCode: 0,
          data: {
            previewId: "p-1",
            url: "https://example.com/",
            canGoBack: false,
            canGoForward: true,
            loading: false,
            viewport: "desktop",
            errors: [],
          },
        }),
      },
    );
    expect(backOut.isError).toBe(false);
    expect(backOut.content).toContain("history: canGoBack=false, canGoForward=true");
    expect(state.refLabel("@e1", "p-1")).toBeNull();

    // tablet viewport + logs kind filtering
    expect(parsePreviewRequest({ action: "viewport", viewport: "tablet" })).toEqual({
      ok: true,
      request: { action: "viewport", viewport: "tablet" },
    });
    const netOnly = await runPreviewRequest(
      { action: "logs", kind: "network", clear: false, previewId: "p-1" },
      {
        env: { SELT_CLI_SOCK: "/tmp/unused.sock", SELT_CLI_TOKEN: "tok" },
        cwd: "/work",
        sessionFile: null,
        allowToolResultImages: false,
        approvalState: state,
        send: async () => ({
          ok: true,
          exitCode: 0,
          data: {
            previewId: "p-1",
            url: "https://example.com/",
            kind: "network",
            loading: false,
            viewport: "tablet",
            console: [],
            network: ["[GET 200] (xhr) https://example.com/api 9ms"],
            errors: [],
          },
        }),
      },
    );
    expect(netOnly.isError).toBe(false);
    expect(netOnly.content).toContain("viewport: tablet");
    expect(netOnly.content).toContain("network (1):");
    expect(netOnly.content).not.toContain("console (");
    expect(netOnly.content).not.toContain("errors:");

    // handoff validation + clear helper
    expect(parsePreviewRequest({ action: "handoff", reason: "Complete 2FA" })).toEqual({
      ok: true,
      request: { action: "handoff", reason: "Complete 2FA" },
    });
    expect(parsePreviewRequest({ action: "handoff" }).ok).toBe(false);
    expect(previewRequestNeedsApproval({ action: "handoff", reason: "Complete 2FA" })).toBe(false);
    const handoffSent: CliCommandRequest[] = [];
    await clearPreviewHandoff({
      env: { SELT_CLI_SOCK: "/tmp/unused.sock", SELT_CLI_TOKEN: "tok" },
      cwd: "/work",
      previewId: "p-1",
      terminalId: "term-1",
      send: async (_target, cmd) => {
        handoffSent.push(cmd);
        return { ok: true, exitCode: 0 };
      },
    });
    expect(handoffSent).toEqual([
      {
        type: "preview",
        action: "handoff",
        clear: true,
        cwd: "/work",
        noFocus: true,
        previewId: "p-1",
        terminalId: "term-1",
      },
    ]);
    expect(extractPreviewIdFromOutput("[Web Preview — untrusted page data]\naction: handoff\npreviewId: prev-42\nurl: https://example.com/")).toBe("prev-42");
    expect(extractPreviewIdFromOutput("no preview id here")).toBeUndefined();
  });

  it("wires inline tool-result images across Responses, Codex, Completions, and Gemini 3+ protocols", () => {
    expect(supportsToolResultImages("openai-codex", "openai-codex-responses", "gpt-5.6-sol")).toBe(true);
    expect(supportsToolResultImages("opencode-zen", "anthropic-messages", "claude-opus-4-6")).toBe(true);
    expect(supportsToolResultImages("openrouter", "openai-responses", "openai/gpt-5.6-terra")).toBe(true);
    expect(supportsToolResultImages("google", "openai-completions", "gemini-3.7-flash")).toBe(true);
    expect(supportsToolResultImages("opencode-zen", "google-generate", "gemini-3.7-flash")).toBe(true);
    expect(supportsToolResultImages("opencode-zen", "google-generate", "gemini-2.5-pro")).toBe(false);

    const base64 = "iVBORw0KGgo=";
    const imageMessages = [
      { role: "user" as const, content: "inspect pricing" },
      {
        role: "assistant" as const,
        content: [
          { type: "tool_use", id: "call-shot", name: "preview", input: { action: "screenshot" } },
          { type: "tool_use", id: "call-status", name: "preview", input: { action: "status" } },
        ],
      },
      {
        role: "user" as const,
        content: [
          {
            type: "tool_result",
            tool_use_id: "call-shot",
            content: [
              { type: "text", text: "action: screenshot" },
              { type: "image", source: { type: "base64", media_type: "image/png", data: base64 } },
            ],
          },
          {
            type: "tool_result",
            tool_use_id: "call-status",
            content: "action: status",
          },
        ],
      },
    ];

    const codexInput = toResponsesInput(imageMessages, "openai-codex");
    expect(codexInput[3]).toEqual({
      type: "function_call_output",
      call_id: "call-shot",
      output: [
        { type: "input_text", text: "action: screenshot" },
        { type: "input_image", image_url: `data:image/png;base64,${base64}` },
      ],
    });

    const completions = toCompletionsMessages("", imageMessages);
    expect(completions.map((m) => m.role)).toEqual(["user", "assistant", "tool", "tool", "user"]);
    expect(completions[2]).toEqual({ role: "tool", tool_call_id: "call-shot", content: "action: screenshot" });
    expect(completions[3]).toEqual({ role: "tool", tool_call_id: "call-status", content: "action: status" });
    expect(completions[4]).toEqual({
      role: "user",
      content: [
        { type: "text", text: "[Image returned by tool call-shot]" },
        { type: "image_url", image_url: { url: `data:image/png;base64,${base64}` } },
      ],
    });

    const googleBody = googleGenerateBody("", imageMessages, []) as {
      contents: Array<{ role: string; parts: Array<Record<string, unknown>> }>;
    };
    const userTurn = googleBody.contents.find((c) => c.role === "user" && c.parts.some((p) => "functionResponse" in p));
    expect(userTurn?.parts).toHaveLength(2);
    expect(userTurn?.parts[0]).toEqual({
      functionResponse: {
        name: "preview",
        id: "call-shot",
        response: { output: "action: screenshot" },
        parts: [{ inlineData: { mimeType: "image/png", data: base64 } }],
      },
    });
    expect(userTurn?.parts.some((p) => "inlineData" in p)).toBe(false);

    const malformed = [
      { role: "assistant" as const, content: [{ type: "tool_use", id: "call-bad", name: "preview", input: { action: "screenshot" } }] },
      {
        role: "user" as const,
        content: [
          {
            type: "tool_result",
            tool_use_id: "call-bad",
            content: [{ type: "image", source: { type: "base64", media_type: "image/png", data: "" } }],
          },
        ],
      },
    ];
    expect(() => toResponsesInput(malformed, "openai-codex")).toThrow(/provider protocol error: invalid image tool result/);
    expect(() => toCompletionsMessages("", malformed)).toThrow(/provider protocol error: invalid image tool result/);
    expect(() => googleGenerateBody("", malformed, [])).toThrow(/provider protocol error: invalid image tool result/);
  });
});
