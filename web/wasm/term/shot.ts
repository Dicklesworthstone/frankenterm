// bun web/wasm/term/shot.ts
// Serves web/ on a free localhost port (transpiling .ts on request), opens demo.html in headless Chrome through
// playwright-core, waits for the replay and benchmarks, and saves:
//   web/wasm/term/demo-screenshot.png   the whole page
//   web/wasm/term/claude-120x36.png     the claude canvas alone
//   web/wasm/term/test-card.png         attributes, colours, wide characters, box drawing, cursor shape
//   web/wasm/term/torture-screen.png    the screen after the torture stream's first MiB
//   web/wasm/term/out/chrome-*.json     the wasm screen snapshots, for parity.ts
//   web/wasm/term/out/chrome-results.json
import { chromium } from "playwright-core";
import { mkdirSync } from "node:fs";
import { normalize } from "node:path";

const here = new URL(".", import.meta.url).pathname;
const root = normalize(here + "../../");
const transpiler = new Bun.Transpiler({ loader: "ts", target: "browser" });

const server = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(req) {
    const path = normalize(root + decodeURIComponent(new URL(req.url).pathname).slice(1));
    if (!path.startsWith(root)) return new Response("forbidden", { status: 403 });
    const file = Bun.file(path);
    if (!(await file.exists())) return new Response("not found", { status: 404 });
    if (path.endsWith(".ts")) {
      return new Response(transpiler.transformSync(await file.text()), {
        headers: { "content-type": "text/javascript; charset=utf-8" },
      });
    }
    return new Response(file);
  },
});
const url = `http://127.0.0.1:${server.port}/wasm/term/demo.html`;
console.log(`serving ${root} at ${url}`);

const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  const page = await browser.newPage({ viewport: { width: 1400, height: 1200 }, deviceScaleFactor: 2 });
  page.on("console", (m) => console.log(`[console.${m.type()}] ${m.text()}`));
  page.on("pageerror", (e) => console.log(`[pageerror] ${e.message}`));
  await page.goto(url);
  await page.waitForFunction(() => window.__done === true, null, { timeout: 180_000 });
  const error = await page.evaluate(() => window.__error);
  const results = await page.evaluate(() => window.__results);
  const snapshots = (await page.evaluate(() => window.__snapshots)) ?? {};
  console.log(await page.locator("#results").textContent());

  mkdirSync(here + "out", { recursive: true });
  await page.screenshot({ path: here + "demo-screenshot.png", fullPage: true });
  await page.locator("#claude").screenshot({ path: here + "claude-120x36.png" });
  await page.locator("#card").screenshot({ path: here + "test-card.png" });
  await page.locator("#torture").screenshot({ path: here + "torture-screen.png" });
  for (const [name, json] of Object.entries(snapshots)) await Bun.write(`${here}out/chrome-${name}.json`, json);
  await Bun.write(`${here}out/chrome-results.json`, JSON.stringify(results, null, 2));
  console.log(JSON.stringify(results, null, 2));
  if (error) throw Error(error);
} finally {
  await browser.close();
  server.stop(true);
}
