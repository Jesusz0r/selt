/**
 * Lightweight A/B benchmark runner comparing Selt (`selt-agent -p`),
 * an optional baseline Selt binary (`selt-base`), OpenCode (`opencode run --format json`),
 * and Pi (`pi --mode json -p`) on identical tasks in isolated temporary Git repos.
 *
 * Opt-in diagnostic/benchmark tool (not wired into CI).
 *
 *   node --experimental-strip-types --no-warnings scripts/bench-compare.ts --help
 */

import { execFileSync, spawn } from "node:child_process";
import {
  accessSync,
  constants as fsConstants,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from "node:fs";
import { homedir, tmpdir } from "node:os";
import { createConnection } from "node:net";
import { createHash } from "node:crypto";
import { dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

export type AgentName = "selt" | "selt-base" | "opencode" | "pi" | "muse";
export type SeltMode = "headless" | "desktop";

export interface BoardSeedNote {
  readonly topic: string;
  readonly message: string;
  readonly kind?: "contract" | "decision" | "status" | "blocker";
}

export interface BenchTask {
  readonly id: string;
  readonly repo: string;
  readonly baseCommit: string;
  readonly prompt: string;
  readonly verify: string;
  readonly setup?: string;
  readonly verifyPatch?: string;
  readonly timeoutS?: number;
  readonly expectedDelegation?: 0 | 1 | 2;
  readonly boardSeed?: readonly BoardSeedNote[];
}

export interface BenchOptions {
  readonly agents: readonly AgentName[];
  readonly runs: number;
  readonly outDir: string;
  readonly provider?: string;
  readonly model?: string;
  readonly opencodeModel?: string;
  readonly piModel?: string;
  readonly museModel?: string;
  readonly effort?: string;
  readonly subagentModel?: string;
  readonly subagentEffort?: string;
  readonly seltMode?: SeltMode;
  readonly seltBin: string;
  readonly seltAppBin?: string;
  readonly seltBaseBin?: string;
  readonly seltBaseAppBin?: string;
  readonly opencodeBin?: string;
  readonly piBin?: string;
  readonly museBin?: string;
  readonly judge?: boolean;
  readonly keepWorktrees?: boolean;
  readonly defaultTimeoutS?: number;
  readonly baseEnv?: NodeJS.ProcessEnv;
}

export interface ModelUsageBreakdown {
  readonly turns: number;
  readonly input: number;
  readonly cacheRead: number;
  readonly cacheWrite: number;
  readonly output: number;
  readonly costUsd: number | null;
}

export interface OrchestrationMetrics {
  readonly delegationLevel: 0 | 1 | 2 | null;
  readonly sessionsOpened: number | null;
  readonly handoffsOpened: number | null;
  readonly subagentsSpawned: number | null;
  readonly untracedSubagents: number | null;
  readonly planTasksTotal: number | null;
  readonly planTasksDone: number | null;
  readonly boardNotesPosted: number | null;
  readonly standbyObserved: boolean | null;
  readonly taskUnblockedObserved: boolean | null;
  readonly modelsUsed: Record<string, ModelUsageBreakdown> | null;
  readonly contractNotesPosted?: number | null;
  readonly decisionNotesPosted?: number | null;
  readonly contractContextInjected?: number | null;
  readonly touchedSummaryInjected?: number | null;
  readonly childShellChecksSeen?: number | null;
  readonly allSiblingsFooterSeen?: boolean | null;
  readonly integrationGateTriggered?: boolean | null;
  readonly postChildBashChecks?: number | null;
  readonly planWaitCalls?: number | null;
  readonly planClaimCalls?: number | null;
  readonly boardReadCalls?: number | null;
}

export type FailureKind = "pass" | "wiring" | "logic" | "timeout" | "error";

export interface QualityScore {
  readonly score: number;
  readonly correctness: number;
  readonly contractClarity: number;
  readonly edgeCases: number;
  readonly simplicity: number;
  readonly rationale: string;
}

export interface AgentMetrics {
  readonly turns: number;
  readonly toolCalls: number | null;
  readonly input: number | null;
  readonly cacheRead: number | null;
  readonly cacheWrite: number | null;
  readonly output: number | null;
  readonly reasoning: number | null;
  readonly costUsd: number | null;
  readonly editsWithoutCheck: number | null;
  readonly settledFailures: number | null;
  readonly nqwFailures: number | null;
  readonly malformedLines: number;
  readonly orchestration?: OrchestrationMetrics;
}

export interface DiffStats {
  readonly filesChanged: number;
  readonly insertions: number;
  readonly deletions: number;
}

export interface TaskRunResult {
  readonly taskId: string;
  readonly agent: AgentName;
  readonly run: number;
  readonly verified: boolean;
  readonly verifyExitCode: number | null;
  readonly agentExitCode: number | null;
  readonly timedOut: boolean;
  readonly durationMs: number;
  readonly diff: DiffStats;
  readonly metrics: AgentMetrics;
  readonly expectedDelegation?: 0 | 1 | 2;
  readonly failureKind?: FailureKind;
  readonly quality?: QualityScore;
  readonly error?: string;
}

export interface AgentSummary {
  readonly agent: AgentName;
  readonly totalRuns: number;
  readonly passedRuns: number;
  readonly passRate: number;
  readonly wiringFailures: number;
  readonly wiringFailureRate: number;
  readonly medianDurationS: number;
  readonly totalTurns: number;
  readonly inputTokens: number | null;
  readonly cacheReadTokens: number | null;
  readonly cacheWriteTokens: number | null;
  readonly outputTokens: number | null;
  readonly reasoningTokens: number | null;
  readonly cacheHitRate: number | null;
  readonly totalCostUsd: number | null;
  readonly unverifiedFailures: number | null;
  readonly avgFilesChanged: number;
  readonly avgQualityScore: number | null;
}

export interface CommandSpec {
  readonly command: string;
  readonly args: readonly string[];
  readonly env: NodeJS.ProcessEnv;
}

const VALID_TASK_ID_RE = /^[A-Za-z0-9_-]{1,64}$/;
const TRACE_TURN_FILE_RE = /^turn-\d+\.json$/;
const DEFAULT_TIMEOUT_S = 600;
const KILL_GRACE_MS = 3_000;
const DEFAULT_INSTALLED_SELT_AGENT = "/Applications/Selt.app/Contents/MacOS/selt-agent";
const DEFAULT_INSTALLED_SELT_APP = "/Applications/Selt.app/Contents/MacOS/selt";
const DESKTOP_STARTUP_TIMEOUT_MS = 20_000;
const DESKTOP_POLL_INTERVAL_MS = 1_500;
const DESKTOP_IDLE_POLLS_NORMAL = 3;
const DESKTOP_IDLE_POLLS_STANDBY = 8;
const MAX_JUDGE_DIFF_CHARS = 40_000;
const MUTATING_TOOLS = new Set(["edit", "edit_file", "write_file", "delete_file"]);
const VALID_BOARD_NOTE_KINDS = new Set(["contract", "decision", "status", "blocker"]);
const WIRING_FAILURE_RE =
  /does not provide an export named|ERR_MODULE_NOT_FOUND|Cannot find module|is not a function|is not a constructor|Cannot read propert(y|ies) of (undefined|null)|ReferenceError:|SyntaxError:|\[WIRING\]/i;

export function classifyVerifyFailure(opts: {
  readonly verified: boolean;
  readonly timedOut: boolean;
  readonly runError?: string;
  readonly verifyLog: string;
}): FailureKind {
  if (opts.verified) return "pass";
  if (opts.timedOut) return "timeout";
  if (opts.runError !== undefined) return "error";
  if (WIRING_FAILURE_RE.test(opts.verifyLog)) return "wiring";
  return "logic";
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function nonEmptyString(value: unknown, label: string): string {
  if (typeof value !== "string" || !value.trim()) {
    throw new Error(`${label} must be a non-empty string`);
  }
  return value.trim();
}

function optionalString(value: unknown, label: string): string | undefined {
  if (value === undefined) return undefined;
  if (typeof value !== "string") throw new Error(`${label} must be a string`);
  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}

function resolveTaskPath(baseDir: string, candidate: string): string {
  return isAbsolute(candidate) ? candidate : resolve(baseDir, candidate);
}

/**
 * Parse a benchmark task definition JSON file (`BenchTask[]` or `{ tasks: BenchTask[] }`).
 * Relative `repo` and `verifyPatch` paths are resolved against `dirname(filePath)`.
 */
export function parseTasksFile(filePath: string): BenchTask[] {
  const absFile = resolve(filePath);
  const baseDir = dirname(absFile);
  let rawParsed: unknown;
  try {
    rawParsed = JSON.parse(readFileSync(absFile, "utf8"));
  } catch (error) {
    const msg = error instanceof Error ? error.message : String(error);
    throw new Error(`failed to parse tasks file ${absFile}: ${msg}`);
  }

  const list = Array.isArray(rawParsed)
    ? rawParsed
    : isRecord(rawParsed) && Array.isArray(rawParsed.tasks)
      ? rawParsed.tasks
      : null;
  if (!list || list.length === 0) {
    throw new Error("tasks file must contain a non-empty array or { tasks: [...] }");
  }

  const seen = new Set<string>();
  const tasks: BenchTask[] = [];
  for (let i = 0; i < list.length; i++) {
    const item = list[i];
    if (!isRecord(item)) throw new Error(`task[${i}] must be an object`);
    const id = nonEmptyString(item.id, `task[${i}].id`);
    if (!VALID_TASK_ID_RE.test(id)) {
      throw new Error(`task[${i}].id '${id}' must match ${VALID_TASK_ID_RE}`);
    }
    if (seen.has(id)) throw new Error(`duplicate task id '${id}'`);
    seen.add(id);

    const repoRaw = nonEmptyString(item.repo, `task[${i}].repo`);
    const baseCommit = nonEmptyString(item.baseCommit, `task[${i}].baseCommit`);
    const prompt = nonEmptyString(item.prompt, `task[${i}].prompt`);
    const verify = nonEmptyString(item.verify, `task[${i}].verify`);
    const setup = optionalString(item.setup, `task[${i}].setup`);
    const verifyPatchRaw = optionalString(item.verifyPatch, `task[${i}].verifyPatch`);
    let timeoutS: number | undefined;
    if (item.timeoutS !== undefined) {
      if (typeof item.timeoutS !== "number" || !Number.isFinite(item.timeoutS) || item.timeoutS <= 0) {
        throw new Error(`task[${i}].timeoutS must be a positive finite number`);
      }
      timeoutS = item.timeoutS;
    }
    let expectedDelegation: 0 | 1 | 2 | undefined;
    if (item.expectedDelegation !== undefined) {
      if (item.expectedDelegation !== 0 && item.expectedDelegation !== 1 && item.expectedDelegation !== 2) {
        throw new Error(`task[${i}].expectedDelegation must be 0, 1, or 2`);
      }
      expectedDelegation = item.expectedDelegation;
    }

    let boardSeed: BoardSeedNote[] | undefined;
    if (item.boardSeed !== undefined) {
      if (!Array.isArray(item.boardSeed)) {
        throw new Error(`task[${i}].boardSeed must be an array`);
      }
      boardSeed = item.boardSeed.map((entry, j) => {
        if (!isRecord(entry)) {
          throw new Error(`task[${i}].boardSeed[${j}] must be an object`);
        }
        const topic = nonEmptyString(entry.topic, `task[${i}].boardSeed[${j}].topic`);
        const message = nonEmptyString(entry.message, `task[${i}].boardSeed[${j}].message`);
        const kindRaw = optionalString(entry.kind, `task[${i}].boardSeed[${j}].kind`);
        if (kindRaw !== undefined && !VALID_BOARD_NOTE_KINDS.has(kindRaw)) {
          throw new Error(
            `task[${i}].boardSeed[${j}].kind '${kindRaw}' must be contract, decision, status, or blocker`,
          );
        }
        return {
          topic,
          message,
          ...(kindRaw !== undefined ? { kind: kindRaw as BoardSeedNote["kind"] } : {}),
        };
      });
    }

    tasks.push({
      id,
      repo: resolveTaskPath(baseDir, repoRaw),
      baseCommit,
      prompt,
      verify,
      ...(setup !== undefined ? { setup } : {}),
      ...(verifyPatchRaw !== undefined ? { verifyPatch: resolveTaskPath(baseDir, verifyPatchRaw) } : {}),
      ...(timeoutS !== undefined ? { timeoutS } : {}),
      ...(expectedDelegation !== undefined ? { expectedDelegation } : {}),
      ...(boardSeed !== undefined ? { boardSeed } : {}),
    });
  }
  return tasks;
}

/**
 * Strip inherited `PI_*` and `SELT_*` environment variables (keeping explicit
 * `SELT_AUTH_PATH` if present) so headless runs never inherit a host session.
 */
export function sanitizeBenchEnv(baseEnv: NodeJS.ProcessEnv = process.env): NodeJS.ProcessEnv {
  const out: NodeJS.ProcessEnv = {};
  for (const [key, value] of Object.entries(baseEnv)) {
    if (value === undefined) continue;
    if (key.startsWith("PI_")) continue;
    if (key.startsWith("SELT_") && key !== "SELT_AUTH_PATH") continue;
    out[key] = value;
  }
  return out;
}

export function buildSeltCommand(opts: {
  readonly prompt: string;
  readonly seltBin: string;
  readonly cwd: string;
  readonly sessionDir: string;
  readonly provider?: string;
  readonly model?: string;
  readonly effort?: string;
  readonly baseEnv?: NodeJS.ProcessEnv;
}): CommandSpec {
  const env = sanitizeBenchEnv(opts.baseEnv);
  env.SELT_CORE_SESSION_FILE = join(opts.sessionDir, "current", "session.jsonl");
  const args: string[] = [
    "-p",
    opts.prompt,
    "--cwd",
    opts.cwd,
    "--permissions",
    "always",
  ];
  if (opts.provider?.trim()) args.push("--provider", opts.provider.trim());
  if (opts.model?.trim()) args.push("--model", opts.model.trim());
  if (opts.effort?.trim()) args.push("--effort", opts.effort.trim());

  return {
    command: opts.seltBin,
    args,
    env,
  };
}

export function resolveOpencodeModel(opts: {
  readonly provider?: string;
  readonly model?: string;
  readonly opencodeModel?: string;
}): string | undefined {
  if (opts.opencodeModel?.trim()) return opts.opencodeModel.trim();
  const model = opts.model?.trim();
  if (!model) return undefined;
  const provider = opts.provider?.trim();
  if (provider && !model.includes("/")) return `${provider}/${model}`;
  return model;
}

export function buildOpencodeCommand(opts: {
  readonly prompt: string;
  readonly opencodeBin: string;
  readonly provider?: string;
  readonly model?: string;
  readonly opencodeModel?: string;
  readonly baseEnv?: NodeJS.ProcessEnv;
}): CommandSpec {
  const env = sanitizeBenchEnv(opts.baseEnv);
  const resolvedModel = resolveOpencodeModel(opts);
  const args = [
    "run",
    "--format",
    "json",
    "--archived",
    "--auto",
    "--standalone",
    ...(resolvedModel ? ["--model", resolvedModel] : []),
    opts.prompt,
  ];
  return {
    command: opts.opencodeBin,
    args,
    env,
  };
}

export function buildPiCommand(opts: {
  readonly prompt: string;
  readonly piBin: string;
  readonly provider?: string;
  readonly model?: string;
  readonly piModel?: string;
  readonly effort?: string;
  readonly baseEnv?: NodeJS.ProcessEnv;
}): CommandSpec {
  const env = sanitizeBenchEnv(opts.baseEnv);
  const args: string[] = ["--mode", "json", "-p", "--no-session", "--no-extensions"];
  if (opts.piModel?.trim()) {
    args.push("--model", opts.piModel.trim());
  } else if (opts.provider?.trim() && opts.model?.trim()) {
    args.push("--provider", opts.provider.trim(), "--model", opts.model.trim());
  } else if (opts.model?.trim()) {
    args.push("--model", opts.model.trim());
  }
  if (opts.effort?.trim()) {
    args.push("--thinking", opts.effort.trim());
  }
  args.push("--", opts.prompt);
  return {
    command: opts.piBin,
    args,
    env,
  };
}

export function resolveMuseModel(opts: {
  readonly model?: string;
  readonly museModel?: string;
}): string | undefined {
  if (opts.museModel?.trim()) return opts.museModel.trim();
  const model = opts.model?.trim();
  if (!model) return undefined;
  const slash = model.lastIndexOf("/");
  return slash >= 0 ? model.slice(slash + 1) : model;
}

export function buildMuseCommand(opts: {
  readonly prompt: string;
  readonly museBin: string;
  readonly cwd: string;
  readonly model?: string;
  readonly museModel?: string;
  readonly effort?: string;
  readonly baseEnv?: NodeJS.ProcessEnv;
}): CommandSpec {
  const env = sanitizeBenchEnv(opts.baseEnv);
  const resolvedModel = resolveMuseModel(opts);
  const args: string[] = [
    "exec",
    "--json",
    "--no-session-log",
    "--yolo",
    "--no-foreign-personal-context",
    "--disable-web-tools",
    "--disable-request-user-input",
    "--workspace",
    opts.cwd,
  ];
  if (resolvedModel) {
    args.push("--model", resolvedModel);
  }
  if (opts.effort?.trim()) {
    args.push("--reasoning-effort", opts.effort.trim());
  }
  args.push("--", opts.prompt);
  return {
    command: opts.museBin,
    args,
    env,
  };
}

function finiteNonNegNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) && value >= 0 ? value : null;
}

interface NullableCounterAcc {
  seen: boolean;
  sum: number;
}

function addNullable(acc: NullableCounterAcc, value: unknown): void {
  const n = finiteNonNegNumber(value);
  if (n === null) return;
  acc.seen = true;
  acc.sum += n;
}

/**
 * Parse OpenCode `--format json` JSONL output into `AgentMetrics`.
 * Keeps omitted usage/cost fields as `null` instead of fabricating zeroes.
 */
export function parseOpencodeJsonl(raw: string): AgentMetrics {
  let turns = 0;
  let toolCalls = 0;
  let malformedLines = 0;
  const input: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheRead: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheWrite: NullableCounterAcc = { seen: false, sum: 0 };
  const output: NullableCounterAcc = { seen: false, sum: 0 };
  const reasoning: NullableCounterAcc = { seen: false, sum: 0 };
  const costUsd: NullableCounterAcc = { seen: false, sum: 0 };

  for (const rawLine of raw.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      malformedLines += 1;
      continue;
    }
    if (!isRecord(parsed)) {
      malformedLines += 1;
      continue;
    }
    const eventType = typeof parsed.type === "string" ? parsed.type : "";
    const part = isRecord(parsed.part) ? parsed.part : null;
    const partType = part && typeof part.type === "string" ? part.type : "";

    if (eventType === "tool_use" || partType === "tool") {
      toolCalls += 1;
    }
    if (eventType === "step_finish" || partType === "step-finish") {
      turns += 1;
      if (part) {
        addNullable(costUsd, part.cost);
        const tokens = isRecord(part.tokens) ? part.tokens : null;
        if (tokens) {
          addNullable(input, tokens.input);
          addNullable(output, tokens.output);
          addNullable(reasoning, tokens.reasoning);
          const cache = isRecord(tokens.cache) ? tokens.cache : null;
          if (cache) {
            addNullable(cacheRead, cache.read);
            addNullable(cacheWrite, cache.write);
          }
        }
      }
    }
  }

  return {
    turns,
    toolCalls,
    input: input.seen ? input.sum : null,
    cacheRead: cacheRead.seen ? cacheRead.sum : null,
    cacheWrite: cacheWrite.seen ? cacheWrite.sum : null,
    output: output.seen ? output.sum : null,
    reasoning: reasoning.seen ? reasoning.sum : null,
    costUsd: costUsd.seen ? Math.round(costUsd.sum * 1e8) / 1e8 : null,
    editsWithoutCheck: null,
    settledFailures: null,
    nqwFailures: null,
    malformedLines,
  };
}

