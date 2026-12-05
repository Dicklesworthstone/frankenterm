import { corpus, rules } from "../facts";
import { escape } from "../layout";
import { figure, type Ctx } from "../parts";
import { AGENT_NAME } from "./tester";

/** A fixture whose recorded answer is this rule alone, for the "Try it" button. Rules without one get none. */
function sample(id: string) {
  const own = corpus.filter((f) => f.expect.length === 1 && f.expect[0]!.rule_id === id && !/dogfood|_fp_|ansi/.test(f.name));
  const any = own.length ? own : corpus.filter((f) => f.expect.some((e) => e.rule_id === id));
  const f = any[0];
  return f ? `${f.agent}/${f.name}` : undefined;
}
const fixtures = (id: string) => corpus.filter((f) => f.expect.some((e) => e.rule_id === id)).length;

const AGENTS = ["claude_code", "codex", "gemini", "wezterm"] as const;
const SEVERITIES = ["critical", "warning", "info"] as const;

/** On a phone the list opens with this many rules, and a button shows the rest. */
const FIRST = 6;
const row = (r: (typeof rules)[number], i: number) => {
  const s = sample(r.id);
  const shown = r.anchors.slice(0, 3);
  const more = r.anchors.length - shown.length;
  const count = fixtures(r.id);
  return `<li class="rl-row${i < FIRST ? "" : " later"}" data-agent="${r.agent}" data-sev="${r.severity}">
<div class="rl-main"><p class="rl-id"><i class="rl-dot" aria-hidden="true"></i><code>${escape(r.id)}</code><span class="rl-sev">${r.severity}</span></p><p class="rl-desc">${escape(r.description)}</p></div>
<div class="rl-anchors"><span class="rl-k">Anchors</span>${shown.map((a) => `<span class="rl-a">${escape(a)}</span>`).join("")}${more ? `<span class="rl-more">+${more}</span>` : ""}<span class="rl-k">${r.regex ? "then a regex" : "no regex"}</span></div>
<div class="rl-side"><p class="rl-wf">${r.workflow ? `<code>${escape(r.workflow)}</code>` : `<span>no workflow</span>`}</p>${
    s
      ? `<button type="button" class="btn sm rl-try" data-fixture="${escape(s)}" aria-label="Try it: ${escape(r.id)}">Try it</button>`
      : `<p class="rl-nofix">No corpus sample</p>`
  }<p class="rl-n">${count} fixture${count === 1 ? "" : "s"}</p></div></li>`;
};

export default (_ctx: Ctx) => {
  const counts = Object.fromEntries(AGENTS.map((a) => [a, rules.filter((r) => r.agent === a).length]));
  const seg = `<div class="seg" role="group" aria-label="Agent" data-seg="agent"><button type="button" data-v="all" aria-pressed="true">All <b>${rules.length}</b></button>${AGENTS.map(
    (a) => `<button type="button" data-v="${a}" aria-pressed="false">${AGENT_NAME[a]} <b>${counts[a]}</b></button>`,
  ).join("")}</div>`;
  const sev = `<div class="rl-sevs" role="group" aria-label="Severity">${SEVERITIES.map(
    (s) =>
      `<button type="button" class="rl-sv" data-sev="${s}" aria-pressed="true"><i aria-hidden="true"></i>${s} <b>${rules.filter((r) => r.severity === s).length}</b></button>`,
  ).join("")}</div>`;
  return figure({
    name: "rules",
    todo: "Filter by agent or severity, and press Try it to load a rule’s corpus sample into the tester above.",
    kind: "live",
    body: `<div class="rl-controls">${seg}${sev}</div>
<p class="rl-count" role="status">Showing all ${rules.length} rules.</p>
<div class="rl-scroll" tabindex="0" role="region" aria-label="Built-in rules"><ol class="rl-list">${rules.map(row).join("")}</ol></div>
<p class="rl-show"><button type="button" class="btn sm" data-more>Show the other ${rules.length - FIRST} rules</button></p>`,
    note: "Read from `patterns.rs` when this page was built. Every match records an event that `ft events`, Robot Mode and MCP clients can read.",
  });
};
