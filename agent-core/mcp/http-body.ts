import type { PolicyHttpResponse } from "../main/policy-fetch.ts";

export class McpHttpBodyError extends Error {
  readonly kind: "too-large" | "invalid-utf8" | "unbounded";
  constructor(kind: "too-large" | "invalid-utf8" | "unbounded", message: string) {
    super(message);
    this.name = "McpHttpBodyError";
    this.kind = kind;
  }
}

/**
 * Fail-closed bounded UTF-8 reader for node:http PolicyHttpResponse streams.
 */
export async function readCappedHttpBody(
  res: PolicyHttpResponse,
  maxBytes: number,
  label: string,
): Promise<string> {
  const declared = res.headers.get("content-length")?.trim() ?? "";
  const declaredBytes = /^\d+$/.test(declared) ? Number(declared) : null;
  if (declaredBytes !== null && !Number.isSafeInteger(declaredBytes)) {
    throw new McpHttpBodyError("unbounded", `mcp ${label} response body cannot be bounded`);
  }
  if (declaredBytes !== null && declaredBytes > maxBytes) {
    res.cancel();
    throw new McpHttpBodyError("too-large", `mcp ${label} response too large`);
  }
  const chunks: Buffer[] = [];
  let used = 0;
  try {
    for await (const chunk of res.body) {
      const raw = chunk as Uint8Array;
      const bytes = raw.byteLength;
      if (used + bytes > maxBytes) {
        throw new McpHttpBodyError("too-large", `mcp ${label} response too large`);
      }
      chunks.push(Buffer.isBuffer(raw) ? raw : Buffer.from(raw.buffer, raw.byteOffset, raw.byteLength));
      used += bytes;
    }
  } catch (err) {
    res.cancel();
    throw err;
  }
  try {
    return new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks, used));
  } catch {
    throw new McpHttpBodyError("invalid-utf8", `mcp ${label} response is not valid UTF-8`);
  }
}
