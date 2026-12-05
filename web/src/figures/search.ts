/**
 * `ft search` in the browser, over a fixed sample of captured pane output.
 *
 * Semantic mode is a port of `HashEmbedder` (crates/frankenterm-core/src/search/hash_embedder.rs): 128 dimensions,
 * FNV-1a over every three- and four-character window of the lowercased text, a sign from bit 32, then L2
 * normalisation. Hybrid mode fuses both rankings the way storage.rs does, `1 / (k + rank + 1)` per lane with k = 60.
 * Lexical mode re-creates SQLite FTS5 with `tokenize='porter unicode61'` and its BM25 (k1 = 1.2, b = 0.75) for plain
 * word queries; SQLite's own ordering can differ in edge cases.
 */
import { $, $$, seg } from "./lib";

export type Mode = "lexical" | "semantic" | "hybrid";
export interface Segment {
  id: number;
  pane: number;
  agent: "claude-code" | "codex" | "gemini" | "shell";
  at: string;
  text: string;
}

/** Captured output from one night: a migration drops a table at 02:14 and the other panes feel it. */
export const SEGMENTS: Segment[] = [
  { id: 1, pane: 4, agent: "shell", at: "01:58", text: "git checkout -b chore/drop-legacy-sessions" },
  { id: 2, pane: 12, agent: "claude-code", at: "02:02", text: "cargo build --release: Finished `release` profile in 3m 12s" },
  { id: 3, pane: 9, agent: "gemini", at: "02:05", text: "✦ Reading 14 files in src/auth" },
  { id: 4, pane: 7, agent: "codex", at: "02:08", text: "Planning: remove unused tables listed in docs/db/cleanup.md" },
  { id: 5, pane: 7, agent: "codex", at: "02:09", text: "Running migration 0042_drop_legacy_sessions against postgres://localhost/app_dev" },
  { id: 6, pane: 7, agent: "codex", at: "02:10", text: "Deleting rows older than 90 days from sessions_archive (1.2M rows)" },
  { id: 7, pane: 3, agent: "claude-code", at: "02:11", text: "⏺ Update(src/auth/session.ts) ⎿ Updated 6 lines" },
  { id: 8, pane: 3, agent: "claude-code", at: "02:12", text: "Do you want to make this edit to session.ts? ❯ 1. Yes  2. No" },
  { id: 9, pane: 12, agent: "claude-code", at: "02:12", text: "error[E0308]: mismatched types: expected `SessionToken`, found `String`" },
  { id: 10, pane: 9, agent: "gemini", at: "02:13", text: "✦ The auth tests load their fixtures from the legacy_sessions table." },
  { id: 11, pane: 7, agent: "codex", at: "02:14", text: "DROP TABLE legacy_sessions CASCADE;" },
  { id: 12, pane: 7, agent: "codex", at: "02:14", text: "NOTICE: drop cascades to 3 other objects: sessions_user_fk, sessions_token_idx, audit_sessions_view" },
  { id: 13, pane: 7, agent: "codex", at: "02:15", text: "Migration 0042 applied in 412 ms. 1 table dropped." },
  { id: 14, pane: 3, agent: "claude-code", at: "02:16", text: 'Error: relation "legacy_sessions" does not exist (SQLSTATE 42P01)' },
  { id: 15, pane: 3, agent: "claude-code", at: "02:16", text: "FAIL tests/auth/session_refresh.test.ts > refreshes an expired session token" },
  { id: 16, pane: 3, agent: "claude-code", at: "02:17", text: "Tests: 12 failed, 188 passed, 200 total (41.2 s)" },
  { id: 17, pane: 12, agent: "claude-code", at: "02:18", text: "Connection refused: postgres://localhost:5432 (is the server running?)" },
  { id: 18, pane: 12, agent: "claude-code", at: "02:19", text: "Retrying the database connection in 5 s (attempt 3 of 10)" },
  { id: 19, pane: 3, agent: "claude-code", at: "02:20", text: "The session tests are failing after the migration: fixture rows are missing." },
  { id: 20, pane: 9, agent: "gemini", at: "02:21", text: "Usage limit reached for all Pro models" },
  { id: 21, pane: 7, agent: "codex", at: "02:22", text: "You've hit your usage limit. Try again at 08:00 UTC." },
  { id: 22, pane: 3, agent: "claude-code", at: "02:23", text: "rate limit reached; try again in 15 minutes" },
  { id: 23, pane: 9, agent: "gemini", at: "02:24", text: "✦ Waiting for the quota to reset before continuing the auth refactor" },
  { id: 24, pane: 4, agent: "shell", at: "02:25", text: "git push origin chore/drop-legacy-sessions" },
  { id: 25, pane: 4, agent: "shell", at: "02:26", text: "remote: Create a pull request for 'chore/drop-legacy-sessions' on GitHub" },
  { id: 26, pane: 12, agent: "claude-code", at: "02:27", text: "Conversation compacted (ctrl+o for history)" },
  { id: 27, pane: 7, agent: "codex", at: "02:28", text: "Token usage: total=48,210 input=41,077 (+ 30,112 cached) output=7,133" },
  { id: 28, pane: 4, agent: "shell", at: "02:29", text: "pg_dump: last backup is app_dev-2026-12-03.sql (4.1 GB)" },
  { id: 29, pane: 4, agent: "shell", at: "02:30", text: 'psql: FATAL: database "app_dev" is being accessed by other users' },
  { id: 30, pane: 12, agent: "claude-code", at: "02:31", text: "Session ended. Goodbye!" },
];

