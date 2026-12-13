/**
 * Shared Node-only socket client transport for the Selt CLI control server.
 *
 * Used by both `electron/cli-client.ts` (standalone `selt` binary) and
 * `agent-core/main/preview.ts` (model-facing `preview` tool).
 */
import { createConnection } from "node:net";
import { MAX_CLI_MESSAGE_BYTES, type CliCommandRequest, type CliResponseEnvelope } from "./cli-protocol.ts";

export interface CliDiscoveryTarget {
  socketPath: string;
  token: string;
}

function parseResponse(raw: string): CliResponseEnvelope | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return null;
  const record = parsed as Record<string, unknown>;
  if (typeof record.ok !== "boolean" || !Number.isSafeInteger(record.exitCode)) return null;
  const response: CliResponseEnvelope = { ok: record.ok, exitCode: record.exitCode as number };
  if (typeof record.message === "string") response.message = record.message;
  if (typeof record.error === "string") response.error = record.error;
  if (record.data !== undefined) response.data = record.data;
  return response;
}

/** One newline-delimited request/response over the control socket. */
export function sendCliRequest(
  target: CliDiscoveryTarget,
  command: CliCommandRequest,
  opts?: { timeoutMs?: number; signal?: AbortSignal },
): Promise<CliResponseEnvelope> {
  if (opts?.signal?.aborted) {
    return Promise.reject(new Error("Request aborted"));
  }
  return new Promise((resolve, reject) => {
    const socket = createConnection(target.socketPath);
    const chunks: Buffer[] = [];
    let bytes = 0;
    let settled = false;
    let timer: ReturnType<typeof setTimeout> | null = null;

    const cleanup = (): void => {
      if (timer) {
        clearTimeout(timer);
        timer = null;
      }
      opts?.signal?.removeEventListener("abort", onAbort);
    };

    const fail = (error: Error): void => {
      if (settled) return;
      settled = true;
      cleanup();
      socket.destroy();
      reject(error);
    };

    const onAbort = (): void => {
      fail(new Error("Request aborted"));
    };

    if (opts?.signal) {
      opts.signal.addEventListener("abort", onAbort, { once: true });
    }
    if (opts?.timeoutMs !== undefined && Number.isFinite(opts.timeoutMs) && opts.timeoutMs > 0) {
      timer = setTimeout(() => fail(new Error("Request timed out")), opts.timeoutMs);
      timer.unref?.();
    }

    socket.on("error", fail);
    socket.on("connect", () => {
      socket.write(`${JSON.stringify({ token: target.token, command })}\n`);
    });
    socket.on("data", (chunk: Buffer) => {
      if (settled) return;
      bytes += chunk.length;
      if (bytes > MAX_CLI_MESSAGE_BYTES) {
        fail(new Error("Response too large"));
        return;
      }
      chunks.push(chunk);
      if (!chunk.includes(0x0a)) return;
      const line = Buffer.concat(chunks).toString("utf8");
      const response = parseResponse(line.slice(0, line.indexOf("\n")));
      if (response === null) {
        fail(new Error("Invalid response from Selt"));
        return;
      }
      settled = true;
      cleanup();
      socket.end();
      resolve(response);
    });
    socket.on("end", () => {
      if (!settled) fail(new Error("Selt closed the connection without a response"));
    });
  });
}