/**
 * Parse Pi `--mode json` JSONL output into `AgentMetrics`.
 * Aggregates only `turn_end` records for `assistant` messages to avoid
 * double-counting `message_end` / `agent_end`.
 */
export function parsePiJsonl(raw: string): AgentMetrics {
  let turns = 0;
  let toolCalls = 0;
  let malformedLines = 0;
  const input: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheRead: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheWrite: NullableCounterAcc = { seen: false, sum: 0 };
  const output: NullableCounterAcc = { seen: false, sum: 0 };
  const reasoning: NullableCounterAcc = { seen: false, sum: 0 };
  const costUsd: NullableCounterAcc = { seen: false, sum: 0 };

  for (const rawLine of raw.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      malformedLines += 1;
      continue;
    }
    if (!isRecord(parsed)) {
      malformedLines += 1;
      continue;
    }
    if (parsed.type !== "turn_end") continue;
    const message = isRecord(parsed.message) ? parsed.message : null;
    if (!message || message.role !== "assistant") continue;

    turns += 1;
    if (Array.isArray(message.content)) {
      for (const block of message.content) {
        if (isRecord(block) && (block.type === "toolCall" || block.type === "tool_use")) {
          toolCalls += 1;
        }
      }
    }
    const usage = isRecord(message.usage) ? message.usage : null;
    if (usage) {
      addNullable(input, usage.input);
      addNullable(cacheRead, usage.cacheRead);
      addNullable(cacheWrite, usage.cacheWrite);
      addNullable(output, usage.output);
      addNullable(reasoning, usage.reasoning);
      const cost = isRecord(usage.cost) ? usage.cost : null;
      if (cost) addNullable(costUsd, cost.total);
    }
  }

  return {
    turns,
    toolCalls,
    input: input.seen ? input.sum : null,
    cacheRead: cacheRead.seen ? cacheRead.sum : null,
    cacheWrite: cacheWrite.seen ? cacheWrite.sum : null,
    output: output.seen ? output.sum : null,
    reasoning: reasoning.seen ? reasoning.sum : null,
    costUsd: costUsd.seen ? Math.round(costUsd.sum * 1e8) / 1e8 : null,
    editsWithoutCheck: null,
    settledFailures: null,
    nqwFailures: null,
    malformedLines,
  };
}

/**
 * Parse Muse Code (`muse exec --json`) JSONL output into `AgentMetrics`.
 * Uses the final `run.usage` record (falling back to model task proposals if timed out)
 * and normalizes `input` to uncached input tokens (`input_tokens - cached_tokens`)
 * so `cacheHitRate` matches Selt, OpenCode, and Pi apples-to-apples.
 */
export function parseMuseJsonl(raw: string): AgentMetrics {
  let proposedModelCalls = 0;
  let toolCalls = 0;
  let malformedLines = 0;
  let lastUsage: Record<string, unknown> | null = null;

  for (const rawLine of raw.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line) continue;
    let parsed: unknown;
    try {
      parsed = JSON.parse(line);
    } catch {
      malformedLines += 1;
      continue;
    }
    if (!isRecord(parsed)) {
      malformedLines += 1;
      continue;
    }
    const payloadType = typeof parsed.payload_type === "string" ? parsed.payload_type : "";
    const payload = isRecord(parsed.payload) ? parsed.payload : null;
    if (!payload) continue;

    if (payloadType === "task.lifecycle.proposed") {
      const ev = isRecord(payload.event) ? payload.event : null;
      const taskKind = ev && typeof ev.task_kind === "string" ? ev.task_kind : "";
      if (taskKind.startsWith("tool.")) {
        toolCalls += 1;
      } else if (taskKind.startsWith("model.")) {
        proposedModelCalls += 1;
      }
    } else if (payloadType === "run.usage") {
      lastUsage = payload;
    }
  }

  let turns = proposedModelCalls;
  const input: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheRead: NullableCounterAcc = { seen: false, sum: 0 };
  const output: NullableCounterAcc = { seen: false, sum: 0 };
  const reasoning: NullableCounterAcc = { seen: false, sum: 0 };

  if (lastUsage) {
    const usageCalls = finiteNonNegNumber(lastUsage.calls);
    if (usageCalls !== null) {
      turns = usageCalls;
    }
    const addModelRow = (row: unknown) => {
      if (!isRecord(row)) return;
      const totalIn = finiteNonNegNumber(row.input_tokens);
      const cached = finiteNonNegNumber(row.cached_tokens) ?? 0;
      if (totalIn !== null) {
        addNullable(input, Math.max(0, totalIn - cached));
      }
      addNullable(cacheRead, row.cached_tokens);
      addNullable(output, row.output_tokens);
      addNullable(reasoning, row.reasoning_tokens);
    };
    if (Array.isArray(lastUsage.models)) {
      for (const m of lastUsage.models) addModelRow(m);
    }
    if (lastUsage.children_included === false && isRecord(lastUsage.children)) {
      const childCalls = finiteNonNegNumber(lastUsage.children.calls);
      if (childCalls !== null) turns += childCalls;
      if (Array.isArray(lastUsage.children.models)) {
        for (const m of lastUsage.children.models) addModelRow(m);
      }
    }
  }

  return {
    turns,
    toolCalls,
    input: input.seen ? input.sum : null,
    cacheRead: cacheRead.seen ? cacheRead.sum : null,
    cacheWrite: null,
    output: output.seen ? output.sum : null,
    reasoning: reasoning.seen ? reasoning.sum : null,
    costUsd: null,
    editsWithoutCheck: null,
    settledFailures: null,
    nqwFailures: null,
    malformedLines,
  };
}

/**
 * Collect Rust `selt-agent` Trace v2 metrics from `<sessionDir>/traces/turn-*.json`.
 * Normalizes `input` to uncached input tokens (`total - cacheRead - cacheWrite`)
 * so `cacheHitRate` matches OpenCode and Pi apples-to-apples.
 */
export function collectSeltMetrics(traceDir: string, stderr: string): AgentMetrics {
  const nqwFromStderr = stderr.includes("no-quiet-wins") ? 1 : 0;
  if (!traceDir || !existsSync(traceDir)) {
    return {
      turns: 0,
      toolCalls: null,
      input: null,
      cacheRead: null,
      cacheWrite: null,
      output: null,
      reasoning: null,
      costUsd: null,
      editsWithoutCheck: null,
      settledFailures: null,
      nqwFailures: nqwFromStderr,
      malformedLines: 0,
    };
  }

  let turns = 0;
  let toolCalls = 0;
  let malformedLines = 0;
  let settledFailures = 0;
  let sawEdit = false;
  let sawBashCheck = false;
  const input: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheRead: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheWrite: NullableCounterAcc = { seen: false, sum: 0 };
  const output: NullableCounterAcc = { seen: false, sum: 0 };
  const reasoning: NullableCounterAcc = { seen: false, sum: 0 };
  const costUsd: NullableCounterAcc = { seen: false, sum: 0 };

  const files = readdirSync(traceDir)
    .filter((name) => TRACE_TURN_FILE_RE.test(name))
    .sort();

  for (const name of files) {
    let parsed: unknown;
    try {
      parsed = JSON.parse(readFileSync(join(traceDir, name), "utf8"));
    } catch {
      malformedLines += 1;
      continue;
    }
    if (!isRecord(parsed)) {
      malformedLines += 1;
      continue;
    }

    turns += 1;
    const totalIn = finiteNonNegNumber(parsed.inputTokens);
    const cr = finiteNonNegNumber(parsed.cacheReadTokens) ?? 0;
    const cw = finiteNonNegNumber(parsed.cacheWriteTokens) ?? 0;
    if (totalIn !== null) {
      addNullable(input, Math.max(0, totalIn - cr - cw));
    }
    addNullable(cacheRead, parsed.cacheReadTokens);
    addNullable(cacheWrite, parsed.cacheWriteTokens);
    addNullable(output, parsed.outputTokens);
    addNullable(reasoning, parsed.reasoningTokens);
    const cost = isRecord(parsed.cost) ? parsed.cost : null;
    if (cost) addNullable(costUsd, cost.usd);

    if (parsed.settled === true && parsed.disposition === "failure") {
      settledFailures += 1;
    }

    if (Array.isArray(parsed.tools)) {
      toolCalls += parsed.tools.length;
      for (const t of parsed.tools) {
        if (!isRecord(t)) continue;
        const toolName = typeof t.name === "string" ? t.name : "";
        if (t.ok === true && MUTATING_TOOLS.has(toolName)) sawEdit = true;
        if (t.ok === true && toolName === "bash") sawBashCheck = true;
      }
    }
  }

  return {
    turns,
    toolCalls,
    input: input.seen ? input.sum : null,
    cacheRead: cacheRead.seen ? cacheRead.sum : null,
    cacheWrite: cacheWrite.seen ? cacheWrite.sum : null,
    output: output.seen ? output.sum : null,
    reasoning: reasoning.seen ? reasoning.sum : null,
    costUsd: costUsd.seen ? Math.round(costUsd.sum * 1e8) / 1e8 : null,
    editsWithoutCheck: sawEdit && !sawBashCheck ? 1 : 0,
    settledFailures,
    nqwFailures: nqwFromStderr,
    malformedLines,
  };
}

