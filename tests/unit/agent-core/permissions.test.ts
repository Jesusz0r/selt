import { describe, expect, it } from "vitest";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  ProjectPermissionsStore,
  bashCommandPrefix,
  isDangerousBash,
  isSensitiveRepoPath,
  matchesBashAllowRules,
  mcpToolNeedsApproval,
  parseInitialPermissionMode,
  shouldAskPermission,
} from "../../../agent-core/main/permissions.ts";
import {
  addPermissionRule,
  emptyProjectPermissionRules,
  normalizeProjectPermissionRules,
  removePermissionRule,
} from "../../../shared/permissions.ts";

describe("agent-core permissions", () => {
  it("parses initial permission mode safely", () => {
    expect(parseInitialPermissionMode(undefined)).toBe("ask");
    expect(parseInitialPermissionMode("all")).toBe("always");
    expect(parseInitialPermissionMode("always")).toBe("always");
    expect(parseInitialPermissionMode("dangerous")).toBe("dangerous");
    expect(parseInitialPermissionMode("unknown")).toBe("ask");
  });

  it("hardens isDangerousBash against path, escape, wrapper, redirection, and remote mutations", () => {
    expect(isDangerousBash("/bin/rm -rf dist")).toBe(true);
    expect(isDangerousBash("r\\m -f tmp.txt")).toBe(true);
    expect(isDangerousBash('""rm -f tmp.txt')).toBe(true);
    expect(isDangerousBash("env -i rm -rf dist")).toBe(true);
    expect(isDangerousBash("git log | xargs rm")).toBe(true);
    expect(isDangerousBash("echo $(whoami)")).toBe(true);
    expect(isDangerousBash("echo `id`")).toBe(true);
    expect(isDangerousBash("echo 'safe' > ~/.zshrc")).toBe(true);
    expect(isDangerousBash("echo test > /etc/hosts")).toBe(true);
    expect(isDangerousBash("echo test > ../outside.txt")).toBe(true);
    expect(isDangerousBash("echo ok > /dev/null")).toBe(false);
    expect(isDangerousBash("echo ok > build.log")).toBe(false);
    expect(isDangerousBash("curl -X DELETE https://api.example.com/item/1")).toBe(true);
    expect(isDangerousBash("curl -XPOST https://api.example.com/hook -d '{}'")).toBe(true);
    expect(isDangerousBash("curl -s https://example.com")).toBe(false);
    expect(isDangerousBash("gh pr merge 42")).toBe(true);
    expect(isDangerousBash("git -C repo branch -D feature")).toBe(true);
    expect(isDangerousBash("git status")).toBe(false);
    expect(isDangerousBash("pnpm run typecheck")).toBe(false);
    expect(isDangerousBash("./node_modules/.bin/tsc --noEmit")).toBe(false);
    expect(isDangerousBash("node --experimental-strip-types scripts/build.ts --bundles-only")).toBe(false);
  });

  it("derives safe bash prefixes and evaluates && chains, benign redirections, and read-only pipes", () => {
    expect(bashCommandPrefix("pnpm run typecheck")).toBe("pnpm run typecheck");
    expect(bashCommandPrefix("pnpm run test 2>&1")).toBe("pnpm run test");
    expect(bashCommandPrefix("git log -n 20 | head -n 5")).toBe("git log");
    expect(bashCommandPrefix("./node_modules/.bin/vitest run tests/unit/foo.test.ts")).toBe("vitest");
    expect(bashCommandPrefix("NODE_ENV=test cargo test --lib")).toBe("cargo test");
    expect(bashCommandPrefix("git status && git diff")).toBeNull();
    expect(bashCommandPrefix("echo hi > out.txt")).toBeNull();
    expect(bashCommandPrefix("git log | tee out.txt")).toBeNull();
    expect(bashCommandPrefix("rm -rf build")).toBeNull();

    const allowed = ["pnpm run typecheck", "vitest", "git status", "git diff"];
    expect(shouldAskPermission("ask", "vitest run tests/unit/foo.test.ts", allowed)).toBe(false);
    expect(shouldAskPermission("ask", "vitest run 2>&1", allowed)).toBe(false);
    expect(shouldAskPermission("ask", "vitest run | head -n 20", allowed)).toBe(false);
    expect(shouldAskPermission("ask", "vitest run || true", allowed)).toBe(false);
    expect(shouldAskPermission("ask", "git status && git diff --stat", allowed)).toBe(false);
    expect(shouldAskPermission("ask", "git status && npm publish", allowed)).toBe(true);
    expect(shouldAskPermission("ask", "vitest run | tee out.txt", allowed)).toBe(true);
    expect(shouldAskPermission("ask", "vitest run | sort -o out.txt", allowed)).toBe(true);
    expect(shouldAskPermission("ask", "vitest run > out.txt", allowed)).toBe(true);
    expect(matchesBashAllowRules("NODE_ENV=test ./node_modules/.bin/vitest run a.test.ts", ["vitest"])).toBe(true);
  });

  it("gates MCP tools using annotations, server wildcards, and exact tool rules", () => {
    expect(
      mcpToolNeedsApproval(
        { server: "railway", original: "list_services", annotations: { readOnlyHint: true } },
        "ask",
        [],
      ),
    ).toBe(false);
    expect(
      mcpToolNeedsApproval(
        { server: "railway", original: "list_services", annotations: { readOnlyHint: true, destructiveHint: true } },
        "ask",
        [],
      ),
    ).toBe(true);
    expect(
      mcpToolNeedsApproval({ server: "stripe", original: "create_refund" }, "ask", []),
    ).toBe(true);
    expect(
      mcpToolNeedsApproval({ server: "stripe", original: "create_refund" }, "ask", ["stripe/create_refund"]),
    ).toBe(false);
    expect(
      mcpToolNeedsApproval({ server: "stripe", original: "create_refund" }, "ask", ["stripe/*"]),
    ).toBe(false);
    expect(
      mcpToolNeedsApproval(
        { server: "stripe", original: "delete_customer", annotations: { destructiveHint: true } },
        "ask",
        ["stripe/*"],
      ),
    ).toBe(true);
    expect(
      mcpToolNeedsApproval(
        { server: "stripe", original: "delete_customer", annotations: { destructiveHint: true } },
        "always",
        [],
      ),
    ).toBe(false);
    expect(
      mcpToolNeedsApproval({ server: "stripe", original: "create_refund" }, "dangerous", []),
    ).toBe(false);
    expect(
      mcpToolNeedsApproval(
        { server: "stripe", original: "delete_customer", annotations: { destructiveHint: true } },
        "dangerous",
        [],
      ),
    ).toBe(true);
  });

  it("protects sensitive repository paths while allowing example env templates", () => {
    expect(isSensitiveRepoPath(".env")).toBe(true);
    expect(isSensitiveRepoPath("apps/web/.env.local")).toBe(true);
    expect(isSensitiveRepoPath(".git/hooks/pre-commit")).toBe(true);
    expect(isSensitiveRepoPath("keys/id_rsa")).toBe(true);
    expect(isSensitiveRepoPath("certs/server.pem")).toBe(true);
    expect(isSensitiveRepoPath(".npmrc")).toBe(true);
    expect(isSensitiveRepoPath(".env.example")).toBe(false);
    expect(isSensitiveRepoPath(".env.sample")).toBe(false);
    expect(isSensitiveRepoPath("src/env.ts")).toBe(false);
  });

  it("sanitizes, persists, and live-reloads ProjectPermissionsStore rules", () => {
    const dir = mkdtempSync(join(tmpdir(), "selt-perms-"));
    try {
      const filePath = join(dir, "project.json");
      const store = new ProjectPermissionsStore(filePath);
      expect(store.rules()).toEqual(emptyProjectPermissionRules());
      expect(store.allow("bash", "pnpm run test:unit")).toBe(true);
      expect(store.allow("bash", "rm -rf; id")).toBe(false);
      expect(store.allow("mcp", "railway/deploy")).toBe(true);
      expect(store.allow("preview", "https://example.com/path?a=1")).toBe(true);
      expect(store.allow("preview", "ftp://example.com")).toBe(false);

      const reloaded = new ProjectPermissionsStore(filePath);
      expect(reloaded.rules()).toEqual({
        bashAllow: ["pnpm run test:unit"],
        mcpAllow: ["railway/deploy"],
        previewOrigins: ["https://example.com"],
      });

      // Simulate Settings UI removing a rule externally via file write.
      const updated = removePermissionRule(reloaded.rules(), "preview", "https://example.com");
      expect(updated.removed).toBe(true);
      writeFileSync(filePath, `${JSON.stringify(updated.rules)}\n`, "utf8");
      expect(store.hasPreviewOrigin("https://example.com")).toBe(false);

      const added = addPermissionRule(updated.rules, "mcp", "cloudflare/*");
      expect(added.added).toBe(true);
      expect(normalizeProjectPermissionRules({
        bashAllow: ["  tsc  ", "tsc", "ok;bad"],
        mcpAllow: ["bad rule", "vercel/deploy"],
        previewOrigins: ["http://localhost:3000/app", "javascript:alert(1)"],
      })).toEqual({
        bashAllow: ["tsc"],
        mcpAllow: ["vercel/deploy"],
        previewOrigins: ["http://localhost:3000"],
      });

      store.clear();
      expect(reloaded.rules()).toEqual(emptyProjectPermissionRules());

      // Preserves in-memory approvals when the backing file path cannot be written to disk
      const blocker = join(dir, "blocked-parent");
      writeFileSync(blocker, "not-a-directory", "utf8");
      const unwritable = new ProjectPermissionsStore(join(blocker, "rules.json"));
      expect(unwritable.allow("preview", "https://example.org/app")).toBe(true);
      expect(unwritable.hasPreviewOrigin("https://example.org")).toBe(true);
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
  });
});
