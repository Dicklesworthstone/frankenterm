import { version } from "./facts";
import { escape } from "./layout";
import { icon, n, title as heading } from "./parts";
import { entries, groups, groupSlug, ref, type Entry } from "./readme";

const contents = (entry: Entry) =>
  entry.sub.map((s) => `<a href="#${s.id}">${escape(s.title)}</a>`).join("");

export function reader(entry: Entry) {
  const i = entries.indexOf(entry);
  const before = entries[i - 1];
  const after = entries[i + 1];
  const part = entries.filter((e) => e.group === entry.group);
  const toc = contents(entry);
  const minutes = Math.max(1, Math.round(entry.words / 230));
  return `<div class="reader"><aside class="rail part" aria-label="${escape(entry.group)}" data-pagefind-ignore><p class="micro">${escape(entry.group)}</p><nav aria-label="Pages in ${escape(entry.group)}">${part
    .map((e) => `<a href="${e.url}"${e === entry ? ' aria-current="page"' : ""}>${escape(e.title)}</a>`)
    .join("")}</nav></aside>
<article class="reading" data-pagefind-body><header><nav class="crumbs" aria-label="Breadcrumb" data-pagefind-ignore><a href="/docs/">Docs</a><span aria-hidden="true">/</span><a href="/docs/#${groupSlug(entry.group)}">${escape(entry.group)}</a></nav><h1 data-pagefind-meta="title">${escape(entry.title)}</h1><p class="facts" data-pagefind-ignore><span><b>${n(entry.words)}</b> words</span><span><b>${minutes}</b> min read</span>${entry.sub.length ? `<span><b>${entry.sub.length}</b> ${entry.sub.length === 1 ? "subsection" : "subsections"}</span>` : ""}<span>From the README at ft ${version}</span></p></header>${
    toc
      ? `<details class="inline-toc" id="contents" data-pagefind-ignore><summary>On this page<small>${entry.sub.length}</small></summary><div>${toc}</div></details>`
      : `<span id="contents"></span>`
  }<div class="prose">${entry.html}</div><nav class="neighbors" aria-label="Previous and next" data-pagefind-ignore>${
    before ? `<a class="prev" href="${before.url}" rel="prev"><small>Previous</small>${escape(before.title)}</a>` : ""
  }${after ? `<a class="next" href="${after.url}" rel="next"><small>Next</small>${escape(after.title)}</a>` : ""}</nav></article>${
    toc
      ? `<aside class="rail toc" aria-label="Contents" data-pagefind-ignore><p class="micro">On this page</p><nav aria-label="On this page: ${escape(entry.title)}">${toc}</nav></aside>`
      : ""
  }</div>`;
}

export function readerDock(entry: Entry) {
  const i = entries.indexOf(entry);
  const before = entries[i - 1];
  const after = entries[i + 1];
  const step = (e: Entry | undefined, glyph: "left" | "right", label: string) =>
    e
      ? `<li><a href="${e.url}" aria-label="${label}: ${escape(e.title)}">${icon(glyph)}${label}</a></li>`
      : `<li><a href="/docs/">${icon("book")}Docs</a></li>`;
  return `<li><a href="#contents" data-sheet>${icon("list")}Contents</a></li><li><a href="/search/" data-palette>${icon("search")}Search</a></li>${step(before, "left", "Previous")}${step(after, "right", "Next")}`;
}

/** Where to start, by what brought you here. Each step is a README heading. */
const paths: [name: string, text: string, steps: [label: string, anchor: string][]][] = [
  [
    "New here",
    "What ft is, ten minutes of commands, and what it does not do yet.",
    [["TL;DR", "tldr"], ["Tour", "10-minute-tour"], ["Install", "installation"], ["Limitations", "limitations"]],
  ],
  [
    "You run agents",
    "Watching panes, rules, workflows, and what to do when something goes wrong.",
    [["Commands", "commands"], ["Detection", "pattern-detection"], ["Playbook", "operator-playbook-excerpts"], ["Troubleshooting", "troubleshooting"]],
  ],
  [
    "You build meta-agents",
    "JSON and TOON envelopes, the MCP server, and the policy gate in front of every send.",
    [["Robot Mode", "robot-mode-json-api"], ["TOON", "deep-dive-toon-encoding"], ["Policy", "deep-dive-policy-engine"], ["Workflows", "deep-dive-workflow-engine"]],
  ],
  [
    "You operate at scale",
    "Admission, memory tiers, transactions and incident bundles.",
    [["Envelope", "operating-envelope"], ["Memory", "deep-dive-fleet-memory-controller"], ["Transactions", "deep-dive-transactional-mission-execution"], ["Incidents", "incident-bundles"]],
  ],
  [
    "You want the internals",
    "The architecture, the async runtime, the storage schema and the algorithms.",
    [["Architecture", "architecture"], ["Cx model", "deep-dive-the-cx-cancellation-model"], ["Storage", "deep-dive-storage-schema-and-migration-strategy"], ["Algorithms", "algorithm--data-structure-catalog"]],
  ],
  [
    "You audit claims",
    "What ships, what is partial, and how each claim maps to an artifact.",
    [["Surface matrix", "supported-surface-matrix"], ["Safety", "safety-guarantees"], ["Engineering", "engineering-discipline"], ["Benchmarks", "performance-benchmarks"]],
  ],
];

