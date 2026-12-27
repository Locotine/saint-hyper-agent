import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
import { createRequire } from "node:module";

function loadTypeScript(searchRoots) {
  const tried = new Set();
  const candidates = [];
  for (const r of searchRoots) {
    if (!r) continue;
    let cur = path.resolve(r);
    for (let i = 0; i < 8; i++) {
      if (!tried.has(cur)) {
        tried.add(cur);
        candidates.push(path.join(cur, "package.json"));
        candidates.push(path.join(cur, "apps", "web", "package.json"));
        candidates.push(path.join(cur, "node_modules", ".bun", "package.json"));
      }
      const parent = path.dirname(cur);
      if (parent === cur) break;
      cur = parent;
    }
  }
  for (const pkgPath of candidates) {
    try {
      const req = createRequire(pkgPath);
      const tsMod = req("typescript");
      const libPath = req.resolve("typescript/lib/lib.d.ts");
      return { ts: tsMod, libraryRoot: path.dirname(libPath) };
    } catch {
      // continue searching
    }
  }
  try {
    const req = createRequire(import.meta.url);
    const tsMod = req("typescript");
    const libPath = req.resolve("typescript/lib/lib.d.ts");
    return { ts: tsMod, libraryRoot: path.dirname(libPath) };
  } catch (err) {
    throw new Error(`TypeScript compiler is not available: ${err?.message ?? err}`);
  }
}

function isPathInside(root, target) {
  const rel = path.relative(path.resolve(root), path.resolve(target));
  return rel === "" || (!rel.startsWith("..") && !path.isAbsolute(rel));
}

const MAX_PROJECT_FILES = 10_000;
const MAX_RESULT_ITEMS = 2_000;

