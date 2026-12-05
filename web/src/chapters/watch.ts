import { corpus, rules } from "../facts";
import { escape } from "../layout";
import delta from "../markup/delta";
import rulesFigure from "../markup/rules";
import tester from "../markup/tester";
import { chapterClose, chapterOpen, copy, section, spell, type Chapter, type Ctx } from "../parts";

export const watch: Chapter = {
  id: "watch",
  number: "02",
  label: "Watch and detect",
  short: "Watch",
  icon: "eye",
  colour: "#4ade80",
  title: "Every pane, *read as it happens*.",
  thesis:
    "`ft watch` captures what each pane prints, remembers what it has already seen, and runs the new text through a rule pack written for the agents you use. A match becomes an event with a rule ID, a severity and the values the rule pulled out of the text.",
  stats: [
    [String(rules.length), "detection rules"],
    [String(new Set(rules.flatMap((r) => (r.workflow ? [r.workflow] : []))).size), "workflows"],
    [String(corpus.length), "corpus samples"],
    ["200 ms", "capture interval"],
  ],
  sections: [
    ["capture", "Capture"],
    ["detect", "Try the rules"],
    ["rules", "Every rule"],
    ["workflows", "Workflows"],
  ],
};

/**
 * What each workflow that a built-in rule names does, from its steps in crates/frankenterm-core/src/workflows/
 * (handlers.rs and builtin_workflows.rs). Where the code and the README's handler catalog differ, this follows the code.
 */
const WORKFLOW_STEPS: Record<string, string[]> = {
  handle_usage_limits: ["Exit Codex", "Save a session summary", "Switch to the best account"],
  handle_claude_code_limits: ["Check the pane", "Skip a repeat", "Classify the limit", "Audit and plan recovery"],
  handle_gemini_quota: ["Classify the quota", "Record it in the audit log", "Plan recovery"],
  handle_compaction: ["Wait for the compaction", "Have the agent reread AGENTS.md", "Confirm the prompt went in"],
  handle_session_end: ["Read tokens and cost", "Save a session record"],
  handle_session_start_context: ["Search past sessions", "Send hints as the first prompt"],
  handle_auth_required: ["Identify the sign-in", "Record it", "Plan recovery", "Cool down"],
  handle_on_error_cass_search: ["Search past sessions for the error", "Collect the fixes", "Record them"],
};

/** The workflows the built-in rules start, in the order the rules name them. */
export const workflows = [...new Set(rules.flatMap((r) => (r.workflow ? [r.workflow] : [])))].map((name) => {
  const steps = WORKFLOW_STEPS[name];
  if (!steps) throw Error(`Give the steps of the workflow ${name} in chapters/watch.ts`);
  return { name, steps, rules: rules.filter((r) => r.workflow === name).map((r) => r.id) };
});

/** How a detection becomes an action, drawn above the workflow cards. */
const flowStrip = `<ol class="flow-strip reveal" aria-label="From output to action"><li><span>Agent prints</span></li><li><span>Rule matches</span></li><li><span>Workflow starts</span></li><li class="gate"><span>Policy gate</span></li><li><span>Pane gets input</span></li></ol>`;

const workflowList = () =>
  `${flowStrip}<ul class="flows">${workflows
    .map(
      (w) =>
        `<li class="reveal${w.rules.length > 6 ? " wide" : ""}"><p class="flow-name"><code>${escape(w.name)}</code></p><ol class="flow-steps">${w.steps
          .map((s) => `<li>${escape(s)}</li>`)
          .join("")}</ol><p class="flow-rules">${w.rules.map((id) => `<span class="tag">${escape(id)}</span>`).join("")}</p></li>`,
    )
    .join("")}</ul>`;

export const renderWatch = (ctx: Ctx) =>
  chapterOpen(watch) +
  section({
    id: "capture",
    eyebrow: "Capture",
    title: "Only the *new* text.",
    kicker:
      "Each pass reads a pane’s recent output and lines it up against the last capture, using up to 1 MiB of overlap, to find where the new text begins. If the two ever fail to line up, ft keeps what it read and marks the gap.",
    more: ["The capture loop", "deep-dive-the-watcher-capture-loop"],
    body: delta(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "detect",
    eyebrow: "Detection",
    title: "Try the *rule pack*.",
    kicker:
      "The built-in pack, compiled from the Rust source and running in your browser. Pick a sample from the test corpus or paste your own output; the near-misses show how a rule tells a real limit from a passing mention.",
    more: ["How the engine works", "deep-dive-pattern-engine-architecture"],
    body: tester(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "rules",
    eyebrow: "Every rule",
    title: `All ${spell(rules.length)} *rules*.`,
    kicker:
      "Each rule is data: the agent, the event it reports, a severity, the keywords that make it a candidate, and an optional regex that confirms it and pulls out values.",
    more: ["Rule drift workflow", "rule-drift-workflow"],
    body: rulesFigure(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "workflows",
    eyebrow: "Workflows",
    title: "From an event to *an action*.",
    kicker:
      "Run `ft watch --auto-handle` and a detection starts a workflow. A workflow that types into a pane goes through the same policy gate as anyone else.",
    more: ["The workflow catalog", "deep-dive-built-in-workflow-handler-catalog"],
    body: workflowList(),
    ref: ctx.ref,
  }) +
  chapterClose;
