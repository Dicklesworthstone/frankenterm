/**
 * "Try the rules": the built-in pack, run in the browser over whatever is in the text box. The result is drawn by
 * `result()`, which the build also uses for the first frame. Other figures can load a corpus fixture into the tester
 * by dispatching `ft:try` on the document with `{ fixture: "agent/name" }`.
 */
import { Engine, type Detection, type Result, type ShippedRule } from "../engine";
import { loadEngine, type WasmDetection } from "./wasm-engine";

export interface DetectData {
  version: string;
  parity: { fixtures: number; ids: number; exact: number };
  rules: ShippedRule[];
  corpus: { id: string; agent: string; name: string; text: string; expect: string[] }[];
}

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
/** Control characters such as ESC show as their names, so ANSI colour codes are visible instead of invisible. */
const show = (s: string) =>
  esc(s).replace(/[\u0000-\u0008\u000b-\u001f\u007f]/g, (c) => `<span class="tt-ctl">${c === "\u001b" ? "ESC" : `0x${c.charCodeAt(0).toString(16)}`}</span>`);
const quote = (s: string, max = 64) => {
  const one = s.replace(/\n/g, "⏎");
  return show(one.length > max ? one.slice(0, max - 1) + "…" : one);
};
const plural = (n: number, one: string, many = one + "s") => `${n} ${n === 1 ? one : many}`;

/** What the Rust engine recorded for a corpus fixture, compared with what the engine on this page found. */
export function verdict(found: string[], expect: string[] | undefined) {
  if (!expect) return `<p class="tt-expect mine">Your own text. There is no recorded answer to compare with.</p>`;
  const same = [...found].sort().join() === [...expect].sort().join();
  const what = expect.length ? expect.map((id) => `<code>${esc(id)}</code>`).join(", ") : "no detection";
  return `<p class="tt-expect ${same ? "same" : "differs"}">Recorded answer in the corpus: ${what}. ${same ? "The engine here agrees." : "The engine here differs."}</p>`;
}

/** A detection from the real engine, drawn like the port's, with the rule's description and workflow beside it. */
function realDetection(d: WasmDetection, rule: ShippedRule | undefined) {
  const kv: [string, string][] = [];
  if (d.matched_text) kv.push(["matched", d.matched_text]);
  for (const [k, v] of Object.entries(d.extracted ?? {})) kv.push([k, typeof v === "string" ? v : JSON.stringify(v)]);
  kv.push(["confidence", String(d.confidence)]);
  const workflow = rule?.workflow;
  return `<li class="tt-det" data-sev="${d.severity}"><p class="tt-det-head"><span class="tt-sev">${d.severity}</span><code>${esc(d.rule_id)}</code></p>${
    rule ? `<p class="tt-desc">${esc(rule.description)}</p>` : ""
  }<dl class="tt-kv">${kv
    .map(([k, v]) => `<div><dt>${esc(k)}</dt><dd>${k === "confidence" ? v : quote(v, 90)}</dd></div>`)
    .join("")}</dl><p class="tt-wf">${workflow ? `Starts <code>${esc(workflow)}</code> under <code>--auto-handle</code>` : "No workflow: the event is recorded for you and your scripts."}</p></li>`;
}

const micros = (us: number) =>
  us < 10 ? `${us.toFixed(1)} µs` : us < 1000 ? `${Math.round(us)} µs` : `${(us / 1000).toFixed(1)} ms`;


function detection(d: Detection) {
  const r = d.rule;
  const kv: [string, string][] = [];
  if (d.matched) kv.push(["matched", d.matched]);
  for (const [k, v] of Object.entries(d.extracted)) kv.push([k, v]);
  kv.push(["confidence", String(d.confidence)]);
  return `<li class="tt-det" data-sev="${r.severity}"><p class="tt-det-head"><span class="tt-sev">${r.severity}</span><code>${esc(r.id)}</code></p><p class="tt-desc">${esc(r.description)}</p><dl class="tt-kv">${kv
    .map(([k, v]) => `<div><dt>${esc(k)}</dt><dd>${k === "confidence" ? v : quote(v, 90)}</dd></div>`)
    .join("")}</dl><p class="tt-wf">${r.workflow ? `Starts <code>${esc(r.workflow)}</code> under <code>--auto-handle</code>` : "No workflow: the event is recorded for you and your scripts."}</p></li>`;
}

