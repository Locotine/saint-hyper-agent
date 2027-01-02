// FILE: fake-claude.mjs
// Purpose: Stands in for the Claude CLI in `scripts/benchmark-saint.ts --fake`. It applies the
//          solution the suite lists for a task and reports a made-up cost of one cent.

import { appendFileSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import readline from "node:readline";

const args = process.argv.slice(2);
if (args.includes("--version")) {
  console.log("9.9.9 (Claude Code)");
  process.exit(0);
}
if (args[0] === "auth") {
  console.log(JSON.stringify({ loggedIn: true, authMethod: "claude.ai" }));
  process.exit(0);
}

const home = process.env.CLAUDE_CONFIG_DIR;
const { tasks } = JSON.parse(readFileSync(path.join(home, "suite.json"), "utf8"));
const steps = tasks.flatMap((task) => [task, ...(task.then ?? [])]);
const session = `fake-${process.pid}`;
const out = (value) => console.log(JSON.stringify({ session_id: session, ...value }));
let turns = 0;

/** Claude keeps every request in a session file, which is what the benchmark counts. */
function record(id) {
  const folder = path.join(home, "projects", process.cwd().replaceAll(/[^A-Za-z0-9]/g, "-"));
  mkdirSync(folder, { recursive: true });
  const line = JSON.stringify({ type: "assistant", message: { id } });
  appendFileSync(path.join(folder, `${session}.jsonl`), `${line}\n`);
}

function say(content) {
  const id = `${session}-${turns}-${content[0].type}`;
  record(id);
  out({
    type: "assistant",
    message: { id, usage: { input_tokens: 10, output_tokens: 5 }, content },
  });
}

function answer(message) {
  const parts = [message.message.content].flat();
  const text = parts
    .map((part) => (typeof part === "string" ? part : (part.text ?? "")))
    .join("\n");
  const task = steps.find((candidate) => text.includes(candidate.prompt));
  if (turns === 0) out({ type: "system", subtype: "init", model: "claude-fake" });
  turns += 1;
  const { files = {}, edits = {} } = task?.solution ?? {};
  if (Object.keys({ ...files, ...edits }).length > 0) {
    say([
      { type: "tool_use", id: `use-${turns}`, name: "Write", input: { file_path: "solution" } },
    ]);
    for (const [file, replacements] of Object.entries(edits)) {
      const text = readFileSync(file, "utf8").replaceAll("\r\n", "\n");
      const edited = replacements.reduce((all, [from, to]) => all.replaceAll(from, () => to), text);
      writeFileSync(file, edited);
    }
    for (const [file, content] of Object.entries(files)) writeFileSync(file, content);
    const done = { type: "tool_result", tool_use_id: `use-${turns}`, content: "ok" };
    out({ type: "user", message: { role: "user", content: [done] } });
  }
  const reply = task ? (task.solution.reply ?? "Done.") : "No task of the suite.";
  say([{ type: "text", text: reply }]);
  const usage = { input_tokens: 10, output_tokens: 5 };
  out({
    type: "result",
    subtype: "success",
    is_error: false,
    result: reply,
    usage,
    // Like Claude Code, a total for the whole process.
    modelUsage: { "claude-fake": { inputTokens: 10 * turns, outputTokens: 5 * turns } },
    total_cost_usd: 0.01 * turns,
  });
}

readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const message = JSON.parse(line);
  if (message.type === "user") answer(message);
  if (message.type !== "control_request") return;
  const response = { subtype: "success", request_id: message.request_id, response: {} };
  out({ type: "control_response", response });
});
