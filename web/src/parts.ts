import heights from "./heights.json";
import { escape } from "./layout";

/** Where a README heading is published, from its GitHub anchor. Filled in by the build; unknown anchors stop it. */
export type Refs = (anchor: string) => string;

/** What every figure's markup receives: README links, and the hashed addresses of the data files. */
export interface Ctx {
  ref: Refs;
  data: Record<string, string>;
  /** A screenshot's address under /media/shots/, with its content hash. Unknown names stop the build. */
  shot: (file: string) => string;
  /** A WebAssembly module's address under /wasm/, with its content hash. */
  wasm: (file: string) => string;
}

/**
 * A real screenshot at the widths it was exported in, from media/shots/<name>-<width>.webp. `ratio` is the
 * picture's width over its height, so the page keeps its room before the image arrives.
 */
export const picture = (
  ctx: Ctx,
  o: { name: string; widths: number[]; ratio: number; sizes: string; alt: string; eager?: boolean; className?: string },
) => {
  const largest = o.widths.at(-1)!;
  const srcset = o.widths.map((w) => `${ctx.shot(`${o.name}-${w}.webp`)} ${w}w`).join(", ");
  return `<img${o.className ? ` class="${o.className}"` : ""} src="${ctx.shot(`${o.name}-${largest}.webp`)}" srcset="${srcset}" sizes="${o.sizes}" width="${largest}" height="${Math.round(largest / o.ratio)}" alt="${escape(o.alt)}" ${o.eager ? 'fetchpriority="high"' : 'loading="lazy"'} decoding="async">`;
};

/** The small tag on a figure. A picture needs none. */
export type Kind = "live" | "example";
const KIND: Record<Kind, string> = { live: "Interactive", example: "Worked example" };

export const icon = (name: keyof typeof ICONS) =>
  `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICONS[name]}</svg>`;
const ICONS = {
  search: '<circle cx="11" cy="11" r="7"/><path d="m20 20-3.6-3.6"/>',
  down: '<path d="M12 5v14M6 13l6 6 6-6"/>',
  right: '<path d="M5 12h14M13 6l6 6-6 6"/>',
  left: '<path d="M19 12H5M11 6l-6 6 6 6"/>',
  out: '<path d="M8 6h10v10M18 6 6 18"/>',
  pause: '<path d="M9 5v14M15 5v14"/>',
  play: '<path d="M8 5.5v13l10.5-6.5z"/>',
  redo: '<path d="M4 12a8 8 0 1 0 2.6-5.9M4 4v5h5"/>',
  book: '<path d="M4 5a2 2 0 0 1 2-2h13v15H6a2 2 0 0 0-2 2zM4 19a2 2 0 0 0 2 2h13v-3"/>',
  list: '<path d="M8 6h12M8 12h12M8 18h12M4 6h.01M4 12h.01M4 18h.01"/>',
  menu: '<path d="M4 8h16M4 16h16"/>',
  home: '<path d="m4 11 8-7 8 7v9H4zM10 20v-6h4v6"/>',
  check: '<path d="m5 12.5 4.5 4.5L19 7.5"/>',
  cross: '<path d="M6 6l12 12M18 6 6 18"/>',
  star: '<path d="m12 3.6 2.6 5.3 5.8.8-4.2 4.1 1 5.8-5.2-2.7-5.2 2.7 1-5.8-4.2-4.1 5.8-.8z"/>',
  copy: '<rect x="8" y="8" width="12" height="12" rx="2.5"/><path d="M16 8V5.5A1.5 1.5 0 0 0 14.5 4h-9A1.5 1.5 0 0 0 4 5.5v9A1.5 1.5 0 0 0 5.5 16H8"/>',
  terminal: '<rect x="3" y="4" width="18" height="16" rx="3"/><path d="m7 9 3 3-3 3M12.5 15H17"/>',
  eye: '<path d="M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12z"/><circle cx="12" cy="12" r="3"/>',
  archive: '<rect x="3" y="4" width="18" height="5" rx="1.5"/><path d="M5 9v9.5A1.5 1.5 0 0 0 6.5 20h11a1.5 1.5 0 0 0 1.5-1.5V9M10 13h4"/>',
  wheel: '<circle cx="12" cy="12" r="8.5"/><circle cx="12" cy="12" r="2.5"/><path d="M12 3.5v6M5 16.5l5-3M19 16.5l-5-3"/>',
  shield: '<path d="M12 3 4.5 6v5.5c0 4.6 3.2 8 7.5 9.5 4.3-1.5 7.5-4.9 7.5-9.5V6z"/><path d="m9 12 2.2 2.2L15.5 10"/>',
  devices: '<rect x="2.5" y="5" width="14" height="10" rx="1.8"/><path d="M6 19h7"/><rect x="17" y="9" width="5" height="11" rx="1.4"/>',
  seal: '<circle cx="12" cy="10" r="6.5"/><path d="m9.3 10 1.9 1.9 3.5-3.5M8.5 15.5 7 21l5-2.2 5 2.2-1.5-5.5"/>',
  bolt: '<path d="m13 2-7 11h5l-1 9 8-12h-5.5z"/>',
  lock: '<rect x="4.5" y="10.5" width="15" height="10" rx="2"/><path d="M8 10.5V7a4 4 0 0 1 8 0v3.5"/>',
  qr: '<path d="M4 4h6v6H4zM14 4h6v6h-6zM4 14h6v6H4zM14 14h2v2h-2zM18 18h2v2h-2zM14 18h2M18 14h2"/>',
} as const;

