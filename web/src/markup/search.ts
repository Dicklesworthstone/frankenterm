import { command, index, PRESETS, rows, search, SEGMENTS, summary } from "../figures/search";
import { escape } from "../layout";
import { figure, icon, seg, type Ctx } from "../parts";

/** The figure as the script leaves it on load: a hybrid search for an exact string. */
const QUERY = PRESETS[0]!;
const MODE = "hybrid";

export default (ctx: Ctx) => {
  const a = search(index(), QUERY, MODE);
  const panes = new Set(SEGMENTS.map((s) => s.pane)).size;
  const body = `<form class="sr-form" role="search" aria-label="Search the captured output">
<label class="sr-field">${icon("search")}<span class="sr-label">Search ${SEGMENTS.length} captured segments</span><input class="sr-q" type="search" name="q" value="${escape(QUERY)}" autocomplete="off" autocapitalize="off" spellcheck="false" enterkeyhint="search"></label>
${seg("sr-mode", "Search mode", [["lexical", "Lexical"], ["semantic", "Semantic"], ["hybrid", "Hybrid"]], MODE)}
</form>
<div class="sr-try"><span class="micro">Try</span><div class="presets">${PRESETS.map(
    (q) => `<button type="button" class="tag" data-q="${escape(q)}" aria-pressed="${q === QUERY}">${escape(q)}</button>`,
  ).join("")}</div></div>
<div class="sr-status"><code class="sr-cmd" data-cmd>${escape(command(QUERY, MODE))}</code><p class="sr-sum" data-summary aria-live="polite">${escape(summary(a))}</p></div>
<ol class="sr-results" aria-label="Results, best first">${rows(a)}</ol>`;
  return figure({
    name: "search",
    todo: "Search one night of agent output three ways.",
    kind: "live",
    body,
    note: `${SEGMENTS.length} sample segments from ${panes} panes, searched by ft’s own \`fnv1a-hash-128\` embedding and rank fusion, ported to your browser, beside FTS5-style BM25.`,
    ref: ctx.ref,
  });
};
