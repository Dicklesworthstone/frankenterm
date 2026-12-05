import { readFileSync } from "node:fs";
import { join } from "node:path";
import { translate as translateRust } from "../engine";
import { repoRoot } from "../facts";
import { compile, html, MARKER, redact, sample, SAMPLES, sentence, type Pattern } from "../figures/redact";
import { escape } from "../layout";
import { figure, spell, toggle, type Ctx } from "../parts";

const SRC = join(repoRoot, "crates/frankenterm-core/src");

/** One Rust string literal starting at `i`: "…", r"…" or r#"…"#. Returns its value and where it ends. */
function literal(s: string, i: number): [string, number] | null {
  while (/\s/.test(s[i]!)) i++;
  if (s[i] === "r") {
    let j = i + 1;
    while (s[j] === "#") j++;
    if (s[j] !== '"') return null;
    const close = '"' + "#".repeat(j - i - 1);
    const end = s.indexOf(close, j + 1);
    return [s.slice(j + 1, end), end + close.length];
  }
  if (s[i] !== '"') return null;
  let out = "";
  let j = i + 1;
  for (; s[j] !== '"'; j++) {
    if (s[j] !== "\\") {
      out += s[j];
      continue;
    }
    const c = s[++j]!;
    if (c === "n") out += "\n";
    else if (c === "t") out += "\t";
    else if (c === "\n") while (/\s/.test(s[j + 1]!)) j++;
    else out += c;
  }
  return [out, j + 1];
}

/** Rust `regex` syntax as JavaScript, with the rule engine's translation: Unicode classes, `\n` as the only line break. */
function translate(rust: string): [string, string] {
  const t = translateRust(rust);
  if (!("source" in t)) throw Error(`A secret pattern ${t.untranslated}: ${rust}`);
  return [t.source, t.flags];
}

/** `SECRET_PATTERNS`, in order, read from the redactor's source. */
function readPatterns(): Pattern[] {
  const src = readFileSync(join(SRC, "redactor.rs"), "utf8");
  const statics = new Map<string, string>();
  for (const m of src.matchAll(/static ([A-Z_0-9]+): LazyLock<Regex>\s*=/g)) {
    let i = src.indexOf("Regex::new(", m.index!) + "Regex::new(".length;
    for (;;) {
      while (/\s/.test(src[i]!)) i++;
      if (src.startsWith("//", i)) i = src.indexOf("\n", i) + 1;
      else break;
    }
    const lit = literal(src, i);
    if (lit) statics.set(m[1]!, lit[0]);
  }
  const at = src.indexOf("static SECRET_PATTERNS: &[SecretPattern] = &[");
  const list = src.slice(at, src.indexOf("\n];", at));
  const patterns = [...list.matchAll(/name: "([a-z_0-9]+)",\s*regex: &([A-Z_0-9]+),/g)].map(([, name, stat]) => {
    const rust = statics.get(stat!);
    if (!rust) throw Error(`No regex found for ${stat}`);
    return [name!, ...translate(rust)] as Pattern;
  });
  if (patterns.length < 20) throw Error(`Read only ${patterns.length} secret patterns from redactor.rs`);
  return patterns;
}
export const PATTERNS = readPatterns();
const COMPILED = compile(PATTERNS);

/**
 * The port must pass the redactor's own corpus (`synthesized_corpus` in redactor_coverage_matrix.rs): every positive
 * secret fully covered by markers and nothing outside it touched, and every negative left alone.
 */
