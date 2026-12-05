/**
 * The capture loop in miniature. A pane prints lines; each poll reads the pane's last few lines and passes the read to
 * a line-for-line port of `extract_delta` in crates/frankenterm-core/src/ingest.rs. The same module draws the frame the
 * server sends and every frame after it, so the two cannot disagree.
 */

/* ---------- The port of extract_delta (legacy search arm) ---------- */

/** ingest.rs MIN_PLAUSIBLE_OVERLAP_BYTES. */
const MIN_PLAUSIBLE_OVERLAP_BYTES = 8;
/** runtime.rs RuntimeConfig::default().overlap_size. */
export const OVERLAP_SIZE = 1_048_576;

export type Delta = { kind: "content"; text: string } | { kind: "none" } | { kind: "gap"; reason: string; text: string };

const utf8 = new TextEncoder();
const bytes = (s: string) => utf8.encode(s);
export const size = (s: string) => bytes(s).length;

/** A short border has to carry something other than whitespace, and be more than one byte. */
function plausible(overlap: Uint8Array) {
  if (overlap.length >= MIN_PLAUSIBLE_OVERLAP_BYTES) return true;
  return overlap.length >= 2 && overlap.some((b) => b !== 0x20 && b !== 0x09 && b !== 0x0a && b !== 0x0c && b !== 0x0d);
}
const isBoundary = (b: Uint8Array, i: number) => i === 0 || i === b.length || (b[i]! & 0xc0) !== 0x80;
const equal = (a: Uint8Array, b: Uint8Array) => a.length === b.length && a.every((v, i) => v === b[i]);

export function extractDelta(previous: string, current: string, overlapSize = OVERLAP_SIZE): Delta {
  if (previous === current) return { kind: "none" };
  if (previous === "") return { kind: "content", text: current };
  if (current.length > previous.length && current.startsWith(previous)) {
    return { kind: "content", text: current.slice(previous.length) };
  }
  if (current === "") return { kind: "gap", reason: "current_empty", text: "" };
  if (overlapSize === 0) return { kind: "gap", reason: "overlap_size_zero", text: current };
  const prev = bytes(previous);
  const cur = bytes(current);
  const max = Math.min(overlapSize, prev.length, cur.length);
  const reason = max < Math.min(prev.length, cur.length) ? "overlap_window_exhausted" : "overlap_not_found";
  let start = prev.length - max;
  while (start < prev.length && !isBoundary(prev, start)) start++;
  const window = prev.subarray(start);
  // Candidates from left to right: the first full match is the longest border.
  for (let pos = 0; pos < window.length; pos++) {
    if (window[pos] !== cur[0] || !isBoundary(window, pos)) continue;
    const len = window.length - pos;
    if (len > cur.length || !isBoundary(cur, len)) continue;
    if (!equal(window.subarray(pos), cur.subarray(0, len))) continue;
    if (!plausible(cur.subarray(0, len))) return { kind: "gap", reason: "overlap_implausible", text: current };
    const rest = new TextDecoder().decode(cur.subarray(len));
    if (rest === "") return { kind: "gap", reason: "content_changed_without_append", text: current };
    return { kind: "content", text: rest };
  }
  return { kind: "gap", reason, text: current };
}

/* ---------- A pane and its polls ---------- */

/** How many lines one capture reads in this miniature. ft reads far more; the logic is the same. */
export const WINDOW = 6;
const TAPE = 15;

export type Scenario = "steady" | "burst" | "clear" | "idle";
export const SCENARIOS: [Scenario, string][] = [
  ["steady", "Prints 2 lines"],
  ["burst", "Prints 9 lines"],
  ["clear", "Is cleared"],
  ["idle", "Prints nothing"],
];

interface Row {
  text: string;
  clear?: boolean;
}
interface Poll {
  seq: number;
  delta: Delta;
  read: number;
  stored: number;
  /** Tape indices of the previous and this capture. */
  prev: number[];
  cur: number[];
  /** Tape indices this poll stored as new text. */
  fresh: number[];
  missed: number[];
  overlap: number;
}
export interface State {
  rows: Row[];
  n: number;
  last: string;
  lastRows: number[];
  seq: number;
  polls: Poll[];
  read: number;
  stored: number;
}

