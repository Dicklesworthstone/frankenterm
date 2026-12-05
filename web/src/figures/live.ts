/**
 * The live fleet. Six agent sessions replay line by line through FrankenTerm's real terminal engine (frankenterm-term,
 * compiled to WebAssembly), painted onto canvases, while its real detection engine (patterns.rs, also WebAssembly)
 * reads each pane's recent lines as a pane of that agent. Detections are computed here, as the lines arrive; none is
 * stored in the page. The flood test times both engines on megabytes generated in this tab.
 */
import { loadEngine, type Agent, type Engine, type WasmDetection } from "./wasm-engine";
import { loadTerm, paint, tortureStream, type Term } from "./wasm-term";

interface Session {
  id: string;
  agent: Agent;
  title: string;
  fixture: string;
  lines: string[];
}

const COLS = 60;
const ROWS = 14;
/** How many recent lines each detection pass reads, as ft reads a pane's new output with some overlap. */
const WINDOW = 6;
const enc = new TextEncoder();
const strip = (s: string) => s.replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, "");
const micros = (us: number) => (us < 1000 ? `${Math.round(us)} µs` : `${(us / 1000).toFixed(1)} ms`);
const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");

interface Pane {
  s: Session;
  el: HTMLElement;
  canvas: HTMLCanvasElement;
  hit: HTMLElement;
  /** Lines fed so far. */
  at: number;
  bytes: Uint8Array;
  seen: Set<string>;
  fontSize: number;
}

/** What a log line says about a detection: its extracted values, or the text it matched. */
function detail(d: WasmDetection) {
  const kv = Object.entries(d.extracted ?? {}).map(([k, v]) => `${k}=${typeof v === "string" ? v : JSON.stringify(v)}`);
  return kv.length ? kv.join(" · ") : d.matched_text;
}

