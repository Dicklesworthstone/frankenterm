import { repo } from "./facts";
import { icon } from "./parts";

export { repo };
export const origin = "https://frankenterm.com";
/** Where this build is served. Link previews are fetched from here; the canonical address is always `origin`. */
export const host = process.env.SITE_ORIGIN?.replace(/\/$/, "") || origin;
export const escape = (s: string) =>
  s
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");

/** The mark: a terminal window sewn shut along one seam, with a prompt and a cursor that blinks. */
export const mark = `<svg class="mark" viewBox="0 0 40 34" aria-hidden="true"><rect class="frame" x="2" y="3" width="36" height="28" rx="6"/><path class="seam" d="M2 11h36"/><path class="stitch" d="M8 8.2v5.6M15 8.2v5.6M22 8.2v5.6"/><path class="prompt" d="m9 18 4.200 3.200L9 24.400"/><rect class="cursor" x="17" y="22.200" width="8" height="2.600" rx="1"/></svg>`;

export interface Shell {
  title: string;
  path: string;
  body: string;
  description?: string;
  /** The middle of the header: the chapters of the home page, or the site's sections. */
  nav?: string;
  dock?: string;
  head?: string;
  solid?: boolean;
  /** The page's share card, with its content hash, and what it shows. */
  share: { src: string; wide?: string; alt: string };
  version: (file: string) => string;
}

export const defaultDescription =
  "FrankenTerm is a terminal and control plane for running many AI coding agents at once. It watches every pane, recognizes rate limits and approval prompts, keeps a searchable record with secrets redacted, and lets scripts and other agents act through a policy gate.";

const site = (path: string, inMenu = false) =>
  [
    ["/", "Overview"],
    ["/docs/", "Docs"],
    ["/docs/10-minute-tour/", "Tour"],
    ["/search/", "Search"],
  ]
    .filter(([to]) => !(inMenu && path === "" && to === "/"))
    .map(([to, label]) => {
      const here = path === to || (to === "/docs/" && path.startsWith("/docs/") && path !== "/docs/10-minute-tour/");
      return `<a href="${to}"${here ? ' aria-current="page"' : ""}><span class="joint" aria-hidden="true"></span>${label}</a>`;
    })
    .join("");

export function shell(o: Shell) {
  const description = o.description ?? defaultDescription;
  const full = o.path === "/" ? o.title : `${o.title} · FrankenTerm`;
  return `<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover"><meta name="theme-color" content="#040806"><title>${escape(full)}</title><meta name="description" content="${escape(description)}"><link rel="canonical" href="${origin + o.path}"><meta property="og:type" content="website"><meta property="og:site_name" content="FrankenTerm"><meta property="og:title" content="${escape(full)}"><meta property="og:description" content="${escape(description)}"><meta property="og:url" content="${host + o.path}"><meta property="og:image" content="${host + o.share.src}"><meta property="og:image:type" content="image/jpeg"><meta property="og:image:width" content="1200"><meta property="og:image:height" content="630"><meta property="og:image:alt" content="${escape(o.share.alt)}"><meta name="twitter:card" content="summary_large_image"><meta name="twitter:title" content="${escape(full)}"><meta name="twitter:description" content="${escape(description)}"><meta name="twitter:image" content="${host + (o.share.wide ?? o.share.src)}"><meta name="twitter:image:alt" content="${escape(o.share.alt)}"><link rel="icon" href="/icon.svg" type="image/svg+xml"><link rel="apple-touch-icon" href="/apple-touch-icon.png"><link rel="preload" href="${o.version("/fonts/inter-latin.woff2")}" as="font" type="font/woff2" crossorigin><link rel="stylesheet" href="${o.version("/site.css")}">${o.head ?? ""}<script type="module" src="${o.version("/site.js")}"></script></head>
<body class="${[o.solid && "solid", o.dock && "docked"].filter(Boolean).join(" ")}"><a class="skip" href="#main">Skip to content</a><header class="top"><div class="bar"><a href="/" class="brand">${mark}FrankenTerm</a><nav class="chapters" aria-label="${o.nav ? "Chapters" : "Site"}">${o.nav ?? site(o.path)}</nav><div class="tools"><a class="find" href="/search/" data-palette aria-label="Search the docs">${icon("search")}<span>Search</span><kbd>/</kbd></a><a class="btn go sm" href="${repo}">GitHub${icon("out")}</a><details class="menu"><summary aria-label="Menu">${icon("menu")}</summary><nav aria-label="Menu">${o.nav ? o.nav + site("", true) : site(o.path, true)}<a class="btn go" href="${repo}">GitHub${icon("out")}</a></nav></details></div></div><span class="progress" aria-hidden="true"><i></i></span></header>
<main id="main">${o.body}</main><footer class="end"><div class="wrap"><a href="/" class="brand">${mark}FrankenTerm</a><span>MIT license, with the OpenAI/Anthropic rider.</span><a href="/docs/">Docs</a><a href="/readme.md" download>README as Markdown</a><a href="${repo}">GitHub</a></div></footer>${o.dock ? `<nav class="dock" aria-label="Quick navigation"><ul>${o.dock}</ul></nav>` : ""}</body></html>`;
}
