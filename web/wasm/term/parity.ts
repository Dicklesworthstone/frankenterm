// bun web/wasm/term/parity.ts
// Native-vs-wasm parity: the same bytes go to ft-term.wasm (in Bun, through wasm-term.ts) and to the host build of
// the same snapshot code (native-parity, which compiles frankenterm-term exactly as native FrankenTerm does), and the
// screen JSON must be byte-identical. If shot.ts has run, Chrome's snapshots (out/chrome-*.json) are compared too.
// Then the same two corpora are benchmarked natively for comparison with the browser numbers.
import { existsSync, mkdirSync } from "node:fs";
// The live figure's six panes (src/figures/live.ts) are compared too, at its 60x14, as the bytes it feeds.
import { loadTerm, repeatTo, tortureStream } from "../../src/figures/wasm-term.ts";
import { fleetSessions } from "../../src/sessions.ts";
import { testCard } from "./card.ts";
import { COLS, ROWS, SESSIONS, sessionBytes, sessionPath } from "./sessions.ts";

const here = new URL(".", import.meta.url).pathname;
const web = new URL("../../", import.meta.url).pathname;
const native = process.env.FT_TERM_NATIVE ?? "/Users/jemanuel/ft-build/site-wasm-term-target/release/ft-term-native";
const term = await loadTerm(new Uint8Array(await Bun.file(web + "static/wasm/ft-term.wasm").arrayBuffer()));
mkdirSync(here + "out", { recursive: true });

const runNative = (bytes: Uint8Array, cols: number, rows: number, ...args: string[]) => {
  // The module's WASI environment is empty, and the engine reads FT_* switches (FT_GRID_ENGINE, FT_MOONSHOT_*,
  // FT_CLUSTER_CHAR_GRAPHEMES, ...) that change its code paths; an inherited shell variable would compare different
  // configurations. So the native side gets an empty environment too.
  const r = Bun.spawnSync([native, String(cols), String(rows), ...args], { stdin: bytes, env: {} });
  if (r.exitCode !== 0) throw Error(`native exited ${r.exitCode}: ${r.stderr.toString()}`);
  return r.stdout.toString();
};

const inputs: [string, Uint8Array, number, number][] = [];
for (const name of SESSIONS) {
  inputs.push([name, sessionBytes(name, await Bun.file(web + sessionPath(name)).text()), COLS, ROWS]);
}
const torture = tortureStream(4 << 20);
inputs.push(["torture1m", torture.subarray(0, 1 << 20), COLS, ROWS]);
inputs.push(["card", new TextEncoder().encode(testCard()), COLS, ROWS]);
const enc = new TextEncoder();
for (const s of fleetSessions()) inputs.push([`live-${s.id}`, enc.encode(s.lines.map((l) => `${l}\r\n`).join("")), 60, 14]);

let failures = 0;
for (const [name, bytes, cols, rows] of inputs) {
  term.create(cols, rows);
  term.feed(bytes);
  const wasm = term.screenJson();
  const nat = runNative(bytes, cols, rows);
  await Bun.write(`${here}out/wasm-${name}.json`, wasm);
  await Bun.write(`${here}out/native-${name}.json`, nat);
  const chromePath = `${here}out/chrome-${name}.json`;
  const chrome = existsSync(chromePath) ? await Bun.file(chromePath).text() : undefined;
  const ok = wasm === nat && (chrome === undefined || chrome === wasm);
  if (!ok) failures++;
  const runs = (JSON.parse(wasm).lines as unknown[][]).reduce((n, l) => n + l.length, 0);
  console.log(
    `${name.padEnd(10)} ${String(bytes.length).padStart(8)} bytes  ${String(wasm.length).padStart(6)} B json  ` +
      `${String(runs).padStart(4)} runs  wasm==native ${wasm === nat}  chrome==wasm ${chrome === undefined ? "n/a" : chrome === wasm}`,
  );
}

const all = new Uint8Array(inputs.slice(0, 3).reduce((n, [, b]) => n + b.length, 0));
inputs.slice(0, 3).reduce((at, [, b]) => (all.set(b, at), at + b.length), 0);
const replay = repeatTo(all, 2 << 20);
for (const [label, bytes, n] of [["replay", replay, 5], ["torture", torture, 3]] as const) {
  term.create(COLS, ROWS);
  term.bench(bytes, 1);
  const w = term.bench(bytes, n);
  runNative(bytes, COLS, ROWS, "bench", "1");
  const [, , us, mbps] = runNative(bytes, COLS, ROWS, "bench", String(n)).trim().split(" ");
  console.log(
    `bench ${label.padEnd(8)} ${(bytes.length / 1e6).toFixed(2)} MB x ${n}: wasm in Bun ${w.mbps.toFixed(1)} MB/s, ` +
      `native ${Number(mbps).toFixed(1)} MB/s (${(Number(us) / 1000).toFixed(1)} ms)`,
  );
}
if (term.stderr()) console.log("module stderr:", term.stderr());
process.exit(failures ? 1 : 0);