export function library() {
  const words = entries.reduce((s, e) => s + e.words, 0);
  return `<section class="lib-head"><div class="lattice" aria-hidden="true"></div><span class="glow" style="width:40rem;height:40rem;left:-12rem;top:-14rem;background:#1d7a48" aria-hidden="true"></span><div class="wrap"><p class="kick"><span class="joint on" aria-hidden="true"></span>The README, ft ${version}</p><h1 class="d2">${heading("The *documentation*.")}</h1><p class="lede">The whole FrankenTerm README, split into ${entries.length} pages: about ${n(Math.round(words / 1000) * 1000)} words on commands, Robot Mode, configuration, architecture and ${entries.filter((e) => e.group === "Deep dives").length} deep dives. Every link inside it still works.</p><div class="cta"><a class="btn go" href="${ref("10-minute-tour")}">Start with the tour${icon("right")}</a><a class="btn" href="/search/" data-palette>${icon("search")}Search the docs</a><a class="btn" href="/readme.md" download>Download Markdown${icon("down")}</a></div></div></section>
<div class="wrap"><h2 class="sr">Where to start</h2><div class="paths three">${paths
    .map(
      ([name, text, steps]) =>
        `<div class="path"><h3>${name}</h3><p>${text}</p><p class="steps">${steps.map(([l, to]) => `<a class="tag" href="${ref(to)}">${l}</a>`).join("")}</p></div>`,
    )
    .join("")}</div>
<label class="filter" data-filter hidden>${icon("search")}<span class="sr">Filter pages by title</span><input type="search" placeholder="Filter by title or topic" autocomplete="off" spellcheck="false"><output aria-live="polite">${entries.length}</output></label>
<nav class="jump" aria-label="Shelves">${groups.map((g) => `<a class="tag" href="#${groupSlug(g)}">${escape(g)}</a>`).join("")}</nav>${groups
    .map((g) => {
      const list = entries.filter((e) => e.group === g);
      return `<section class="shelf" id="${groupSlug(g)}"><header><h2>${escape(g)}</h2><span>${list.length} ${list.length === 1 ? "page" : "pages"}</span></header><div class="cards">${list
        .map(
          (e) =>
            `<a class="card" href="${e.url}"><span class="row"><b>${e.sub.length ? `${e.sub.length} ${e.sub.length === 1 ? "subsection" : "subsections"}` : "No subsections"}</b><span>${n(e.words)} words</span></span><strong>${escape(e.title)}</strong><p>${escape(e.summary)}</p></a>`,
        )
        .join("")}</div></section>`;
    })
    .join("")}</div>`;
}

export const search = `<div class="wrap searchpage"><h1 class="d2">${heading("Search *the docs*.")}</h1><form action="/search/" role="search"><div class="q">${icon("search")}<label class="sr" for="query">Search every page of the documentation</label><input type="search" id="query" name="q" placeholder="wait-for, compaction, approval, TOON" maxlength="240" aria-describedby="query-help" autocomplete="off" spellcheck="false" autofocus></div><small id="query-help">Put quotation marks around an exact phrase.</small></form><p id="status" role="status"></p><div id="results"></div><noscript><p class="lede">Full-text search needs JavaScript. <a class="txt" href="/docs/">Browse the docs instead.</a></p></noscript></div>`;

export const missing = `<div class="wrap simple"><p class="kick"><span class="joint" aria-hidden="true"></span>404</p><h1 class="d2">${heading("No such *page*.")}</h1><p class="lede">This page may have moved. Search for it, or start from the documentation.</p><div class="cta"><a class="btn go" href="/docs/">Open the docs</a><a class="btn" href="/search/" data-palette>${icon("search")}Search</a></div></div>`;