/** A heading with one word picked out: `Stop babysitting *your agents*.` */
export const title = (s: string) => escape(s).replace(/\*(.+?)\*/g, '<em class="g">$1</em>');

/** Inline copy: `code`, **bold** and [links](url). `[text](§anchor)` opens a README heading in the docs. */
export const copy = (s: string, ref?: Refs) =>
  escape(s)
    // Code of up to 24 characters stays on one line, as in the docs.
    .replace(/`(.+?)`/g, (_, c: string) => `<code${c.length <= 24 ? ' class="nw"' : ""}>${c}</code>`)
    .replace(/\*\*(.+?)\*\*/g, "<strong>$1</strong>")
    .replace(/\[(.+?)\]\((.+?)\)/g, (_, text, to: string) => {
      const href = to.startsWith("§") ? ref!(to.slice(1)) : to;
      return `<a class="txt" href="${href}">${text}</a>`;
    });

export interface Chapter {
  id: string;
  number: string;
  label: string;
  short: string;
  icon: keyof typeof ICONS;
  colour: string;
  title: string;
  thesis: string;
  sections: [id: string, label: string][];
  /** Headline numbers for the chapter, where its sections don't already show them. */
  stats?: [value: string, label: string][];
}

export const chapterOpen = (c: Chapter) => `
<div class="chapter" data-chapter="${c.id}" style="--chapter:${c.colour}">
<section class="opener" aria-labelledby="${c.id}-title"><span class="ghost" aria-hidden="true">${c.number}</span><div class="wrap" id="${c.id}"><div class="reveal">
<p class="kick"><span class="joint on" aria-hidden="true"></span><span class="num">${c.number}</span>${escape(c.label)}</p>
<h2 class="d2" id="${c.id}-title">${title(c.title)}</h2><p class="lede">${copy(c.thesis)}</p>${
  c.stats
    ? `<ul class="opener-stats">${c.stats.map(([v, l]) => `<li><b>${escape(v)}</b><span>${escape(l)}</span></li>`).join("")}</ul>`
    : ""
}
<ul class="opener-index">${c.sections
  .map(([id, label]) => `<li><a href="#${id}">${escape(label)}</a></li>`)
  .join("")}</ul></div></div></section>`;
export const chapterClose = "</div>";

export function section(o: {
  id: string;
  eyebrow: string;
  title: string;
  kicker?: string;
  /** Where the docs go into it: what the link says, and the README anchor it opens. */
  more?: [text: string, anchor: string];
  body: string;
  layout?: "wide" | "split";
  ref: Refs;
  /** A section outside the chapters heads the outline itself, with an h2. */
  level?: 2 | 3;
}) {
  const h = `h${o.level ?? 3}`;
  const head = `<p class="kick small"><span class="joint on" aria-hidden="true"></span>${escape(o.eyebrow)}</p><${h} class="d3" id="${o.id}-title">${title(o.title)}</${h}>`;
  const more = o.more ? `<a class="more" href="${o.ref(o.more[1])}">${escape(o.more[0])}${icon("right")}</a>` : "";
  const kicker = o.kicker ? `<p class="kicker">${copy(o.kicker, o.ref)}</p>` : "";
  return o.layout === "split"
    ? `<section class="sec split" id="${o.id}" aria-labelledby="${o.id}-title"><div class="wrap split-grid"><div class="sec-head reveal">${head}${kicker}${more}</div><div class="sec-body">${o.body}</div></div></section>`
    : `<section class="sec" id="${o.id}" aria-labelledby="${o.id}-title"><div class="wrap"><div class="sec-head wide reveal"><div>${head}${kicker}</div>${more}</div><div class="sec-body">${o.body}</div></div></section>`;
}