function isExecutableFile(filePath: string): boolean {
  try {
    const st = statSync(filePath);
    if (!st.isFile()) return false;
    accessSync(filePath, fsConstants.X_OK);
    return true;
  } catch {
    return false;
  }
}

export function resolveDefaultSeltBin(): string {
  const localRelease = resolve("target", "release", "selt-agent");
  if (isExecutableFile(localRelease)) return localRelease;
  return DEFAULT_INSTALLED_SELT_AGENT;
}

export function resolveDefaultSeltAppBin(): string {
  const localRelease = resolve("target", "release", "selt");
  if (isExecutableFile(localRelease)) return localRelease;
  return DEFAULT_INSTALLED_SELT_APP;
}

export function resolveDefaultOpencodeBin(env: NodeJS.ProcessEnv = process.env): string | null {
  const pathDirs = (env.PATH ?? "").split(process.platform === "win32" ? ";" : ":").filter(Boolean);
  for (const dir of pathDirs) {
    const candidate = join(dir, "opencode");
    if (isExecutableFile(candidate)) return candidate;
  }
  const fallback = join(homedir(), ".opencode", "bin", "opencode");
  return isExecutableFile(fallback) ? fallback : null;
}

export function resolveDefaultPiBin(env: NodeJS.ProcessEnv = process.env): string | null {
  const pathDirs = (env.PATH ?? "").split(process.platform === "win32" ? ";" : ":").filter(Boolean);
  for (const dir of pathDirs) {
    const candidate = join(dir, "pi");
    if (isExecutableFile(candidate)) return candidate;
  }
  const fallback = join(homedir(), ".local", "bin", "pi");
  return isExecutableFile(fallback) ? fallback : null;
}

export function resolveDefaultMuseBin(env: NodeJS.ProcessEnv = process.env): string | null {
  const pathDirs = (env.PATH ?? "").split(process.platform === "win32" ? ";" : ":").filter(Boolean);
  for (const dir of pathDirs) {
    const candidate = join(dir, "muse");
    if (isExecutableFile(candidate)) return candidate;
  }
  const fallback = join(homedir(), ".local", "bin", "muse");
  return isExecutableFile(fallback) ? fallback : null;
}

interface SpawnOutcome {
  readonly exitCode: number | null;
  readonly timedOut: boolean;
  readonly stdout: string;
  readonly stderr: string;
  readonly durationMs: number;
}

async function spawnBounded(spec: {
  readonly command: string;
  readonly args: readonly string[];
  readonly cwd: string;
  readonly env: NodeJS.ProcessEnv;
  readonly timeoutMs: number;
}): Promise<SpawnOutcome> {
  const startedAt = Date.now();
  return new Promise((resolveDone) => {
    const child = spawn(spec.command, [...spec.args], {
      cwd: spec.cwd,
      env: spec.env,
      detached: true,
      stdio: ["ignore", "pipe", "pipe"],
    });
    const outChunks: Buffer[] = [];
    const errChunks: Buffer[] = [];
    child.stdout?.on("data", (chunk: Buffer) => outChunks.push(chunk));
    child.stderr?.on("data", (chunk: Buffer) => errChunks.push(chunk));

    let timedOut = false;
    let settled = false;
    let killEscalationTimer: ReturnType<typeof setTimeout> | null = null;

    const killTree = (signal: NodeJS.Signals) => {
      if (typeof child.pid !== "number") return;
      try {
        process.kill(-child.pid, signal);
      } catch {
        try {
          child.kill(signal);
        } catch {
          /* already exited */
        }
      }
    };

    const timeoutTimer = setTimeout(() => {
      timedOut = true;
      killTree("SIGTERM");
      killEscalationTimer = setTimeout(() => killTree("SIGKILL"), KILL_GRACE_MS);
    }, spec.timeoutMs);

    const finish = (exitCode: number | null) => {
      if (settled) return;
      settled = true;
      clearTimeout(timeoutTimer);
      if (killEscalationTimer) clearTimeout(killEscalationTimer);
      resolveDone({
        exitCode,
        timedOut,
        stdout: Buffer.concat(outChunks).toString("utf8"),
        stderr: Buffer.concat(errChunks).toString("utf8"),
        durationMs: Date.now() - startedAt,
      });
    };

    child.once("error", (err) => {
      errChunks.push(Buffer.from(`\n${err.message}\n`, "utf8"));
      finish(null);
    });
    child.once("close", (code) => {
      finish(code);
    });
  });
}

interface CliControlResponse {
  readonly ok: boolean;
  readonly exitCode?: number;
  readonly message?: string;
  readonly error?: string;
  readonly data?: Record<string, unknown>;
}

/**
 * Send one authenticated JSON command to Selt's local `CliControlServer` Unix socket.
 */
export async function sendSeltCliCommand(
  socketPath: string,
  token: string,
  command: Record<string, unknown>,
  timeoutMs = 25_000,
): Promise<CliControlResponse> {
  return new Promise((resolveDone, rejectDone) => {
    const socket = createConnection(socketPath);
    let settled = false;
    let buf = "";

    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      socket.destroy();
      rejectDone(new Error(`Selt CLI command timed out after ${timeoutMs}ms`));
    }, timeoutMs);

    const finishOk = (resp: CliControlResponse) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      socket.end();
      resolveDone(resp);
    };
    const finishErr = (err: Error) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      socket.destroy();
      rejectDone(err);
    };

    socket.once("error", (err) => finishErr(err instanceof Error ? err : new Error(String(err))));
    socket.once("connect", () => {
      socket.write(`${JSON.stringify({ token, command })}\n`);
    });
    socket.on("data", (chunk: Buffer) => {
      buf += chunk.toString("utf8");
      const nl = buf.indexOf("\n");
      if (nl === -1) return;
      const line = buf.slice(0, nl).trim();
      try {
        const parsed = JSON.parse(line) as CliControlResponse;
        finishOk(parsed);
      } catch (err) {
        finishErr(new Error(`Invalid Selt CLI response JSON: ${err instanceof Error ? err.message : String(err)}`));
      }
    });
    socket.once("end", () => {
      if (settled) return;
      const trimmed = buf.trim();
      if (!trimmed) {
        finishErr(new Error("Selt closed the connection without a response"));
        return;
      }
      try {
        finishOk(JSON.parse(trimmed) as CliControlResponse);
      } catch (err) {
        finishErr(new Error(`Invalid Selt CLI response JSON: ${err instanceof Error ? err.message : String(err)}`));
      }
    });
  });
}

function collectTurnTraceFiles(rootDir: string, out: string[] = []): string[] {
  if (!rootDir || !existsSync(rootDir)) return out;
  let entries;
  try {
    entries = readdirSync(rootDir, { withFileTypes: true });
  } catch {
    return out;
  }
  for (const entry of entries) {
    const full = join(rootDir, entry.name);
    if (entry.isDirectory()) {
      collectTurnTraceFiles(full, out);
    } else if (entry.isFile() && TRACE_TURN_FILE_RE.test(entry.name) && dirname(full).endsWith("traces")) {
      out.push(full);
    }
  }
  return out;
}

export interface DesktopObservedEvents {
  readonly standbyObserved?: boolean;
  readonly taskUnblockedObserved?: boolean;
  readonly touchedPathsObserved?: number;
  readonly allSiblingsDoneObserved?: boolean;
  readonly contractNotesSeen?: readonly string[];
  readonly decisionNotesSeen?: readonly string[];
  readonly allNoteTopicsSeen?: readonly string[];
}

function collectSessionTranscriptFiles(rootDir: string, out: string[] = []): string[] {
  if (!rootDir || !existsSync(rootDir)) return out;
  let entries;
  try {
    entries = readdirSync(rootDir, { withFileTypes: true });
  } catch {
    return out;
  }
  for (const entry of entries) {
    const full = join(rootDir, entry.name);
    if (entry.isDirectory()) {
      collectSessionTranscriptFiles(full, out);
    } else if (entry.isFile() && entry.name === "session.jsonl") {
      out.push(full);
    }
  }
  return out;
}

function isContractNote(note: Record<string, unknown>): boolean {
  const kind = typeof note.kind === "string" ? note.kind.toLowerCase() : "";
  if (kind === "contract") return true;
  const topic = typeof note.topic === "string" ? note.topic.trim().toLowerCase() : "";
  return topic.startsWith("contract:");
}

function isDecisionNote(note: Record<string, unknown>): boolean {
  const kind = typeof note.kind === "string" ? note.kind.toLowerCase() : "";
  if (kind === "decision") return true;
  const topic = typeof note.topic === "string" ? note.topic.trim().toLowerCase() : "";
  return topic.startsWith("decision:");
}

/**
 * Aggregate metrics across EVERY Selt agent session created under `<seltHome>/.selt/agent-sessions/`
 * (leader + every `handoff` worker tab), plus sidecar events, transcripts, and final Plan Board state.
 */
