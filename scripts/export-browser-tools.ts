// FILE: export-browser-tools.ts
// Purpose: Writes the browser tool definitions the Rust gateway serves from the shared catalogue.
// Usage: bun scripts/export-browser-tools.ts

import { writeFileSync } from "node:fs";

import { BROWSER_GATEWAY_TOOLS } from "@saint/shared/browserAutomationCatalogue";

writeFileSync(
  new URL("../crates/saint-server/src/agent_gateway/browser_tools.json", import.meta.url),
  `${JSON.stringify(BROWSER_GATEWAY_TOOLS, null, 2)}\n`,
);
