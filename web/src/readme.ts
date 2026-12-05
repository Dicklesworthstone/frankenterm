/**
 * README.md as a set of pages: one per second-level heading, under /docs/. Headings keep the anchors GitHub gives
 * them, so every `#anchor` link in the README still lands; links into the repository go to GitHub; footnotes become
 * links. Unknown anchors stop the build.
 */
import MarkdownIt from "markdown-it";
import { readme, repo } from "./facts";

export interface Heading {
  id: string;
  title: string;
  level: number;
}
export interface Entry {
  id: string;
  /** The heading as written, with its Markdown. */
  raw: string;
  title: string;
  url: string;
  group: string;
  words: number;
  sub: Heading[];
  summary: string;
  html: string;
}

/* ---------- GitHub's heading anchors ---------- */
const seen = new Map<string, number>();
/** github-slugger: lower case, punctuation removed, spaces to hyphens, repeats numbered. */
function slug(text: string) {
  const base = text
    .toLowerCase()
    .replace(/[^\p{L}\p{M}\p{N}\p{Pc} -]/gu, "")
    .replace(/ /g, "-");
  const n = seen.get(base);
  seen.set(base, (n ?? -1) + 1);
  return n === undefined ? base : `${base}-${n + 1}`;
}
/** Heading text as GitHub sees it for the anchor: inline code, emphasis and link syntax removed. */
const plain = (md: string) =>
  md
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\*\*([^*]+)\*\*/g, "$1")
    .replace(/\*([^*]+)\*/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(/<[^>]+>/g, "")
    .trim();

/* ---------- Pass 1: headings, sections and footnotes ---------- */
interface Raw {
  title: string;
  id: string;
  lines: string[];
  headings: Heading[];
}
const sections: Raw[] = [];
const notes = new Map<string, { text: string; section: string; n: number }>();
{
  let fence = "";
  let current: Raw | undefined;
  for (const line of readme.split("\n")) {
    const f = line.match(/^\s*(`{3,}|~{3,})/);
    if (f && (!fence || f[1]!.startsWith(fence[0]!.repeat(fence.length)))) fence = fence ? "" : f[1]!;
    const h = !fence && !f && line.match(/^(#{1,6})\s+(.+?)\s*#*\s*$/);
    if (h) {
      const level = h[1]!.length;
      const title = h[2]!;
      const id = slug(plain(title));
      if (level === 2) {
        current = { title, id, lines: [], headings: [] };
        sections.push(current);
        continue;
      }
      current?.headings.push({ id, title: plain(title), level });
    }
    const def = !fence && line.match(/^\[\^([\w-]+)\]:\s+(.*)$/);
    if (def && current) {
      notes.set(def[1]!, { text: def[2]!, section: current.id, n: notes.size + 1 });
      continue;
    }
    current?.lines.push(line);
  }
}

/* ---------- Where each section lives ---------- */
const GROUPS: [group: string, match: RegExp][] = [
  ["Start here", /^(TL;DR|10-Minute Tour|Why use ft\?|Supported Surface Matrix|How ft Compares|Real-World Scenarios|Installation|Setup & First-Run Checklist|FAQ|Limitations)$/],
  ["Use it", /^(Commands|Robot Mode|Configuration|Pattern Detection|Operator Playbook|Troubleshooting|Operating Envelope|Mission Objective Planner|Incident Bundles|Observability Surfaces|Secure Distributed Mode|Compile-Time Feature Matrix)/],
  ["How it works", /^(Design Philosophy|Glossary|Why FrankenTerm Owns|Architecture|Algorithm|Design Decisions)/],
  ["Deep dives", /^Deep Dive/],
  ["Trust and proof", /^(Safety Guarantees|Substrate Audit Discipline|Engineering Discipline|Performance Benchmarks|Testing|Reference Card|Maintainers)/],
  ["The project", /^(Build, Beads|About Contributions|License)/],
];
export const groups = GROUPS.map(([g]) => g);
const groupOf = (title: string) => {
  const g = GROUPS.find(([, re]) => re.test(plain(title)))?.[0];
  if (!g) throw Error(`README section "${title}" has no group in readme.ts`);
  return g;
};
export const groupSlug = (g: string) => g.toLowerCase().replace(/[^a-z]+/g, "-");

/** A short address from the title: "Deep Dive: Search Modes — Lexical, Semantic, Hybrid" is /docs/search-modes/. */
const paths = new Map<string, string>();
{
  const taken = new Set<string>();
  for (const s of sections) {
    const short = plain(s.title)
      .replace(/^Deep Dive:\s*/, "")
      .replace(/\s*\([^)]*\)/g, "")
      .replace(/\s+[—–-]\s+.*$/, "")
      .replace(/:\s.*$/, "")
      .toLowerCase()
      .replace(/[;'’]/g, "")
      .replace(/&/g, " and ")
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-|-$/g, "");
    if (taken.has(short)) throw Error(`Two README sections shorten to /docs/${short}/`);
    taken.add(short);
    paths.set(s.id, `/docs/${short}/`);
  }
}
const path = (id: string) => paths.get(id)!;

const anchors = new Map<string, string>();
for (const s of sections) {
  anchors.set(s.id, path(s.id));
  for (const h of s.headings) anchors.set(h.id, `${path(s.id)}#${h.id}`);
}
/** Where a README anchor is published. Unknown anchors stop the build. */
export function ref(anchor: string) {
  const to = anchors.get(anchor.replace(/^#/, ""));
  if (!to) throw Error(`No README heading has the anchor #${anchor}`);
  return to;
}

/* ---------- Pass 2: render ---------- */
const md = new MarkdownIt({ html: true, linkify: false, typographer: false });
const esc = md.utils.escapeHtml;
const blob = (p: string) => `${repo}/blob/main/${p.replace(/^\.\//, "")}`;
function href(to: string) {
  if (/^[a-z]+:/i.test(to) || to.startsWith("//")) return to;
  if (to.startsWith("#")) return ref(decodeURIComponent(to.slice(1)));
  return blob(to);
}
md.renderer.rules.link_open = (tokens, i, options, _env, self) => {
  const t = tokens[i]!;
  const to = href(String(t.attrGet("href") ?? ""));
  t.attrSet("href", to);
  if (/^https?:/.test(to)) t.attrSet("rel", "noopener");
  t.attrJoin("class", "txt");
  return self.renderToken(tokens, i, options);
};
let queue: Heading[] = [];
/** The heading the renderer is under, and how many tables it has met on this page: a table's region is named by both. */
let under = "";
let tables = 0;
md.renderer.rules.heading_open = (tokens, i, options, _env, self) => {
  const t = tokens[i]!;
  const h = queue.shift();
  if (!h || h.level !== Number(t.tag.slice(1))) throw Error(`Heading out of step near ${tokens[i + 1]?.content}`);
  t.attrSet("id", h.id);
  under = plain(h.title);
  // A page's title is its README `##` heading, set as the h1, so a `###` inside it is the page's h2.
  const tag = `h${Math.max(2, h.level - 1)}`;
  t.tag = tag;
  tokens[i + 2]!.tag = tag;
  return self.renderToken(tokens, i, options);
};
md.renderer.rules.heading_close = (tokens, i) => {
  const id = tokens[i - 2]?.attrGet("id");
  // The # is drawn by CSS, so the heading's text, and the search index, stay clean.
  return `<a class="anchor" href="#${id}" aria-label="Link to this heading"></a></${tokens[i]!.tag}>\n`;
};
md.renderer.rules.fence = (tokens, i) => {
  const t = tokens[i]!;
  const lang = t.info.trim().split(/\s+/)[0] ?? "";
  return `<div class="code">${lang ? `<span class="lang">${esc(lang)}</span>` : ""}<button type="button" class="copy" hidden>Copy</button><pre tabindex="0" aria-label="${lang ? esc(lang) + " code" : "Code"}"><code${lang ? ` class="language-${esc(lang)}"` : ""}>${esc(t.content)}</code></pre></div>\n`;
};
// Inline code of up to 24 characters never wraps; longer code may break where a line cannot hold it.
md.renderer.rules.code_inline = (tokens, i) => {
  const code = tokens[i]!.content;
  return `<code${code.length <= 24 ? ' class="nw"' : ""}>${esc(code)}</code>`;
};
// A wide table scrolls inside its frame; the frame is focusable so a keyboard can scroll it too.
md.renderer.rules.table_open = (tokens, i) => {
  let cols = 0;
  for (let j = i; j < tokens.length && tokens[j]!.type !== "tr_close"; j++) if (tokens[j]!.type === "th_open") cols++;
  const min = cols <= 2 ? 20 : Math.min(60, cols * 10);
  tables++;
  return `<div class="tablewrap"><div class="tablescroll" tabindex="0" role="region" aria-label="${esc(`Table ${tables}${under ? `, ${under}` : ""}`)}"><table style="--tw:${min}rem">\n`;
};
md.renderer.rules.table_close = () => "</table></div></div>\n";

/** Footnote references become numbered links to the note, wherever it is published. */
function footnotes(src: string) {
  // A note cited twice on one page gets its back-reference id only at the first citation.
  const cited = new Set<string>();
  return src.replace(/\[\^([\w-]+)\]/g, (all, id: string) => {
    const n = notes.get(id);
    if (!n) return all;
    const anchor = cited.has(id) ? "" : ` id="ref-${id}"`;
    cited.add(id);
    return `<sup class="fn"><a href="${path(n.section)}#fn-${id}"${anchor}>${n.n}</a></sup>`;
  });
}

const words = (s: string) => s.split(/\s+/).filter((w) => /\w/.test(w)).length;
const ENTITIES: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'", nbsp: " " };
const decode = (s: string) =>
  s.replace(/&(#x[\da-f]+|#\d+|[a-z]+);/gi, (all, e: string) =>
    e[0] !== "#" ? (ENTITIES[e] ?? all) : String.fromCodePoint(e[1] === "x" || e[1] === "X" ? parseInt(e.slice(2), 16) : Number(e.slice(1))),
  );
/** Rendered HTML as plain text: blocks stay apart, inline markup joins its neighbours (`**F**ranken` is one word). */
const text = (html: string) =>
  decode(
    html
      .replace(/<!--[\s\S]*?-->/g, "")
      // A code block, with its language and copy button.
      .replace(/<div class="code">[\s\S]*?<\/pre><\/div>/g, " ")
      .replace(/<pre[\s\S]*?<\/pre>/g, " ")
      .replace(/<sup class="fn">[\s\S]*?<\/sup>/g, "")
      .replace(/<\/?(?:p|div|li|ul|ol|h\d|table|thead|tbody|tr|td|th|blockquote|details|summary|br|hr)\b[^>]*>/g, " ")
      .replace(/<[^>]+>/g, ""),
  )
    .replace(/\s+/g, " ")
    .trim();
/**
 * A page's description, for link previews and the library: its opening paragraph when that stands alone, or else
 * the start of the page read as prose. Headings become lead-ins (dropped when only code or a table follows them),
 * list items are run together and tables are left out.
 */
function describe(html: string) {
  const opening = html.match(/^<p>([\s\S]*?)<\/p>/)?.[1];
  let s = opening === undefined ? "" : text(opening);
  if (s.length < 60 || s.endsWith(":")) {
    s = text(
      html
        .replace(/<div class="tablewrap">[\s\S]*?<\/table><\/div><\/div>/g, " ")
        // A collapsed block's "click to open" line is not prose.
        .replace(/<summary\b[\s\S]*?<\/summary>/g, " ")
        .replace(/<(h\d)\b[^>]*>([\s\S]*?)<\/\1>/g, (_, _tag, inner: string) => {
          const t = text(inner);
          return ` \u0002${/[.:?!]$/.test(t) ? t : `${t}:`}\u0003 `;
        })
        .replace(/<\/li>/g, "\u0001</li>"),
    )
      // A heading with nothing but code or a table under it says nothing here.
      .replace(/\u0002[^\u0003]*\u0003\s*(?=\u0002|$)/g, "")
      // Text that leads into a heading ends there as a sentence, so lead-ins do not chain colon after colon.
      .replace(/:\s*\u0002/g, ". \u0002")
      .replace(/[\u0002\u0003]/g, "")
      // The ends of nested items arrive together; they make one separator.
      .replace(/(\s*\u0001)+/g, "\u0001")
      .replace(/([.:;?!])?\s*\u0001\s*/g, (_, mark: string | undefined) => (mark ? `${mark} ` : "; "))
      .replace(/[;\s]+$/, "");
  }
  return s.length > 220 ? `${s.slice(0, 217).replace(/[\s,;:]+\S*$/, "")}…` : s;
}

export const entries: Entry[] = sections.map((s) => {
  queue = [...s.headings];
  under = "";
  tables = 0;
  const body = footnotes(s.lines.join("\n"));
  let html = md.render(body);
  if (queue.length) throw Error(`${s.title}: ${queue.length} headings were not rendered`);
  const own = [...notes].filter(([, n]) => n.section === s.id);
  if (own.length) {
    html += `<ol class="footnotes">${own
      .map(([id, n]) => `<li id="fn-${id}" value="${n.n}">${md.renderInline(n.text)}</li>`)
      .join("")}</ol>`;
  }
  return {
    id: s.id,
    raw: s.title,
    title: plain(s.title).replace(/^Deep Dive:\s*/, ""),
    url: path(s.id),
    group: groupOf(s.title),
    words: words(text(html)),
    sub: s.headings.filter((h) => h.level === 3),
    summary: describe(html),
    html,
  };
});
if (entries.length < 40) throw Error(`README split into only ${entries.length} sections`);
/** Inline Markdown for headings: `code` and *emphasis*. */
export const inline = (s: string) => md.renderInline(s);