export function collectSeltDesktopMetrics(opts: {
  readonly seltHome: string;
  readonly eventsDir: string;
  readonly boardFinal?: Record<string, unknown> | null;
  readonly standbyObserved?: boolean;
  readonly observed?: DesktopObservedEvents;
  readonly desktopStderr?: string;
}): AgentMetrics {
  const sessionsRoot = join(opts.seltHome, ".selt", "agent-sessions");
  const traceFiles = collectTurnTraceFiles(sessionsRoot).sort();
  const transcriptFiles = collectSessionTranscriptFiles(sessionsRoot).sort();

  const sessionDirs = new Set<string>();
  let turns = 0;
  let toolCalls = 0;
  let malformedLines = 0;
  let settledFailures = 0;
  let sawEdit = false;
  let sawBashCheck = false;
  let handoffsFromTraces = 0;
  let subagentsFromTraces = 0;
  let taskUnblockedObserved = Boolean(opts.observed?.taskUnblockedObserved);
  let contractContextInjected = 0;
  let transcriptTouchedCount = 0;
  let childShellChecksSeen = 0;
  let inboxTouchedCount = opts.observed?.touchedPathsObserved ?? 0;
  let allSiblingsFooterSeen = Boolean(opts.observed?.allSiblingsDoneObserved);
  let integrationGateTriggered = false;
  let postChildBashChecks = 0;
  let planWaitCalls = 0;
  let planClaimCalls = 0;
  let boardReadCalls = 0;
  const contractTopicsSeen = new Set<string>(opts.observed?.contractNotesSeen ?? []);
  const decisionTopicsSeen = new Set<string>(opts.observed?.decisionNotesSeen ?? []);
  const input: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheRead: NullableCounterAcc = { seen: false, sum: 0 };
  const cacheWrite: NullableCounterAcc = { seen: false, sum: 0 };
  const output: NullableCounterAcc = { seen: false, sum: 0 };
  const reasoning: NullableCounterAcc = { seen: false, sum: 0 };
  const costUsd: NullableCounterAcc = { seen: false, sum: 0 };

  const modelAcc = new Map<
    string,
    { turns: number; input: number; cacheRead: number; cacheWrite: number; output: number; costUsd: NullableCounterAcc }
  >();

  for (const file of traceFiles) {
    sessionDirs.add(dirname(dirname(file)));
    let parsed: unknown;
    try {
      parsed = JSON.parse(readFileSync(file, "utf8"));
    } catch {
      malformedLines += 1;
      continue;
    }
    if (!isRecord(parsed)) {
      malformedLines += 1;
      continue;
    }

    turns += 1;
    const totalIn = finiteNonNegNumber(parsed.inputTokens);
    const cr = finiteNonNegNumber(parsed.cacheReadTokens) ?? 0;
    const cw = finiteNonNegNumber(parsed.cacheWriteTokens) ?? 0;
    const uncachedIn = totalIn !== null ? Math.max(0, totalIn - cr - cw) : null;
    const outTok = finiteNonNegNumber(parsed.outputTokens) ?? 0;
    if (uncachedIn !== null) addNullable(input, uncachedIn);
    addNullable(cacheRead, parsed.cacheReadTokens);
    addNullable(cacheWrite, parsed.cacheWriteTokens);
    addNullable(output, parsed.outputTokens);
    addNullable(reasoning, parsed.reasoningTokens);
    const cost = isRecord(parsed.cost) ? parsed.cost : null;
    const turnCost = cost ? finiteNonNegNumber(cost.usd) : null;
    if (turnCost !== null) addNullable(costUsd, turnCost);

    const prov = typeof parsed.provider === "string" && parsed.provider.trim() ? parsed.provider.trim() : "unknown";
    const mod = typeof parsed.model === "string" && parsed.model.trim() ? parsed.model.trim() : "unknown";
    const modelKey = `${prov}/${mod}`;
    let entry = modelAcc.get(modelKey);
    if (!entry) {
      entry = {
        turns: 0,
        input: 0,
        cacheRead: 0,
        cacheWrite: 0,
        output: 0,
        costUsd: { seen: false, sum: 0 },
      };
      modelAcc.set(modelKey, entry);
    }
    entry.turns += 1;
    entry.input += uncachedIn ?? 0;
    entry.cacheRead += cr;
    entry.cacheWrite += cw;
    entry.output += outTok;
    if (turnCost !== null) addNullable(entry.costUsd, turnCost);

    if (parsed.settled === true && parsed.disposition === "failure") {
      settledFailures += 1;
    }
    if (typeof parsed.reason === "string" && parsed.reason.includes("no_quiet_wins")) {
      integrationGateTriggered = true;
    }
    if (Array.isArray(parsed.tools)) {
      toolCalls += parsed.tools.length;
      for (const t of parsed.tools) {
        if (!isRecord(t)) continue;
        const toolName = typeof t.name === "string" ? t.name : "";
        if (t.ok === true && MUTATING_TOOLS.has(toolName)) sawEdit = true;
        if (t.ok === true && toolName === "bash") sawBashCheck = true;
        if (t.ok === true && toolName === "handoff") handoffsFromTraces += 1;
        if (t.ok === true && toolName === "spawn_subagent") subagentsFromTraces += 1;
        if (transcriptFiles.length === 0 && typeof t.outputPreview === "string") {
          if (t.outputPreview.includes("Published contracts & decisions")) contractContextInjected += 1;
          if (t.outputPreview.includes("Touched files (verified):") || t.outputPreview.includes("Touched files:")) {
            transcriptTouchedCount += 1;
          }
          if (t.outputPreview.includes("Shell checks observed in child:")) childShellChecksSeen += 1;
        }
      }
    }
  }

  // Inspect session transcripts for exact coordination signals, contract notes, and post-child checks.
  for (const tf of transcriptFiles) {
    let raw = "";
    try {
      raw = readFileSync(tf, "utf8");
    } catch {
      continue;
    }
    let sawChildCompletionInSession = false;
    const pendingBashToolIds = new Set<string>();
    for (const line of raw.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      let rec: unknown;
      try {
        rec = JSON.parse(trimmed);
      } catch {
        continue;
      }
      if (!isRecord(rec) || rec.type !== "message" || !isRecord(rec.message)) continue;
      const role = rec.message.role;
      const content = rec.message.content;

      const scanText = (text: string) => {
        if (text.includes("Published contracts & decisions")) contractContextInjected += 1;
        if (text.includes("Touched files (verified):") || text.includes("Touched files:")) {
          transcriptTouchedCount += 1;
        }
        if (text.includes("Shell checks observed in child:")) childShellChecksSeen += 1;
        if (text.includes("All handed-off siblings have finished.")) allSiblingsFooterSeen = true;
        if (text.includes("Integration check required:") || text.includes("Unverified file edits; requesting a post-edit check")) {
          integrationGateTriggered = true;
        }
        if (
          text.includes("[Handoff completed:") ||
          text.includes("Handoff finished:") ||
          text.includes("Subagent completed") ||
          /Subagent\s+\S+\s+(?:done|settled|failed|killed)/.test(text) ||
          text.includes("[Subagent results]") ||
          text.includes("All handed-off siblings have finished.")
        ) {
          sawChildCompletionInSession = true;
        }
        if (
          text.includes("[Task unblocked:") ||
          text.includes("TaskUnblocked") ||
          text.includes("task_unblocked")
        ) {
          taskUnblockedObserved = true;
        }
      };

      if (typeof content === "string") {
        scanText(content);
      } else if (Array.isArray(content)) {
        for (const block of content) {
          if (!isRecord(block)) continue;
          if (typeof block.text === "string") scanText(block.text);
          if (block.type === "tool_result" && typeof block.content === "string") {
            scanText(block.content);
            if (
              typeof block.tool_use_id === "string" &&
              pendingBashToolIds.has(block.tool_use_id) &&
              block.is_error !== true
            ) {
              postChildBashChecks += 1;
              pendingBashToolIds.delete(block.tool_use_id);
            }
          }
          if (role === "assistant" && block.type === "tool_use") {
            const toolName = typeof block.name === "string" ? block.name : "";
            const inputObj = isRecord(block.input) ? block.input : null;
            if (toolName === "bash" && sawChildCompletionInSession && typeof block.id === "string") {
              pendingBashToolIds.add(block.id);
            }
            if (toolName === "sessions" && inputObj) {
              const action = typeof inputObj.action === "string" ? inputObj.action : "";
              if (action === "plan_wait") planWaitCalls += 1;
              if (action === "plan_claim" || action === "plan_claim_next") planClaimCalls += 1;
              if (action === "board_read") boardReadCalls += 1;
              if (action === "board_post") {
                const topic = typeof inputObj.topic === "string" ? inputObj.topic.trim() : "";
                const kind = typeof inputObj.kind === "string" ? inputObj.kind.trim().toLowerCase() : "";
                if (kind === "contract" || topic.toLowerCase().startsWith("contract:")) {
                  contractTopicsSeen.add(topic || "contract");
                } else if (kind === "decision" || topic.toLowerCase().startsWith("decision:")) {
                  decisionTopicsSeen.add(topic || "decision");
                }
              }
            }
          }
        }
      }
    }
  }

  let nqwFailures = (opts.desktopStderr ?? "").includes("no-quiet-wins") ? 1 : 0;
  if ((opts.desktopStderr ?? "").includes("Unverified file edits")) {
    integrationGateTriggered = true;
  }
  let subagentsFromSidecar = 0;
  let tracedSubagentLogsCount = 0;
  const subagentSidecarRe = /^term-\d+-bg-\d+\.jsonl$/;
  if (opts.eventsDir && existsSync(opts.eventsDir)) {
    for (const name of readdirSync(opts.eventsDir)) {
      const full = join(opts.eventsDir, name);
      if (name.endsWith(".jsonl")) {
        let raw = "";
        try {
          raw = readFileSync(full, "utf8");
        } catch {
          continue;
        }
        let lastChildUsage: { model: string; totals: Record<string, unknown> } | null = null;
        const isSubagentLog = subagentSidecarRe.test(name);
        for (const line of raw.split(/\r?\n/)) {
          const trimmed = line.trim();
          if (!trimmed) continue;
          try {
            const ev = JSON.parse(trimmed) as Record<string, unknown>;
            if (ev.type === "subagent_spawn") subagentsFromSidecar += 1;
            if (ev.type === "agent_settled" && ev.criticalClass === "no-quiet-wins") {
              nqwFailures += 1;
              integrationGateTriggered = true;
            }
            if (isSubagentLog && ev.type === "agent_settings" && isRecord(ev.usageTotals)) {
              const m = typeof ev.model === "string" && ev.model.trim() ? ev.model.trim() : "unknown";
              lastChildUsage = { model: m, totals: ev.usageTotals };
            }
          } catch {
            /* ignore partial line */
          }
        }
        if (lastChildUsage) {
          tracedSubagentLogsCount += 1;
          const t = lastChildUsage.totals;
          const totalIn = finiteNonNegNumber(t.inputTokens);
          const cr = finiteNonNegNumber(t.cacheReadTokens) ?? 0;
          const cw = finiteNonNegNumber(t.cacheWriteTokens) ?? 0;
          const uncachedIn = totalIn !== null ? Math.max(0, totalIn - cr - cw) : 0;
          const outTok = finiteNonNegNumber(t.outputTokens) ?? 0;
          const childTurns = finiteNonNegNumber(t.turns) ?? 0;
          const costNanos = finiteNonNegNumber(t.costNanoUsd);
          const childCost = costNanos !== null ? costNanos / 1e9 : null;

          turns += childTurns;
          if (totalIn !== null) addNullable(input, uncachedIn);
          addNullable(cacheRead, t.cacheReadTokens);
          addNullable(cacheWrite, t.cacheWriteTokens);
          addNullable(output, t.outputTokens);
          if (childCost !== null) addNullable(costUsd, childCost);

          let entry = modelAcc.get(lastChildUsage.model);
          if (!entry) {
            entry = {
              turns: 0,
              input: 0,
              cacheRead: 0,
              cacheWrite: 0,
              output: 0,
              costUsd: { seen: false, sum: 0 },
            };
            modelAcc.set(lastChildUsage.model, entry);
          }
          entry.turns += childTurns;
          entry.input += uncachedIn;
          entry.cacheRead += cr;
          entry.cacheWrite += cw;
          entry.output += outTok;
          if (childCost !== null) addNullable(entry.costUsd, childCost);
        }
      } else if (name.startsWith("inbox-")) {
        try {
          const st = statSync(full);
          if (st.isDirectory()) {
            for (const entry of readdirSync(full)) {
              if (!entry.endsWith(".json")) continue;
              const raw = readFileSync(join(full, entry), "utf8");
              if (raw.includes("task_unblocked") || raw.includes("TaskUnblocked")) {
                taskUnblockedObserved = true;
              }
              if (raw.includes("touchedPaths")) {
                inboxTouchedCount += 1;
              }
              if (raw.includes('"remainingSiblings":0') || raw.includes('"remainingSiblings": 0')) {
                allSiblingsFooterSeen = true;
              }
            }
          }
        } catch {
          /* ignore */
        }
      } else if (name.startsWith("session-inbox-")) {
        try {
          const raw = readFileSync(full, "utf8");
          if (raw.includes("task_unblocked") || raw.includes("TaskUnblocked")) {
            taskUnblockedObserved = true;
          }
          if (raw.includes("touchedPaths")) {
            inboxTouchedCount += 1;
          }
        } catch {
          /* ignore */
        }
      }
    }
  }

  const board = opts.boardFinal && isRecord(opts.boardFinal.board) ? opts.boardFinal.board : null;
  const boardTasks = board && Array.isArray(board.tasks) ? board.tasks : [];
  const boardNotes = board && Array.isArray(board.notes) ? board.notes : [];
  const boardSessions = board && Array.isArray(board.sessions) ? board.sessions : [];
  const planTasksTotal = boardTasks.length;
  const planTasksDone = boardTasks.filter(
    (t) => isRecord(t) && typeof t.state === "string" && t.state.toLowerCase() === "done",
  ).length;
  for (const n of boardNotes) {
    if (!isRecord(n)) continue;
    const topic = typeof n.topic === "string" ? n.topic.trim() : "";
    if (isContractNote(n)) contractTopicsSeen.add(topic || "contract");
    else if (isDecisionNote(n)) decisionTopicsSeen.add(topic || "decision");
  }
  const boardNotesPosted = Math.max(boardNotes.length, opts.observed?.allNoteTopicsSeen?.length ?? 0);
  const standbyFromBoard = boardSessions.some(
    (s) => isRecord(s) && typeof s.status === "string" && s.status.toLowerCase() === "standby",
  );
  const standbyObserved = Boolean(opts.standbyObserved || opts.observed?.standbyObserved || standbyFromBoard);

  const sessionsList =
    opts.boardFinal && isRecord(opts.boardFinal.sessions) && Array.isArray(opts.boardFinal.sessions.sessions)
      ? opts.boardFinal.sessions.sessions
      : [];
  const childSessionsLive = sessionsList.filter(
    (s) => isRecord(s) && typeof s.parentTerminalId === "string" && s.parentTerminalId.length > 0,
  ).length;

  const handoffsOpened = Math.max(handoffsFromTraces, childSessionsLive);
  const subagentsSpawned = Math.max(subagentsFromTraces, subagentsFromSidecar);
  const delegationLevel: 0 | 1 | 2 =
    handoffsOpened > 0 || planTasksTotal > 0 ? 2 : subagentsSpawned > 0 ? 1 : 0;

  const modelsUsed: Record<string, ModelUsageBreakdown> = {};
  for (const [k, v] of modelAcc.entries()) {
    modelsUsed[k] = {
      turns: v.turns,
      input: v.input,
      cacheRead: v.cacheRead,
      cacheWrite: v.cacheWrite,
      output: v.output,
      costUsd: v.costUsd.seen ? Math.round(v.costUsd.sum * 1e8) / 1e8 : null,
    };
  }

  return {
    turns,
    toolCalls,
    input: input.seen ? input.sum : null,
    cacheRead: cacheRead.seen ? cacheRead.sum : null,
    cacheWrite: cacheWrite.seen ? cacheWrite.sum : null,
    output: output.seen ? output.sum : null,
    reasoning: reasoning.seen ? reasoning.sum : null,
    costUsd: costUsd.seen ? Math.round(costUsd.sum * 1e8) / 1e8 : null,
    editsWithoutCheck: sawEdit && !sawBashCheck ? 1 : 0,
    settledFailures,
    nqwFailures,
    malformedLines,
    orchestration: {
      delegationLevel,
      sessionsOpened: Math.max(sessionDirs.size, sessionsList.filter((s) => isRecord(s) && s.kind === "agent").length),
      handoffsOpened,
      subagentsSpawned,
      untracedSubagents: Math.max(0, subagentsSpawned - tracedSubagentLogsCount),
      planTasksTotal,
      planTasksDone,
      boardNotesPosted,
      standbyObserved,
      taskUnblockedObserved,
      modelsUsed,
      contractNotesPosted: contractTopicsSeen.size,
      decisionNotesPosted: decisionTopicsSeen.size,
      contractContextInjected,
      touchedSummaryInjected: Math.max(transcriptTouchedCount, inboxTouchedCount),
      childShellChecksSeen,
      allSiblingsFooterSeen,
      integrationGateTriggered,
      postChildBashChecks,
      planWaitCalls,
      planClaimCalls,
      boardReadCalls,
    },
  };
}

