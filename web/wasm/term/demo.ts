// The standalone test page's script (demo.html): replays the staged agent sessions through ft-term.wasm, paints them,
// and measures the real parser's throughput in this browser. Results land on window for the Chrome driver (shot.ts).
import { loadTerm, paint, repeatTo, tortureStream, type Term } from "../../src/figures/wasm-term.ts";
import { testCard } from "./card.ts";
import { COLS, ROWS, SESSIONS, sessionBytes, sessionPath } from "./sessions.ts";

declare global {
  interface Window {
    __results?: Record<string, unknown>;
    __snapshots?: Record<string, string>;
    __done?: boolean;
    __error?: string;
  }
}

const out = document.getElementById("results")!;
const lines: string[] = [];
const say = (line: string) => {
  lines.push(line);
  out.textContent = lines.join("\n");
};
const canvas = (id: string) => document.getElementById(id) as HTMLCanvasElement;
const frame = () => new Promise((r) => requestAnimationFrame(r));
const mb = (n: number) => (n / 1e6).toFixed(2);

function bench(term: Term, label: string, bytes: Uint8Array, iterations: number) {
  term.bench(bytes, 1); // warm-up: tier-up and first allocations
  const r = term.bench(bytes, iterations);
  say(`${label}: ${mb(r.bytes)} MB x ${iterations} in ${(r.us / 1000).toFixed(1)} ms -> ${r.mbps.toFixed(1)} MB/s`);
  return r;
}

async function main() {
  await Promise.all([document.fonts.load("14px Pragmasevka"), document.fonts.load("700 14px Pragmasevka")]);
  const t0 = performance.now();
  const term = await loadTerm("/static/wasm/ft-term.wasm");
  const loadMs = performance.now() - t0;
  say(`ft-term.wasm instantiated in ${loadMs.toFixed(0)} ms`);

  const results: Record<string, unknown> = { loadMs, userAgent: navigator.userAgent, dpr: devicePixelRatio };
  const snapshots: Record<string, string> = {};
  const corpus: Uint8Array[] = [];

  for (const name of SESSIONS) {
    const text = await (await fetch("/" + sessionPath(name))).text();
    const bytes = sessionBytes(name, text);
    corpus.push(bytes);

    // Whole: one feed, the snapshot the parity check compares with native.
    term.create(COLS, ROWS);
    term.feed(bytes);
    snapshots[name] = term.screenJson();

    // Streamed: small feeds painted frame by frame, the way a pane receives output.
    term.create(COLS, ROWS);
    const step = name === "claude" ? 53 : 4096;
    for (let i = 0; i < bytes.length; i += step) {
      term.feed(bytes.subarray(i, i + step));
      paint(canvas(name), term.screen(), { fontSize: 14 });
      await frame();
    }
    const streamed = term.screenJson();
    const screen = term.screen();
    paint(canvas(name), screen, { fontSize: 14 });
    const same = streamed === snapshots[name];
    document.getElementById(`${name}-cap`)!.textContent =
      `${name}: ${bytes.length} bytes, title "${term.title()}", cursor ${screen.cursor.x},${screen.cursor.y}` +
      `, chunked feed ${same ? "matches" : "DIFFERS from"} the single feed`;
    results[`${name}Bytes`] = bytes.length;
    results[`${name}Title`] = term.title();
    results[`${name}ChunkedMatches`] = same;
  }

  const all = new Uint8Array(corpus.reduce((n, b) => n + b.length, 0));
  corpus.reduce((at, b) => (all.set(b, at), at + b.length), 0);
  const replay = repeatTo(all, 2 << 20);
  term.create(COLS, ROWS);
  results.replay = bench(term, "replay (the three sessions, repeated)", replay, 5);
  const t1 = performance.now();
  const torture = tortureStream(4 << 20);
  const genMs = performance.now() - t1;
  results.torture = bench(term, `torture stream (generated in ${genMs.toFixed(0)} ms)`, torture, 3);

  term.create(COLS, ROWS);
  term.feed(torture.subarray(0, 1 << 20));
  snapshots.torture1m = term.screenJson();
  paint(canvas("torture"), term.screen(), { fontSize: 14 });
  document.getElementById("torture-cap")!.textContent = "torture stream: the screen after its first 1 MiB";

  term.create(COLS, ROWS);
  term.feed(testCard());
  snapshots.card = term.screenJson();
  paint(canvas("card"), term.screen(), { fontSize: 14 });
  document.getElementById("card-cap")!.textContent = `test card: title "${term.title()}"`;
  if (term.stderr()) say(`module stderr: ${term.stderr()}`);

  window.__results = results;
  window.__snapshots = snapshots;
  window.__done = true;
}

main().catch((e) => {
  say(`error: ${e instanceof Error ? e.stack ?? e.message : String(e)}`);
  window.__error = String(e);
  window.__done = true;
});