/**
 * Room kept for a figure whose script changes its height when it starts: its settled height on a phone, a tablet and
 * a desktop, from heights.json. The file is empty because every figure's first state is drawn here, at its final
 * height, so none needs room kept. It stays for a figure that cannot be drawn ahead of its script.
 */
const room = (name: string) => {
  const h = (heights as Record<string, number[]>)[name];
  return h ? ` style="--hp:${h[0]}px;--ht:${h[1]}px;--hd:${h[2]}px"` : "";
};

/** A figure: one line that says what to do with it, the thing itself, and a footnote where one helps. */
export function figure(o: {
  name: string;
  todo: string;
  kind?: Kind;
  note?: string;
  body: string;
  className?: string;
  /** Data the figure's script needs, as attributes on the figure. */
  data?: Record<string, string>;
  ref?: Refs;
  /** Whether its controls need the figure's script. Live figures do; a worked example may too. */
  controls?: boolean;
}) {
  const data = Object.entries(o.data ?? {})
    .map(([k, v]) => ` data-${k}="${escape(v)}"`)
    .join("");
  const head = o.todo || o.kind
    ? `<header class="fig-head"><p class="todo">${escape(o.todo)}</p>${o.kind ? `<span class="tagged ${o.kind}">${KIND[o.kind]}</span>` : ""}</header>\n`
    : "";
  // Without scripts a figure with controls still shows its first state, drawn here; home.css dims the controls.
  const nojs =
    (o.controls ?? o.kind === "live")
      ? `<noscript><p class="noscript">This figure runs in your browser and needs JavaScript. Without it you see its first state, and its controls do nothing.</p></noscript>`
      : "";
  return `<figure class="fig reveal ${o.className ?? ""}" id="fig-${o.name}" data-fig="${o.name}"${data}>
${head}<div class="fig-body"${room(o.name)}>${nojs}${o.body}</div>${o.note ? `
<figcaption class="fig-foot">${copy(o.note, o.ref)}</figcaption>` : ""}</figure>`;
}

export const seg = (name: string, label: string, options: [value: string, text: string][], on: string) =>
  `<div class="seg" role="group" aria-label="${escape(label)}" data-seg="${name}">${options
    .map(
      ([v, text]) =>
        `<button type="button" data-v="${v}" aria-pressed="${v === on}">${escape(text)}</button>`,
    )
    .join("")}</div>`;

export const toggle = (name: string, label: string, on = false) =>
  `<button type="button" class="toggle" data-toggle="${name}" aria-pressed="${on}"><i></i>${escape(label)}</button>`;

export const read = (name: string, label: string, value: string, note = "") =>
  `<div class="read" data-read="${name}"><small>${escape(label)}</small><b>${escape(value)}</b>${note || note === "" ? `<span>${escape(note)}</span>` : ""}</div>`;

/** A terminal pane: a title bar and a body set in the terminal font. */
export const term = (label: string, body: string, className = "") =>
  `<div class="term ${className}"><div class="term-bar" aria-hidden="true"><i></i><i></i><i></i><span>${escape(label)}</span></div><pre class="term-body">${body}</pre></div>`;

const ONES = "zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen".split(" ");
const TENS = "twenty thirty forty fifty sixty seventy eighty ninety".split(" ");
/** 42 as "forty-two", so counts taken from the source can open a sentence. */
export function spell(n: number, capital = false) {
  const s = n < 20 ? ONES[n]! : n < 100 ? `${TENS[Math.floor(n / 10) - 2]}${n % 10 ? `-${ONES[n % 10]}` : ""}` : String(n);
  return capital ? s[0]!.toUpperCase() + s.slice(1) : s;
}
export const n = (v: number) => v.toLocaleString("en-US");
