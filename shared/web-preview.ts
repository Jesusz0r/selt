/**
 * Pure helpers for the live Web Preview (localhost + approved external https://)
 * and visual inspector.
 *
 * Zero Node imports: this module bundles into the renderer, the preview
 * preload and the main process alike. Everything here treats page data as
 * untrusted text: ANSI/control sequences are stripped, values are capped and
 * the draft that reaches a terminal is clearly tagged as page-supplied.
 */

import type { WebPreviewBounds } from "./types.js";

export const MAX_PREVIEW_ERRORS = 10;
export const MAX_PREVIEW_CONSOLE_LOGS = 50;
export const MAX_PREVIEW_NETWORK_LOGS = 50;
export const MAX_PREVIEW_ERROR_BYTES = 512;
export const MAX_PREVIEW_TEXT_CHARS = 240;
export const MAX_PREVIEW_SELECTOR_CHARS = 240;
export const PREVIEW_GET_PROPERTIES = ["text", "html", "value", "title", "url"] as const;
export type PreviewGetProperty = (typeof PREVIEW_GET_PROPERTIES)[number];
export const PREVIEW_VIEWPORTS = ["desktop", "tablet", "mobile"] as const;
export const PREVIEW_SCROLL_DIRECTIONS = ["up", "down", "left", "right", "top", "bottom"] as const;
export type PreviewScrollDirection = (typeof PREVIEW_SCROLL_DIRECTIONS)[number];
export const PREVIEW_LOG_KINDS = ["all", "console", "network", "errors"] as const;
export type PreviewLogKind = (typeof PREVIEW_LOG_KINDS)[number];
export const PREVIEW_PASTE_CHORD_ERROR = "press cannot paste the clipboard; use fill or type with the text";

export function isPreviewPasteChord(key: string): boolean {
  const parts = key.toLowerCase().split("+").map((p) => p.trim()).filter(Boolean);
  const last = parts.at(-1);
  const modified = parts.some((p) => p === "meta" || p === "cmd" || p === "command" || p === "control" || p === "ctrl");
  return (last === "v" && modified) || (last === "insert" && parts.includes("shift"));
}

/** Marker that frames every inspector or error draft delivered to a terminal. */
export const PREVIEW_SELECTION_HEADER = "[Web Preview selection — untrusted page data]";
export const PREVIEW_SELECTION_FOOTER = "[/Web Preview selection]";
export const PREVIEW_ERRORS_HEADER = "[Web Preview errors — untrusted page data]";
export const PREVIEW_ERRORS_FOOTER = "[/Web Preview errors]";