/** The result in one line: shown above the stages, and read out by a live region once typing settles. */
export function summary(res: Result) {
  const n = res.detections.length;
  return !res.passed
    ? "No anchor appears, so no rule runs."
    : n
      ? `${plural(n, "detection")}: ${res.detections.map((d) => d.rule.id).join(", ")}.`
      : `${plural(res.candidates.length, "candidate rule")}, no detection.`;
}

export function result(res: Result, anchors: number) {
  const n = res.detections.length;
  const hit = res.candidates.map((c) => c.anchor).filter((a, i, all) => all.indexOf(a) === i);
  const stage1 = res.passed
    ? `<p>At least one of the pack’s ${anchors} anchors appears: ${hit
        .slice(0, 3)
        .map((a) => `<q>${quote(a, 40)}</q>`)
        .join(", ")}${hit.length > 3 ? ` and ${hit.length - 3} more` : ""}.</p>`
    : `<p>None of the pack’s ${anchors} anchors appears, so no rule is a candidate and no regex runs.</p>`;
  const cands = res.candidates
    .map(
      (c) =>
        `<li class="tt-cand ${c.regex}"><code>${esc(c.rule.id)}</code><span class="tt-anchor">on <q>${quote(c.anchor, 34)}</q></span><span class="tt-re">${
          c.regex === "match" ? "regex matched" : c.regex === "miss" ? "regex missed" : c.regex === "none" ? "no regex: the anchor decides" : "regex not run"
        }</span></li>`,
    )
    .join("");
  const stage2 = res.passed
    ? `<p>Rules with an anchor in the text: ${res.candidates.length}. Each one then runs its confirming regex.</p><ul class="tt-cands">${cands}</ul>`
    : `<p class="tt-skip">Skipped.</p>`;
  const stage3 = n
    ? `<ul class="tt-dets">${res.detections.map(detection).join("")}</ul>`
    : `<p class="${res.passed ? "" : "tt-skip"}">${res.passed ? "Every candidate’s regex missed, so nothing is recorded. A keyword alone does not make an event." : "Skipped."}</p>`;
  return `<ol class="tt-stages">
<li class="tt-stage ${res.passed ? "pass" : "stop"}"><span class="tt-n">1</span><div><h4>Anchor search</h4>${stage1}</div></li>
<li class="tt-stage ${res.passed ? (res.candidates.length ? "pass" : "stop") : "off"}"><span class="tt-n">2</span><div><h4>Candidates, then regex</h4>${stage2}</div></li>
<li class="tt-stage ${n ? "pass" : res.passed ? "stop" : "off"}"><span class="tt-n">3</span><div><h4>Detections</h4>${stage3}</div></li></ol>`;
}