function createTypeScriptService(ts, libraryRoot, workspaceRoot) {
  const display = (parts) => ts.displayPartsToString(parts ? [...parts] : undefined);
  const root = ts.sys.realpath?.(workspaceRoot) ?? path.resolve(workspaceRoot);
  let documents = new Map();
  let nextRevision = 0;
  let projectDirectory = root;
  let lastConfigRefresh = 0;
  let projectVersion = 0;
  let files = [];
  let options = {};
  let configuredFiles = [];
  let configuredOptions = {};
  let configStamp = "";
  let inferredJavaScript = false;
  const inferredOptions = {
    allowJs: true,
    checkJs: true,
    target: ts.ScriptTarget.ESNext,
    module: ts.ModuleKind.ESNext,
    moduleResolution: ts.ModuleResolutionKind.Bundler,
    jsx: ts.JsxEmit.ReactJSX,
    allowImportingTsExtensions: true,
    noEmit: true,
    plugins: [],
  };

  const allowedLibraries = new Set();
  const allowed = (file) => {
    const absolute = path.resolve(file);
    if (allowedLibraries.has(absolute)) return true;
    if (!isPathInside(root, absolute) && !isPathInside(libraryRoot, absolute)) return false;
    try {
      const real = ts.sys.realpath?.(absolute) ?? absolute;
      const library = isPathInside(libraryRoot, real);
      if (library) allowedLibraries.add(absolute);
      return library || isPathInside(root, real);
    } catch {
      return false;
    }
  };
  const resolve = (relative) => {
    if (path.isAbsolute(relative) || relative.includes("\0")) {
      throw new Error("Expected a workspace-relative path.");
    }
    const file = path.resolve(root, relative);
    if (!isPathInside(root, file) || !allowed(file)) {
      throw new Error("Language request escaped its workspace.");
    }
    return file;
  };
  const readFile = (file) => {
    if (!allowed(file)) return undefined;
    const contents = documents.get(path.resolve(file))?.contents ?? ts.sys.readFile(file);
    return contents !== undefined && contents.length <= 2_000_000 ? contents : undefined;
  };
  const fileExists = (file) =>
    allowed(file) && (documents.has(path.resolve(file)) || ts.sys.fileExists(file));
  const readDirectory = (dir, extensions, excludes, includes, depth) =>
    allowed(dir)
      ? ts.sys
          .readDirectory(dir, extensions, excludes, includes, depth)
          .filter(allowed)
          .slice(0, MAX_PROJECT_FILES + 1)
      : [];

  const parseConfig = (configFile, stamp) => {
    const baseDirectory = configFile ? path.dirname(configFile) : root;
    const config = configFile ? ts.readConfigFile(configFile, readFile) : undefined;
    if (config?.error) {
      throw new Error(ts.flattenDiagnosticMessageText(config.error.messageText, "\n"));
    }
    const parsed = ts.parseJsonConfigFileContent(
      config?.config ?? {
        compilerOptions: {
          allowJs: true,
          checkJs: true,
          target: "ESNext",
          module: "ESNext",
          moduleResolution: "Bundler",
          jsx: "react-jsx",
          allowImportingTsExtensions: true,
        },
        exclude: ["node_modules", ".git", "dist", "build"],
      },
      { ...ts.sys, readFile, fileExists, readDirectory },
      baseDirectory,
      { noEmit: true },
      configFile,
    );
    if (parsed.fileNames.length > MAX_PROJECT_FILES) {
      throw new Error("This project exceeds the language service's 10,000-file limit.");
    }
    configuredFiles = parsed.fileNames.filter(allowed);
    configuredOptions = { ...parsed.options, noEmit: true, plugins: [] };
    projectDirectory = baseDirectory;
    if (configStamp !== stamp) service.cleanupSemanticCache();
    configStamp = stamp;
    lastConfigRefresh = Date.now();
  };

  const refreshConfig = (requestedFile) => {
    let directory = path.dirname(requestedFile);
    let configFile;
    while (isPathInside(root, directory)) {
      configFile = [
        path.join(directory, "tsconfig.json"),
        path.join(directory, "jsconfig.json"),
      ].find(fileExists);
      if (configFile || directory === root) break;
      directory = path.dirname(directory);
    }
    const stamp = `${configFile ?? "inferred"}:${configFile ? ts.sys.getModifiedTime?.(configFile)?.getTime() : 0}`;
    if (stamp !== configStamp || Date.now() - lastConfigRefresh >= 2_000) {
      parseConfig(configFile, stamp);
    }
    inferredJavaScript = /\.[cm]?jsx?$/i.test(requestedFile) && !configuredOptions.allowJs;
    files = inferredJavaScript ? [] : configuredFiles;
    options = inferredJavaScript ? inferredOptions : configuredOptions;
  };

  const host = {
    getCompilationSettings: () => options,
    getScriptFileNames: () => [
      ...new Set([
        ...files,
        ...[...documents.keys()].filter((file) =>
          (inferredJavaScript ? /\.[cm]?jsx?$/i : /\.[cm]?[jt]sx?$/i).test(file),
        ),
      ]),
    ],
    getScriptVersion: (file) =>
      documents.has(path.resolve(file))
        ? `buffer:${documents.get(path.resolve(file)).revision}`
        : // TypeScript's own files stay as they are, and every request asks about all of them.
          isPathInside(libraryRoot, file)
          ? "library"
          : `disk:${allowed(file) ? ts.sys.getModifiedTime?.(file)?.getTime() : 0}`,
    getScriptSnapshot: (file) => {
      const text = readFile(file);
      return text === undefined ? undefined : ts.ScriptSnapshot.fromString(text);
    },
    getCurrentDirectory: () => projectDirectory,
    getDefaultLibFileName: (compilerOptions) => ts.getDefaultLibFilePath(compilerOptions),
    getProjectVersion: () => String(projectVersion),
    useCaseSensitiveFileNames: () => ts.sys.useCaseSensitiveFileNames,
    readFile,
    fileExists,
    readDirectory,
    directoryExists: (dir) => allowed(dir) && ts.sys.directoryExists(dir),
    getDirectories: (dir) =>
      allowed(dir)
        ? ts.sys.getDirectories(dir).filter((name) => allowed(path.join(dir, name)))
        : [],
    realpath: (file) => (allowed(file) ? (ts.sys.realpath?.(file) ?? file) : file),
  };

  const service = ts.createLanguageService(host);
  const preferences = {
    includeCompletionsForModuleExports: false,
    includeCompletionsWithInsertText: true,
    includeInlayParameterNameHints: "all",
    includeInlayParameterNameHintsWhenArgumentMatchesName: false,
    includeInlayFunctionParameterTypeHints: true,
    includeInlayVariableTypeHints: true,
    includeInlayPropertyDeclarationTypeHints: true,
    includeInlayFunctionLikeReturnTypeHints: true,
    includeInlayEnumMemberValueHints: true,
  };

  const location = (file, span) => {
    if (!isPathInside(root, file) || !allowed(file)) return undefined;
    const source = service.getProgram()?.getSourceFile(file);
    if (!source) return undefined;
    const start = source.getLineAndCharacterOfPosition(span.start);
    const end = source.getLineAndCharacterOfPosition(span.start + span.length);
    return {
      relativePath: path.relative(root, file).split(path.sep).join("/"),
      start: span.start,
      length: span.length,
      line: start.line,
      character: start.character,
      endLine: end.line,
      endCharacter: end.character,
    };
  };

  const fileEdits = (changes) => {
    if (changes.length > 200) throw new Error("Refactoring affects more than 200 files.");
    let total = 0;
    return changes.map((change) => {
      if (
        change.isNewFile ||
        !isPathInside(root, change.fileName) ||
        !allowed(change.fileName) ||
        path
          .relative(root, change.fileName)
          .split(path.sep)
          .some((part) => part === ".git" || part === "node_modules")
      ) {
        throw new Error("Edit escapes workspace or creates a file.");
      }
      const expectedContents = readFile(change.fileName);
      if (expectedContents === undefined) throw new Error("Cannot load source for edit.");
      total +=
        expectedContents.length +
        change.textChanges.reduce((sum, edit) => sum + edit.newText.length, 0);
      if (total > 8_000_000 || change.textChanges.length > 10_000) {
        throw new Error("Refactoring exceeds safe edit transaction size.");
      }
      return {
        relativePath: path.relative(root, change.fileName).split(path.sep).join("/"),
        expectedContents,
        edits: change.textChanges.map(({ span, newText }) => ({
          start: span.start,
          length: span.length,
          newText,
        })),
      };
    });
  };

  const diagnostics = (file) =>
    [
      ...service.getSyntacticDiagnostics(file),
      ...service.getSemanticDiagnostics(file),
      ...service.getSuggestionDiagnostics(file),
    ].slice(0, MAX_RESULT_ITEMS);

  const mapDiagnostic = (item) => ({
    start: item.start ?? 0,
    length: item.length ?? 0,
    severity:
      item.category === ts.DiagnosticCategory.Error
        ? "error"
        : item.category === ts.DiagnosticCategory.Warning
          ? "warning"
          : item.category === ts.DiagnosticCategory.Suggestion
            ? "hint"
            : "info",
    message: ts.flattenDiagnosticMessageText(item.messageText, "\n"),
    code: item.code,
    unnecessary: item.reportsUnnecessary === true,
    deprecated: item.reportsDeprecated === true,
  });

  return {
    request(input) {
      if (input.documents.reduce((sum, doc) => sum + doc.contents.length, 0) > 8_000_000) {
        throw new Error("Open document snapshots exceed 8 MB.");
      }
      documents = new Map(
        input.documents.map((doc) => {
          const absolute = resolve(doc.relativePath);
          const previous = documents.get(absolute);
          return [
            absolute,
            {
              contents: doc.contents,
              version: doc.version,
              revision: previous?.contents === doc.contents ? previous.revision : ++nextRevision,
            },
          ];
        }),
      );
      const file = resolve(input.relativePath);
      const doc = documents.get(file);
      if (!doc) throw new Error("A current document snapshot is required.");
      if (input.offset > doc.contents.length || input.offset + input.length > doc.contents.length) {
        throw new Error("Invalid document range.");
      }
      projectVersion++;
      refreshConfig(file);
      const base = { version: doc.version };
      const formatting = {
        indentSize: input.tabSize || 2,
        tabSize: input.tabSize || 2,
        convertTabsToSpaces: input.insertSpaces ?? true,
        newLineCharacter: "\n",
        semicolons: ts.SemicolonPreference.Ignore,
      };
      const span = { start: input.offset, length: input.length };

      switch (input.operation) {
        case "completion": {
          const result = service.getCompletionsAtPosition(file, input.offset, preferences);
          const word = /[$\p{ID_Continue}]*$/u.exec(doc.contents.slice(0, input.offset))?.[0] ?? "";
          return {
            ...base,
            completions: (result?.entries ?? []).slice(0, MAX_RESULT_ITEMS).map((entry) => ({
              label: entry.name,
              kind: entry.kind,
              sortText: entry.sortText,
              insertText: entry.insertText ?? entry.name,
              replacement: entry.replacementSpan ??
                result?.optionalReplacementSpan ?? {
                  start: input.offset - word.length,
                  length: word.length,
                },
              ...(entry.source ? { source: entry.source } : {}),
            })),
          };
        }
        case "completionResolve": {
          if (!input.query) return base;
          const result = service.getCompletionEntryDetails(
            file,
            input.offset,
            input.query,
            formatting,
            input.completionSource,
            preferences,
            undefined,
          );
          return result
            ? {
                ...base,
                text: `${display(result.displayParts)}\n\n${display(result.documentation)}`,
              }
            : base;
        }
        case "hover": {
          const result = service.getQuickInfoAtPosition(file, input.offset);
          return result
            ? {
                ...base,
                text: `${display(result.displayParts)}\n\n${display(result.documentation)}`,
                span: result.textSpan,
              }
            : base;
        }
        case "signature": {
          const result = service.getSignatureHelpItems(file, input.offset, undefined);
          return result
            ? {
                ...base,
                activeSignature: result.selectedItemIndex,
                activeParameter: result.argumentIndex,
                signatures: result.items.map((item) => ({
                  label:
                    display(item.prefixDisplayParts) +
                    item.parameters
                      .map((p) => display(p.displayParts))
                      .join(display(item.separatorDisplayParts)) +
                    display(item.suffixDisplayParts),
                  documentation: display(item.documentation),
                  parameters: item.parameters.map((p) => ({
                    label: display(p.displayParts),
                    documentation: display(p.documentation),
                  })),
                })),
              }
            : base;
        }
        case "definition":
        case "typeDefinition":
        case "references": {
          const entries =
            input.operation === "typeDefinition"
              ? service.getTypeDefinitionAtPosition(file, input.offset)
              : input.operation === "references"
                ? service.getReferencesAtPosition(file, input.offset)
                : service.getDefinitionAtPosition(file, input.offset);
          return {
            ...base,
            locations: (entries ?? []).slice(0, MAX_RESULT_ITEMS).flatMap((entry) => {
              const value = location(entry.fileName, entry.textSpan);
              return value ? [value] : [];
            }),
          };
        }
        case "rename": {
          const info = service.getRenameInfo(file, input.offset, {
            allowRenameOfImportPath: false,
          });
          if (!info.canRename) throw new Error(info.localizedErrorMessage);
          if (!input.newName || !/^[$\p{ID_Start}][$\p{ID_Continue}]*$/u.test(input.newName)) {
            throw new Error("Enter a valid identifier.");
          }
          const changes = new Map();
          for (const item of service.findRenameLocations(file, input.offset, false, false, true) ??
            []) {
            const edits = changes.get(item.fileName) ?? [];
            edits.push({
              span: item.textSpan,
              newText: (item.prefixText ?? "") + input.newName + (item.suffixText ?? ""),
            });
            changes.set(item.fileName, edits);
          }
          const renamedFiles = fileEdits(
            [...changes].map(([fileName, textChanges]) => ({ fileName, textChanges })),
          );
          return { ...base, edits: renamedFiles };
        }
        case "documentSymbols": {
          const symbols = [];
          const visit = (item, container) => {
            const loc = location(file, item.nameSpan ?? item.spans[0]);
            const extent = location(file, item.spans[0]);
            if (loc) {
              symbols.push({
                name: item.text,
                kind: item.kind,
                containerName: container,
                location: loc,
                ...(extent ? { extent } : {}),
              });
            }
            item.childItems?.forEach((child) => visit(child, item.text));
          };
          service.getNavigationTree(file).childItems?.forEach((child) => visit(child, ""));
          return { ...base, symbols: symbols.slice(0, MAX_RESULT_ITEMS) };
        }
        case "workspaceSymbols":
          return {
            ...base,
            symbols: service
              .getNavigateToItems(input.query ?? "", MAX_RESULT_ITEMS)
              .flatMap((item) => {
                const loc = location(item.fileName, item.textSpan);
                return loc
                  ? [
                      {
                        name: item.name,
                        kind: item.kind,
                        containerName: item.containerName ?? "",
                        location: loc,
                      },
                    ]
                  : [];
              }),
          };
        case "diagnostics":
          return { ...base, diagnostics: diagnostics(file).map(mapDiagnostic) };
        case "codeActions": {
          const codes = diagnostics(file)
            .filter(
              (item) =>
                (item.start ?? 0) <= span.start + span.length &&
                (item.start ?? 0) + (item.length ?? 0) >= span.start,
            )
            .map((item) => item.code);
          const actions = [];
          for (const fix of service.getCodeFixesAtPosition(
            file,
            span.start,
            span.start + span.length,
            codes,
            formatting,
            preferences,
          )) {
            if (fix.commands?.length) continue;
            try {
              actions.push({
                title: fix.description,
                kind: "quickfix",
                edits: fileEdits(fix.changes),
              });
            } catch {
              // skip unsafe fixes
            }
          }
          for (const refactor of service.getApplicableRefactors(
            file,
            { pos: span.start, end: span.start + span.length },
            preferences,
          )) {
            for (const action of refactor.actions) {
              if (action.notApplicableReason) continue;
              try {
                const result = service.getEditsForRefactor(
                  file,
                  formatting,
                  { pos: span.start, end: span.start + span.length },
                  refactor.name,
                  action.name,
                  preferences,
                );
                if (result && !result.commands?.length) {
                  actions.push({
                    title: action.description,
                    kind: "refactor",
                    edits: fileEdits(result.edits),
                  });
                }
              } catch {
                // skip
              }
            }
          }
          return { ...base, actions };
        }
        case "format":
          return {
            ...base,
            edits: fileEdits([
              {
                fileName: file,
                textChanges: input.length
                  ? service.getFormattingEditsForRange(
                      file,
                      span.start,
                      span.start + span.length,
                      formatting,
                    )
                  : service.getFormattingEditsForDocument(file, formatting),
              },
            ]),
          };
        case "organizeImports":
          return {
            ...base,
            edits: fileEdits(
              service.organizeImports({ type: "file", fileName: file }, formatting, preferences),
            ),
          };
        case "inlayHints":
          return {
            ...base,
            hints: service
              .provideInlayHints(
                file,
                span.length ? span : { start: 0, length: doc.contents.length },
                preferences,
              )
              .slice(0, MAX_RESULT_ITEMS)
              .map((hint) => ({
                offset: hint.position,
                text: hint.text,
                kind: hint.kind === ts.InlayHintKind.Parameter ? "parameter" : "type",
                whitespaceBefore: hint.whitespaceBefore ?? false,
                whitespaceAfter: hint.whitespaceAfter ?? false,
              })),
          };
        case "folding":
          return {
            ...base,
            folding: service
              .getOutliningSpans(file)
              .slice(0, MAX_RESULT_ITEMS)
              .map((item) => item.textSpan),
          };
        default:
          return base;
      }
    },
  };
}