const CONTROL_CHARS = /[\u0000-\u001f\u007f]/;
const CONTROL_CHARS_ALL = /[\u0000-\u001f\u007f]/g;
const ANSI_OSC = /\u001b\][^\u0007\u001b]*(?:\u0007|\u001b\\)/g;
const ANSI_CSI = /\u001b\[[0-?]*[ -/]*[@-~]/g;
const ANSI_OTHER = /\u001b[@-_]?/g;

/** Bare dev-server origins that are complete URLs once `http://` is prepended. */
const BARE_LOCAL_HOST =
  /^(?:localhost|127\.0\.0\.1|\[::1\]|0\.0\.0\.0|(?:[a-z0-9-]+\.)+localhost):\d{1,5}(?:[/?#]\S*)?$/i;

/** Clamp by UTF-16 length without splitting a surrogate pair. */
function clampChars(value: string, maxChars: number): string {
  const cap = Number.isFinite(maxChars) ? Math.max(0, Math.floor(maxChars)) : 0;
  if (cap === 0) return "";
  if (value.length <= cap) return value;
  let end = cap;
  const last = value.charCodeAt(end - 1);
  if (last >= 0xd800 && last <= 0xdbff) end -= 1;
  return value.slice(0, Math.max(0, end));
}

function normalizeHostName(hostname: string): string {
  let host = hostname.trim().toLowerCase();
  if (host.startsWith("[") && host.endsWith("]")) host = host.slice(1, -1);
  const zone = host.indexOf("%");
  if (zone !== -1) host = host.slice(0, zone);
  return host.replace(/\.+$/, "");
}

function parseIpv4Octets(host: string): [number, number, number, number] | null {
  const parts = host.split(".");
  if (parts.length !== 4) return null;
  const out: number[] = [];
  for (const part of parts) {
    if (!/^\d{1,3}$/.test(part)) return null;
    const n = Number(part);
    if (n < 0 || n > 255) return null;
    out.push(n);
  }
  return [out[0]!, out[1]!, out[2]!, out[3]!];
}

function isRestrictedIpv4Octets(a: number, b: number, _c: number, _d: number): boolean {
  if (a === 0 || a === 10 || a === 127) return true;
  if (a === 100 && b >= 64 && b <= 127) return true;
  if (a === 169 && b === 254) return true;
  if (a === 172 && b >= 16 && b <= 31) return true;
  if (a === 192 && b === 168) return true;
  if (a >= 224) return true;
  return false;
}

function parseIpv6Groups(host: string): number[] | null {
  if (!host.includes(":")) return null;
  const halves = host.split("::");
  if (halves.length > 2) return null;

  const parseSide = (side: string, allowTrailingIpv4: boolean): number[] | null => {
    if (!side) return [];
    const tokens = side.split(":");
    const groups: number[] = [];
    for (let i = 0; i < tokens.length; i++) {
      const token = tokens[i]!;
      if (!token) return null;
      if (allowTrailingIpv4 && i === tokens.length - 1 && token.includes(".")) {
        const ipv4 = parseIpv4Octets(token);
        if (!ipv4) return null;
        groups.push((ipv4[0] << 8) | ipv4[1], (ipv4[2] << 8) | ipv4[3]);
      } else {
        if (!/^[0-9a-f]{1,4}$/.test(token)) return null;
        groups.push(Number.parseInt(token, 16));
      }
    }
    return groups;
  };

  if (halves.length === 1) {
    const groups = parseSide(halves[0]!, true);
    return groups && groups.length === 8 ? groups : null;
  }
  const left = parseSide(halves[0]!, false);
  const right = parseSide(halves[1]!, true);
  if (!left || !right) return null;
  const missing = 8 - left.length - right.length;
  if (missing < 1) return null;
  return [...left, ...new Array<number>(missing).fill(0), ...right];
}

/** True for localhost, loopback, or a strict `*.localhost` subdomain. */
export function isLocalhostPreviewHostname(hostname: string): boolean {
  const host = normalizeHostName(hostname);
  if (host === "localhost" || host === "127.0.0.1" || host === "::1") return true;
  return host.length > ".localhost".length && host.endsWith(".localhost");
}

/** True for private, link-local, multicast, loopback, and `.local`/`.internal` hosts. */
export function isRestrictedPreviewHostname(hostname: string): boolean {
  const host = normalizeHostName(hostname);
  if (!host) return true;
  if (host === "local" || host.endsWith(".local") || host === "internal" || host.endsWith(".internal")) return true;
  const ipv4 = parseIpv4Octets(host);
  if (ipv4) return isRestrictedIpv4Octets(ipv4[0], ipv4[1], ipv4[2], ipv4[3]);
  const ipv6 = parseIpv6Groups(host);
  if (!ipv6) return false;
  if (ipv6.every((g) => g === 0)) return true; // ::
  if (ipv6.slice(0, 7).every((g) => g === 0) && ipv6[7] === 1) return true; // ::1
  if ((ipv6[0]! & 0xfe00) === 0xfc00) return true; // fc00::/7 ULA
  if ((ipv6[0]! & 0xffc0) === 0xfe80) return true; // fe80::/10 link-local
  if ((ipv6[0]! & 0xff00) === 0xff00) return true; // ff00::/8 multicast
  if (ipv6.slice(0, 5).every((g) => g === 0) && ipv6[5] === 0xffff) {
    const hi = ipv6[6]!;
    const lo = ipv6[7]!;
    return isRestrictedIpv4Octets((hi >> 8) & 0xff, hi & 0xff, (lo >> 8) & 0xff, lo & 0xff);
  }
  // NAT64 well-known prefix 64:ff9b::/96 (embedded IPv4 in last two groups)
  if (ipv6[0] === 0x0064 && ipv6[1] === 0xff9b && ipv6.slice(2, 6).every((g) => g === 0)) {
    const hi = ipv6[6]!;
    const lo = ipv6[7]!;
    return isRestrictedIpv4Octets((hi >> 8) & 0xff, hi & 0xff, (lo >> 8) & 0xff, lo & 0xff);
  }
  return false;
}

/** True when a hostname is either localhost or a non-restricted external host. */
export function isAllowedPreviewHostname(hostname: string): boolean {
  if (isLocalhostPreviewHostname(hostname)) return true;
  return !isRestrictedPreviewHostname(hostname);
}

/**
 * Parse a preview URL for either localhost http(s) or public external https://.
 * Rejects non-http(s) schemes, credentials, external http://, and private/SSRF hosts.
 */
export function normalizePreviewUrl(
  raw: string,
): { ok: true; url: string; displayUrl: string } | { ok: false; error: string } {
  const value = raw.trim();
  if (!value) return { ok: false, error: "Enter a localhost or https:// URL" };
  if (CONTROL_CHARS.test(value)) return { ok: false, error: "The URL contains control characters" };
  const candidate = BARE_LOCAL_HOST.test(value) ? `http://${value}` : value;
  let url: URL;
  try {
    url = new URL(candidate);
  } catch {
    return { ok: false, error: "Enter a valid URL, for example http://localhost:3000 or https://example.com" };
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    return { ok: false, error: "Only http and https preview URLs are allowed" };
  }
  if (url.username || url.password) return { ok: false, error: "URL credentials are not allowed" };
  if (url.hostname === "0.0.0.0") url.hostname = "localhost";
  const localhost = isLocalhostPreviewHostname(url.hostname);
  if (!localhost) {
    if (url.protocol !== "https:") {
      return { ok: false, error: "External preview URLs must use https://" };
    }
    if (isRestrictedPreviewHostname(url.hostname)) {
      return { ok: false, error: "Preview URL host is not allowed" };
    }
  }
  const href = url.href;
  const displayUrl = url.pathname === "/" && !url.search && !url.hash ? url.origin : href;
  return { ok: true, url: href, displayUrl };
}

/** True when a URL is safe to load in a preview view. */
export function isAllowedPreviewUrl(raw: string): boolean {
  return normalizePreviewUrl(raw).ok;
}

/** True when a URL resolves to localhost/loopback rather than an external host. */
export function isLocalhostPreviewUrl(raw: string): boolean {
  const parsed = normalizePreviewUrl(raw);
  if (!parsed.ok) return false;
  try {
    return isLocalhostPreviewHostname(new URL(parsed.url).hostname);
  } catch {
    return false;
  }
}

/** One line of untrusted text: no ANSI, no control characters, capped. */
export function sanitizePreviewText(raw: string, maxChars: number): string {
  const clean = raw
    .replace(ANSI_OSC, "")
    .replace(ANSI_CSI, "")
    .replace(ANSI_OTHER, "")
    .replace(CONTROL_CHARS_ALL, " ")
    .replace(/\s+/g, " ")
    .trim();
  return clampChars(clean, maxChars);
}

/** URL for a prompt: origin + path + query only (no credentials, hash or controls). */
export function sanitizePreviewUrlForPrompt(raw: string): string {
  let value = raw;
  try {
    const url = new URL(raw);
    value = `${url.origin}${url.pathname}${url.search}`;
  } catch {
    // Not a URL: fall through to plain text sanitization.
  }
  return clampChars(sanitizePreviewText(value, MAX_PREVIEW_TEXT_CHARS), MAX_PREVIEW_TEXT_CHARS);
}

/** Cap a string by encoded UTF-8 bytes without splitting a code point. */
export function truncateUtf8Bytes(raw: string, maxBytes: number): string {
  const cap = Number.isFinite(maxBytes) ? Math.max(0, Math.floor(maxBytes)) : 0;
  if (cap === 0 || raw.length === 0) return "";
  if (raw.length * 3 <= cap) return raw;
  let used = 0;
  let i = 0;
  while (i < raw.length) {
    const cp = raw.codePointAt(i)!;
    const step = cp > 0xffff ? 2 : 1;
    const bytes = cp <= 0x7f ? 1 : cp <= 0x7ff ? 2 : cp <= 0xffff ? 3 : 4;
    if (used + bytes > cap) break;
    used += bytes;
    i += step;
  }
  return i === raw.length ? raw : raw.slice(0, i);
}

/** One bounded error line. Never carries headers, cookies or page HTML. */
export function formatPreviewErrorLine(err: {
  source: "console" | "network" | "load";
  message: string;
  url?: string;
  statusCode?: number;
}): string {
  const message = sanitizePreviewText(err.message, MAX_PREVIEW_TEXT_CHARS * 4) || "Preview error";
  const status =
    typeof err.statusCode === "number" && Number.isFinite(err.statusCode)
      ? ` (HTTP ${Math.trunc(err.statusCode)})`
      : "";
  const url = err.url ? ` ${sanitizePreviewUrlForPrompt(err.url)}` : "";
  return truncateUtf8Bytes(`[${err.source}] ${message}${status}${url}`, MAX_PREVIEW_ERROR_BYTES);
}

/** One bounded console log line (log/info/warn/error). */
export function formatPreviewConsoleLogLine(entry: {
  level: "log" | "info" | "warn" | "error";
  message: string;
  url?: string;
}): string {
  const message = sanitizePreviewText(entry.message, MAX_PREVIEW_TEXT_CHARS * 4) || "Console message";
  const url = entry.url ? ` ${sanitizePreviewUrlForPrompt(entry.url)}` : "";
  return truncateUtf8Bytes(`[${entry.level}] ${message}${url}`, MAX_PREVIEW_ERROR_BYTES);
}

/** One bounded network log line (no headers, cookies, or bodies). */
export function formatPreviewNetworkLogLine(entry: {
  method?: string;
  statusCode?: number;
  error?: string;
  url: string;
  resourceType?: string;
  durationMs?: number;
}): string {
  const method = sanitizePreviewText(entry.method ?? "GET", 16).toUpperCase() || "GET";
  const outcome = typeof entry.statusCode === "number" && Number.isFinite(entry.statusCode)
    ? String(Math.trunc(entry.statusCode))
    : sanitizePreviewText(entry.error ?? "FAILED", 64) || "FAILED";
  const rtype = entry.resourceType ? ` (${sanitizePreviewText(entry.resourceType, 24)})` : "";
  const dur = typeof entry.durationMs === "number" && Number.isFinite(entry.durationMs) && entry.durationMs >= 0
    ? ` ${Math.round(entry.durationMs)}ms`
    : "";
  const url = sanitizePreviewUrlForPrompt(entry.url);
  return truncateUtf8Bytes(`[${method} ${outcome}]${rtype} ${url}${dur}`, MAX_PREVIEW_ERROR_BYTES);
}

/** Rounded CSS rect. Width and height never go below zero. */
function roundRect(rect: { x: number; y: number; width: number; height: number }): {
  x: number;
  y: number;
  width: number;
  height: number;
} {
  const round = (value: number) => (Number.isFinite(value) ? Math.round(value) : 0);
  return {
    x: round(rect.x),
    y: round(rect.y),
    width: Math.max(0, round(rect.width)),
    height: Math.max(0, round(rect.height)),
  };
}

/**
 * The staged inspector draft. It always starts with the untrusted-data
 * marker so no line can be read as a slash command or a bang command.
 */
export function formatPreviewSelectionDraft(opts: {
  kind?: "element" | "region";
  selector: string;
  tag: string;
  text: string;
  rect: { x: number; y: number; width: number; height: number };
  url: string;
  note?: string;
  imagePath?: string;
  errors?: readonly string[];
}): string {
  const rect = roundRect(opts.rect);
  const selector = sanitizePreviewText(opts.selector, MAX_PREVIEW_SELECTOR_CHARS) || "unknown";
  const tag = sanitizePreviewText(opts.tag, 40) || "element";
  const lines = [
    PREVIEW_SELECTION_HEADER,
    `url: ${sanitizePreviewUrlForPrompt(opts.url)}`,
  ];
  if (opts.kind === "region") {
    lines.push(`region: ${rect.width}x${rect.height} at ${rect.x}, ${rect.y}`);
    lines.push(`context: ${selector}`);
  } else {
    lines.push(`element: <${tag}>`);
    lines.push(`selector: ${selector}`);
    lines.push(`bounds: ${rect.width}x${rect.height} at ${rect.x}, ${rect.y}`);
  }
  const text = sanitizePreviewText(opts.text, MAX_PREVIEW_TEXT_CHARS);
  if (text) lines.push(`text: ${text}`);
  const note = sanitizePreviewText(opts.note ?? "", MAX_PREVIEW_TEXT_CHARS);
  if (note) lines.push(`note: ${note}`);
  const imagePath = sanitizePreviewText(opts.imagePath ?? "", MAX_PREVIEW_TEXT_CHARS);
  if (imagePath) lines.push(`image: ${imagePath}`);
  const errors = (opts.errors ?? []).slice(-MAX_PREVIEW_ERRORS);
  if (errors.length > 0) {
    lines.push("recent errors:");
    for (const error of errors) {
      const line = truncateUtf8Bytes(sanitizePreviewText(error, MAX_PREVIEW_ERROR_BYTES), MAX_PREVIEW_ERROR_BYTES);
      if (line) lines.push(`- ${line}`);
    }
  }
  lines.push(PREVIEW_SELECTION_FOOTER);
  return lines.join("\n");
}

/** Staged console/network errors draft delivered to a terminal as untrusted page data. */
export function formatPreviewErrorsDraft(opts: {
  url: string;
  errors: readonly string[];
  note?: string;
}): string {
  const lines = [
    PREVIEW_ERRORS_HEADER,
    `url: ${sanitizePreviewUrlForPrompt(opts.url)}`,
  ];
  const note = sanitizePreviewText(opts.note ?? "", MAX_PREVIEW_TEXT_CHARS);
  if (note) lines.push(`note: ${note}`);
  lines.push("errors:");
  for (const rawError of opts.errors.slice(-MAX_PREVIEW_ERRORS)) {
    const line = truncateUtf8Bytes(sanitizePreviewText(rawError, MAX_PREVIEW_ERROR_BYTES), MAX_PREVIEW_ERROR_BYTES);
    if (line) lines.push(`- ${line}`);
  }
  lines.push(PREVIEW_ERRORS_FOOTER);
  return lines.join("\n");
}

/** CSS bounds scaled by the window zoom factor, as non-negative integers. */
export function scalePreviewBounds(
  bounds: WebPreviewBounds,
  zoomFactor: number,
): { x: number; y: number; width: number; height: number } {
  const zoom = Number.isFinite(zoomFactor) && zoomFactor > 0 ? zoomFactor : 1;
  const scale = (value: number) => (Number.isFinite(value) ? Math.max(0, Math.round(value * zoom)) : 0);
  return { x: scale(bounds.x), y: scale(bounds.y), width: scale(bounds.width), height: scale(bounds.height) };
}

/**
 * Reference-counted suspension for the native preview view. A native
 * WebContentsView composites above the DOM, so every overlay (modal, review,
 * menu, drag) suspends it; it restores only when the last reason resumes.
 * Listeners fire on the false <-> true transitions only.
 */
export class PreviewSuspensionCoordinator {
  private active = new Set<string>();
  private listeners = new Set<(suspended: boolean, reasons: ReadonlySet<string>) => void>();

  suspend(reason: string): void {
    const wasSuspended = this.isSuspended;
    this.active.add(reason);
    if (!wasSuspended && this.isSuspended) this.notify();
  }

  resume(reason: string): void {
    const wasSuspended = this.isSuspended;
    this.active.delete(reason);
    if (wasSuspended && !this.isSuspended) this.notify();
  }

  get isSuspended(): boolean {
    return this.active.size > 0;
  }

  get reasons(): ReadonlySet<string> {
    return this.active;
  }

  onChange(listener: (suspended: boolean, reasons: ReadonlySet<string>) => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  private notify(): void {
    const suspended = this.isSuspended;
    for (const listener of [...this.listeners]) listener(suspended, this.active);
  }
}