function sleepMs(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

async function waitForCliDiscovery(
  discoveryPath: string,
  timeoutMs: number,
): Promise<{ socketPath: string; token: string }> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (existsSync(discoveryPath)) {
      try {
        const parsed = JSON.parse(readFileSync(discoveryPath, "utf8")) as {
          socketPath?: string;
          token?: string;
        };
        if (parsed.socketPath && parsed.token && existsSync(parsed.socketPath)) {
          return { socketPath: parsed.socketPath, token: parsed.token };
        }
      } catch {
        /* partial write; retry */
      }
    }
    await sleepMs(200);
  }
  throw new Error(`Timed out after ${timeoutMs}ms waiting for Selt CLI socket at ${discoveryPath}`);
}

function hasAnyEventInDir(eventsDir: string, leaderTid: string): boolean {
  const leaderLog = join(eventsDir, `${leaderTid}.jsonl`);
  if (!existsSync(leaderLog)) return false;
  try {
    const raw = readFileSync(leaderLog, "utf8");
    return raw.includes("agent_start") || raw.includes("tool_start") || raw.includes("agent_settled");
  } catch {
    return false;
  }
}

function hasActiveSidecarWork(eventsDir: string): boolean {
  if (!existsSync(eventsDir)) return false;
  try {
    for (const name of readdirSync(eventsDir)) {
      if (name.startsWith("subagent-live-")) return true;
      if (name.startsWith("inbox-")) {
        const full = join(eventsDir, name);
        if (statSync(full).isDirectory()) {
          const files = readdirSync(full).filter((f) => f.endsWith(".json"));
          if (files.length > 0) return true;
        }
      }
      if (name.startsWith("session-inbox-")) {
        const st = statSync(join(eventsDir, name));
        if (st.size > 0) {
          const raw = readFileSync(join(eventsDir, name), "utf8").trim();
          if (raw.length > 0 && raw !== "[]" && raw !== '{"messages":[]}') {
            try {
              const parsed = JSON.parse(raw) as unknown;
              if (Array.isArray(parsed) && parsed.length > 0) return true;
              if (isRecord(parsed) && Array.isArray(parsed.messages) && parsed.messages.length > 0) {
                return true;
              }
            } catch {
              /* ignore partial file */
            }
          }
        }
      }
    }
  } catch {
    /* ignore */
  }
  return false;
}

function snapshotTransientInbox(
  eventsDir: string,
  state: {
    taskUnblockedObserved: boolean;
    touchedPathsObserved: number;
    allSiblingsDoneObserved: boolean;
    seenInboxIds: Set<string>;
  },
): void {
  if (!existsSync(eventsDir)) return;
  try {
    for (const name of readdirSync(eventsDir)) {
      const full = join(eventsDir, name);
      if (name.startsWith("inbox-") && statSync(full).isDirectory()) {
        for (const entry of readdirSync(full)) {
          if (!entry.endsWith(".json")) continue;
          const raw = readFileSync(join(full, entry), "utf8").trim();
          if (!raw) continue;
          const item = JSON.parse(raw) as unknown;
          if (!isRecord(item)) continue;
          const id = typeof item.id === "string" ? item.id : `${name}/${entry}`;
          if (state.seenInboxIds.has(id)) continue;
          state.seenInboxIds.add(id);
          const kind = typeof item.kind === "string" ? item.kind : "";
          if (kind === "task_unblocked" || kind === "TaskUnblocked") state.taskUnblockedObserved = true;
          if (Array.isArray(item.touchedPaths) && item.touchedPaths.length > 0) state.touchedPathsObserved += 1;
          if (item.remainingSiblings === 0) state.allSiblingsDoneObserved = true;
        }
        continue;
      }
      if (!name.startsWith("session-inbox-")) continue;
      const raw = readFileSync(join(eventsDir, name), "utf8").trim();
      if (!raw) continue;
      const parsed = JSON.parse(raw) as unknown;
      const items = Array.isArray(parsed)
        ? parsed
        : isRecord(parsed) && Array.isArray(parsed.messages)
          ? parsed.messages
          : [];
      for (const item of items) {
        if (!isRecord(item)) continue;
        const id = typeof item.id === "string" ? item.id : `${name}:${JSON.stringify(item).slice(0, 80)}`;
        if (state.seenInboxIds.has(id)) continue;
        state.seenInboxIds.add(id);
        const kind = typeof item.kind === "string" ? item.kind : "";
        if (kind === "task_unblocked" || kind === "TaskUnblocked") state.taskUnblockedObserved = true;
        if (Array.isArray(item.touchedPaths) && item.touchedPaths.length > 0) state.touchedPathsObserved += 1;
        if (item.remainingSiblings === 0) state.allSiblingsDoneObserved = true;
      }
    }
  } catch {
    /* ignore partial write */
  }
}

async function runSeltDesktopTask(opts: {
  readonly task: BenchTask;
  readonly worktreeDir: string;
  readonly artifactDir: string;
  readonly seltAppBin: string;
  readonly seltBin: string;
  readonly provider?: string;
  readonly model?: string;
  readonly effort?: string;
  readonly subagentModel?: string;
  readonly subagentEffort?: string;
  readonly timeoutMs: number;
  readonly baseEnv?: NodeJS.ProcessEnv;
}): Promise<{
  readonly agentExitCode: number | null;
  readonly timedOut: boolean;
  readonly durationMs: number;
  readonly metrics: AgentMetrics;
}> {
  const seltHome = join(opts.artifactDir, "selt-home");
  const seltAppData = join(seltHome, ".selt", "app");
  const seltEventsDir = join(opts.artifactDir, "selt-events");
  mkdirSync(seltAppData, { recursive: true });
  mkdirSync(seltEventsDir, { recursive: true });

  const prefs: Record<string, unknown> = {
    defaultPermissions: "always",
    notifyOnBlocked: false,
    notifyOnVerify: false,
    notifyOnTaskDone: false,
  };
  if (opts.subagentModel?.trim()) prefs.subagentModel = opts.subagentModel.trim();
  if (opts.effort?.trim()) prefs.defaultEffort = opts.effort.trim();
  if (opts.subagentEffort?.trim()) prefs.subagentEffort = opts.subagentEffort.trim();
  writeFileSync(join(seltAppData, "preferences.json"), `${JSON.stringify(prefs, null, 2)}\n`, "utf8");

  const env = sanitizeBenchEnv(opts.baseEnv);
  if (!env.SELT_AUTH_PATH) {
    const realAuth = join(homedir(), ".selt", "agent", "auth.json");
    if (existsSync(realAuth)) {
      env.SELT_AUTH_PATH = realAuth;
    }
  }
  env.HOME = seltHome;
  env.SELT_EVENTS_DIR = seltEventsDir;
  env.SELT_CORE_BIN = opts.seltBin;

  const child = spawn(opts.seltAppBin, ["--project", opts.worktreeDir], {
    cwd: opts.worktreeDir,
    env,
    detached: true,
    stdio: ["ignore", "pipe", "pipe"],
  });
  const outChunks: Buffer[] = [];
  const errChunks: Buffer[] = [];
  child.stdout?.on("data", (c: Buffer) => outChunks.push(c));
  child.stderr?.on("data", (c: Buffer) => errChunks.push(c));

  const killDesktop = async () => {
    if (typeof child.pid !== "number") return;
    try {
      process.kill(-child.pid, "SIGTERM");
    } catch {
      try {
        child.kill("SIGTERM");
      } catch {
        /* already exited */
      }
    }
    const waitExit = new Promise<void>((res) => {
      if (child.exitCode !== null || child.signalCode !== null) {
        res();
        return;
      }
      child.once("close", () => res());
      setTimeout(res, KILL_GRACE_MS);
    });
    await waitExit;
    if (child.exitCode === null && child.signalCode === null) {
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {
        try {
          child.kill("SIGKILL");
        } catch {
          /* already exited */
        }
      }
    }
  };

  let timedOut = false;
  let durationMs = 0;
  let standbyObserved = false;
  let boardFinal: Record<string, unknown> | null = null;
  let agentExitCode: number | null = 0;
  const inboxSnap = {
    taskUnblockedObserved: false,
    touchedPathsObserved: 0,
    allSiblingsDoneObserved: false,
    seenInboxIds: new Set<string>(),
  };
  const contractNotesSeen = new Set<string>();
  const decisionNotesSeen = new Set<string>();
  const allNoteTopicsSeen = new Set<string>();

  try {
    const discovery = await waitForCliDiscovery(
      join(seltAppData, "cli-control.json"),
      DESKTOP_STARTUP_TIMEOUT_MS,
    );

    if (opts.task.boardSeed && opts.task.boardSeed.length > 0) {
      for (const seed of opts.task.boardSeed) {
        const postCmd: Record<string, unknown> = {
          type: "plan_board_post",
          topic: seed.topic,
          message: seed.message,
          broadcast: false,
        };
        if (seed.kind) postCmd.kind = seed.kind;
        const seedResp = await sendSeltCliCommand(discovery.socketPath, discovery.token, postCmd);
        if (!seedResp.ok) {
          throw new Error(`boardSeed '${seed.topic}' failed: ${seedResp.error ?? "unknown error"}`);
        }
        allNoteTopicsSeen.add(seed.topic);
        if (seed.kind === "contract" || seed.topic.toLowerCase().startsWith("contract:")) {
          contractNotesSeen.add(seed.topic);
        } else if (seed.kind === "decision" || seed.topic.toLowerCase().startsWith("decision:")) {
          decisionNotesSeen.add(seed.topic);
        }
      }
    }

    const initialListResp = await sendSeltCliCommand(discovery.socketPath, discovery.token, {
      type: "session_list_live",
    });
    const initialTabIds = new Set<string>();
    const initSessions = initialListResp.data?.sessions;
    if (Array.isArray(initSessions)) {
      for (const s of initSessions) {
        if (isRecord(s) && typeof s.terminalId === "string") initialTabIds.add(s.terminalId);
      }
    }

    const startedAt = Date.now();
    const deadline = startedAt + opts.timeoutMs;
    const handoffCmd: Record<string, unknown> = {
      type: "handoff",
      target: "agent",
      prompt: opts.task.prompt,
      cwd: opts.worktreeDir,
      focus: false,
      notifyParent: false,
      title: "Bench Leader",
    };
    if (opts.provider?.trim()) handoffCmd.provider = opts.provider.trim();
    if (opts.model?.trim()) handoffCmd.model = opts.model.trim();
    if (opts.effort?.trim()) handoffCmd.effort = opts.effort.trim();

    const leaderResp = await sendSeltCliCommand(discovery.socketPath, discovery.token, handoffCmd);
    if (!leaderResp.ok) {
      throw new Error(`handoff failed: ${leaderResp.error ?? "unknown error"}`);
    }
    const leaderTid =
      typeof leaderResp.data?.terminalId === "string" ? leaderResp.data.terminalId : "";
    if (!leaderTid) {
      throw new Error("handoff response missing terminalId");
    }

    let sawLeaderActivity = false;
    let idleStreak = 0;
    const sessionsRoot = join(seltHome, ".selt", "agent-sessions");

    while (Date.now() < deadline) {
      await sleepMs(DESKTOP_POLL_INTERVAL_MS);
      if (child.exitCode !== null || child.signalCode !== null) {
        agentExitCode = child.exitCode;
        break;
      }

      const [liveResp, boardResp] = await Promise.all([
        sendSeltCliCommand(discovery.socketPath, discovery.token, {
          type: "session_list_live",
          terminalId: leaderTid,
        }).catch(() => null),
        sendSeltCliCommand(discovery.socketPath, discovery.token, {
          type: "plan_board_read",
          terminalId: leaderTid,
        }).catch(() => null),
      ]);

      const sessions =
        liveResp?.data && Array.isArray(liveResp.data.sessions) ? liveResp.data.sessions : [];
      const boardSessions =
        boardResp?.data && Array.isArray(boardResp.data.sessions) ? boardResp.data.sessions : [];
      const boardNotes =
        boardResp?.data && Array.isArray(boardResp.data.notes) ? boardResp.data.notes : [];
      for (const n of boardNotes) {
        if (!isRecord(n)) continue;
        const topic = typeof n.topic === "string" ? n.topic.trim() : "";
        if (topic) allNoteTopicsSeen.add(topic);
        if (isContractNote(n)) contractNotesSeen.add(topic || "contract");
        else if (isDecisionNote(n)) decisionNotesSeen.add(topic || "decision");
      }
      snapshotTransientInbox(seltEventsDir, inboxSnap);

      const anyStandByNow = boardSessions.some(
        (s) => isRecord(s) && typeof s.status === "string" && s.status.toLowerCase() === "standby",
      );
      if (anyStandByNow) standbyObserved = true;

      const leaderTab = sessions.find((s) => isRecord(s) && s.terminalId === leaderTid);
      if (
        (isRecord(leaderTab) && leaderTab.busy === true) ||
        hasAnyEventInDir(seltEventsDir, leaderTid) ||
        collectTurnTraceFiles(sessionsRoot).length > 0
      ) {
        sawLeaderActivity = true;
      }

      const hasBusyAgentTab = sessions.some(
        (s) =>
          isRecord(s) &&
          typeof s.terminalId === "string" &&
          !initialTabIds.has(s.terminalId) &&
          s.kind === "agent" &&
          s.exited !== true &&
          s.busy === true,
      );
      const hasActiveWork = hasBusyAgentTab || hasActiveSidecarWork(seltEventsDir);

      if (sawLeaderActivity && !hasActiveWork) {
        idleStreak += 1;
        const needed = anyStandByNow ? DESKTOP_IDLE_POLLS_STANDBY : DESKTOP_IDLE_POLLS_NORMAL;
        if (idleStreak >= needed) {
          durationMs = Date.now() - startedAt;
          break;
        }
      } else {
        idleStreak = 0;
      }
    }

    if (durationMs === 0) {
      durationMs = Date.now() - startedAt;
      if (Date.now() >= deadline) timedOut = true;
    }

    try {
      const [finalBoard, finalSessions, finalClaims] = await Promise.all([
        sendSeltCliCommand(discovery.socketPath, discovery.token, {
          type: "plan_board_read",
          terminalId: leaderTid,
        }),
        sendSeltCliCommand(discovery.socketPath, discovery.token, {
          type: "session_list_live",
          terminalId: leaderTid,
        }),
        sendSeltCliCommand(discovery.socketPath, discovery.token, {
          type: "claims_list",
          terminalId: leaderTid,
        }),
      ]);
      boardFinal = {
        leaderTerminalId: leaderTid,
        board: finalBoard.data ?? null,
        sessions: finalSessions.data ?? null,
        claims: finalClaims.data ?? null,
      };
      writeFileSync(join(opts.artifactDir, "board-final.json"), JSON.stringify(boardFinal, null, 2), "utf8");
    } catch {
      /* app may have exited */
    }
  } finally {
    await killDesktop();
    const stdoutText = Buffer.concat(outChunks).toString("utf8");
    const stderrText = Buffer.concat(errChunks).toString("utf8");
    writeFileSync(join(opts.artifactDir, "selt-desktop.stdout.log"), stdoutText, "utf8");
    writeFileSync(join(opts.artifactDir, "selt-desktop.stderr.log"), stderrText, "utf8");
  }

  const observed: DesktopObservedEvents = {
    standbyObserved,
    taskUnblockedObserved: inboxSnap.taskUnblockedObserved,
    touchedPathsObserved: inboxSnap.touchedPathsObserved,
    allSiblingsDoneObserved: inboxSnap.allSiblingsDoneObserved,
    contractNotesSeen: [...contractNotesSeen],
    decisionNotesSeen: [...decisionNotesSeen],
    allNoteTopicsSeen: [...allNoteTopicsSeen],
  };
  writeFileSync(join(opts.artifactDir, "observed-events.json"), JSON.stringify(observed, null, 2), "utf8");

  const desktopStderr = Buffer.concat(errChunks).toString("utf8");
  const metrics = collectSeltDesktopMetrics({
    seltHome,
    eventsDir: seltEventsDir,
    boardFinal,
    standbyObserved,
    observed,
    desktopStderr,
  });
  return { agentExitCode, timedOut, durationMs, metrics };
}