function checkCorpus() {
  const src = readFileSync(join(SRC, "redactor_coverage_matrix.rs"), "utf8");
  const start = src.indexOf("pub fn synthesized_corpus()");
  const body = src.slice(start, src.indexOf("\n}\n", start));
  let count = 0;
  const failed: string[] = [];
  for (const m of body.matchAll(/\b(pos|neg)\(/g)) {
    let i = m.index! + m[0].length;
    const args: string[] = [];
    for (let k = 0; k < (m[1] === "pos" ? 6 : 4); k++) {
      for (;;) {
        while (/[\s,]/.test(body[i]!)) i++;
        if (body.startsWith("//", i)) i = body.indexOf("\n", i) + 1;
        else break;
      }
      const lit = literal(body, i);
      if (!lit) break;
      args.push(lit[0]);
      i = lit[1];
    }
    if (args.length < 4) continue;
    count++;
    const input = args[3]!;
    const found = spans(input);
    let ok: boolean;
    if (m[1] === "pos") {
      // As `classify_replacement_spans` scores it: the secret fully covered, and no replacement wholly outside it.
      const s = input.indexOf(args[4]!);
      const e = s + args[4]!.length;
      let reach = s;
      for (const [a, b] of found.toSorted((x, y) => x[0] - y[0])) if (a <= reach && b > reach) reach = b;
      ok = s >= 0 && reach >= e && found.every(([a, b]) => a < e && b > s);
    } else ok = !found.length;
    if (!ok) failed.push(args[0]!);
  }
  if (count < 50) throw Error(`Read only ${count} vectors from the redactor corpus`);
  if (failed.length) throw Error(`The redactor port fails corpus vectors: ${failed.join(", ")}`);
  return count;
}

/** The input characters each replacement consumed, as [first, last + 1], through every pass. */
function spans(input: string) {
  let text = input;
  let map = Array.from({ length: input.length }, (_, i) => i);
  const out: [number, number][] = [];
  for (const [, re] of COMPILED) {
    let next = "";
    const nextMap: number[] = [];
    let last = 0;
    for (const m of text.matchAll(re)) {
      const at = m.index!;
      const own = map.slice(at, at + m[0].length).filter((k) => k >= 0);
      if (own.length) out.push([Math.min(...own), Math.max(...own) + 1]);
      next += text.slice(last, at) + MARKER;
      nextMap.push(...map.slice(last, at), ...Array<number>(MARKER.length).fill(-1));
      last = at + m[0].length;
    }
    next += text.slice(last);
    nextMap.push(...map.slice(last));
    text = next;
    map = nextMap;
  }
  return out;
}
export const CORPUS = checkCorpus();

export default (ctx: Ctx) => {
  const first = SAMPLES[0]![0];
  const r = redact(sample(first), COMPILED);
  const list = PATTERNS.map(
    ([name], i) =>
      `<li data-p="${name}"${r.hits.has(name) ? ' class="on"' : ""}><span class="n">${i + 1}</span><code>${name}</code><b>${r.hits.has(name) ? `×${r.hits.get(name)}` : ""}</b></li>`,
  ).join("");
  const body = `<div class="rd-top"><div class="presets" role="group" aria-label="Sample text">${SAMPLES.map(
    ([id, label]) => `<button type="button" class="tag" data-sample="${id}" aria-pressed="${id === first}">${escape(label)}</button>`,
  ).join("")}</div>${toggle("rd-names", "Name the pattern")}</div>
<div class="rd-panes">
<div class="term rd-in"><div class="term-bar" aria-hidden="true"><i></i><i></i><i></i><span>What the pane printed</span><em>Editable</em></div><textarea class="term-body" aria-label="Text to redact. Edit it or paste your own." spellcheck="false" autocapitalize="off" autocomplete="off" placeholder="Paste or type text with a secret in it."></textarea></div>
<div class="term rd-out"><div class="term-bar" aria-hidden="true"><i></i><i></i><i></i><span>What ft stores and returns</span></div><pre class="term-body" aria-label="The text after redaction">${html(r)}</pre></div>
</div>
<p class="tt-badge-line rd-real" data-real><span class="tt-badge">redactor.rs · WebAssembly</span>FrankenTerm’s own redactor runs here, in your browser.</p>
<p class="rd-say" data-say aria-live="polite">${escape(sentence(r, PATTERNS.length))}</p>
<div class="rd-cat"><p class="micro">The ${PATTERNS.length} patterns, in the order they run</p><ol class="rd-list">${list}</ol></div>
<script type="application/json" class="rd-patterns">${JSON.stringify(PATTERNS).replace(/</g, "\\u003c")}</script>`;
  return figure({
    name: "redact",
    todo: "Pick a sample or paste your own. Nothing leaves this tab.",
    kind: "live",
    body,
    data: { engine: ctx.wasm("ft-engine.wasm") },
    note: `The redaction is done by FrankenTerm’s own \`redactor.rs\`, compiled to WebAssembly, with its ${spell(PATTERNS.length)} \`SECRET_PATTERNS\`. The sample secrets are generated in your browser and are not real keys.`,
    ref: ctx.ref,
  });
};
