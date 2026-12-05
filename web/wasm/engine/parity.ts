/**
 * Runs ft-engine.wasm through the site's own loader (src/figures/wasm-engine.ts, with its WASI shim) and the native
 * build of the same crate side by side, and checks that they answer identically.
 *
 *   bun  web/wasm/engine/parity.ts [ft-engine.wasm] [ft-site-engine-native]
 *   node web/wasm/engine/parity.ts [ft-engine.wasm] [ft-site-engine-native]
 *
 * 1. Every corpus fixture through `detect`, with and without its agent, and through `redact`; the wasm detections
 *    are also held against the fixture's .expect.json.
 * 2. `rules`, `redact` over token-shaped samples, `toon` over JSON samples, and three bad requests.
 * 3. Throughput: `bench` inside the module, and detect() calls timed from JavaScript, beside the native figures.
 *
 * Responses are compared as raw text, byte for byte, after cutting out the timing fields (elapsed_us,
 * engine_init_us). Nothing else is normalised.
 */
import { spawnSync } from "node:child_process";
import { readdirSync, readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { loadEngine, type BenchResult, type DetectResult, type Op } from "../../src/figures/wasm-engine.ts";

const here = fileURLToPath(new URL(".", import.meta.url));
const repo = join(here, "../../..");
const wasmPath = process.argv[2] ?? join(here, "../../static/wasm/ft-engine.wasm");
const nativeBin = process.argv[3] ?? join(homedir(), "ft-build/site-wasm-engine-target/release/ft-site-engine-native");
const isBun = typeof (globalThis as { Bun?: unknown }).Bun !== "undefined";
const runtime = isBun ? `bun ${process.versions.bun}` : `node ${process.versions.node}`;

/* ---------- Inputs ---------- */

const corpusDir = join(repo, "crates/frankenterm-core/tests/corpus");
interface Fixture {
  agent: string;
  name: string;
  text: string;
  expect: { rule_id: string; matched_text?: string; extracted?: Record<string, unknown> }[];
}
const fixtures: Fixture[] = readdirSync(corpusDir, { withFileTypes: true })
  .filter((d) => d.isDirectory())
  .map((d) => d.name)
  .sort()
  .flatMap((agent) =>
    readdirSync(join(corpusDir, agent))
      .filter((f) => f.endsWith(".txt"))
      .sort()
      .map((f) => ({
        agent,
        name: f.replace(/\.txt$/, ""),
        text: readFileSync(join(corpusDir, agent, f), "utf8"),
        expect: JSON.parse(readFileSync(join(corpusDir, agent, f.replace(/\.txt$/, ".expect.json")), "utf8")),
      })),
  );

// Token-shaped probes are assembled at run time so that no secret-looking literal sits in the repository.
const a = (n: number) => "abcdefghijklmnopqrstuvwxyz0123456789".repeat(4).slice(0, n);
const secrets = [
  `export ANTHROPIC_API_KEY=${["sk-", "ant-", "api03-"].join("")}${a(40)}`,
  `OPENAI_API_KEY=${"sk-" + "proj-"}${a(48)}`,
  `git remote set-url origin https://${"ghp_"}${a(36)}@github.com/o/r.git`,
  `aws_access_key_id = ${"AKIA"}${"QWERTYUIOPASDFGH"}`,
  `curl -H "Authorization: ${"Bearer"} ${a(32)}.${a(20)}.${a(24)}" https://api.example.com`,
  `DATABASE_URL=${"postgres"}://admin:${"hunter2" + a(6)}@db.internal:5432/app`,
  `${"-----BEGIN "}${"RSA PRIVATE KEY-----"}\n${a(64)}\n${"-----END "}${"RSA PRIVATE KEY-----"}`,
  `slack: ${"xoxb-"}${"123456789012-1234567890123-"}${a(24)}`,
  "nothing to see here: cargo build --release finished in 4.2s",
  "ünïcödé ✓ 日本語 text with no secrets, and an emoji 🦀",
];

const toonDocs = [
  `{"ok":true,"data":{"panes":[{"pane_id":1,"title":"claude","cwd":"/home/u/app","rows":48,"cols":160},{"pane_id":2,"title":"codex","cwd":"/home/u/api","rows":48,"cols":160}]},"elapsed_ms":3,"version":"0.15.21"}`,
  `{"numbers":[0,-1,1.5,1.0,1e5,0.1,-0.0,12345678901234567890,3.141592653589793238462643383279],"big":9007199254740993}`,
  `{"empty_object":{},"empty_array":[],"nested":{"a":{"b":{"c":[1,[2,[3]]]}}},"null":null,"bool":false}`,
  `{"strings":["plain","with, comma","with: colon","  padded  ","quote\\"inside","line\\nbreak","日本語","-dash","123","true",""]}`,
  `[{"id":"a","n":1},{"id":"b","n":2},{"id":"c","n":3,"extra":true}]`,
  `"just a string"`,
  `42`,
];

/* ---------- Calls ---------- */

interface Call {
  op: Op;
  request: Record<string, unknown>;
  group: string;
  fixture?: Fixture;
}
const calls: Call[] = [{ op: "rules", request: {}, group: "rules" }];
for (const f of fixtures) {
  calls.push({ op: "detect", request: { text: f.text }, group: "detect, corpus", fixture: f });
  calls.push({ op: "detect", request: { text: f.text, agent: f.agent }, group: "detect with agent, corpus" });
  calls.push({ op: "redact", request: { text: f.text }, group: "redact, corpus" });
}
for (const s of secrets) calls.push({ op: "redact", request: { text: s }, group: "redact, samples" });
for (const d of toonDocs) calls.push({ op: "toon", request: { json: d }, group: "toon, samples" });
calls.push({ op: "detect", request: { text: "" }, group: "edge cases" });
calls.push({ op: "detect", request: { text: "x", agent: "nobody" }, group: "edge cases" });
calls.push({ op: "toon", request: { json: "{not json" }, group: "edge cases" });
calls.push({ op: "redact", request: {}, group: "edge cases" });

const VOLATILE = /"(?:elapsed_us|engine_init_us)":[-+0-9.eE]+,?/g;
const strip = (json: string) => json.replace(VOLATILE, "").replace(/,}/g, "}");

