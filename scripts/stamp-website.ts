/**
 * Write Cargo.toml's `[workspace.package].version` into the static site.
 *
 * The pages workflow runs this before upload. The HTML keeps `__VERSION__`
 * so the badge and download URLs cannot drift from the release tag.
 */
import { readFileSync, writeFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { parseChangelog, renderChangelogHtml } from "./changelog.mjs";

function readWorkspaceVersion(toml: string): string | null {
  let inWorkspacePkg = false;
  for (const rawLine of toml.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (line.startsWith("[")) {
      inWorkspacePkg = line === "[workspace.package]";
      continue;
    }
    if (!inWorkspacePkg) continue;
    const match = line.match(/^version\s*=\s*"([^"]+)"/);
    if (match) return match[1];
  }
  return null;
}

const version = readWorkspaceVersion(readFileSync("Cargo.toml", "utf8"));
if (!version || !/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version)) {
  throw new Error(`Cargo.toml [workspace.package].version is not a release version: ${String(version)}`);
}

// The browser cannot run TypeScript. Emit the site script next to the HTML
// before the pages upload. Source of truth is website/app.ts.
writeFileSync("website/app.js", stripTypeScriptTypes(readFileSync("website/app.ts", "utf8")));

const changelogHtml = renderChangelogHtml(parseChangelog(readFileSync("CHANGELOG.md", "utf8")));
const CHANGELOG_MARKER = "<!-- __CHANGELOG_ENTRIES__ -->";

const files = ["website/index.html", "website/guide.html", "website/changelog.html"];
for (const file of files) {
  let text = readFileSync(file, "utf8");
  if (!text.includes("__VERSION__")) throw new Error(`${file} has no __VERSION__ token`);
  text = text.replaceAll("__VERSION__", version);
  if (file === "website/changelog.html") {
    if (!text.includes(CHANGELOG_MARKER)) {
      throw new Error(`${file} has no ${CHANGELOG_MARKER} token`);
    }
    text = text.replace(CHANGELOG_MARKER, changelogHtml);
  }
  writeFileSync(file, text);
}