export default async function mount(root: HTMLElement) {
  const data = (await (await fetch(root.dataset.detect!)).json()) as DetectData;
  const engine = new Engine(data.rules);
  const fixtures = new Map(data.corpus.map((f) => [f.id, f]));
  const text = root.querySelector<HTMLTextAreaElement>("[data-text]")!;
  const select = root.querySelector<HTMLSelectElement>("[data-sample]")!;
  const expectBox = root.querySelector<HTMLElement>("[data-expect]")!;
  const out = root.querySelector<HTMLElement>("[data-out]")!;
  const sum = root.querySelector<HTMLElement>("[data-sum]")!;
  // The summary on screen follows every keystroke; a screen reader hears it once the text has settled.
  const said = root.querySelector<HTMLElement>("[data-said]")!;
  let saying = 0;
  const chips = [...root.querySelectorAll<HTMLButtonElement>("[data-fixture]")];
  let expect: string[] | undefined = fixtures.get(select.value)?.expect;
  // Text typed before the data arrived is the reader's own, with no recorded answer to compare.
  const own = text.value !== text.defaultValue;
  if (own) {
    expect = undefined;
    select.value = "";
    for (const c of chips) c.setAttribute("aria-pressed", "false");
  }

  // FrankenTerm's own engine, compiled to WebAssembly. The port above draws the stages; the detections, the summary and
  // the comparison with the recorded answer come from the real engine once it has loaded.
  const real = root.querySelector<HTMLElement>("[data-real]")!;
  const rulesById = new Map(data.rules.map((r) => [r.id, r]));
  const wasm = loadEngine(root.dataset.engine!).catch((error) => {
    console.error("The WebAssembly engine did not load", error);
    real.textContent = "The WebAssembly engine did not load; the port’s answer is shown.";
    return null;
  });
  let generation = 0;

  const run = () => {
    const res = engine.detect(text.value);
    sum.textContent = summary(res);
    clearTimeout(saying);
    saying = window.setTimeout(() => {
      if (said.textContent !== sum.textContent) said.textContent = sum.textContent;
    }, 900);
    out.innerHTML = result(res, engine.anchors.length);
    expectBox.innerHTML = verdict(
      res.detections.map((d) => d.rule.id),
      expect,
    );
    const mine = ++generation;
    const input = text.value;
    const recorded = expect;
    void wasm.then(async (w) => {
      if (!w) return;
      const got = await w.detect(input).catch((error) => {
        // The port's answer is already on screen; leave it there.
        console.error("The WebAssembly engine refused this text", error);
        return null;
      });
      if (!got || mine !== generation) return;
      const n = got.detections.length;
      sum.textContent = n ? `${plural(n, "detection")}: ${got.detections.map((d) => d.rule_id).join(", ")}.` : summary(res);
      // One call is shorter than the browser's clock can see (Chrome rounds it to 100 µs on this page), so the time
      // shown is the module's own average over enough runs to add up to a few milliseconds.
      const us = real.querySelector<HTMLElement>("[data-us]");
      if (us) {
        const runs = Math.max(20, Math.min(2000, Math.round(400_000 / Math.max(64, input.length))));
        const b = await w.bench(input, runs, "detect").catch(() => null);
        if (b && mine === generation && b.elapsed_us > 0) {
          us.textContent = ` · ${micros(b.elapsed_us / b.iterations)} a run`;
          us.classList.remove("tt-pending");
        }
      }
      const stage = out.querySelector<HTMLElement>(".tt-stage:last-child > div");
      if (stage)
        stage.innerHTML = `<h4>Detections</h4>${
          n
            ? `<ul class="tt-dets">${got.detections.map((d) => realDetection(d, rulesById.get(d.rule_id))).join("")}</ul>`
            : `<p>${res.passed ? "Every candidate’s regex missed, so nothing is recorded. A keyword alone does not make an event." : "No rule is a candidate, so nothing is recorded."}</p>`
        }`;
      real.dataset.on = "";
      expectBox.innerHTML = verdict(
        got.detections.map((d) => d.rule_id),
        recorded,
      );
    });
  };
  const load = (id: string) => {
    const f = fixtures.get(id);
    if (!f) return;
    text.value = f.text;
    expect = f.expect;
    select.value = id;
    for (const c of chips) c.setAttribute("aria-pressed", String(c.dataset.fixture === id));
    run();
  };

  let queued = 0;
  text.addEventListener("input", () => {
    expect = undefined;
    select.value = "";
    for (const c of chips) c.setAttribute("aria-pressed", "false");
    clearTimeout(queued);
    queued = window.setTimeout(run, 90);
  });
  select.addEventListener("change", () => load(select.value));
  for (const c of chips) c.addEventListener("click", () => load(c.dataset.fixture!));
  document.addEventListener("ft:try", (e) => {
    const id = (e as CustomEvent<{ fixture: string }>).detail.fixture;
    load(id);
    root.scrollIntoView({ behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth", block: "start" });
    text.focus({ preventScroll: true });
  });
  select.disabled = false;
  for (const c of chips) c.disabled = false;
  root.dataset.loaded = "";
  // A rule chosen in the catalogue before this figure had its data.
  const waiting = document.documentElement.dataset.ftTry;
  if (waiting) {
    delete document.documentElement.dataset.ftTry;
    load(waiting);
    text.focus({ preventScroll: true });
  } else run();
  // The server drew the first sample with the port; this run redraws it the same way, then lets the real engine answer.
}