const ROUTES = ["/api/items", "/api/cart", "/api/user", "/api/search", "/api/orders"];
function print(s: State, count: number) {
  for (let k = 0; k < count; k++) {
    const i = s.n++;
    const route = ROUTES[i % ROUTES.length]!;
    const method = i % 4 === 1 ? "POST" : "GET ";
    s.rows.push({ text: `${method} ${route}?page=${i} 200 ${3 + ((i * 7) % 19)}ms` });
  }
}

/** What one capture reads: the last WINDOW lines since the most recent clear, newline-terminated. */
function capture(s: State) {
  let from = s.rows.length;
  let taken = 0;
  while (from > 0 && taken < WINDOW && !s.rows[from - 1]!.clear) {
    from--;
    taken++;
  }
  const idx = Array.from({ length: s.rows.length - from }, (_, k) => from + k);
  return { idx, text: idx.map((i) => s.rows[i]!.text + "\n").join("") };
}

export function start(): State {
  const s: State = { rows: [], n: 0, last: "", lastRows: [], seq: 0, polls: [], read: 0, stored: 0 };
  // Enough history to fill the tape, so the first frame has no empty rows.
  print(s, TAPE - 2);
  poll(s);
  happen(s, "steady");
  poll(s);
  return s;
}

export function happen(s: State, what: Scenario) {
  if (what === "steady") print(s, 2);
  if (what === "burst") print(s, 9);
  if (what === "clear") {
    s.rows.push({ text: "", clear: true });
    s.rows.push({ text: "" });
    s.rows.push({ text: "$ npm run dev" });
  }
}

export function poll(s: State) {
  const { idx, text } = capture(s);
  const delta = extractDelta(s.last, text);
  const stored = delta.kind === "none" ? 0 : size(delta.text);
  let fresh: number[] = [];
  let overlap = 0;
  if (delta.kind === "content") {
    // Rows whose text lies in the stored tail.
    const from = text.length - delta.text.length;
    let at = 0;
    for (const i of idx) {
      const end = at + s.rows[i]!.text.length + 1;
      if (end > from) fresh.push(i);
      at = end;
    }
    overlap = size(text.slice(0, from));
  }
  if (delta.kind === "gap") fresh = idx;
  // Lines printed after the previous capture that this capture no longer reaches.
  const after = s.lastRows.length ? s.lastRows.at(-1)! + 1 : 0;
  const missed: number[] = [];
  if (delta.kind === "gap" && s.lastRows.length) {
    for (let i = after; i < (idx[0] ?? s.rows.length); i++) if (!s.rows[i]!.clear) missed.push(i);
  }
  s.seq++;
  s.read += size(text);
  s.stored += stored;
  s.polls.push({ seq: s.seq, delta, read: size(text), stored, prev: s.lastRows, cur: idx, fresh, missed, overlap });
  s.last = text;
  s.lastRows = idx;
}

/* ---------- Drawing ---------- */

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
const n = (v: number) => v.toLocaleString("en-US");
const lines = (k: number) => `${k} line${k === 1 ? "" : "s"}`;

function verdict(p: Poll) {
  const d = p.delta;
  if (p.seq === 1) return { cls: "content", head: "First capture", text: `Nothing to compare with yet, so the whole read is stored: ${n(p.stored)} B.` };
  if (d.kind === "none") return { cls: "none", head: "No change", text: "This read matches the last one byte for byte. Nothing is stored." };
  if (d.kind === "content") {
    return {
      cls: "content",
      head: "Delta",
      text: `The end of the last read matches the start of this one (${n(p.overlap)} B of overlap). Only the new ${lines(p.fresh.length)} are stored: ${n(p.stored)} B of the ${n(p.read)} B read.`,
    };
  }
  const why =
    d.reason === "overlap_implausible"
      ? "The only overlap is a newline, and one byte of whitespace is no evidence that the reads are continuous."
      : d.reason === "overlap_not_found"
        ? "No part of the last read lines up with the start of this one."
        : "The reads do not line up.";
  const lost = p.missed.length ? ` ${lines(p.missed.length)} printed between the polls were never read, and the gap says so.` : "";
  return {
    cls: "gap",
    head: "Gap",
    text: `${why} ft stores this whole read, ${n(p.stored)} B, with a gap record.${lost}`,
  };
}