export default async function mount(root: HTMLElement) {
  const [sessions, engine, term] = await Promise.all([
    fetch(root.dataset.sessions!).then((r) => r.json() as Promise<Session[]>),
    loadEngine(root.dataset.engine!),
    loadTerm(root.dataset.term!),
  ]);
  // Both weights the sessions use, so no glyph is first measured with a fallback font.
  await Promise.all([document.fonts.load('14px "Pragmasevka"'), document.fonts.load('bold 14px "Pragmasevka"')]).catch(
    () => undefined,
  );
  const status = root.querySelector<HTMLElement>("[data-status]")!;
  const log = root.querySelector<HTMLElement>("[data-log]")!;
  const meter = (k: string) => root.querySelector<HTMLElement>(`[data-m="${k}"]`)!;
  const panes: Pane[] = sessions.map((s) => {
    const el = root.querySelector<HTMLElement>(`[data-pane="${s.id}"]`)!;
    return {
      s,
      el,
      canvas: el.querySelector("canvas")!,
      hit: el.querySelector<HTMLElement>("[data-hit]")!,
      at: 0,
      bytes: new Uint8Array(0),
      seen: new Set(),
      fontSize: 11,
    };
  });
  let bytes = 0;
  let lines = 0;
  let hits = 0;
  let engineUs = 0;
  let started = 0;

  /** The pane drawn by the real terminal: a fresh terminal fed everything this pane has received so far. */
  const draw = (p: Pane) => {
    term.create(COLS, ROWS);
    term.feed(p.bytes);
    const screen = term.screen();
    const opts = { fontSize: p.fontSize, padding: 7, focused: false };
    // Fit the grid to the pane: the largest font that keeps the canvas no wider than its box. Cells are whole device
    // pixels, so a few rounds settle within about a cell of the box's width.
    const want = p.canvas.parentElement!.clientWidth * devicePixelRatio;
    let fs = p.fontSize;
    let best = 0;
    for (let round = 0; round < 6; round++) {
      paint(p.canvas, screen, { ...opts, fontSize: fs });
      const w = p.canvas.width;
      if (w <= want) best = Math.max(best, fs);
      if (want <= 0 || (w <= want && want - w <= (2 * want) / COLS)) break;
      fs = Math.max(6, fs * (w > want ? Math.min(0.97, want / w) : want / w));
    }
    // Cell widths step a whole pixel at a time, so the rounds can straddle the box; keep the widest that fits.
    if (p.canvas.width > want && best) {
      fs = best;
      paint(p.canvas, screen, { ...opts, fontSize: fs });
    }
    p.fontSize = fs;
    // Shown at its painted size, one canvas pixel per device pixel, so the glyphs stay sharp; it is at most a cell
    // narrower than the pane, whose background matches the terminal's.
    const dpr = devicePixelRatio;
    p.canvas.parentElement!.style.background = screen.bg;
    p.canvas.style.width = `${p.canvas.width / dpr}px`;
    p.canvas.style.height = `${p.canvas.height / dpr}px`;
    p.canvas.style.aspectRatio = "auto";
  };

  const record = (p: Pane, d: WasmDetection) => {
    const key = `${d.rule_id}|${d.matched_text}`;
    if (p.seen.has(key)) return;
    p.seen.add(key);
    hits++;
    p.el.dataset.sev = d.severity;
    p.hit.hidden = false;
    p.hit.classList.remove("calm");
    p.hit.textContent = d.rule_id;
    const li = document.createElement("li");
    li.dataset.sev = d.severity;
    const t = ((performance.now() - started) / 1000).toFixed(1);
    li.innerHTML = `<span>+${t} s · ${esc(p.s.title.split(" · ")[1] ?? p.s.id)}</span><code>${esc(d.rule_id)}</code><span class="x">${esc(detail(d))}</span>`;
    log.prepend(li);
  };

  let run = 0;
  /** Feed one line, redraw, and let the detection engine read the pane's recent lines. */
  const step = async (p: Pane, mine: number) => {
    const line = p.s.lines[p.at++]!;
    const chunk = enc.encode(`${line}\r\n`);
    const next = new Uint8Array(p.bytes.length + chunk.length);
    next.set(p.bytes);
    next.set(chunk, p.bytes.length);
    p.bytes = next;
    bytes += chunk.length;
    lines++;
    draw(p);
    const recent = p.s.lines.slice(Math.max(0, p.at - WINDOW), p.at).map(strip).join("\n");
    const res = await engine.detect(recent, p.s.agent);
    // A replay started while this pass ran has reset the panes; its answer belongs to the old run.
    if (mine !== run) return;
    engineUs += res.elapsed_us;
    for (const d of res.detections) record(p, d);
    if (p.at === p.s.lines.length && !p.seen.size) {
      // The session ended without an event: the engine read it all and found nothing worth recording.
      p.hit.hidden = false;
      p.hit.classList.add("calm");
      p.hit.textContent = "no event";
    }
    meter("bytes").textContent = bytes.toLocaleString("en-US");
    meter("lines").textContent = String(lines);
    meter("hits").textContent = String(hits);
    meter("time").textContent = micros(engineUs);
  };

  let speed = 1;
  const replay = async () => {
    const mine = ++run;
    root.dataset.running = "";
    status.textContent = "Live in this tab";
    log.textContent = "";
    bytes = lines = hits = engineUs = 0;
    started = performance.now();
    for (const p of panes) {
      p.at = 0;
      p.bytes = new Uint8Array(0);
      p.seen.clear();
      p.hit.hidden = true;
      delete p.el.dataset.sev;
      draw(p);
    }
    // Panes take turns, a line at a time, each at its own pace, like a real fleet.
    const pace = panes.map((_, i) => 0.7 + ((i * 37) % 10) / 12);
    const due = panes.map((_, i) => i * 160);
    let clock = 0;
    while (mine === run && panes.some((p) => p.at < p.s.lines.length)) {
      const i = due.indexOf(Math.min(...due.map((d, j) => (panes[j]!.at < panes[j]!.s.lines.length ? d : Infinity))));
      const wait = due[i]! - clock;
      if (speed && wait > 0) await new Promise((r) => setTimeout(r, wait / speed));
      if (mine !== run) return;
      clock = Math.max(clock, due[i]!);
      await step(panes[i]!, mine);
      due[i]! += 140 * pace[i]!;
    }
    if (mine === run) {
      delete root.dataset.running;
      status.textContent = `${hits} events from ${panes.length} panes`;
    }
  };

  const speeds = [...root.querySelectorAll<HTMLButtonElement>('[data-seg="lv-speed"] button')];
  const setSpeed = (v: number) => {
    speed = v;
    for (const o of speeds) o.setAttribute("aria-pressed", String(Number(o.dataset.v) === v));
  };
  for (const b of speeds)
    b.addEventListener("click", () => {
      setSpeed(Number(b.dataset.v));
      if (!speed) void replay();
    });
  root.querySelector("[data-replay]")!.addEventListener("click", () => void replay());

  // The flood test: megabytes made in this tab, through each engine, timed inside the WebAssembly modules.
  const flood = root.querySelector<HTMLButtonElement>("[data-flood]")!;
  const floodOut = root.querySelector<HTMLElement>("[data-flood-out]")!;
  const f = (k: string) => floodOut.querySelector<HTMLElement>(`[data-f="${k}"]`)!;
  flood.addEventListener("click", async () => {
    flood.disabled = true;
    floodOut.hidden = false;
    for (const k of ["term", "detect", "found"]) f(k).textContent = "running…";
    try {
      await floodTest();
    } catch (error) {
      console.error("The flood test stopped", error);
      for (const k of ["term", "detect", "found"]) if (f(k).textContent === "running…") f(k).textContent = "stopped";
    } finally {
      flood.disabled = false;
      for (const p of panes) draw(p);
    }
  });
  const floodTest = async () => {
    await new Promise((r) => setTimeout(r, 30));
    const torture = tortureStream(4 << 20);
    term.create(120, 36);
    // A short warm-up first: the browser compiles the module's hot code on first use, and a cold run under-reports.
    term.bench(torture.subarray(0, 256 << 10), 1);
    const t = term.bench(torture, 1);
    f("term").textContent = `${Math.round(t.mbps)} MB/s`;
    await new Promise((r) => setTimeout(r, 30));
    // Two megabytes of agent output as a fleet produces it: ordinary work lines, with an event every few hundred.
    const all = sessions.flatMap((s) => s.lines.map(strip)).filter((l) => l.trim());
    const quiet: string[] = [];
    const loud: string[] = [];
    for (const l of all) ((await engine.detect(l)).detections.length ? loud : quiet).push(l);
    const parts: string[] = [];
    let size = 0;
    for (let i = 0; size < 2_000_000; i++) {
      const l = i % 400 === 399 && loud.length ? loud[Math.floor(i / 400) % loud.length]! : quiet[i % quiet.length]!;
      parts.push(l);
      size += l.length + 1;
    }
    const text = parts.join("\n");
    await engine.bench(text.slice(0, 200_000), 1, "detect");
    const d = await engine.bench(text, 1, "detect");
    f("detect").textContent = `${Math.round(d.mb_per_s)} MB/s`;
    f("found").textContent = d.found.toLocaleString("en-US");
  };

  // Blank terminals first, so every pane has its final size before the replay starts.
  for (const p of panes) draw(p);
  // Starts when it comes into view; a reader who prefers less motion gets the finished fleet at once.
  if (matchMedia("(prefers-reduced-motion: reduce)").matches) setSpeed(0);
  const seen = new IntersectionObserver(
    (entries) => {
      if (!entries.some((e) => e.isIntersecting)) return;
      seen.disconnect();
      void replay();
    },
    { threshold: 0.25 },
  );
  seen.observe(root);
  let resizing = 0;
  addEventListener("resize", () => {
    cancelAnimationFrame(resizing);
    resizing = requestAnimationFrame(() => {
      for (const p of panes) draw(p);
    });
  });
}
