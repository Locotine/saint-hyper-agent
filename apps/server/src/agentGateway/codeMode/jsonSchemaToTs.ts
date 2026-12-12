// FILE: jsonSchemaToTs.ts
// Purpose: Deterministic JSON Schema -> compact TypeScript declaration printer
//          for Saint Code Mode (`saint_api_search`). Produces token-efficient
//          TypeScript signatures (5-8x smaller than raw MCP JSON Schemas).
// Layer: Agent gateway Code Mode

export interface RenderTsOptions {
  /** Property names omitted from top-level object inputs (e.g. `toolSummary`). */
  readonly omitTopLevelProperties?: ReadonlySet<string>;
  /** Maximum schema nesting depth before falling back to `unknown`. */
  readonly maxDepth?: number;
  /** Include property descriptions as inline JSDoc comments (`detail: "full"`). */
  readonly includePropertyDocs?: boolean;
}

const VALID_TS_IDENTIFIER = /^[A-Za-z_$][A-Za-z0-9_$]*$/;

function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

function formatPropertyKey(key: string): string {
  return VALID_TS_IDENTIFIER.test(key) ? key : JSON.stringify(key);
}

function sanitizeSingleLineDoc(text: string, maxChars = 160): string {
  const collapsed = text.replace(/\s+/g, " ").trim().replaceAll("*/", "* /");
  return collapsed.length <= maxChars ? collapsed : `${collapsed.slice(0, maxChars - 1)}…`;
}

function primitiveType(typeName: string): string {
  switch (typeName) {
    case "string":
      return "string";
    case "number":
    case "integer":
      return "number";
    case "boolean":
      return "boolean";
    case "null":
      return "null";
    default:
      return "unknown";
  }
}

export function jsonSchemaToTsType(
  schema: unknown,
  options: RenderTsOptions = {},
  depth = 0,
): string {
  const maxDepth = options.maxDepth ?? 5;
  if (!isRecord(schema) || depth > maxDepth) {
    return "unknown";
  }

  if ("const" in schema) {
    return JSON.stringify(schema.const);
  }

  if (Array.isArray(schema.enum) && schema.enum.length > 0) {
    const members = schema.enum.slice(0, 24).map((item) => JSON.stringify(item));
    return schema.enum.length > 24 ? `${members.join(" | ")} | string` : members.join(" | ");
  }

  for (const unionKey of ["anyOf", "oneOf"] as const) {
    const variants = schema[unionKey];
    if (Array.isArray(variants) && variants.length > 0) {
      const rendered = [...new Set(variants.map((v) => jsonSchemaToTsType(v, options, depth + 1)))];
      return rendered.length === 1 ? rendered[0]! : `(${rendered.join(" | ")})`;
    }
  }

  if (Array.isArray(schema.allOf) && schema.allOf.length > 0) {
    const rendered = [
      ...new Set(schema.allOf.map((v) => jsonSchemaToTsType(v, options, depth + 1))),
    ];
    return rendered.length === 1 ? rendered[0]! : rendered.join(" & ");
  }

  const rawType = schema.type;
  if (Array.isArray(rawType) && rawType.length > 0) {
    const types = rawType
      .filter((entry): entry is string => typeof entry === "string")
      .map((entry) =>
        entry === "object" || entry === "array"
          ? jsonSchemaToTsType({ ...schema, type: entry }, options, depth)
          : primitiveType(entry),
      );
    return types.length > 0 ? [...new Set(types)].join(" | ") : "unknown";
  }

  if (rawType === "array" || ("items" in schema && rawType === undefined)) {
    const items = schema.items;
    if (Array.isArray(items)) {
      const tuple = items.map((item) => jsonSchemaToTsType(item, options, depth + 1));
      return `[${tuple.join(", ")}]`;
    }
    const itemType = items ? jsonSchemaToTsType(items, options, depth + 1) : "unknown";
    return /^[A-Za-z0-9_$]+$/.test(itemType) ? `${itemType}[]` : `Array<${itemType}>`;
  }

  if (rawType === "object" || isRecord(schema.properties) || "additionalProperties" in schema) {
    const properties = isRecord(schema.properties) ? schema.properties : {};
    const omit = depth === 0 ? options.omitTopLevelProperties : undefined;
    const keys = Object.keys(properties).filter((key) => !omit?.has(key));
    const requiredSet = new Set(
      Array.isArray(schema.required)
        ? schema.required.filter((entry): entry is string => typeof entry === "string")
        : [],
    );

    if (keys.length === 0) {
      if (isRecord(schema.additionalProperties)) {
        const valueType = jsonSchemaToTsType(schema.additionalProperties, options, depth + 1);
        return `Record<string, ${valueType}>`;
      }
      return schema.additionalProperties === false
        ? "Record<string, never>"
        : "Record<string, unknown>";
    }

    const includeDocs = options.includePropertyDocs === true && depth <= 1;
    const fields = keys.map((key) => {
      const propSchema = properties[key];
      const propType = jsonSchemaToTsType(propSchema, options, depth + 1);
      const optional = requiredSet.has(key) ? "" : "?";
      const propLine = `${formatPropertyKey(key)}${optional}: ${propType}`;
      if (
        includeDocs &&
        isRecord(propSchema) &&
        typeof propSchema.description === "string" &&
        propSchema.description.trim().length > 0
      ) {
        return `  /** ${sanitizeSingleLineDoc(propSchema.description, 140)} */\n  ${propLine};`;
      }
      return includeDocs ? `  ${propLine};` : propLine;
    });

    return includeDocs ? `{\n${fields.join("\n")}\n}` : `{ ${fields.join("; ")} }`;
  }

  if (typeof rawType === "string") {
    return primitiveType(rawType);
  }

  return "unknown";
}

/**
 * Render one SDK method as a TypeScript declaration line (or block when
 * `detail === "full"`). Automatically marks `input` optional when no remaining
 * top-level property is required.
 */
export function renderSdkMethodDeclaration(input: {
  readonly sdkPath: string;
  readonly mcpToolName: string;
  readonly description: string;
  readonly inputSchema: Record<string, unknown>;
  readonly readOnly: boolean;
  readonly destructive: boolean;
  readonly detail: "signatures" | "full";
  readonly omitTopLevelProperties?: ReadonlySet<string>;
}): string {
  const omit = input.omitTopLevelProperties;
  const properties = isRecord(input.inputSchema.properties) ? input.inputSchema.properties : {};
  const visibleKeys = Object.keys(properties).filter((key) => !omit?.has(key));
  const requiredKeys = Array.isArray(input.inputSchema.required)
    ? input.inputSchema.required.filter(
        (key): key is string => typeof key === "string" && !omit?.has(key) && key in properties,
      )
    : [];

  const modeTag = input.readOnly ? "read-only" : input.destructive ? "mutating" : "action";
  const summary = sanitizeSingleLineDoc(input.description, input.detail === "full" ? 320 : 150);
  const header = `// [${modeTag}] ${summary} (mcp: ${input.mcpToolName})`;

  if (visibleKeys.length === 0 && input.inputSchema.additionalProperties === false) {
    return `${header}\n${input.sdkPath}(): Promise<unknown>;`;
  }

  const paramOptional = requiredKeys.length === 0 ? "?" : "";
  const tsType = jsonSchemaToTsType(input.inputSchema, {
    ...(omit ? { omitTopLevelProperties: omit } : {}),
    includePropertyDocs: input.detail === "full",
  });

  return `${header}\n${input.sdkPath}(input${paramOptional}: ${tsType}): Promise<unknown>;`;
}
