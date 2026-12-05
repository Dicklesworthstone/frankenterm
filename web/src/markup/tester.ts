import { shipped } from "../data";
import { Engine } from "../engine";
import { corpus } from "../facts";
import { escape } from "../layout";
import { figure, type Ctx } from "../parts";
import { result, summary, verdict } from "../figures/tester";

export const AGENT_NAME: Record<string, string> = {
  claude_code: "Claude Code",
  codex: "Codex",
  gemini: "Gemini",
  wezterm: "Terminal",
};

const engine = new Engine(shipped);
const id = (f: (typeof corpus)[number]) => `${f.agent}/${f.name}`;
const find = (key: string) => {
  const f = corpus.find((c) => id(c) === key);
  if (!f) throw Error(`tester: no fixture ${key}`);
  return f;
};

/** Samples worth one press each: what the pack is for, and what it deliberately ignores. */
const PICKS: [label: string, fixture: string][] = [
  ["Codex usage limit", "codex/usage_reached_v3"],
  ["Edit prompt", "claude_code/approval_edit_cli_2026_10"],
  ["Compaction", "claude_code/compaction_v2"],
  ["Session summary", "codex/session_summary_v2"],
  ["Near-miss", "claude_code/usage_reached_near_miss"],
  ["An agent’s prose", "wezterm/connection_lost_fp_prose"],
];
const FIRST = PICKS[0]![1];

const options = () =>
  ["claude_code", "codex", "gemini", "wezterm"]
    .flatMap((agent) => {
      const own = corpus.filter((f) => f.agent === agent);
      const group = (label: string, list: typeof own) =>
        list.length
          ? `<optgroup label="${escape(`${AGENT_NAME[agent]}: ${label}`)}">${list
              .map((f) => `<option value="${escape(id(f))}"${id(f) === FIRST ? " selected" : ""}>${escape(id(f))}</option>`)
              .join("")}</optgroup>`
          : "";
      return [group("detections", own.filter((f) => f.expect.length)), group("no detection expected", own.filter((f) => !f.expect.length))];
    })
    .join("");

export default (ctx: Ctx) => {
  const first = find(FIRST);
  const res = engine.detect(first.text);
  // The stages are drawn by a JavaScript port so each step can be shown; the detections come from the real engine.
  const note =
    "Detections come from FrankenTerm’s own `patterns.rs`, compiled to WebAssembly, which gives the native build’s answer on every fixture in the corpus. The first two stages are drawn by a JavaScript port so you can see each step.";
  return figure({
    name: "tester",
    todo: "Pick a sample, or paste output from one of your own agents.",
    kind: "live",
    data: { detect: ctx.data.detect!, engine: ctx.wasm("ft-engine.wasm") },
    body: `<div class="tt-grid"><div class="tt-in">
<div class="tt-picks" role="group" aria-label="Samples">${PICKS.map(
      ([label, f]) => `<button type="button" class="tag" data-fixture="${escape(f)}" aria-pressed="${f === FIRST}" disabled>${escape(label)}</button>`,
    ).join("")}</div>
<label class="tt-select"><span>Every fixture in the corpus</span><select data-sample disabled><option value="">Your own text</option>${options()}</select></label>
<label class="tt-box"><span class="tt-label">Agent output</span><textarea data-text rows="7" spellcheck="false" autocapitalize="off" autocomplete="off">${escape(first.text)}</textarea></label>
<div data-expect>${verdict(
      res.detections.map((d) => d.rule.id),
      first.expect.map((e) => e.rule_id),
    )}</div></div>
<div class="tt-out"><p class="tt-real" data-real><span class="tt-badge">patterns.rs · WebAssembly<span data-us class="tt-pending"> · 0.0 µs a run</span></span>The real engine, running in your browser.</p><p class="tt-sum" data-sum>${escape(summary(res))}</p><p class="sr" data-said aria-live="polite"></p><div data-out>${result(res, engine.anchors.length)}</div></div></div>`,
    note,
    ref: ctx.ref,
  });
};
