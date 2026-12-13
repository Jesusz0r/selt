/**
 * Authenticated local Unix domain socket control server for Selt CLI
 * subcommands. Separate from the external-CLI HookServer and deliberately
 * minimal-privilege: it never exposes sidecars, write leases, or core protocol.
 *
 * One newline-delimited JSON request/response per connection. A 32-byte token
 * (mode 0o600 socket, 0o600 discovery file) gates every request.
 */
import { randomBytes, timingSafeEqual } from "node:crypto";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, rmSync, unlinkSync } from "node:fs";
import { createServer, type Server, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { durableAtomicWrite } from "../shared/durable-write.ts";
import { isRecord } from "../shared/guards.ts";
import {
  CLI_PREVIEW_ACTIONS,
  MAX_CLI_MESSAGE_BYTES,
  type CliCommandRequest,
  type CliPreviewAction,
  type CliResponseEnvelope,
} from "../shared/cli-protocol.ts";
import {
  PREVIEW_GET_PROPERTIES,
  PREVIEW_LOG_KINDS,
  PREVIEW_SCROLL_DIRECTIONS,
  type PreviewGetProperty,
  type PreviewLogKind,
  type PreviewScrollDirection,
} from "../shared/web-preview.ts";

/** macOS `sun_path` is 104 bytes including the terminator. */
const MAX_SOCKET_PATH_BYTES = 100;
/** Time allowed to finish one request line; cleared before handlers run. */
const READ_TIMEOUT_MS = 5_000;

export interface CliControlHandlers {
  open(req: Extract<CliCommandRequest, { type: "open" }>): Promise<CliResponseEnvelope>;
  verify(req: Extract<CliCommandRequest, { type: "verify" }>): Promise<CliResponseEnvelope>;
  preview(req: Extract<CliCommandRequest, { type: "preview" }>): Promise<CliResponseEnvelope>;
  attention(req: Extract<CliCommandRequest, { type: "attention" }>): Promise<CliResponseEnvelope>;
}

function invalidRequest(message = "Invalid request"): CliResponseEnvelope {
  return { ok: false, exitCode: 2, error: message };
}

function parseCommand(value: unknown): CliCommandRequest | null {
  if (!isRecord(value) || typeof value.type !== "string") return null;
  switch (value.type) {
    case "open":
      if (typeof value.target !== "string" || typeof value.cwd !== "string") return null;
      if (value.noFocus !== undefined && typeof value.noFocus !== "boolean") return null;
      if (value.terminalId !== undefined && typeof value.terminalId !== "string") return null;
      return {
        type: "open",
        target: value.target,
        cwd: value.cwd,
        ...(value.noFocus !== undefined ? { noFocus: value.noFocus } : {}),
        ...(value.terminalId !== undefined ? { terminalId: value.terminalId } : {}),
      };
    case "verify":
      if (typeof value.cwd !== "string") return null;
      if (value.wait !== undefined && typeof value.wait !== "boolean") return null;
      if (value.json !== undefined && typeof value.json !== "boolean") return null;
      if (value.terminalId !== undefined && typeof value.terminalId !== "string") return null;
      return {
        type: "verify",
        cwd: value.cwd,
        ...(value.wait !== undefined ? { wait: value.wait } : {}),
        ...(value.json !== undefined ? { json: value.json } : {}),
        ...(value.terminalId !== undefined ? { terminalId: value.terminalId } : {}),
      };
    case "preview": {
      if (typeof value.cwd !== "string") return null;
      let action: CliPreviewAction = "open";
      if (value.action !== undefined) {
        if (typeof value.action !== "string" || !(CLI_PREVIEW_ACTIONS as readonly string[]).includes(value.action)) {
          return null;
        }
        action = value.action as CliPreviewAction;
      }
      const optBoundedStr = (raw: unknown, max: number, allowEmpty = false): string | undefined | null => {
        if (raw === undefined) return undefined;
        if (typeof raw !== "string" || raw.length > max || /\0/.test(raw)) return null;
        if (!allowEmpty && raw.trim() === "") return null;
        return raw;
      };
      if (value.terminalId !== undefined && typeof value.terminalId !== "string") return null;
      const previewId = optBoundedStr(value.previewId, 128);
      if (previewId === null) return null;
      if (value.clearErrors !== undefined && typeof value.clearErrors !== "boolean") return null;
      if (value.url !== undefined && typeof value.url !== "string") return null;
      if (value.viewport !== undefined && value.viewport !== "desktop" && value.viewport !== "tablet" && value.viewport !== "mobile") return null;
      const selector = optBoundedStr(value.selector, 2_000);
      if (selector === null) return null;
      const text = optBoundedStr(value.text, 10_000, true);
      if (text === null) return null;
      const key = optBoundedStr(value.key, 80);
      if (key === null) return null;
      const expectedOrigin = optBoundedStr(value.expectedOrigin, 256);
      if (expectedOrigin === null) return null;
      if (value.ms !== undefined && (typeof value.ms !== "number" || !Number.isSafeInteger(value.ms) || value.ms < 1 || value.ms > 20_000)) {
        return null;
      }
      if (value.amount !== undefined && (typeof value.amount !== "number" || !Number.isSafeInteger(value.amount) || value.amount < 1 || value.amount > 10_000)) {
        return null;
      }
      let property: PreviewGetProperty | undefined;
      if (value.property !== undefined) {
        if (typeof value.property !== "string" || !(PREVIEW_GET_PROPERTIES as readonly string[]).includes(value.property)) {
          return null;
        }
        property = value.property as PreviewGetProperty;
      }
      let direction: PreviewScrollDirection | undefined;
      if (value.direction !== undefined) {
        if (typeof value.direction !== "string" || !(PREVIEW_SCROLL_DIRECTIONS as readonly string[]).includes(value.direction)) {
          return null;
        }
        direction = value.direction as PreviewScrollDirection;
      }
      let kind: PreviewLogKind | undefined;
      if (value.kind !== undefined) {
        if (typeof value.kind !== "string" || !(PREVIEW_LOG_KINDS as readonly string[]).includes(value.kind)) {
          return null;
        }
        kind = value.kind as PreviewLogKind;
      }
      if (value.clear !== undefined && typeof value.clear !== "boolean") return null;
      const reason = optBoundedStr(value.reason, 400);
      if (reason === null) return null;
      if (value.interactive !== undefined && typeof value.interactive !== "boolean") return null;
      if (value.compact !== undefined && typeof value.compact !== "boolean") return null;
      if (value.urls !== undefined && typeof value.urls !== "boolean") return null;
      if (value.noFocus !== undefined && typeof value.noFocus !== "boolean") return null;

      if (action === "open" && typeof value.url !== "string") return null;
      if (action === "viewport" && value.viewport !== "desktop" && value.viewport !== "tablet" && value.viewport !== "mobile") return null;
      if (action === "click" && selector === undefined) return null;
      if (action === "hover" && selector === undefined) return null;
      if (action === "scroll" && direction === undefined && selector === undefined) return null;
      if (action === "fill" && (selector === undefined || text === undefined)) return null;
      if (action === "type" && (selector === undefined || text === undefined || text.trim() === "")) return null;
      if (action === "press" && key === undefined) return null;
      if (action === "wait") {
        const waitArgs = [value.ms !== undefined, selector !== undefined, text !== undefined && text.trim() !== ""];
        if (text !== undefined && text.trim() === "") return null;
        if (waitArgs.filter(Boolean).length !== 1) return null;
      }
      if (action === "get") {
        if (!property) return null;
        if ((property === "text" || property === "html" || property === "value") && selector === undefined) return null;
      }
      if (action === "handoff" && value.clear !== true && reason === undefined) return null;

      return {
        type: "preview",
        action,
        cwd: value.cwd,
        ...(value.url !== undefined ? { url: value.url } : {}),
        ...(previewId !== undefined ? { previewId } : {}),
        ...(value.viewport !== undefined ? { viewport: value.viewport } : {}),
        ...(value.clearErrors !== undefined ? { clearErrors: value.clearErrors } : {}),
        ...(selector !== undefined ? { selector } : {}),
        ...(text !== undefined ? { text } : {}),
        ...(key !== undefined ? { key } : {}),
        ...(value.ms !== undefined ? { ms: value.ms } : {}),
        ...(property !== undefined ? { property } : {}),
        ...(direction !== undefined ? { direction } : {}),
        ...(value.amount !== undefined ? { amount: value.amount } : {}),
        ...(kind !== undefined ? { kind } : {}),
        ...(value.clear !== undefined ? { clear: value.clear } : {}),
        ...(reason !== undefined ? { reason } : {}),
        ...(value.interactive !== undefined ? { interactive: value.interactive } : {}),
        ...(value.compact !== undefined ? { compact: value.compact } : {}),
        ...(value.urls !== undefined ? { urls: value.urls } : {}),
        ...(expectedOrigin !== undefined ? { expectedOrigin } : {}),
        ...(value.noFocus !== undefined ? { noFocus: value.noFocus } : {}),
        ...(value.terminalId !== undefined ? { terminalId: value.terminalId } : {}),
      };
    }
    case "attention":
      if (value.json !== undefined && typeof value.json !== "boolean") return null;
      return { type: "attention", ...(value.json !== undefined ? { json: value.json } : {}) };
    default:
      return null;
  }
}

interface CliControlServerInit {
  server: Server;
  socketPath: string;
  token: string;
  discoveryPath: string;
  handlers: CliControlHandlers;
  fallbackDir: string | null;
}

export class CliControlServer {
  readonly socketPath: string;
  readonly token: string;
  readonly discoveryPath: string;
  private readonly server: Server;
  private readonly handlers: CliControlHandlers;
  private readonly fallbackDir: string | null;
  private readonly sockets = new Set<Socket>();
  private closed = false;

  private constructor(init: CliControlServerInit) {
    this.server = init.server;
    this.socketPath = init.socketPath;
    this.token = init.token;
    this.discoveryPath = init.discoveryPath;
    this.handlers = init.handlers;
    this.fallbackDir = init.fallbackDir;
  }

  static async start(userDataDir: string, handlers: CliControlHandlers): Promise<CliControlServer> {
    const token = randomBytes(32).toString("hex");
    mkdirSync(userDataDir, { recursive: true });

    const preferred = join(userDataDir, `cli-control-${process.pid}.sock`);
    let fallbackDir: string | null = null;
    let socketPath = preferred;
    if (Buffer.byteLength(preferred, "utf8") > MAX_SOCKET_PATH_BYTES) {
      fallbackDir = mkdtempSync(join(tmpdir(), "tcli-"));
      chmodSync(fallbackDir, 0o700);
      socketPath = join(fallbackDir, "c.sock");
    }

    rmSync(socketPath, { force: true });
    const server = createServer();
    const instance = new CliControlServer({
      server,
      socketPath,
      token,
      discoveryPath: join(userDataDir, "cli-control.json"),
      handlers,
      fallbackDir,
    });
    server.on("connection", (socket) => instance.take(socket));

    try {
      await new Promise<void>((resolve, reject) => {
        const fail = (error: Error): void => reject(error);
        server.once("error", fail);
        server.listen(socketPath, () => {
          server.removeListener("error", fail);
          resolve();
        });
      });
      chmodSync(socketPath, 0o600);
      await durableAtomicWrite(
        instance.discoveryPath,
        `${JSON.stringify({ pid: process.pid, socketPath, token })}\n`,
      );
      chmodSync(instance.discoveryPath, 0o600);
      return instance;
    } catch (error) {
      server.close();
      rmSync(socketPath, { force: true });
      if (fallbackDir) rmSync(fallbackDir, { recursive: true, force: true });
      throw error;
    }
  }

  /** Idempotent: stop accepting, drop clients, remove owned files. */
  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    for (const socket of this.sockets) socket.destroy();
    this.sockets.clear();
    await new Promise<void>((resolve) => this.server.close(() => resolve()));
    rmSync(this.socketPath, { force: true });
    if (this.fallbackDir) rmSync(this.fallbackDir, { recursive: true, force: true });
    this.removeOwnedDiscovery();
  }

  private removeOwnedDiscovery(): void {
    try {
      const parsed: unknown = JSON.parse(readFileSync(this.discoveryPath, "utf8"));
      if (isRecord(parsed) && parsed.pid === process.pid && parsed.token === this.token) {
        unlinkSync(this.discoveryPath);
      }
    } catch {
      /* already gone or owned by another instance */
    }
  }

  private authorized(value: unknown): boolean {
    if (typeof value !== "string") return false;
    const expected = Buffer.from(this.token, "utf8");
    const actual = Buffer.from(value, "utf8");
    return actual.length === expected.length && timingSafeEqual(expected, actual);
  }

  private async handle(line: string): Promise<CliResponseEnvelope> {
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      return invalidRequest();
    }
    if (!isRecord(parsed)) return invalidRequest();
    if (!this.authorized(parsed.token)) return { ok: false, exitCode: 2, error: "Unauthorized" };
    const command = parseCommand(parsed.command);
    if (command === null) return invalidRequest();
    switch (command.type) {
      case "open":
        return this.handlers.open(command);
      case "verify":
        return this.handlers.verify(command);
      case "preview":
        return this.handlers.preview(command);
      case "attention":
        return this.handlers.attention(command);
    }
  }

  private take(socket: Socket): void {
    if (this.closed) {
      socket.destroy();
      return;
    }
    this.sockets.add(socket);
    const chunks: Buffer[] = [];
    let bytes = 0;
    let settled = false;
    const timeout = setTimeout(() => {
      if (settled) return;
      settled = true;
      socket.destroy();
    }, READ_TIMEOUT_MS);
    const settle = (): boolean => {
      if (settled) return false;
      settled = true;
      clearTimeout(timeout);
      return true;
    };
    const reply = (response: CliResponseEnvelope): void => {
      if (socket.destroyed) return;
      const payload = `${JSON.stringify(response)}\n`;
      if (Buffer.byteLength(payload, "utf8") > MAX_CLI_MESSAGE_BYTES) {
        socket.end(`${JSON.stringify({ ok: false, exitCode: 1, error: "Response exceeded protocol size limit" })}\n`);
        return;
      }
      socket.end(payload);
    };

    socket.once("close", () => {
      settle();
      this.sockets.delete(socket);
    });
    socket.on("error", () => {
      settle();
      socket.destroy();
    });
    socket.on("data", (chunk: Buffer) => {
      if (settled) return;
      bytes += chunk.length;
      if (bytes > MAX_CLI_MESSAGE_BYTES) {
        settle();
        if (!socket.destroyed) {
          socket.write(`${JSON.stringify({ ok: false, exitCode: 2, error: "Request too large" })}\n`);
          socket.destroySoon();
        }
        return;
      }
      chunks.push(chunk);
      if (!chunk.includes(0x0a)) return;
      if (!settle()) return;
      const line = Buffer.concat(chunks).toString("utf8");
      void this.handle(line.slice(0, line.indexOf("\n"))).then(reply, (error: unknown) => {
        reply({ ok: false, exitCode: 2, error: error instanceof Error ? error.message : "Request failed" });
      });
    });
  }
}
