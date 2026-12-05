import {
  ACTORS,
  decisionJson,
  evaluate,
  INITIAL,
  LABEL,
  next,
  PANE,
  sentence,
  STEPS,
  strip,
  TEXTS,
  trust,
} from "../figures/gate";
import { escape } from "../layout";
import { figure, seg, toggle, type Ctx } from "../parts";

/** A fixed code for the page as built; the script issues a fresh one for each new refusal. */
const CODE = "K7Q2M9XD";
const ICONS = `<svg class="i-pass" viewBox="0 0 16 16" aria-hidden="true"><path d="m3.5 8.4 3 3 6-6.6"/></svg><svg class="i-deny" viewBox="0 0 16 16" aria-hidden="true"><path d="M4.5 4.5l7 7M11.5 4.5l-7 7"/></svg><svg class="i-approve" viewBox="0 0 16 16" aria-hidden="true"><rect x="3.5" y="7.2" width="9" height="6" rx="1.4"/><path d="M5.6 7.2V5.6a2.4 2.4 0 0 1 4.8 0v1.6"/></svg>`;

const group = (title: string, body: string) => `<div class="gc-group"><p class="micro">${escape(title)}</p>${body}</div>`;
const labelled = (title: string, body: string) => `<div class="gc-row"><span class="gc-label">${escape(title)}</span>${body}</div>`;

export default (ctx: Ctx) => {
  const r = evaluate(INITIAL);
  // 24 hours after a fixed moment, so the built page doesn’t change from build to build.
  const expires = 1_796_400_000_000 + 86_400_000;
  const controls = `<div class="gate-controls">
${group("Who sends it", `${seg("gate-actor", "Who sends it", ACTORS, INITIAL.actor)}<p class="gc-trust" data-trust>${escape(trust(INITIAL))}</p>`)}
${group("What it sends", seg("gate-text", "What it sends", TEXTS.map((t) => [t.id, t.text]), INITIAL.text))}
${group(
  `Pane ${PANE}`,
  labelled("Shell", seg("gate-shell", "Shell", [["prompt", "At a prompt"], ["running", "Command running"], ["unknown", "No evidence"]], INITIAL.shell)) +
    labelled("Screen", seg("gate-screen", "Screen", [["normal", "Normal"], ["full", "Full-screen app"], ["unknown", "Unknown"]], INITIAL.screen)) +
    labelled("Reservation", seg("gate-reservation", "Reservation", [["free", "Free"], ["held", "Held by another"], ["unknown", "Lookup failed"]], INITIAL.reservation)),
)}
${group(
  "Conditions",
  `<div class="toggles">${toggle("gate-gap", "Capture gap")}${toggle("gate-rate", "30 sends this minute")}${toggle("gate-trauma", "Failed 3 times in a row")}${toggle("gate-kill", "Kill switch tripped")}</div>`,
)}
<p class="gate-strip" data-strip data-verdict="${r.verdict}"><i aria-hidden="true"></i><span>${escape(strip(r))}</span></p>
</div>`;
  const steps = `<div class="gate-steps"><p class="micro">The checks, in order</p><ol>${STEPS.map((step, i) => {
    const s = r.steps[i]!;
    return `<li class="gs" data-step="${step.id}" data-status="${s.status}"><span class="gs-n">${i + 1}</span><span class="gs-main"><b>${escape(step.name)}</b><span class="gs-note">${escape(s.note)}</span></span><span class="gs-mark">${ICONS}</span></li>`;
  }).join("")}</ol></div>`;
  const decision = `<div class="gate-decision" data-decision data-verdict="${r.verdict}">
<p class="micro">What ft returns</p>
<p class="gd-label"><i aria-hidden="true"></i><span data-label>${LABEL[r.verdict]}</span></p>
<p class="gd-say" data-say aria-live="polite">${escape(sentence(r))}</p>
<pre class="gd-json" data-json tabindex="0" role="region" aria-label="The decision">${decisionJson(INITIAL, r, CODE, expires)}</pre>
<div class="gd-next" data-next${r.verdict === "approve" ? "" : " hidden"}><p class="micro">To let it through</p><pre class="gd-cli">${next(INITIAL, CODE)}</pre></div>
</div>`;
  return figure({
    name: "gate",
    todo: "Change who is sending, what, and the state of the pane.",
    kind: "live",
    body: `<div class="gate-grid">${controls}${steps}${decision}</div>`,
    data: { code: CODE, expires: String(expires) },
    note: "The checks a `send_text` meets, in the order `evaluate_authorization` in `policy.rs` runs them, with ft’s own rule codes and the default `[safety]` settings.",
    ref: ctx.ref,
  });
};