/**
 * Each shows one difference: an exact string; a phrase only lexical takes literally (semantic also finds the usage
 * limits); three words no one segment holds, so lexical finds nothing; and stemming, which matches “failing” to
 * “FAIL” and “failed”.
 */
export const PRESETS = ["DROP TABLE", "rate limit", "database connection refused", "tests failing"];

/* ---------- Lexical: FTS5 'porter unicode61' and bm25() ---------- */

/** Both lanes measure text in UTF-8 bytes, as SQLite and Rust do. */
const utf8 = new TextEncoder();
/** unicode61's token characters: everything but separators and punctuation, here letters, marks, numbers, private use. */
const TOKEN = /[\p{L}\p{M}\p{N}\p{Co}]+/gu;
/**
 * A token as unicode61 indexes it: lower case, and with its default remove_diacritics 1, Latin letters lose their
 * accents ("sessión" is "session"). Marks in other scripts stay.
 */
const fold = (w: string) =>
  w
    .toLowerCase()
    .normalize("NFD")
    .replace(/(\p{Script=Latin})\p{M}+/gu, "$1")
    .normalize("NFC");
export const words = (s: string) => (s.match(TOKEN) ?? []).map(fold).filter(Boolean);

const STEP2: Record<string, string> = {
  ational: "ate", tional: "tion", enci: "ence", anci: "ance", izer: "ize", bli: "ble", alli: "al", entli: "ent", eli: "e",
  ousli: "ous", ization: "ize", ation: "ate", ator: "ate", alism: "al", iveness: "ive", fulness: "ful", ousness: "ous",
  aliti: "al", iviti: "ive", biliti: "ble", logi: "log",
};
const STEP3: Record<string, string> = { icate: "ic", ative: "", alize: "al", iciti: "ic", ical: "ic", ful: "", ness: "" };
const C = "[^aeiou][^aeiouy]*";
const V = "[aeiouy][aeiou]*";
const MGR0 = new RegExp(`^(${C})?${V}${C}`);
const MEQ1 = new RegExp(`^(${C})?${V}${C}(${V})?$`);
const MGR1 = new RegExp(`^(${C})?${V}${C}${V}${C}`);
const VOWEL = new RegExp(`^(${C})?[aeiouy]`);
const CVC = new RegExp(`^${C}[aeiouy][^aeiouwxy]$`);

