// FILE: production-assets.ts
// Purpose: Prune unreferenced production icons while retaining both visual variants,
//          and generate the in-memory SVG manifest so CentralIcon renders synchronous
//          `data:image/svg+xml` masks without per-icon WebView2 / network fetches.
// Layer: Web build helper (not imported by the client)

import fs from "node:fs/promises";
import path from "node:path";

const SOURCE_EXTENSIONS = new Set([".ts", ".tsx", ".js", ".jsx", ".mts", ".cts"]);
export const CENTRAL_ICON_DIRECTORIES = ["central-icons-reversed", "central-icons-fill"] as const;

const STANDARD_SVG_OPEN =
  '<svg width="24px" height="24px" viewBox="0 0 24 24" fill="none" xmlns="http://www.w3.org/2000/svg">';
const STANDARD_SVG_CLOSE = "</svg>";

export async function listFiles(root: string): Promise<string[]> {
  const entries = await fs
    .readdir(root, { withFileTypes: true })
    .catch((error: NodeJS.ErrnoException) => {
      if (error.code === "ENOENT") return [];
      throw error;
    });
  const files: string[] = [];
  for (const entry of entries) {
    const name = path.join(root, entry.name);
    if (entry.isDirectory()) files.push(...(await listFiles(name)));
    else if (entry.isFile()) files.push(name);
  }
  return files;
}

export async function collectRequiredCentralIconNames(
  sourceRoots: readonly string[],
  ignoredFiles: ReadonlySet<string> = new Set(),
): Promise<Set<string>> {
  // Include shared contracts: persisted choices (for example Space icons) are
  // dynamic at render time, but their allowed names are literals in the schema.
  const required = new Set<string>();
  const literal = /["'`]([a-z0-9][a-z0-9-]*)(?:\.svg)?["'`]/g;
  for (const root of sourceRoots) {
    for (const file of await listFiles(root)) {
      const normalizedFile = path.resolve(file);
      if (ignoredFiles.has(normalizedFile)) continue;
      if (!SOURCE_EXTENSIONS.has(path.extname(file))) continue;
      for (const match of (await fs.readFile(file, "utf8")).matchAll(literal)) {
        if (match[1]) required.add(match[1]);
      }
    }
  }
  return required;
}

function compactSvgPayload(rawSvg: string): string {
  const collapsed = rawSvg
    .replace(/\r?\n/g, " ")
    .replace(/\s{2,}/g, " ")
    .trim();
  if (collapsed.startsWith(STANDARD_SVG_OPEN) && collapsed.endsWith(STANDARD_SVG_CLOSE)) {
    return collapsed.slice(STANDARD_SVG_OPEN.length, collapsed.length - STANDARD_SVG_CLOSE.length);
  }
  return collapsed;
}

export async function generateCentralIconsManifestModule(input: {
  readonly publicDirectory: string;
  readonly manifestPath: string;
  readonly sourceRoots: readonly string[];
}): Promise<{
  readonly reversedCount: number;
  readonly fillCount: number;
  readonly updated: boolean;
}> {
  const resolvedManifest = path.resolve(input.manifestPath);
  const required = await collectRequiredCentralIconNames(
    input.sourceRoots,
    new Set([resolvedManifest]),
  );

  const variantEntries: Record<"reversed" | "fill", Array<readonly [string, string]>> = {
    reversed: [],
    fill: [],
  };

  for (const [variant, directory] of [
    ["reversed", "central-icons-reversed"],
    ["fill", "central-icons-fill"],
  ] as const) {
    const publicFiles = await listFiles(path.join(input.publicDirectory, directory));
    const svgFiles = publicFiles
      .filter((file) => file.endsWith(".svg"))
      .sort((left, right) =>
        path.basename(left, ".svg").localeCompare(path.basename(right, ".svg")),
      );
    for (const file of svgFiles) {
      const name = path.basename(file, ".svg");
      if (required.size > 0 && !required.has(name)) continue;
      const raw = await fs.readFile(file, "utf8");
      variantEntries[variant].push([name, compactSvgPayload(raw)]);
    }
  }

  const formatMap = (pairs: ReadonlyArray<readonly [string, string]>): string =>
    pairs.map(([key, val]) => `    ${JSON.stringify(key)}: ${JSON.stringify(val)},`).join("\n");

  const nextSource = [
    "// FILE: centralIconsManifest.generated.ts",
    "// Purpose: Auto-generated in-memory Central SVG payloads so CSS masks paint synchronously",
    "//          via data: URIs without per-icon HTTP / WebView2 WebResourceRequested fetches.",
    "// Layer: Web UI generated asset manifest (maintained by scripts/production-assets.ts)",
    "",
    "export const CENTRAL_ICON_STANDARD_SVG_OPEN =",
    `  ${JSON.stringify(STANDARD_SVG_OPEN)};`,
    'export const CENTRAL_ICON_STANDARD_SVG_CLOSE = "</svg>";',
    "",
    "export const CENTRAL_ICON_SVG_PAYLOADS: Readonly<{",
    "  reversed: Readonly<Record<string, string>>;",
    "  fill: Readonly<Record<string, string>>;",
    "}> = {",
    "  reversed: {",
    formatMap(variantEntries.reversed),
    "  },",
    "  fill: {",
    formatMap(variantEntries.fill),
    "  },",
    "};",
    "",
  ].join("\n");

  const existing = await fs.readFile(resolvedManifest, "utf8").catch(() => null);
  const updated = existing !== nextSource;
  if (updated) {
    await fs.writeFile(resolvedManifest, nextSource, "utf8");
  }
  return {
    reversedCount: variantEntries.reversed.length,
    fillCount: variantEntries.fill.length,
    updated,
  };
}

export async function pruneProductionIcons(
  publicDirectory: string,
  outputDirectory: string,
  sourceRoots: readonly string[],
  ignoredFiles: ReadonlySet<string> = new Set(),
): Promise<void> {
  const required = await collectRequiredCentralIconNames(sourceRoots, ignoredFiles);
  for (const directory of CENTRAL_ICON_DIRECTORIES) {
    const publicFiles = await listFiles(path.join(publicDirectory, directory));
    const available = publicFiles
      .filter((file) => file.endsWith(".svg"))
      .map((file) => path.basename(file, ".svg"));
    const retained = new Set(available.filter((name) => required.has(name)));
    // Fail conservatively when the source scan cannot identify this set.
    if (retained.size === 0) continue;
    let removed = 0;
    for (const name of available) {
      if (retained.has(name)) continue;
      await Promise.all(
        [".svg", ".svg.gz", ".svg.br"].map((suffix) =>
          fs.rm(path.join(outputDirectory, directory, `${name}${suffix}`), { force: true }),
        ),
      );
      removed += 1;
    }
    console.info(
      `[central-icons] ${directory}: retained ${retained.size}/${available.length}, pruned ${removed}.`,
    );
  }
}