function captureDiffStats(worktreeDir: string, diffFilePath: string, judgeDiffPath?: string): DiffStats {
  const statusOut = execFileSync("git", ["-C", worktreeDir, "status", "--porcelain"], { encoding: "utf8" });
  const changedFiles = statusOut
    .split(/\r?\n/)
    .map((line) => line.trimEnd())
    .filter(Boolean).length;
  const numstatOut = execFileSync("git", ["-C", worktreeDir, "diff", "--numstat"], { encoding: "utf8" });
  let insertions = 0;
  let deletions = 0;
  for (const line of numstatOut.split(/\r?\n/)) {
    if (!line.trim()) continue;
    const [insStr, delStr] = line.split("\t");
    const ins = Number.parseInt(insStr ?? "", 10);
    const del = Number.parseInt(delStr ?? "", 10);
    if (Number.isFinite(ins)) insertions += ins;
    if (Number.isFinite(del)) deletions += del;
  }
  const diffText = execFileSync("git", ["-C", worktreeDir, "diff"], { encoding: "utf8" });
  writeFileSync(diffFilePath, diffText, "utf8");

  if (judgeDiffPath) {
    const parts: string[] = [];
    if (diffText.trim()) parts.push(diffText);
    const untracked = execFileSync(
      "git",
      ["-C", worktreeDir, "ls-files", "--others", "--exclude-standard"],
      { encoding: "utf8" },
    )
      .split(/\r?\n/)
      .map((s) => s.trim())
      .filter((s) => s && !s.includes("node_modules/") && /\.(ts|js|mjs|cjs|md|json)$/.test(s));
    for (const rel of untracked) {
      try {
        const content = readFileSync(join(worktreeDir, rel), "utf8");
        parts.push(`\n--- /dev/null\n+++ b/${rel}\n${content}\n`);
      } catch {
        /* ignore unreadable */
      }
    }
    writeFileSync(judgeDiffPath, parts.join("\n"), "utf8");
  }

  return {
    filesChanged: changedFiles,
    insertions,
    deletions,
  };
}

async function runBlindQualityJudge(opts: {
  readonly task: BenchTask;
  readonly rep: number;
  readonly candidates: readonly { readonly agent: AgentName; readonly verifyExitCode: number | null; readonly timedOut: boolean; readonly judgeDiff: string }[];
  readonly outDir: string;
  readonly seltBin: string;
  readonly provider?: string;
  readonly model?: string;
  readonly effort?: string;
  readonly baseEnv?: NodeJS.ProcessEnv;
}): Promise<Map<AgentName, QualityScore>> {
  const scores = new Map<AgentName, QualityScore>();
  if (opts.candidates.length === 0) return scores;

  const labels = ["A", "B", "C", "D", "E", "F"];
  const shuffled = [...opts.candidates].sort((a, b) => {
    const ha = createHash("sha256").update(`${opts.task.id}:${opts.rep}:${a.agent}`).digest("hex");
    const hb = createHash("sha256").update(`${opts.task.id}:${opts.rep}:${b.agent}`).digest("hex");
    return ha.localeCompare(hb);
  });

  const labelToAgent = new Map<string, AgentName>();
  const sections: string[] = [];
  for (let i = 0; i < shuffled.length; i++) {
    const c = shuffled[i]!;
    const label = labels[i] ?? `C${i + 1}`;
    labelToAgent.set(label, c.agent);
    const trimmedDiff =
      c.judgeDiff.length > MAX_JUDGE_DIFF_CHARS
        ? `${c.judgeDiff.slice(0, MAX_JUDGE_DIFF_CHARS)}\n...(truncated)...`
        : c.judgeDiff;
    const status = c.timedOut ? "TIMEOUT" : c.verifyExitCode === 0 ? "PASS" : `FAIL (exit ${String(c.verifyExitCode)})`;
    sections.push(`## Candidate ${label}\nVerify status: ${status}\n\`\`\`diff\n${trimmedDiff || "(empty diff)"}\n\`\`\``);
  }

  const prompt = [
    "You are a strict, blind code-quality reviewer. Do NOT use any tools and do NOT edit any files.",
    "Score each anonymized candidate solution from 1 (poor) to 5 (excellent) on:",
    "- correctness",
    "- contractClarity",
    "- edgeCases",
    "- simplicity",
    "Output ONLY valid JSON (no markdown fences) matching:",
    '{"candidates":{"A":{"correctness":4,"contractClarity":4,"edgeCases":4,"simplicity":4,"rationale":"short 1-sentence note"}}}',
    "",
    `Task: ${opts.task.id}`,
    opts.task.prompt,
    "",
    ...sections,
  ].join("\n");

  const judgeDir = join(opts.outDir, "judge-session", `${opts.task.id}-r${opts.rep}`);
  mkdirSync(judgeDir, { recursive: true });
  const spec = buildSeltCommand({
    prompt,
    seltBin: opts.seltBin,
    cwd: opts.outDir,
    sessionDir: judgeDir,
    provider: opts.provider,
    model: opts.model,
    effort: opts.effort ? "low" : undefined,
    baseEnv: opts.baseEnv,
  });

  const outcome = await spawnBounded({
    command: spec.command,
    args: spec.args,
    cwd: opts.outDir,
    env: spec.env,
    timeoutMs: 180_000,
  });

  const rawText = outcome.stdout.trim();
  const jsonStart = rawText.indexOf("{");
  const jsonEnd = rawText.lastIndexOf("}");
  if (jsonStart === -1 || jsonEnd <= jsonStart) {
    writeFileSync(
      join(opts.outDir, `judge-${opts.task.id}-r${opts.rep}.json`),
      JSON.stringify({ error: "judge returned non-JSON", stdout: rawText, stderr: outcome.stderr }, null, 2),
      "utf8",
    );
    return scores;
  }

  try {
    const parsed = JSON.parse(rawText.slice(jsonStart, jsonEnd + 1)) as {
      candidates?: Record<string, Record<string, unknown>>;
    };
    const mapping: Record<string, string> = {};
    for (const [label, agent] of labelToAgent.entries()) {
      mapping[label] = agent;
      const row = parsed.candidates?.[label];
      if (!row) continue;
      const clamp = (v: unknown): number => {
        const n = typeof v === "number" && Number.isFinite(v) ? v : 0;
        return Math.max(0, Math.min(5, Math.round(n * 100) / 100));
      };
      const correctness = clamp(row.correctness);
      const contractClarity = clamp(row.contractClarity);
      const edgeCases = clamp(row.edgeCases);
      const simplicity = clamp(row.simplicity);
      const score = Math.round(((correctness + contractClarity + edgeCases + simplicity) / 4) * 100) / 100;
      const rationale = typeof row.rationale === "string" ? row.rationale.trim() : "";
      scores.set(agent, { score, correctness, contractClarity, edgeCases, simplicity, rationale });
    }
    writeFileSync(
      join(opts.outDir, `judge-${opts.task.id}-r${opts.rep}.json`),
      JSON.stringify({ mapping, raw: parsed }, null, 2),
      "utf8",
    );
  } catch (err) {
    writeFileSync(
      join(opts.outDir, `judge-${opts.task.id}-r${opts.rep}.json`),
      JSON.stringify({ error: err instanceof Error ? err.message : String(err), stdout: rawText }, null, 2),
      "utf8",
    );
  }
  return scores;
}

function median(values: readonly number[]): number {
  if (values.length === 0) return 0;
  const sorted = [...values].sort((a, b) => a - b);
  const mid = Math.floor(sorted.length / 2);
  if (sorted.length % 2 === 1) return sorted[mid] ?? 0;
  return ((sorted[mid - 1] ?? 0) + (sorted[mid] ?? 0)) / 2;
}

function sumKnown(values: readonly (number | null)[]): number | null {
  let seen = false;
  let sum = 0;
  for (const v of values) {
    if (v === null) continue;
    seen = true;
    sum += v;
  }
  return seen ? sum : null;
}

export function aggregateResults(runs: readonly TaskRunResult[]): AgentSummary[] {
  const agents = [...new Set(runs.map((r) => r.agent))];
  return agents.map((agent) => {
    const group = runs.filter((r) => r.agent === agent);
    const totalRuns = group.length;
    const passedRuns = group.filter((r) => r.verified).length;
    const wiringFailures = group.filter((r) => r.failureKind === "wiring").length;
    const inputTokens = sumKnown(group.map((r) => r.metrics.input));
    const cacheReadTokens = sumKnown(group.map((r) => r.metrics.cacheRead));
    const cacheWriteTokens = sumKnown(group.map((r) => r.metrics.cacheWrite));
    const outputTokens = sumKnown(group.map((r) => r.metrics.output));
    const reasoningTokens = sumKnown(group.map((r) => r.metrics.reasoning));
    const totalCostRaw = sumKnown(group.map((r) => r.metrics.costUsd));
    const totalCostUsd = totalCostRaw !== null ? Math.round(totalCostRaw * 1e6) / 1e6 : null;
    const unverifiedFailures = sumKnown(group.map((r) => r.metrics.nqwFailures));

    let cacheHitRate: number | null = null;
    if (cacheReadTokens !== null && inputTokens !== null) {
      const denom = cacheReadTokens + inputTokens + (cacheWriteTokens ?? 0);
      if (denom > 0) cacheHitRate = Math.round((cacheReadTokens / denom) * 10_000) / 10_000;
    }

    const totalFiles = group.reduce((acc, r) => acc + r.diff.filesChanged, 0);
    const qualityValues = group.map((r) => r.quality?.score ?? null).filter((v): v is number => v !== null);
    const avgQualityScore =
      qualityValues.length > 0
        ? Math.round((qualityValues.reduce((a, b) => a + b, 0) / qualityValues.length) * 100) / 100
        : null;
    return {
      agent,
      totalRuns,
      passedRuns,
      passRate: totalRuns > 0 ? Math.round((passedRuns / totalRuns) * 10_000) / 10_000 : 0,
      wiringFailures,
      wiringFailureRate: totalRuns > 0 ? Math.round((wiringFailures / totalRuns) * 10_000) / 10_000 : 0,
      medianDurationS: Math.round((median(group.map((r) => r.durationMs)) / 1000) * 100) / 100,
      totalTurns: group.reduce((acc, r) => acc + r.metrics.turns, 0),
      inputTokens,
      cacheReadTokens,
      cacheWriteTokens,
      outputTokens,
      reasoningTokens,
      cacheHitRate,
      totalCostUsd,
      unverifiedFailures,
      avgFilesChanged: totalRuns > 0 ? Math.round((totalFiles / totalRuns) * 100) / 100 : 0,
      avgQualityScore,
    };
  });
}

function fmtInt(value: number | null): string {
  return value === null ? "n/a" : value.toLocaleString("en-US");
}

function fmtCost(value: number | null): string {
  return value === null ? "n/a" : `$${value.toFixed(4)}`;
}

function fmtPct(value: number | null): string {
  return value === null ? "n/a" : `${(value * 100).toFixed(1)}%`;
}

