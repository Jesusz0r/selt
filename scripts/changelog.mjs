/**
 * Canonical parser, release-note extractor, and HTML renderer for CHANGELOG.md.
 *
 * Shared by:
 *   - scripts/stamp-website.ts (renders website/changelog.html during GitHub Pages deploy)
 *   - .github/workflows/release.yml (extracts a tag's release notes for GitHub Releases)
 *
 * Zero dependencies; standard ESM compatible with Node 18+.
 */
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const REPO_URL = "https://github.com/Jesusz0r/selt";

/**
 * Normalize a version tag for matching (e.g. "v0.3.36" and "0.3.36" both map to "0.3.36").
 */
export function normalizeVersion(tag) {
  return String(tag || "").trim().replace(/^v/i, "");
}

/**
 * Parse Keep a Changelog markdown into structured release entries.
 *
 * Expects headings of the form:
 *   ## [Unreleased]
 *   ## [v0.3.36] - 2026-12-26
 *   ## [0.3.36] - 2026-12-26
 */
export function parseChangelog(markdown) {
  const lines = markdown.split(/\r?\n/);
  const releases = [];
  let current = null;
  let currentSection = null;
  let rawLines = [];

  function flushRelease() {
    if (!current) return;
    current.rawBody = rawLines.join("\n").trim();
    releases.push(current);
    current = null;
    currentSection = null;
    rawLines = [];
  }

  for (const line of lines) {
    const releaseMatch = line.match(/^##\s+\[([^\]]+)\](?:\s*-\s*(\d{4}-\d{2}-\d{2}))?\s*$/);
    if (releaseMatch) {
      flushRelease();
      const label = releaseMatch[1].trim();
      const isUnreleased = label.toLowerCase() === "unreleased";
      const version = isUnreleased
        ? "Unreleased"
        : label.startsWith("v")
          ? label
          : `v${label}`;
      current = {
        version,
        isUnreleased,
        date: releaseMatch[2] || null,
        rawBody: "",
        sections: [],
      };
      continue;
    }

    if (!current) continue;

    // Stop before footer reference links like `[v0.3.36]: https://...`
    if (/^\[[^\]]+\]:\s+https?:\/\//.test(line)) {
      flushRelease();
      continue;
    }

    rawLines.push(line);

    const sectionMatch = line.match(/^###\s+(.+?)\s*$/);
    if (sectionMatch) {
      currentSection = { heading: sectionMatch[1], items: [] };
      current.sections.push(currentSection);
      continue;
    }

    const itemMatch = line.match(/^\s*-\s+(.+?)\s*$/);
    if (itemMatch) {
      if (!currentSection) {
        currentSection = { heading: "Changes", items: [] };
        current.sections.push(currentSection);
      }
      currentSection.items.push(itemMatch[1]);
      continue;
    }

    // Continuation line for the previous bullet item.
    if (currentSection && currentSection.items.length > 0 && /^\s+\S/.test(line)) {
      const idx = currentSection.items.length - 1;
      currentSection.items[idx] += ` ${line.trim()}`;
    }
  }

  flushRelease();
  return releases;
}

/**
 * Extract the raw markdown body for a specific tag (e.g. "v0.3.36" or "0.3.36").
 * Returns null if the tag is not present or has an empty body.
 */
export function extractReleaseNotes(markdown, tag) {
  const target = normalizeVersion(tag);
  if (!target) return null;
  const releases = parseChangelog(markdown);
  const found = releases.find(
    (entry) => !entry.isUnreleased && normalizeVersion(entry.version) === target
  );
  if (!found || !found.rawBody) return null;
  return found.rawBody;
}

function escapeHtml(text) {
  return String(text)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

/**
 * Convert safe inline Markdown (`code`, **bold**, [label](https://...)) into HTML.
 * Supports bold spans containing inline code (e.g. `**Per-file ranges in `read_files`**`).
 */
function renderInlineMarkdown(text) {
  const codeSpans = [];
  const withPlaceholders = String(text)
    .replaceAll("\u0000", "")
    .replace(/`([^`]+)`/g, (_match, code) => {
      const idx = codeSpans.push(`<code>${escapeHtml(code)}</code>`) - 1;
      return `\u0000CODE${idx}\u0000`;
    });

  let html = escapeHtml(withPlaceholders);
  html = html.replace(
    /\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g,
    '<a class="link" href="$2" target="_blank" rel="noopener">$1</a>'
  );
  html = html.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  return html.replace(/\u0000CODE(\d+)\u0000/g, (_match, idx) => codeSpans[Number(idx)] ?? "");
}

function categoryKind(heading) {
  const normalized = heading.trim().toLowerCase();
  if (normalized === "added") return "added";
  if (normalized === "improved" || normalized === "changed") return "improved";
  if (normalized === "fixed") return "fixed";
  if (normalized === "removed" || normalized === "security") return "removed";
  return "other";
}

/**
 * Render released CHANGELOG entries into semantic HTML for website/changelog.html.
 * Unreleased entries are intentionally omitted from the published site.
 */
export function renderChangelogHtml(releases) {
  const published = releases.filter((entry) => !entry.isUnreleased && entry.sections.length > 0);
  if (published.length === 0) {
    return `<p class="changelog-empty">No published releases yet. See <a class="link" href="${REPO_URL}/releases" target="_blank" rel="noopener">GitHub Releases</a>.</p>`;
  }

  return published
    .map((entry, idx) => {
      const id = escapeHtml(entry.version);
      const tagUrl = `${REPO_URL}/releases/tag/${encodeURIComponent(entry.version)}`;
      const latestPill = idx === 0 ? '<span class="changelog-latest">Latest</span>' : "";
      const dateHtml = entry.date
        ? `<time class="changelog-date" datetime="${escapeHtml(entry.date)}">${escapeHtml(entry.date)}</time>`
        : "";

      const groupsHtml = entry.sections
        .filter((section) => section.items.length > 0)
        .map((section) => {
          const kind = categoryKind(section.heading);
          const itemsHtml = section.items
            .map((item) => `              <li>${renderInlineMarkdown(item)}</li>`)
            .join("\n");
          return [
            `          <div class="changelog-group">`,
            `            <span class="changelog-badge changelog-badge--${kind}">${escapeHtml(section.heading)}</span>`,
            `            <ul>`,
            itemsHtml,
            `            </ul>`,
            `          </div>`,
          ].join("\n");
        })
        .join("\n");

      return [
        `      <article class="changelog-entry" id="${id}">`,
        `        <div class="changelog-meta">`,
        `          <div class="changelog-meta-top">`,
        `            <a class="changelog-ver" href="#${id}">${id}</a>`,
        latestPill ? `            ${latestPill}` : null,
        `          </div>`,
        dateHtml ? `          ${dateHtml}` : null,
        `          <a class="changelog-gh" href="${tagUrl}" target="_blank" rel="noopener">GitHub Release ↗</a>`,
        `        </div>`,
        `        <div class="changelog-body">`,
        groupsHtml,
        `        </div>`,
        `      </article>`,
      ]
        .filter(Boolean)
        .join("\n");
    })
    .join("\n\n");
}

function runCli() {
  const [, , cmd, arg1, arg2] = process.argv;
  if (cmd === "extract") {
    if (!arg1) {
      console.error("Usage: node scripts/changelog.mjs extract <tag> [CHANGELOG.md]");
      process.exit(2);
    }
    const changelogPath = arg2 || "CHANGELOG.md";
    const markdown = readFileSync(changelogPath, "utf8");
    const notes = extractReleaseNotes(markdown, arg1);
    if (!notes) {
      process.exit(1);
    }
    process.stdout.write(`${notes}\n`);
    return;
  }

  console.error("Unknown command. Supported: extract <tag> [CHANGELOG.md]");
  process.exit(2);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  runCli();
}