/* ---------- Native: one response per line, verbatim ---------- */

const runNative = (input: unknown[]) => {
  const r = spawnSync(nativeBin, { input: JSON.stringify(input), maxBuffer: 1 << 30 });
  if (r.status !== 0) throw Error(`native run failed (${r.status}): ${r.stderr}`);
  return r.stdout.toString().split("\n").slice(0, -1);
};
const nativeRaw = runNative(calls.map(({ op, request }) => ({ op, request })));
if (nativeRaw.length !== calls.length) throw Error(`native gave ${nativeRaw.length} answers for ${calls.length} calls`);

/* ---------- WebAssembly, through the site's loader ---------- */

const wasmBytes = readFileSync(wasmPath);
const t0 = performance.now();
// Bun's fetch reads file: URLs and labels .wasm application/wasm, so instantiateStreaming runs; Node's fetch does
// not read files, so it is handed a Response.
const engine = await loadEngine(
  isBun ? pathToFileURL(wasmPath) : new Response(wasmBytes, { headers: { "content-type": "application/wasm" } }),
);
const loadMs = performance.now() - t0;

const tally = new Map<string, { same: number; total: number }>();
const diffs: string[] = [];
let corpusMatch = 0;
const canon = (v: unknown) =>
  JSON.stringify(v && typeof v === "object" && !Array.isArray(v) ? Object.fromEntries(Object.entries(v).sort()) : (v ?? {}));
for (const [i, call] of calls.entries()) {
  const wasmText = await engine.raw(call.op, call.request);
  const w = strip(wasmText);
  const n = strip(nativeRaw[i]!);
  const t = tally.get(call.group) ?? { same: 0, total: 0 };
  t.total++;
  if (w === n) t.same++;
  else diffs.push(`${call.group} #${i}\n  wasm   ${w.slice(0, 300)}\n  native ${n.slice(0, 300)}`);
  tally.set(call.group, t);

  const f = call.fixture;
  if (f) {
    const got = (JSON.parse(wasmText) as DetectResult).detections;
    const ok =
      got.length === f.expect.length &&
      got.every(
        (d, j) =>
          d.rule_id === f.expect[j]!.rule_id &&
          d.matched_text === f.expect[j]!.matched_text &&
          canon(d.extracted) === canon(f.expect[j]!.extracted),
      );
    if (ok) corpusMatch++;
    else diffs.push(`corpus ${f.agent}/${f.name}: expected [${f.expect.map((e) => e.rule_id)}] wasm [${got.map((d) => d.rule_id)}]`);
  }
}

const rules = await engine.rules();
console.log(`runtime: ${runtime}`);
console.log(`module: ${wasmPath} (${wasmBytes.length} bytes); loaded in ${loadMs.toFixed(1)} ms; engine built in ${(rules.engine_init_us / 1000).toFixed(1)} ms; ${rules.rules.length} rules in ${rules.packs.length} packs`);
console.log(`corpus: wasm detect vs .expect.json (rule ids, matched text, extracted): ${corpusMatch}/${fixtures.length}`);
for (const [group, t] of tally) console.log(`wasm == native (raw text), ${group}: ${t.same}/${t.total}`);
for (const d of diffs) console.log(`DIFF ${d}`);

/* ---------- Throughput ---------- */

const corpusText = fixtures.map((f) => f.text).join("\n");
const readme = readFileSync(join(repo, "README.md"), "utf8");
const texts: [string, string][] = [
  ["corpus, all fixtures joined", corpusText],
  ["README.md", readme],
];
const bytesOf = (s: string) => new TextEncoder().encode(s).length;
for (const [name, text] of texts) {
  for (const op of ["detect", "redact"] as const) {
    const probe = await engine.bench(text, 1, op);
    const iterations = Math.max(3, Math.ceil(1_500_000 / Math.max(probe.elapsed_us, 1)));
    const w = await engine.bench(text, iterations, op);
    const n = JSON.parse(runNative([{ op: "bench", request: { text, iterations, op } }])[0]!) as BenchResult;
    let js = "";
    if (op === "detect") {
      const count = Math.max(3, Math.min(iterations, 300));
      const s = performance.now();
      for (let i = 0; i < count; i++) await engine.detect(text);
      const ms = performance.now() - s;
      js = `; detect() from JS, with marshalling: ${((bytesOf(text) * count) / (ms * 1000)).toFixed(1)} MB/s`;
    }
    console.log(
      `${op}, ${name} (${bytesOf(text)} bytes) x ${iterations}: wasm ${w.mb_per_s.toFixed(1)} MB/s, native ${n.mb_per_s.toFixed(1)} MB/s, found ${w.found}/${n.found}${js}`,
    );
  }
}
if (diffs.length) process.exitCode = 1;