export function formatMarkdownReport(
  summary: readonly AgentSummary[],
  runs: readonly TaskRunResult[],
): string {
  const lines: string[] = [];
  const label = summary.length > 0 ? ` (${summary.map((s) => s.agent).join(" vs ")})` : "";
  lines.push(`# Agent Benchmark Summary${label}`);
  lines.push("");
  lines.push("## Overall");
  lines.push("");
  lines.push(
    "| Agent | Pass@1 | Wiring Fails | Avg Quality | Median s | Turns | Input | Cache Read | Cache % | Output | Reasoning | Cost USD | NQW Fails | Avg Files |",
  );
  lines.push("| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |");
  for (const row of summary) {
    const qStr = row.avgQualityScore === null ? "n/a" : `${row.avgQualityScore.toFixed(2)}/5`;
    lines.push(
      `| ${row.agent} | ${row.passedRuns}/${row.totalRuns} (${fmtPct(row.passRate)}) | ${row.wiringFailures}/${row.totalRuns} (${fmtPct(row.wiringFailureRate)}) | ${qStr} | ${row.medianDurationS.toFixed(2)} | ${row.totalTurns} | ${fmtInt(row.inputTokens)} | ${fmtInt(row.cacheReadTokens)} | ${fmtPct(row.cacheHitRate)} | ${fmtInt(row.outputTokens)} | ${fmtInt(row.reasoningTokens)} | ${fmtCost(row.totalCostUsd)} | ${fmtInt(row.unverifiedFailures)} | ${row.avgFilesChanged.toFixed(2)} |`,
    );
  }
  lines.push("");
  lines.push("## Per Run");
  lines.push("");
  lines.push(
    "| Task | Run | Agent | Result | Quality | Duration s | Turns | Tools | Input | Cache Read | Output | Reasoning | Cost USD | Diff |",
  );
  lines.push("| --- | ---: | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |");
  for (const run of runs) {
    const settleSuffix =
      (run.metrics.nqwFailures ?? 0) > 0
        ? " (NQW)"
        : (run.metrics.settledFailures ?? 0) > 0
          ? " (settled-fail)"
          : "";
    const failTag =
      !run.verified && !run.timedOut && run.failureKind ? ` [${run.failureKind}]` : "";
    const status = (run.timedOut ? "TIMEOUT" : run.verified ? "PASS" : "FAIL") + failTag + settleSuffix;
    const qStr = run.quality ? `${run.quality.score.toFixed(2)}/5` : "n/a";
    const durS = (run.durationMs / 1000).toFixed(2);
    const diffSummary = `${run.diff.filesChanged}f (+${run.diff.insertions}/-${run.diff.deletions})`;
    lines.push(
      `| ${run.taskId} | ${run.run} | ${run.agent} | ${status} | ${qStr} | ${durS} | ${run.metrics.turns} | ${fmtInt(run.metrics.toolCalls)} | ${fmtInt(run.metrics.input)} | ${fmtInt(run.metrics.cacheRead)} | ${fmtInt(run.metrics.output)} | ${fmtInt(run.metrics.reasoning)} | ${fmtCost(run.metrics.costUsd)} | ${diffSummary} |`,
    );
  }

  const orchRuns = runs.filter((r) => r.metrics.orchestration !== undefined);
  if (orchRuns.length > 0) {
    lines.push("");
    lines.push("## Orchestration & Model Split");
    lines.push("");
    lines.push(
      "| Task | Run | Agent | Level (Exp) | Sessions | Handoffs | Subagents (Untraced) | Plan Tasks | Notes (C/D) | BoardRead | Ctx Inj | Touched | ShellChk | AllDone | Gate | PostChildBash | Wait/Claim | StandBy | Unblocked | Models Used |",
    );
    lines.push("| --- | ---: | --- | :---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | :---: | :---: | ---: | ---: | :---: | :---: | --- |");
    for (const run of orchRuns) {
      const o = run.metrics.orchestration!;
      const exp = run.expectedDelegation !== undefined ? `L${run.expectedDelegation}` : "n/a";
      const lvl = o.delegationLevel !== null ? `L${o.delegationLevel} (${exp})` : `n/a (${exp})`;
      const modelsStr = o.modelsUsed
        ? Object.entries(o.modelsUsed)
            .map(([m, u]) => `${m} (${u.turns}t, ${fmtInt(u.output)} out)`)
            .join("; ")
        : "n/a";
      const notesStr = `${fmtInt(o.boardNotesPosted)} (${fmtInt(o.contractNotesPosted ?? null)}/${fmtInt(o.decisionNotesPosted ?? null)})`;
      const waitClaimStr = `${fmtInt(o.planWaitCalls ?? null)}/${fmtInt(o.planClaimCalls ?? null)}`;
      lines.push(
        `| ${run.taskId} | ${run.run} | ${run.agent} | ${lvl} | ${fmtInt(o.sessionsOpened)} | ${fmtInt(o.handoffsOpened)} | ${fmtInt(o.subagentsSpawned)} (${fmtInt(o.untracedSubagents)}) | ${fmtInt(o.planTasksDone)}/${fmtInt(o.planTasksTotal)} | ${notesStr} | ${fmtInt(o.boardReadCalls ?? null)} | ${fmtInt(o.contractContextInjected ?? null)} | ${fmtInt(o.touchedSummaryInjected ?? null)} | ${fmtInt(o.childShellChecksSeen ?? null)} | ${o.allSiblingsFooterSeen ? "yes" : "no"} | ${o.integrationGateTriggered ? "yes" : "no"} | ${fmtInt(o.postChildBashChecks ?? null)} | ${waitClaimStr} | ${o.standbyObserved ? "yes" : "no"} | ${o.taskUnblockedObserved ? "yes" : "no"} | ${modelsStr || "none"} |`,
      );
    }
  }

  const judgedRuns = runs.filter((r) => r.quality !== undefined);
  if (judgedRuns.length > 0) {
    lines.push("");
    lines.push("## Blind Quality Breakdown");
    lines.push("");
    lines.push("| Task | Run | Agent | Overall | Correctness | Contract | Edge Cases | Simplicity | Rationale |");
    lines.push("| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | --- |");
    for (const run of judgedRuns) {
      const q = run.quality!;
      lines.push(
        `| ${run.taskId} | ${run.run} | ${run.agent} | ${q.score.toFixed(2)} | ${q.correctness} | ${q.contractClarity} | ${q.edgeCases} | ${q.simplicity} | ${q.rationale.replace(/\|/g, "/")} |`,
      );
    }
  }
  lines.push("");
  return lines.join("\n");
}

function createIsolatedWorkspace(repo: string, baseCommit: string): { rootDir: string; workspaceDir: string } {
  const rootDir = mkdtempSync(join(tmpdir(), "selt-bench-ws-"));
  const workspaceDir = join(rootDir, "workspace");
  mkdirSync(workspaceDir, { recursive: true });
  try {
    const archive = execFileSync("git", ["-C", repo, "archive", "--format=tar", baseCommit], {
      maxBuffer: 64 * 1024 * 1024,
    });
    execFileSync("tar", ["-xf", "-", "-C", workspaceDir], {
      input: archive,
      stdio: ["pipe", "pipe", "pipe"],
    });
    const git = (...args: string[]) => execFileSync("git", ["-C", workspaceDir, ...args], { stdio: "pipe" });
    git("init", "-q");
    git("config", "user.name", "Bench");
    git("config", "user.email", "bench@selt.local");
    git("add", "-A");
    git("commit", "--allow-empty", "-qm", "bench base");
    return { rootDir, workspaceDir };
  } catch (err) {
    rmSync(rootDir, { recursive: true, force: true });
    throw err;
  }
}

export async function runBenchmark(
  tasks: readonly BenchTask[],
  opts: BenchOptions,
): Promise<{ readonly runs: TaskRunResult[]; readonly summary: AgentSummary[] }> {
  if (opts.agents.length === 0) throw new Error("at least one agent must be selected");
  if (!Number.isInteger(opts.runs) || opts.runs <= 0) {
    throw new Error("runs must be a positive integer");
  }

  const outDir = resolve(opts.outDir);
  mkdirSync(outDir, { recursive: true });
  const runsRoot = join(outDir, "runs");
  mkdirSync(runsRoot, { recursive: true });

  const seltMode: SeltMode = opts.seltMode ?? "headless";
  const seltBin = resolve(opts.seltBin);
  if (opts.agents.includes("selt") && !isExecutableFile(seltBin)) {
    throw new Error(`Selt binary not found or not executable at ${seltBin} (pass --selt-bin)`);
  }
  const seltAppBin = resolve(opts.seltAppBin ?? resolveDefaultSeltAppBin());
  if (opts.agents.includes("selt") && seltMode === "desktop" && !isExecutableFile(seltAppBin)) {
    throw new Error(`Selt desktop app binary not found or not executable at ${seltAppBin} (pass --selt-app-bin)`);
  }
  const seltBaseBin = resolve(opts.seltBaseBin ?? DEFAULT_INSTALLED_SELT_AGENT);
  if (opts.agents.includes("selt-base") && !isExecutableFile(seltBaseBin)) {
    throw new Error(
      `Selt baseline binary not found or not executable at ${seltBaseBin} (pass --selt-base-bin)`,
    );
  }
  const seltBaseAppBin = opts.seltBaseAppBin ? resolve(opts.seltBaseAppBin) : seltAppBin;
  if (opts.agents.includes("selt-base") && seltMode === "desktop" && !isExecutableFile(seltBaseAppBin)) {
    throw new Error(
      `Selt baseline desktop app binary not found or not executable at ${seltBaseAppBin} (pass --selt-base-app-bin)`,
    );
  }
  const opencodeBin = opts.agents.includes("opencode")
    ? (opts.opencodeBin ?? resolveDefaultOpencodeBin(opts.baseEnv))
    : null;
  if (opts.agents.includes("opencode") && !opencodeBin) {
    throw new Error(
      "OpenCode executable not found on PATH or ~/.opencode/bin/opencode (pass --opencode-bin)",
    );
  }
  const piBin = opts.agents.includes("pi")
    ? (opts.piBin ?? resolveDefaultPiBin(opts.baseEnv))
    : null;
  if (opts.agents.includes("pi") && !piBin) {
    throw new Error("Pi executable not found on PATH or ~/.local/bin/pi (pass --pi-bin)");
  }
  const museBin = opts.agents.includes("muse")
    ? (opts.museBin ?? resolveDefaultMuseBin(opts.baseEnv))
    : null;
  if (opts.agents.includes("muse") && !museBin) {
    throw new Error("Muse executable not found on PATH or ~/.local/bin/muse (pass --muse-bin)");
  }

  const results: TaskRunResult[] = [];
  const defaultTimeoutS = opts.defaultTimeoutS ?? DEFAULT_TIMEOUT_S;

  for (const task of tasks) {
    for (let rep = 1; rep <= opts.runs; rep++) {
      const judgeCandidates: { agent: AgentName; verifyExitCode: number | null; timedOut: boolean; judgeDiff: string; resultIndex: number }[] = [];
      for (const agent of opts.agents) {
        const artifactDir = join(runsRoot, task.id, `${agent}-r${rep}`);
        mkdirSync(artifactDir, { recursive: true });
        const judgeDiffPath = join(artifactDir, "judge-diff.txt");

        const { rootDir: workspaceRoot, workspaceDir: worktreeDir } = createIsolatedWorkspace(
          task.repo,
          task.baseCommit,
        );
        if (opts.keepWorktrees) {
          writeFileSync(join(artifactDir, "worktree-path.txt"), `${worktreeDir}\n`, "utf8");
        }

        let verifyExitCode: number | null = null;
        let agentExitCode: number | null = null;
        let timedOut = false;
        let durationMs = 0;
        let diff: DiffStats = { filesChanged: 0, insertions: 0, deletions: 0 };
        let metrics: AgentMetrics = {
          turns: 0,
          toolCalls: null,
          input: null,
          cacheRead: null,
          cacheWrite: null,
          output: null,
          reasoning: null,
          costUsd: null,
          editsWithoutCheck: null,
          settledFailures: null,
          nqwFailures: null,
          malformedLines: 0,
        };
        let runError: string | undefined;
        let verifyLog = "";

        try {
          const timeoutMs = (task.timeoutS ?? defaultTimeoutS) * 1000;
          const sanitizedEnv = sanitizeBenchEnv(opts.baseEnv);

          if (task.setup) {
            const setupOut = await spawnBounded({
              command: "sh",
              args: ["-c", task.setup],
              cwd: worktreeDir,
              env: sanitizedEnv,
              timeoutMs,
            });
            writeFileSync(join(artifactDir, "setup.log"), `${setupOut.stdout}\n${setupOut.stderr}`, "utf8");
            if (setupOut.exitCode !== 0) {
              throw new Error(`setup failed with exit ${String(setupOut.exitCode)}`);
            }
          }

          if ((agent === "selt" || agent === "selt-base") && seltMode === "desktop") {
            const desktopRes = await runSeltDesktopTask({
              task,
              worktreeDir,
              artifactDir,
              seltAppBin: agent === "selt" ? seltAppBin : seltBaseAppBin,
              seltBin: agent === "selt" ? seltBin : seltBaseBin,
              provider: opts.provider,
              model: opts.model,
              effort: opts.effort,
              subagentModel: opts.subagentModel,
              subagentEffort: opts.subagentEffort,
              timeoutMs,
              baseEnv: opts.baseEnv,
            });
            agentExitCode = desktopRes.agentExitCode;
            timedOut = desktopRes.timedOut;
            durationMs = desktopRes.durationMs;
            metrics = desktopRes.metrics;
          } else if (agent === "selt" || agent === "selt-base") {
            const sessionDir = join(artifactDir, "session");
            const traceDir = join(sessionDir, "traces");
            mkdirSync(traceDir, { recursive: true });
            const spec = buildSeltCommand({
              prompt: task.prompt,
              seltBin: agent === "selt" ? seltBin : seltBaseBin,
              cwd: worktreeDir,
              sessionDir,
              provider: opts.provider,
              model: opts.model,
              effort: opts.effort,
              baseEnv: opts.baseEnv,
            });
            const outcome = await spawnBounded({
              command: spec.command,
              args: spec.args,
              cwd: worktreeDir,
              env: spec.env,
              timeoutMs,
            });
            agentExitCode = outcome.exitCode;
            timedOut = outcome.timedOut;
            durationMs = outcome.durationMs;
            writeFileSync(join(artifactDir, "stdout.log"), outcome.stdout, "utf8");
            writeFileSync(join(artifactDir, "stderr.log"), outcome.stderr, "utf8");
            metrics = collectSeltMetrics(traceDir, outcome.stderr);
          } else if (agent === "opencode") {
            const spec = buildOpencodeCommand({
              prompt: task.prompt,
              opencodeBin: opencodeBin!,
              provider: opts.provider,
              model: opts.model,
              opencodeModel: opts.opencodeModel,
              baseEnv: opts.baseEnv,
            });
            const outcome = await spawnBounded({
              command: spec.command,
              args: spec.args,
              cwd: worktreeDir,
              env: spec.env,
              timeoutMs,
            });
            agentExitCode = outcome.exitCode;
            timedOut = outcome.timedOut;
            durationMs = outcome.durationMs;
            writeFileSync(join(artifactDir, "stdout.jsonl"), outcome.stdout, "utf8");
            writeFileSync(join(artifactDir, "stderr.log"), outcome.stderr, "utf8");
            metrics = parseOpencodeJsonl(outcome.stdout);
          } else if (agent === "pi") {
            const spec = buildPiCommand({
              prompt: task.prompt,
              piBin: piBin!,
              provider: opts.provider,
              model: opts.model,
              piModel: opts.piModel,
              effort: opts.effort,
              baseEnv: opts.baseEnv,
            });
            const outcome = await spawnBounded({
              command: spec.command,
              args: spec.args,
              cwd: worktreeDir,
              env: spec.env,
              timeoutMs,
            });
            agentExitCode = outcome.exitCode;
            timedOut = outcome.timedOut;
            durationMs = outcome.durationMs;
            writeFileSync(join(artifactDir, "stdout.jsonl"), outcome.stdout, "utf8");
            writeFileSync(join(artifactDir, "stderr.log"), outcome.stderr, "utf8");
            metrics = parsePiJsonl(outcome.stdout);
          } else {
            const spec = buildMuseCommand({
              prompt: task.prompt,
              museBin: museBin!,
              cwd: worktreeDir,
              model: opts.model,
              museModel: opts.museModel,
              effort: opts.effort,
              baseEnv: opts.baseEnv,
            });
            const outcome = await spawnBounded({
              command: spec.command,
              args: spec.args,
              cwd: worktreeDir,
              env: spec.env,
              timeoutMs,
            });
            agentExitCode = outcome.exitCode;
            timedOut = outcome.timedOut;
            durationMs = outcome.durationMs;
            writeFileSync(join(artifactDir, "stdout.jsonl"), outcome.stdout, "utf8");
            writeFileSync(join(artifactDir, "stderr.log"), outcome.stderr, "utf8");
            metrics = parseMuseJsonl(outcome.stdout);
          }

          diff = captureDiffStats(worktreeDir, join(artifactDir, "diff.patch"), judgeDiffPath);

          let patchApplied = true;
          if (task.verifyPatch) {
            try {
              execFileSync("git", ["-C", worktreeDir, "apply", task.verifyPatch], { stdio: "pipe" });
            } catch (patchErr) {
              patchApplied = false;
              const msg = patchErr instanceof Error ? patchErr.message : String(patchErr);
              runError = `verifyPatch failed to apply: ${msg}`;
              writeFileSync(join(artifactDir, "verify.log"), `${runError}\n`, "utf8");
            }
          }

          if (patchApplied) {
            const verifyOut = await spawnBounded({
              command: "sh",
              args: ["-c", task.verify],
              cwd: worktreeDir,
              env: sanitizedEnv,
              timeoutMs,
            });
            verifyExitCode = verifyOut.exitCode;
            verifyLog = `${verifyOut.stdout}\n${verifyOut.stderr}`;
            writeFileSync(join(artifactDir, "verify.log"), verifyLog, "utf8");
          }
        } catch (err) {
          runError = err instanceof Error ? err.message : String(err);
        } finally {
          if (!opts.keepWorktrees) {
            rmSync(workspaceRoot, { recursive: true, force: true });
          }
        }

        const verified = !timedOut && runError === undefined && verifyExitCode === 0;
        const failureKind = classifyVerifyFailure({ verified, timedOut, runError, verifyLog });
        const statusTag = timedOut ? "TIMEOUT" : verified ? "PASS" : `FAIL(${failureKind})`;
        process.stderr.write(
          `[bench] ${task.id} ${agent} r${rep}: ${statusTag} ${(durationMs / 1000).toFixed(1)}s turns=${metrics.turns} tools=${metrics.toolCalls ?? "n/a"}\n`,
        );
        const result: TaskRunResult = {
          taskId: task.id,
          agent,
          run: rep,
          verified,
          verifyExitCode,
          agentExitCode,
          timedOut,
          durationMs,
          diff,
          metrics,
          failureKind,
          ...(task.expectedDelegation !== undefined ? { expectedDelegation: task.expectedDelegation } : {}),
          ...(runError !== undefined ? { error: runError } : {}),
        };
        const resultIndex = results.length;
        results.push(result);
        if (opts.judge) {
          let judgeDiff = "";
          try {
            judgeDiff = readFileSync(judgeDiffPath, "utf8");
          } catch {
            /* missing diff */
          }
          judgeCandidates.push({ agent, verifyExitCode, timedOut, judgeDiff, resultIndex });
        }
      }

      if (opts.judge && judgeCandidates.length > 0 && isExecutableFile(seltBin)) {
        const qualityMap = await runBlindQualityJudge({
          task,
          rep,
          candidates: judgeCandidates,
          outDir,
          seltBin,
          provider: opts.provider,
          model: opts.model,
          effort: opts.effort,
          baseEnv: opts.baseEnv,
        });
        for (const c of judgeCandidates) {
          const q = qualityMap.get(c.agent);
          if (q && results[c.resultIndex]) {
            results[c.resultIndex] = { ...results[c.resultIndex]!, quality: q };
          }
        }
      }
    }
  }

  const summary = aggregateResults(results);
  writeFileSync(join(outDir, "results.json"), JSON.stringify({ summary, runs: results }, null, 2), "utf8");
  writeFileSync(join(outDir, "summary.md"), formatMarkdownReport(summary, results), "utf8");
  return { runs: results, summary };
}