export function render(s: State) {
  const p = s.polls.at(-1)!;
  const first = Math.max(0, s.rows.length - TAPE);
  const pad = TAPE - (s.rows.length - first);
  const prev = new Set(p.prev);
  const cur = new Set(p.cur);
  const fresh = new Set(p.fresh);
  const missed = new Set(p.missed);
  const gap = p.delta.kind === "gap";
  let tape = "";
  for (let k = 0; k < pad; k++) tape += `<li class="dl-row pad" aria-hidden="true"></li>`;
  for (let i = first; i < s.rows.length; i++) {
    const r = s.rows[i]!;
    if (r.clear) {
      tape += `<li class="dl-row clear"><span class="dl-g"></span><span class="dl-t">screen cleared</span></li>`;
      continue;
    }
    const cls = [
      prev.has(i) ? "in-prev" : "",
      cur.has(i) ? "in-cur" : "",
      fresh.has(i) ? (gap ? "snap" : "new") : "",
      missed.has(i) ? "missed" : "",
    ]
      .filter(Boolean)
      .join(" ");
    const tag = fresh.has(i) && !gap ? "new" : missed.has(i) ? "not read" : "";
    tape += `<li class="dl-row ${cls}"><span class="dl-g"><i></i><i></i></span><span class="dl-t">${esc(r.text) || "&nbsp;"}</span>${tag ? `<span class="dl-tag">${tag}</span>` : ""}</li>`;
  }
  const v = verdict(p);
  const reason = p.delta.kind === "gap" ? `<code>${esc(p.delta.reason)}</code>` : "";
  const log = s.polls
    .slice(-5)
    .reverse()
    .map((q) => {
      const kind = q.seq === 1 ? "first" : q.delta.kind === "content" ? "delta" : q.delta.kind === "gap" ? "gap" : "none";
      const what = q.delta.kind === "gap" ? q.delta.reason : q.delta.kind === "none" ? "no change" : lines(q.fresh.length);
      return `<li class="dl-seg ${kind}"><span class="dl-seq">#${q.seq}</span><span class="dl-kind">${kind === "first" ? "delta" : kind}</span><span class="dl-what">${esc(what)}</span><span class="dl-b">${q.stored ? `${n(q.stored)} B` : "0 B"}</span></li>`;
    })
    .join("");
  return `<div class="dl-pane"><p class="dl-label"><span>The pane</span><span class="dl-key"><i class="k-prev"></i>last read<i class="k-cur"></i>this read</span></p><ol class="dl-tape" aria-label="The pane's output, oldest first">${tape}</ol></div>
<div class="dl-side"><div class="dl-verdict ${v.cls}"><p class="dl-head"><b>Poll ${p.seq}: ${v.head}</b>${reason}</p><p>${v.text}</p></div>
<ol class="dl-log" aria-label="Segments stored, newest first">${log}</ol>
<div class="dl-sum"><p><small>Read</small><b>${n(s.read)} B</b></p><p><small>Stored</small><b>${n(s.stored)} B</b></p><p><small>Polls</small><b>${s.seq}</b></p></div></div>`;
}

/* ---------- The figure ---------- */

export default function mount(root: HTMLElement) {
  const view = root.querySelector<HTMLElement>(".dl-view")!;
  const group = root.querySelector<HTMLElement>('[data-seg="between"]')!;
  const again = root.querySelector<HTMLButtonElement>("[data-poll]")!;
  const reset = root.querySelector<HTMLButtonElement>("[data-reset]")!;
  // The view is redrawn whole, so the verdict is announced from a live region that stays in place.
  const said = root.querySelector<HTMLElement>("[data-said]")!;
  let s = start();
  let chosen: Scenario = "steady";
  const draw = (announce = true) => {
    view.innerHTML = render(s);
    // The headline, the gap's reason code if any, and the explanation, as separate sentences.
    const parts = [".dl-head b", ".dl-head code", ".dl-head + p"].map((q) => view.querySelector(q)?.textContent?.trim());
    said.textContent = announce ? parts.filter(Boolean).join(". ") : "";
  };
  const pick = (v: Scenario) => {
    chosen = v;
    for (const b of group.querySelectorAll("button")) b.setAttribute("aria-pressed", String(b.dataset.v === v));
  };
  group.addEventListener("click", (e) => {
    const b = (e.target as Element).closest<HTMLButtonElement>("button");
    if (!b) return;
    pick(b.dataset.v as Scenario);
    happen(s, chosen);
    poll(s);
    draw();
  });
  again.addEventListener("click", () => {
    happen(s, chosen);
    poll(s);
    draw();
  });
  reset.addEventListener("click", () => {
    s = start();
    pick("steady");
    draw(false);
  });
  again.disabled = false;
  reset.disabled = false;
}