const services = new Map();
let syntaxTypeScript = null;

// TypeScript `checkSyntaxTsFallback` (fastTools/outline.ts): parse diagnostics only, no
// project, for the fast file tools' post-write syntax check.
function checkSyntax(input) {
  syntaxTypeScript ??= loadTypeScript([
    input.cwd,
    process.env.SAINT_EDITOR_SEARCH_ROOT,
    process.env.SAINT_EDITOR_MANIFEST_DIR,
    process.cwd(),
  ]).ts;
  const ts = syntaxTypeScript;
  const kind =
    input.language === "tsx"
      ? ts.ScriptKind.TSX
      : input.language === "javascript"
        ? ts.ScriptKind.JS
        : input.language === "jsx"
          ? ts.ScriptKind.JSX
          : ts.ScriptKind.TS;
  const text = input.text;
  const sourceFile = ts.createSourceFile(input.path, text, ts.ScriptTarget.Latest, true, kind);
  const errors = (sourceFile.parseDiagnostics ?? []).slice(0, 20).map((diag) => {
    const startOffset = diag.start ?? 0;
    const endOffset = startOffset + (diag.length ?? 0);
    const start = sourceFile.getLineAndCharacterOfPosition(startOffset);
    const end = sourceFile.getLineAndCharacterOfPosition(Math.min(text.length, endOffset));
    return {
      line: start.line + 1,
      column: start.character + 1,
      endLine: end.line + 1,
      endColumn: end.character + 1,
      message: ts.flattenDiagnosticMessageText(diag.messageText, " "),
    };
  });
  return { checked: true, language: input.language, ok: errors.length === 0, errors };
}

const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });

rl.on("line", (line) => {
  if (!line.trim()) return;
  let req;
  try {
    req = JSON.parse(line);
  } catch (err) {
    process.stdout.write(`${JSON.stringify({ id: 0, error: String(err) })}\n`);
    return;
  }
  try {
    const input = req.payload;
    if (input.operation === "syntax") {
      process.stdout.write(`${JSON.stringify({ id: req.id, result: checkSyntax(input) })}\n`);
      return;
    }
    const key = path.resolve(input.cwd);
    let svc = services.get(key);
    if (!svc) {
      const { ts, libraryRoot } = loadTypeScript([
        input.cwd,
        process.env.SAINT_EDITOR_SEARCH_ROOT,
        process.env.SAINT_EDITOR_MANIFEST_DIR,
        process.cwd(),
      ]);
      svc = createTypeScriptService(ts, libraryRoot, input.cwd);
      services.set(key, svc);
    }
    const result = svc.request(input);
    process.stdout.write(`${JSON.stringify({ id: req.id, result })}\n`);
  } catch (err) {
    process.stdout.write(
      `${JSON.stringify({ id: req.id, error: err instanceof Error ? err.message : String(err) })}\n`,
    );
  }
});
