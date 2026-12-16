#!/usr/bin/env bun
/**
 * Extracts a version section from CHANGELOG.md and formats it to match
 * Saint Hyper Agent's GitHub Release notes style (icon-decorated headings +
 * Full Changelog comparison link).
 *
 * Usage:
 *   bun run scripts/extract-release-notes.ts <version> [previous-tag]
 */

import { readFileSync } from "node:fs";
import { resolve } from "node:path";

const REPO = process.env.GITHUB_REPOSITORY ?? "Locotine/saint-hyper-agent";

const HEADING_ICONS: ReadonlyArray<readonly [RegExp, string]> = [
  [/^Added$/i, "✨ Added"],
  [/^Improved$/i, "🚀 Improved"],
  [/^Fixed$/i, "🐛 Fixed"],
  [/^Security$/i, "🔒 Security"],
  [/^Performance$/i, "⚡ Performance"],
  [/^Changed$/i, "🔄 Changed"],
  [/^Removed$/i, "🗑️ Removed"],
  [/^Known limitations$/i, "⚠️ Known limitations"],
  [/^Upgrading\b/i, "⬆️ "],
];

function decorateHeadings(markdown: string): string {
  return markdown.replace(/^###\s+(.+)$/gm, (_full, rawTitle: string) => {
    const title = rawTitle.trim();
    // Preserve headings that already start with a non-ASCII icon.
    if (title.length > 0 && title.charCodeAt(0) >= 128) {
      return `### ${title}`;
    }
    for (const [pattern, replacement] of HEADING_ICONS) {
      if (pattern.test(title)) {
        return replacement.endsWith(" ") ? `### ${replacement}${title}` : `### ${replacement}`;
      }
    }
    return `### ${title}`;
  });
}

function extractSection(
  changelog: string,
  version: string,
): {
  readonly body: string;
  readonly previousVersion: string | null;
} | null {
  const sections = changelog.split(/(?=^## )/m);
  const parsed: Array<{ readonly version: string; readonly body: string }> = [];
  for (const part of sections) {
    const match = part.match(/^##\s+([^\s]+)(?:[^\n]*)\n([\s\S]*)$/);
    if (!match) continue;
    parsed.push({
      version: match[1]!.replace(/^v/, ""),
      body: match[2]!.trim(),
    });
  }
  const normalized = version.replace(/^v/, "");
  const index = parsed.findIndex((entry) => entry.version === normalized);
  if (index === -1) return null;
  return {
    body: parsed[index]!.body,
    previousVersion: parsed[index + 1]?.version ?? null,
  };
}

const rawVersion = process.argv[2]?.trim();
if (!rawVersion) {
  console.error("Usage: bun run scripts/extract-release-notes.ts <version> [previous-tag]");
  process.exit(1);
}

const version = rawVersion.replace(/^v/, "");
const explicitPrevTag = process.argv[3]?.trim() || null;
const changelogPath = resolve(process.cwd(), "CHANGELOG.md");
const changelog = readFileSync(changelogPath, "utf8");
const section = extractSection(changelog, version);

if (!section) {
  console.error(`Version ${version} not found in CHANGELOG.md`);
  process.exit(2);
}

const prevTag = explicitPrevTag ?? (section.previousVersion ? `v${section.previousVersion}` : null);
const decoratedBody = decorateHeadings(section.body);
const fullChangelogLine = prevTag
  ? `🔗 **Full Changelog**: https://github.com/${REPO}/compare/${prevTag}...v${version}`
  : `🔗 **Full Changelog**: https://github.com/${REPO}/commits/v${version}`;

process.stdout.write(`${decoratedBody}\n\n${fullChangelogLine}\n`);
