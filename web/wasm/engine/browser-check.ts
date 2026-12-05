/**
 * The same parity check as parity.ts, in a real browser: headless Chrome (playwright-core, as src/smoke.ts uses it)
 * loads src/figures/wasm-engine.ts bundled by Bun, fetches ft-engine.wasm from a local server with a `?v=` address
 * the way the page will, and answers every corpus fixture; the answers are compared byte for byte with the native
 * build's. Then it times detect and redact inside Chrome.
 *
 *   bun web/wasm/engine/browser-check.ts [ft-engine.wasm] [ft-site-engine-native]
 */
import { spawnSync } from "node:child_process";
import { readdirSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { chromium } from "playwright-core";

const here = import.meta.dir;
const web = join(here, "../..");
const repo = join(web, "..");
const wasmPath = process.argv[2] ?? join(web, "static/wasm/ft-engine.wasm");
const nativeBin = process.argv[3] ?? join(homedir(), "ft-build/site-wasm-engine-target/release/ft-site-engine-native");

const corpusDir = join(repo, "crates/frankenterm-core/tests/corpus");
const fixtures = readdirSync(corpusDir, { withFileTypes: true })
  .filter((d) => d.isDirectory())
  .map((d) => d.name)
  .sort()
  .flatMap((agent) =>
    readdirSync(join(corpusDir, agent))
      .filter((f) => f.endsWith(".txt"))
      .sort()
      .map((f) => ({ agent, text: readFileSync(join(corpusDir, agent, f), "utf8") })),
  );
const calls = [
  { op: "rules", request: {} },
  ...fixtures.flatMap((f) => [
    { op: "detect", request: { text: f.text } },
    { op: "detect", request: { text: f.text, agent: f.agent } },
    { op: "redact", request: { text: f.text } },
  ]),
  { op: "toon", request: { json: `{"ok":true,"data":{"panes":[{"pane_id":1,"title":"claude"},{"pane_id":2,"title":"codex"}]},"n":[1.0,1e5,0.1]}` } },
];
const texts = [
  ["corpus, all fixtures joined", fixtures.map((f) => f.text).join("\n")],
  ["README.md", readFileSync(join(repo, "README.md"), "utf8")],
];

const native = spawnSync(nativeBin, { input: JSON.stringify(calls), maxBuffer: 1 << 30 });
if (native.status !== 0) throw Error(`native run failed: ${native.stderr}`);
const nativeRaw = native.stdout.toString().split("\n").slice(0, -1);

const built = await Bun.build({ entrypoints: [join(web, "src/figures/wasm-engine.ts")], target: "browser", format: "esm", minify: true });
if (!built.success) throw Error(built.logs.join("\n"));
const loader = await built.outputs[0]!.text();

const page = `<!doctype html><meta charset="utf-8"><title>ft-engine.wasm check</title><script type="module">
import { loadEngine } from "/loader.js";
const calls = await (await fetch("/calls.json")).json();
const texts = await (await fetch("/texts.json")).json();
const t0 = performance.now();
const engine = await loadEngine("/wasm/ft-engine.wasm?v=check");
const loadMs = performance.now() - t0;
const answers = [];
for (const c of calls) answers.push(await engine.raw(c.op, c.request));
const benches = [];
for (const [name, text] of texts) {
  for (const op of ["detect", "redact"]) {
    const probe = await engine.bench(text, 1, op);
    const iterations = Math.max(3, Math.ceil(1500000 / Math.max(probe.elapsed_us, 1)));
    benches.push({ ...(await engine.bench(text, iterations, op)), name, textBytes: new TextEncoder().encode(text).length });
  }
}
window.__done = { answers, benches, loadMs, ua: navigator.userAgent };
</script>`;

const server = Bun.serve({
  port: 0,
  fetch(req) {
    const path = new URL(req.url).pathname;
    if (path === "/") return new Response(page, { headers: { "content-type": "text/html" } });
    if (path === "/loader.js") return new Response(loader, { headers: { "content-type": "text/javascript" } });
    if (path === "/calls.json") return Response.json(calls);
    if (path === "/texts.json") return Response.json(texts);
    if (path === "/wasm/ft-engine.wasm") return new Response(Bun.file(wasmPath), { headers: { "content-type": "application/wasm" } });
    return new Response("not found", { status: 404 });
  },
});

const browser = await chromium.launch({ channel: "chrome", headless: true });
try {
  const tab = await browser.newPage();
  const errors: string[] = [];
  tab.on("pageerror", (e) => errors.push(String(e)));
  await tab.goto(`http://127.0.0.1:${server.port}/`);
  await tab.waitForFunction(() => (window as { __done?: unknown }).__done || null, null, { timeout: 300_000 }).catch(() => {
    throw Error(`page did not finish: ${errors.join("; ")}`);
  });
  const done = (await tab.evaluate(() => (window as { __done?: unknown }).__done)) as {
    answers: string[];
    benches: { name: string; op: string; textBytes: number; iterations: number; mb_per_s: number }[];
    loadMs: number;
    ua: string;
  };
  const strip = (json: string) => json.replace(/"(?:elapsed_us|engine_init_us)":[-+0-9.eE]+,?/g, "").replace(/,}/g, "}");
  let same = 0;
  const diffs: number[] = [];
  done.answers.forEach((w, i) => (strip(w) === strip(nativeRaw[i]!) ? same++ : diffs.push(i)));
  console.log(`browser: ${done.ua.match(/Chrome\/[\d.]+/)?.[0] ?? done.ua}; module loaded in ${done.loadMs.toFixed(1)} ms`);
  console.log(`wasm in Chrome == native (raw text): ${same}/${calls.length}${diffs.length ? `; differing calls ${diffs.slice(0, 10)}` : ""}`);
  for (const b of done.benches) console.log(`${b.op}, ${b.name} (${b.textBytes} bytes) x ${b.iterations}: ${b.mb_per_s.toFixed(1)} MB/s in Chrome`);
  if (errors.length) console.log(`page errors: ${errors.join("; ")}`);
  if (diffs.length || errors.length) process.exitCode = 1;
} finally {
  await browser.close();
  server.stop(true);
}