/** Porter's 1980 stemmer, as SQLite's porter tokenizer applies it: to every token of 3 to 64 bytes. */
export function stem(word: string) {
  const bytes = utf8.encode(word).length;
  if (bytes < 3 || bytes > 64) return word;
  let w = word;
  const y = w[0] === "y";
  if (y) w = "Y" + w.slice(1);
  let m: RegExpExecArray | null;
  if ((m = /^(.+?)(ss|i)es$/.exec(w))) w = m[1]! + m[2]!;
  else if ((m = /^(.+?)([^s])s$/.exec(w))) w = m[1]! + m[2]!;
  if ((m = /^(.+?)eed$/.exec(w))) {
    if (MGR0.test(m[1]!)) w = w.slice(0, -1);
  } else if ((m = /^(.+?)(ed|ing)$/.exec(w)) && VOWEL.test(m[1]!)) {
    w = m[1]!;
    if (/(at|bl|iz)$/.test(w)) w += "e";
    else if (/([^aeiouylsz])\1$/.test(w)) w = w.slice(0, -1);
    else if (CVC.test(w)) w += "e";
  }
  if ((m = /^(.+?)y$/.exec(w)) && VOWEL.test(m[1]!)) w = m[1]! + "i";
  if ((m = /^(.+?)(ational|tional|enci|anci|izer|bli|alli|entli|eli|ousli|ization|ation|ator|alism|iveness|fulness|ousness|aliti|iviti|biliti|logi)$/.exec(w)) && MGR0.test(m[1]!))
    w = m[1]! + STEP2[m[2]!];
  if ((m = /^(.+?)(icate|ative|alize|iciti|ical|ful|ness)$/.exec(w)) && MGR0.test(m[1]!)) w = m[1]! + STEP3[m[2]!];
  if ((m = /^(.+?)(al|ance|ence|er|ic|able|ible|ant|ement|ment|ent|ou|ism|ate|iti|ous|ive|ize)$/.exec(w))) {
    if (MGR1.test(m[1]!)) w = m[1]!;
  } else if ((m = /^(.+?)(s|t)(ion)$/.exec(w)) && MGR1.test(m[1]! + m[2]!)) w = m[1]! + m[2]!;
  if ((m = /^(.+?)e$/.exec(w)) && (MGR1.test(m[1]!) || (MEQ1.test(m[1]!) && !CVC.test(m[1]!)))) w = m[1]!;
  if (/ll$/.test(w) && MGR1.test(w)) w = w.slice(0, -1);
  if (y) w = "y" + w.slice(1);
  return w;
}
export const terms = (s: string) => words(s).map(stem);

export interface Index {
  docs: { seg: Segment; terms: string[]; vector: Float32Array }[];
  avg: number;
}
export function index(segments = SEGMENTS): Index {
  const docs = segments.map((seg) => ({ seg, terms: terms(seg.text), vector: embed(seg.text) }));
  return { docs, avg: docs.reduce((n, d) => n + d.terms.length, 0) / docs.length };
}

/** Rows holding every query term, ordered as `ORDER BY bm25 ASC, captured_at ASC, id ASC`. */
function lexical(ix: Index, query: string[]) {
  const unique = [...new Set(query)];
  if (!unique.length) return [];
  const n = ix.docs.length;
  const idf = unique.map((t) => {
    const hit = ix.docs.filter((d) => d.terms.includes(t)).length;
    const v = Math.log((n - hit + 0.5) / (hit + 0.5));
    return v <= 0 ? 1e-6 : v;
  });
  return ix.docs
    .filter((d) => unique.every((t) => d.terms.includes(t)))
    .map((d) => {
      let s = 0;
      unique.forEach((t, i) => {
        const f = d.terms.filter((x) => x === t).length;
        s += (idf[i]! * (f * 2.2)) / (f + 1.2 * (1 - 0.75 + (0.75 * d.terms.length) / ix.avg));
      });
      return { doc: d, score: -s };
    })
    .sort((a, b) => a.score - b.score || a.doc.seg.at.localeCompare(b.doc.seg.at) || a.doc.seg.id - b.doc.seg.id);
}

/* ---------- Semantic: fnv1a-hash-128 ---------- */

const OFFSET = 0xcbf29ce484222325n;
const PRIME = 0x100000001b3n;
const MASK = 0xffffffffffffffffn;
const fnv1a = (bytes: Uint8Array) => {
  let h = OFFSET;
  for (const b of bytes) h = ((h ^ BigInt(b)) * PRIME) & MASK;
  return h;
};
export function embed(text: string, dimension = 128) {
  const v = new Float32Array(dimension);
  const chars = [...text.toLowerCase()];
  for (let n = 3; n <= 4; n++) {
    for (let i = 0; i + n <= chars.length; i++) {
      const h = fnv1a(utf8.encode(chars.slice(i, i + n).join("")));
      v[Number(h % BigInt(dimension))]! += (h >> 32n) & 1n ? -1 : 1;
    }
  }
  const norm = Math.hypot(...v);
  if (norm > 1.1920929e-7) for (let i = 0; i < dimension; i++) v[i]! /= norm;
  return v;
}
function semantic(ix: Index, query: string) {
  const q = embed(query);
  const qn = Math.hypot(...q);
  const out: { doc: Index["docs"][number]; score: number }[] = [];
  for (const doc of ix.docs) {
    const dn = Math.hypot(...doc.vector);
    if (qn * dn <= 1.1920929e-7) continue;
    let dot = 0;
    for (let i = 0; i < q.length; i++) dot += q[i]! * doc.vector[i]!;
    out.push({ doc, score: dot / (qn * dn) });
  }
  return out.sort((a, b) => b.score - a.score || a.doc.seg.id - b.doc.seg.id);
}

/* ---------- Fusion ---------- */

