// Connects to the browser of instance.mjs. The page stays open between scripts.
// Environment: QC_URL (http://127.0.0.1:3898), QC_DEBUG_PORT (9333), QC_DIR (screenshots).
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../../..");
const { chromium } = createRequire(path.join(root, "apps/web/package.json"))("playwright");
const URL_ = process.env.QC_URL ?? "http://127.0.0.1:3898";
const DIR = process.env.QC_DIR ?? ".";

/** `fresh` opens a second profile without cookies and storage. It ends with the script. */
export async function open({ fresh = false, width = 1280, height = 800 } = {}) {
  const port = process.env.QC_DEBUG_PORT ?? "9333";
  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${port}`);
  const context = fresh ? await browser.newContext() : browser.contexts()[0];
  const page = context.pages()[0] ?? (await context.newPage());
  await page.setViewportSize({ width, height });
  page.setDefaultTimeout(6000);
  const errors = [];
  page.on("console", (line) => line.type() === "error" && errors.push(line.text().slice(0, 300)));
  page.on("pageerror", (error) => errors.push(`PAGE ERROR ${error.message.slice(0, 300)}`));
  page.on("response", (answer) => {
    if (answer.status() >= 400) errors.push(`${answer.status()} ${answer.url().slice(0, 160)}`);
  });
  if (!page.url().startsWith(URL_)) await page.goto(URL_);
  return {
    context,
    page,
    errors,
    shot: (name) => page.screenshot({ path: path.join(DIR, `${name}.png`) }),
    text: () => page.evaluate(() => document.body.innerText.replace(/\n+/g, "\n")),
  };
}
