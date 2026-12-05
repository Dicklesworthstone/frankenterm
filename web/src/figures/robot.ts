/**
 * Robot Mode responses recorded from ft, in JSON or TOON, with the token counts ft's own `--stats` flag would print.
 * The helpers are pure so the markup can draw the same first frame at build time.
 */
import { $, $$, seg } from "./lib";

export interface Capture {
  id: string;
  command: string;
  note: string;
  json: string;
  toon: string;
  recorded: boolean;
}
export type Format = "json" | "toon";

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
const bytes = (s: string) => new TextEncoder().encode(s).length;

/** ft's estimate (crates/frankenterm/src/main.rs, `estimate_tokens`): the larger of bytes ÷ 4 and the word count. */
export const estimate = (s: string) => Math.max(Math.floor(bytes(s) / 4), s.split(/\s+/).filter(Boolean).length);

/** What `--stats` prints: compact JSON against TOON, and the saving in whole percent, negative when TOON is larger. */
/**
 * Pretty JSON made compact the way serde writes it: the whitespace between tokens goes and every token stays as
 * written. Parsing and re-serializing instead would print serde's 1.0 as 1 and change the count.
 */
export function compact(json: string) {
  let out = "";
  let inString = false;
  for (let i = 0; i < json.length; i++) {
    const c = json[i]!;
    if (inString) {
      out += c;
      if (c === "\\") out += json[++i] ?? "";
      else if (c === '"') inString = false;
    } else if (c === '"') {
      inString = true;
      out += c;
    } else if (!/\s/.test(c)) out += c;
  }
  return out;
}

export function stats(c: Capture) {
  const json = estimate(compact(c.json));
  const toon = estimate(c.toon);
  const saved = json > 0 ? 100 - Math.trunc((toon * 100) / json) : 0;
  return { json, toon, saved, line: `[stats] JSON: ${json} tokens, TOON: ${toon} tokens (${saved}% savings)` };
}

/** The command as typed, with the format and stats flags that go before the subcommand. */
export const typed = (c: Capture, f: Format) => c.command.replace(/^ft robot /, `ft robot --format ${f} --stats `);

/** The top-level keys of the envelope, the same for every command. */
const ENVELOPE = new Set(["ok", "data", "error_data", "error", "error_code", "hint", "elapsed_ms", "version", "now", "schema_version"]);

const value = (v: string) => {
  if (!v) return "";
  if (/^"/.test(v)) return `<span class="s">${esc(v)}</span>`;
  if (/^-?\d+(\.\d+)?$/.test(v)) return `<span class="n">${v}</span>`;
  if (/^(true|false|null)$/.test(v)) return `<span class="k">${v}</span>`;
  return `<span class="s">${esc(v)}</span>`;
};

/** One line as a block that carries its indent, so a long value wraps under itself (see .ln in robot.css). */
const lines = (src: string, paintLine: (body: string, indent: number) => string) =>
  src
    .split("\n")
    .map((line) => {
      const indent = line.match(/^\s*/)![0].length;
      return `<span class="ln" style="--i:${indent}">${paintLine(line.slice(indent), indent)}</span>`;
    })
    .join("");

const rest = (s: string) =>
  esc(s).replace(
    /"(?:[^"\\]|\\.)*"|(-?\b\d+(?:\.\d+)?(?:[eE][+-]?\d+)?\b)|\b(true|false|null)\b/g,
    (all, num?: string, kw?: string) =>
      num ? `<span class="n">${num}</span>` : kw ? `<span class="k">${kw}</span>` : `<span class="s">${all}</span>`,
  );

/** JSON with keys, strings, numbers and keywords marked. Keys of the envelope itself are marked apart. */
export const paintJson = (src: string) =>
  lines(src, (body, indent) => {
    const m = body.match(/^"((?:[^"\\]|\\.)*)"(:\s*)(.*)$/);
    if (!m) return rest(body);
    const [, key, colon, tail] = m;
    const env = indent === 2 && ENVELOPE.has(key!);
    return `<span class="${env ? "e" : "key"}">"${esc(key!)}"</span>${colon}${rest(tail!)}`;
  });

/** TOON: `key: value`, `key[n]{fields}:` table headers, `- ` list items and comma-separated rows. */
export const paintToon = (src: string) =>
  lines(src, (body, indent) => {
    const m = body.match(/^(- )?([A-Za-z_][\w.-]*)(\[\d+\](?:\{[^}]*\})?)?:(?: (.*))?$/);
    if (m) {
      const [, dash = "", key, head = "", val = ""] = m;
      const env = !indent && !dash && ENVELOPE.has(key!);
      return `${dash ? `<span class="p">${dash}</span>` : ""}<span class="${env ? "e" : "key"}">${esc(key!)}</span>${head ? `<span class="h">${esc(head)}</span>` : ""}:${val ? " " + value(val) : ""}`;
    }
    // A table row: values separated by commas, quoted where they hold one.
    const cells = body.match(/"(?:[^"\\]|\\.)*"|[^,]+|(?<=,)(?=,|$)/g) ?? [];
    return cells.map(value).join('<span class="p">,</span>');
  });

export const paint = (c: Capture, f: Format) => (f === "json" ? paintJson(c.json) : paintToon(c.toon));

/** One plain sentence about the two counts, so that no saving is claimed beyond this response. */
export function verdict(c: Capture) {
  const s = stats(c);
  if (s.saved > 0) return `TOON is ${s.saved}% smaller than compact JSON for this response.`;
  if (s.saved < 0) return `TOON is ${-s.saved}% larger than compact JSON for this response. Short replies carry little to compact.`;
  return "The two come out the same size for this response.";
}

export const badge = (c: Capture, version: string) =>
  c.recorded ? `Recorded from ft ${version}` : "Example payload, encoded with the toon CLI";

export default async function mount(root: HTMLElement) {
  const data: { version: string; captures: Capture[] } = await (await fetch(root.dataset.robot!)).json();
  const byId = new Map(data.captures.map((c) => [c.id, c]));
  const out = $(root, "[data-out]");
  const cmd = $(root, "[data-cmd]");
  const stat = $(root, "[data-stat]");
  const tag = $(root, "[data-badge]");
  const note = $(root, "[data-note]");
  const said = $(root, "[data-verdict]");
  const reads = Object.fromEntries($$(root, "[data-read]").map((el) => [el.dataset.read!, $(el, "b")]));
  let id = root.dataset.first!;
  let format: Format = "json";
  // Fades the foot of the response while more of it is below.
  const more = () => out.classList.toggle("rb-more", out.scrollTop + out.clientHeight < out.scrollHeight - 4);
  out.addEventListener("scroll", more, { passive: true });
  new ResizeObserver(more).observe(out);
  const show = () => {
    const c = byId.get(id);
    if (!c) return;
    const s = stats(c);
    cmd.textContent = typed(c, format);
    stat.textContent = s.line;
    out.innerHTML = paint(c, format);
    out.scrollTop = 0;
    tag.textContent = badge(c, data.version);
    tag.classList.toggle("rb-example", !c.recorded);
    note.textContent = c.note;
    said.textContent = verdict(c);
    reads.json!.textContent = String(s.json);
    reads.toon!.textContent = String(s.toon);
    reads.saved!.textContent = `${s.saved > 0 ? "" : s.saved < 0 ? "−" : ""}${Math.abs(s.saved)}%`;
    root.dataset.format = format;
    more();
  };
  seg(root, "rb-cmd", (v) => {
    id = v;
    show();
  });
  seg(root, "rb-fmt", (v) => {
    format = v as Format;
    show();
  });
  show();
}