export const RRF_K = 60;
export interface Hit {
  seg: Segment;
  score: number;
  lexical?: { rank: number; bm25: number; part: number };
  semantic?: { rank: number; cosine: number; part: number };
}
export interface Answer {
  mode: Mode;
  hits: Hit[];
  lexicalCount: number;
  semanticCount: number;
  /** Hybrid asked for, but the semantic lane had nothing to give, so ft ran it as lexical. */
  fellBack: boolean;
  /** FTS5 would refuse the query, so ft's lexical lane, and with it the whole search, fails. */
  refused: boolean;
  terms: string[];
  query: string;
}

/**
 * Whether FTS5 would refuse the query, which ft hands to it unchanged (validate_fts_query_backend in storage.rs).
 * Outside "double quotes" FTS5 takes words of ASCII letters, digits, _ and any non-ASCII character, with + ( ) ^ and
 * a trailing * as syntax; other ASCII punctuation is an error (- and : name columns, which do not exist), as is an
 * unclosed quote or a query that opens with NOT. Checked against SQLite's FTS5.
 */
export function refused(query: string) {
  if ((query.match(/"/g)?.length ?? 0) % 2) return true;
  const outside = query.replace(/"[^"]*"/g, " ");
  return /^\s*NOT\b/.test(outside) || /[^A-Za-z0-9_\s+()^*\u0080-\u{10FFFF}]/u.test(outside);
}

/** One `ft search` call. Lanes are cut the way storage.rs cuts them: lexical to 4 × limit, semantic to limit. */
export function search(ix: Index, raw: string, mode: Mode, limit = 6): Answer {
  // Trimmed once, so both lanes see the query the figure shows in its `ft search` line.
  const query = raw.trim();
  if (mode !== "semantic" && query && refused(query)) {
    return { mode, hits: [], lexicalCount: 0, semanticCount: 0, fellBack: false, refused: true, terms: [], query };
  }
  const q = terms(query);
  const lex = mode === "semantic" ? [] : lexical(ix, q).slice(0, limit * 4);
  const sem = mode === "lexical" ? [] : semantic(ix, query).slice(0, limit);
  const fellBack = mode === "hybrid" && !sem.length;
  const by = new Map<number, Hit>();
  const add = (id: number, seg: Segment) => by.get(id) ?? by.set(id, { seg, score: 0 }).get(id)!;
  lex.forEach((r, rank) => {
    const h = add(r.doc.seg.id, r.doc.seg);
    // Run as lexical, ft keeps each hit's reciprocal rank as its score (reciprocal_rank_score in storage.rs).
    const part = fellBack ? 1 / (rank + 1) : 1 / (RRF_K + rank + 1);
    h.lexical = { rank, bm25: -r.score, part };
    h.score += part;
  });
  sem.forEach((r, rank) => {
    const h = add(r.doc.seg.id, r.doc.seg);
    const part = 1 / (RRF_K + rank + 1);
    h.semantic = { rank, cosine: r.score, part };
    h.score += part;
  });
  const hits = [...by.values()].sort((a, b) => b.score - a.score || a.seg.id - b.seg.id).slice(0, limit);
  return { mode, hits, lexicalCount: lex.length, semanticCount: sem.length, fellBack, refused: false, terms: q, query };
}

/* ---------- Markup, shared with the build ---------- */

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
const AGENT: Record<Segment["agent"], string> = { "claude-code": "#f0a875", codex: "#a5b4fc", gemini: "#7dd3fc", shell: "#86efac" };

/** The segment's text with each word that matched a query term picked out. */
function marked(text: string, q: string[]) {
  if (!q.length) return esc(text);
  return text
    .split(/([\p{L}\p{M}\p{N}\p{Co}]+)/u)
    .map((part, i) => (i % 2 && q.includes(stem(fold(part))) ? `<mark>${esc(part)}</mark>` : esc(part)))
    .join("");
}
const fixed = (v: number, d: number) => v.toFixed(d).replace("-", "−");

/** A lane's place in the fused list: its rank, or a dash where the lane did not return the segment. */
const chip = (name: string, rank?: number) =>
  `<span class="sr-chip${rank === undefined ? " off" : ""}">${name} <b>${rank === undefined ? "–" : `#${rank + 1}`}</b></span>`;

function score(a: Answer, h: Hit, top: number) {
  if (a.mode === "lexical") {
    const v = h.lexical!.bm25;
    return `<span class="sr-bar" style="--w:${((v / top) * 100).toFixed(1)}%"><i></i></span><span class="sr-val">bm25 <b>${fixed(-v, 2)}</b></span>`;
  }
  if (a.mode === "semantic") {
    const v = h.semantic!.cosine;
    return `<span class="sr-bar" style="--w:${(Math.max(0, v) * 100).toFixed(1)}%"><i></i></span><span class="sr-val">cosine <b>${fixed(v, 3)}</b></span>`;
  }
  const parts = [h.lexical, h.semantic].filter((p) => p).map((p) => `1/${(a.fellBack ? 0 : RRF_K) + p!.rank + 1}`);
  return `<span class="sr-chips">${chip("lexical", h.lexical?.rank)}${chip("semantic", h.semantic?.rank)}</span><span class="sr-val">${parts.join(" + ")} = <b>${fixed(h.score, 4)}</b></span>`;
}

export function rows(a: Answer) {
  if (!a.query) return `<li class="sr-none">Type a word or two, or pick one of the searches above.</li>`;
  if (a.refused) {
    return `<li class="sr-none">ft passes the query to SQLite’s FTS5, which reads punctuation such as - : . ' and / as query syntax, so this search stops with a query error. Put the words in double quotes to search for them as text, or use semantic mode.</li>`;
  }
  if (!a.hits.length) {
    const why =
      a.mode === "lexical"
        ? "No segment holds every word of the query, and lexical search wants them all. Semantic and hybrid modes still rank the nearest segments."
        : "The query is shorter than three characters, so it has no fragments to embed.";
    return `<li class="sr-none">${why}</li>`;
  }
  const top = a.mode === "lexical" ? a.hits[0]!.lexical!.bm25 : 1;
  const words = a.mode === "semantic" ? [] : a.terms;
  return a.hits
    .map(
      (h, i) =>
        `<li class="sr-row"><span class="sr-rank">${i + 1}</span><div class="sr-main"><p class="sr-meta"><span class="sr-pane" style="--a:${AGENT[h.seg.agent]}">pane ${h.seg.pane}</span><span>${h.seg.agent}</span><time>${h.seg.at}</time></p><p class="sr-text">${marked(h.seg.text, words)}</p></div><div class="sr-score">${score(a, h, top)}</div></li>`,
    )
    .join("");
}

/** One sentence on what each lane returned, read out after every search. */
export function summary(a: Answer) {
  if (!a.query) return "";
  if (a.refused) return "FTS5 would refuse this query, so ft reports a query error.";
  const n = (v: number, one: string, many: string) => `${v} ${v === 1 ? one : many}`;
  if (a.mode === "lexical") return `${n(a.lexicalCount, "segment holds", "segments hold")} every term of the query.`;
  if (a.mode === "semantic")
    return a.semanticCount ? `The ${a.semanticCount} nearest of ${SEGMENTS.length} segments by cosine similarity.` : "No embedding for so short a query.";
  if (a.fellBack)
    return `No embedding for so short a query, so ft runs hybrid as lexical: ${n(a.lexicalCount, "match", "matches")}, each scored 1/rank.`;
  return `Lexical returned ${a.lexicalCount}, semantic ${a.semanticCount}. Each adds 1/(${RRF_K} + rank) to a segment’s score.`;
}

/** The same search at a shell: single quotes, with any single quote inside closed and reopened. */
export const command = (query: string, mode: Mode) =>
  `ft search '${query.trim().replace(/'/g, `'\\''`)}' --mode ${mode} --limit 6`;

/* ---------- Behaviour ---------- */

export default function mount(root: HTMLElement) {
  const ix = index();
  const input = $<HTMLInputElement>(root, ".sr-q");
  const list = $(root, ".sr-results");
  const sum = $(root, "[data-summary]");
  const cmd = $(root, "[data-cmd]");
  const presets = $$<HTMLButtonElement>(root, "[data-q]");
  const modes = seg(root, "sr-mode", () => run());
  const run = () => {
    const a = search(ix, input.value, modes.value as Mode);
    list.innerHTML = rows(a);
    sum.textContent = summary(a);
    cmd.textContent = command(input.value, a.mode);
    for (const b of presets) b.setAttribute("aria-pressed", String(b.dataset.q === a.query));
  };
  for (const b of presets)
    b.addEventListener("click", () => {
      input.value = b.dataset.q!;
      run();
    });
  let queued = 0;
  input.addEventListener("input", () => {
    cancelAnimationFrame(queued);
    queued = requestAnimationFrame(run);
  });
  $(root, "form").addEventListener("submit", (e) => e.preventDefault());
  // A search typed before the script arrived is answered now.
  if (input.value !== input.defaultValue) run();
}