function printHelp(): void {
  const lines = [
    "Usage: node --experimental-strip-types --no-warnings scripts/bench-compare.ts --tasks <file.json> [options]",
    "",
    "Options:",
    "  --tasks <path>           JSON file containing BenchTask[] or { tasks: BenchTask[] } (required)",
    "  --agents <list>          Comma-separated agents: selt,selt-base,opencode,pi,muse (default: selt,opencode)",
    "  --provider <id>          Provider name passed to Selt/Pi (and prefix for OpenCode if --opencode-model unset)",
    "  --model <id>             Model ID for Selt/Pi (e.g. gpt-5.4)",
    "  --opencode-model <id>    Explicit OpenCode model (provider/model); overrides --provider/--model",
    "  --pi-model <id>          Explicit Pi --model pattern/id; overrides --provider/--model",
    "  --muse-model <id>        Explicit Muse Code model id (e.g. muse-ember-1.1); overrides --model",
    "  --effort <level>         Reasoning effort level passed to Selt/Pi (e.g. low, medium, high)",
    "  --subagent-model <p/m>   Executor model for Selt desktop subagents/handoffs (e.g. openrouter/meta/muse-ember-1.1)",
    "  --subagent-effort <lvl>  Executor reasoning effort for Selt desktop subagents/handoffs",
    "  --selt-mode <mode>       Selt execution mode: headless or desktop (default: headless)",
    "  --selt-app-bin <path>    Path to Selt desktop app binary (default: target/release/selt or installed app)",
    "  --judge                  Run blind diff quality judging via selt-agent",
    "  --runs <n>               Repetitions per task and agent (default: 1)",
    "  --out <dir>              Output directory for logs, results.json, summary.md (default: ./bench-out)",
    "  --selt-bin <path>        Path to Selt agent binary (default: target/release/selt-agent or installed app)",
    "  --selt-base-bin <path>   Path to baseline Selt binary (default: /Applications/Selt.app/Contents/MacOS/selt-agent)",
    "  --selt-base-app-bin <p>  Path to baseline Selt desktop app binary (required for selt-base in desktop mode)",
    "  --opencode-bin <path>    Path to opencode CLI binary (default: auto-detect PATH or ~/.opencode/bin/opencode)",
    "  --pi-bin <path>          Path to pi CLI binary (default: auto-detect PATH or ~/.local/bin/pi)",
    "  --muse-bin <path>        Path to muse CLI binary (default: auto-detect PATH or ~/.local/bin/muse)",
    "  --keep-worktrees         Keep detached worktrees after the run for inspection",
    "  --help, -h               Show this help text",
  ];
  process.stdout.write(`${lines.join("\n")}\n`);
}

export function parseCliArgs(argv: readonly string[]): {
  readonly help: boolean;
  readonly tasksPath?: string;
  readonly options: BenchOptions;
} {
  let help = false;
  let tasksPath: string | undefined;
  let agents: AgentName[] = ["selt", "opencode"];
  let provider: string | undefined;
  let model: string | undefined;
  let opencodeModel: string | undefined;
  let piModel: string | undefined;
  let museModel: string | undefined;
  let effort: string | undefined;
  let subagentModel: string | undefined;
  let subagentEffort: string | undefined;
  let seltMode: SeltMode = "headless";
  let seltAppBin: string | undefined;
  let judge = false;
  let runs = 1;
  let outDir = resolve("bench-out");
  let seltBin = resolveDefaultSeltBin();
  let seltBaseBin: string | undefined;
  let seltBaseAppBin: string | undefined;
  let opencodeBin: string | undefined;
  let piBin: string | undefined;
  let museBin: string | undefined;
  let keepWorktrees = false;

  const takeValue = (index: number, flag: string): string => {
    const next = argv[index + 1];
    if (!next || next.startsWith("--")) throw new Error(`${flag} requires a value`);
    return next;
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i]!;
    if (arg === "--help" || arg === "-h") {
      help = true;
    } else if (arg === "--tasks") {
      tasksPath = takeValue(i++, arg);
    } else if (arg === "--agents") {
      const raw = takeValue(i++, arg);
      const parsed = raw
        .split(",")
        .map((s) => s.trim())
        .filter(Boolean);
      for (const a of parsed) {
        if (a !== "selt" && a !== "selt-base" && a !== "opencode" && a !== "pi" && a !== "muse") {
          throw new Error(`unknown agent '${a}'`);
        }
      }
      agents = parsed as AgentName[];
    } else if (arg === "--provider") {
      provider = takeValue(i++, arg);
    } else if (arg === "--model") {
      model = takeValue(i++, arg);
    } else if (arg === "--opencode-model") {
      opencodeModel = takeValue(i++, arg);
    } else if (arg === "--pi-model") {
      piModel = takeValue(i++, arg);
    } else if (arg === "--muse-model") {
      museModel = takeValue(i++, arg);
    } else if (arg === "--effort") {
      effort = takeValue(i++, arg);
    } else if (arg === "--subagent-model") {
      subagentModel = takeValue(i++, arg);
    } else if (arg === "--subagent-effort") {
      subagentEffort = takeValue(i++, arg);
    } else if (arg === "--selt-mode") {
      const raw = takeValue(i++, arg);
      if (raw !== "headless" && raw !== "desktop") {
        throw new Error(`--selt-mode must be 'headless' or 'desktop' (got '${raw}')`);
      }
      seltMode = raw;
    } else if (arg === "--selt-app-bin") {
      seltAppBin = resolve(takeValue(i++, arg));
    } else if (arg === "--judge") {
      judge = true;
    } else if (arg === "--runs") {
      const val = Number.parseInt(takeValue(i++, arg), 10);
      if (!Number.isInteger(val) || val <= 0) throw new Error("--runs must be a positive integer");
      runs = val;
    } else if (arg === "--out") {
      outDir = resolve(takeValue(i++, arg));
    } else if (arg === "--selt-bin") {
      seltBin = resolve(takeValue(i++, arg));
    } else if (arg === "--selt-base-bin") {
      seltBaseBin = resolve(takeValue(i++, arg));
    } else if (arg === "--selt-base-app-bin") {
      seltBaseAppBin = resolve(takeValue(i++, arg));
    } else if (arg === "--opencode-bin") {
      opencodeBin = takeValue(i++, arg);
    } else if (arg === "--pi-bin") {
      piBin = takeValue(i++, arg);
    } else if (arg === "--muse-bin") {
      museBin = takeValue(i++, arg);
    } else if (arg === "--keep-worktrees") {
      keepWorktrees = true;
    } else {
      throw new Error(`unknown option '${arg}'`);
    }
  }

  return {
    help,
    tasksPath,
    options: {
      agents,
      runs,
      outDir,
      provider,
      model,
      opencodeModel,
      piModel,
      museModel,
      effort,
      subagentModel,
      subagentEffort,
      seltMode,
      seltBin,
      seltAppBin,
      seltBaseBin,
      seltBaseAppBin,
      opencodeBin,
      piBin,
      museBin,
      judge,
      keepWorktrees,
    },
  };
}

async function main(): Promise<void> {
  const { help, tasksPath, options } = parseCliArgs(process.argv.slice(2));
  if (help) {
    printHelp();
    return;
  }
  if (!tasksPath) {
    printHelp();
    process.exitCode = 1;
    return;
  }
  const tasks = parseTasksFile(tasksPath);
  const { summary, runs } = await runBenchmark(tasks, options);
  process.stdout.write(`${formatMarkdownReport(summary, runs)}\n`);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  void main().catch((error) => {
    console.error(`bench-compare: ${error instanceof Error ? error.message : String(error)}`);
    process.exit(1);
  });
}
