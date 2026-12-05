/**
 * A worked example of `ft tx run`: four steps across four panes, each with its undo. Event names, reason and error
 * codes, lifecycle states and the order of compensation follow crates/frankenterm-core/src/tx_execution.rs and plan.rs:
 * prepare checks every step, commit runs them in order and stops at the first failure (the commit report marks later
 * steps skipped, `commit_skipped_after_failure`, and no event is recorded for them), and compensation runs for the
 * committed steps, newest first. Ledger hashes are illustrative; ft's keys are `txk:v2:` and a SHA-256 over the plan,
 * step and action.
 */
import { $, $$, reduced, seen, seg } from "./lib";

export const STEPS = [
  { id: "tx-step:1", pane: 3, run: "git apply rename-tests.patch", undo: "git apply -R rename-tests.patch" },
  { id: "tx-step:2", pane: 7, run: "git apply rename-storage.patch", undo: "git apply -R rename-storage.patch" },
  { id: "tx-step:3", pane: 9, run: "git apply rename-api.patch", undo: "git apply -R rename-api.patch" },
  { id: "tx-step:4", pane: 12, run: "git apply rename-docs.patch", undo: "git apply -R rename-docs.patch" },
];

export type StepState = "planned" | "ready" | "committed" | "failed" | "skipped" | "compensated";
export interface Frame {
  /** The event ft records, as `reason_code` on a `TxObservabilityEvent`, or a step's own reason. */
  event: string;
  detail?: string;
  tone?: "ok" | "bad" | "warn" | "dim";
  /** The contract's lifecycle state once this frame has happened. */
  state: string;
  phase: "prepare" | "commit" | "compensate" | "done";
  steps: StepState[];
  undo: boolean[];
  ledger?: { step: string; kind: "action" | "compensation"; outcome: string };
}

/** Every frame of one run, failing at step `fail` (1 to 4), or at none when it is 0. */
export function frames(fail: number): Frame[] {
  const out: Frame[] = [];
  const steps: StepState[] = STEPS.map(() => "planned");
  const undo = STEPS.map(() => false);
  let state = "planned";
  const push = (f: Omit<Frame, "steps" | "undo" | "state"> & { state?: string }) => {
    if (f.state) state = f.state;
    out.push({ ...f, state, steps: [...steps], undo: [...undo] });
  };
  push({ event: "tx.prepare.started", phase: "prepare", tone: "dim" });
  STEPS.forEach((_, i) => (steps[i] = "ready"));
  push({ event: "tx.prepare.all_ready", detail: "every step passed its gates", phase: "prepare", tone: "ok", state: "prepared" });
  push({ event: "tx.commit.started", phase: "commit", tone: "dim", state: "committing" });
  for (const [i, s] of STEPS.entries()) {
    if (i + 1 === fail) {
      steps[i] = "failed";
      // The steps after it never run: the commit report marks them skipped, and no event is recorded for them.
      for (let j = i + 1; j < STEPS.length; j++) steps[j] = "skipped";
      push({ event: "tx.commit.step_failed", detail: `${s.id} commit_step_failed_injected FTX3999`, phase: "commit", tone: "bad", ledger: { step: s.id, kind: "action", outcome: "failed" } });
      break;
    }
    steps[i] = "committed";
    push({ event: "tx.commit.step_committed", detail: `${s.id} send_text_succeeded`, phase: "commit", tone: "ok", ledger: { step: s.id, kind: "action", outcome: "success" } });
  }
  if (!fail) {
    push({ event: "tx.execution.committed", detail: "every step committed", phase: "done", tone: "ok", state: "committed" });
    return out;
  }
  push({ event: "tx.compensation.started", detail: fail === 1 ? "no step committed" : `undo ${fail - 1} committed ${fail === 2 ? "step" : "steps"}, newest first`, phase: "compensate", tone: "dim", state: "compensating" });
  if (fail === 1) {
    // Nothing had committed, so there is nothing to undo, and ft reports the transaction as compensated.
    push({ event: "tx.compensation.nothing_to_compensate", detail: "no undo to run", phase: "compensate", tone: "ok" });
    push({ event: "tx.execution.compensated", detail: "outcome compensated", phase: "done", tone: "ok", state: "compensated" });
    return out;
  }
  // The compensation phase records its outcome first; each step's undo is written to the ledger, with its own event,
  // after it (run_compensation_phase, then record_compensation_results_to_ledger).
  push({ event: "tx.compensation.fully_rolled_back", detail: `${fail - 1} ${fail === 2 ? "undo" : "undos"} succeeded`, phase: "compensate", tone: "ok" });
  for (let i = fail - 2; i >= 0; i--) {
    steps[i] = "compensated";
    undo[i] = true;
    push({ event: "tx.compensate.step_compensated", detail: `${STEPS[i]!.id} ${STEPS[i]!.undo.split(" ").slice(-1)[0]} reversed`, phase: "compensate", tone: "ok", ledger: { step: STEPS[i]!.id, kind: "compensation", outcome: "compensated" } });
  }
  push({ event: "tx.execution.compensated", detail: "outcome compensated", phase: "done", tone: "ok", state: "rolled_back" });
  return out;
}

/** A short stand-in hash, so that each record visibly carries the one before it. Not ft's hash. */
function hex(s: string) {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) h = Math.imul(h ^ s.charCodeAt(i), 0x01000193) >>> 0;
  return h.toString(16).padStart(8, "0");
}

export const PHASES: Frame["phase"][] = ["prepare", "commit", "compensate", "done"];

const STATE_LABEL: Record<StepState, string> = {
  planned: "planned",
  ready: "ready",
  committed: "committed",
  failed: "failed",
  skipped: "skipped",
  compensated: "undone",
};

export const command = (fail: number) => `ft tx run --contract-file tx.json${fail ? ` --fail-step tx-step:${fail}` : ""}`;

/** The figure's moving parts for the frames up to `n`, as markup. */
export function view(all: Frame[], n: number) {
  const f = all[Math.max(0, n - 1)]!;
  const shown = all.slice(0, n);
  const rows = STEPS.map(
    (s, i) =>
      `<li data-st="${f.steps[i]}"${f.undo[i] ? " data-undone" : ""}><span class="tx-n">${i + 1}</span><span class="tx-act"><small>pane ${s.pane} · ${s.id}</small><code>${s.run}</code><code class="tx-undo">↺ ${s.undo}</code></span><span class="tx-st">${STATE_LABEL[f.steps[i]!]}</span></li>`,
  ).join("");
  const log = shown
    .map((x) => `<li class="${x.tone ?? ""}"><b>${x.event}</b>${x.detail ? ` <span>${x.detail}</span>` : ""}</li>`)
    .join("");
  let prev = "";
  const ledger = shown
    .filter((x) => x.ledger)
    .map((x, i) => {
      const key = hex(`${x.ledger!.kind}|tx-plan:session-token|${x.ledger!.step}`);
      const self = hex(`${key}|${x.ledger!.outcome}|${prev}`);
      const row = `<li><span class="tx-n">${i + 1}</span><code>txk:v2:${key}…</code><span>${x.ledger!.step} · ${x.ledger!.kind}</span><span class="tx-o" data-o="${x.ledger!.outcome}">${x.ledger!.outcome}</span><code class="tx-prev">${prev ? `prev ${prev}…` : "first record"}</code></li>`;
      prev = self;
      return row;
    })
    .join("");
  // A phase is behind the run only if it happened: a clean commit never compensates.
  const reached = new Set(shown.map((x) => x.phase));
  const phases = Object.fromEntries(
    PHASES.map((p) => [p, p === f.phase ? "now" : reached.has(p) ? "past" : ""]),
  ) as Record<Frame["phase"], string>;
  return { rows, log, ledger, state: f.state, phase: f.phase, phases };
}

/* ---------- Behaviour ---------- */

export default function mount(root: HTMLElement) {
  const steps = $(root, ".tx-steps");
  const log = $(root, ".tx-log");
  const ledger = $(root, ".tx-ledger");
  const state = $(root, "[data-state]");
  const cmd = $(root, "[data-cmd]");
  const phases = $$<HTMLElement>(root, "[data-phase]");
  const replay = $<HTMLButtonElement>(root, "[data-replay]");
  const said = $(root, "[data-said]");
  let fail = Number(root.querySelector<HTMLElement>('[data-seg="tx-fail"] [aria-pressed="true"]')?.dataset.v ?? 3);
  let timer = 0;
  let run = 0;

  const draw = (all: Frame[], n: number) => {
    const v = view(all, n);
    steps.innerHTML = v.rows;
    log.innerHTML = v.log;
    log.scrollTop = log.scrollHeight;
    ledger.innerHTML = v.ledger || `<li class="tx-empty">No record yet: prepare writes none.</li>`;
    ledger.scrollTop = ledger.scrollHeight;
    state.textContent = v.state;
    for (const p of phases) p.dataset.on = v.phases[p.dataset.phase as Frame["phase"]] ?? "";
    root.dataset.phase = v.phase;
  };
  /** Plays a run. One the reader started ends with a single announcement of how it ended. */
  const play = (asked: boolean) => {
    clearTimeout(timer);
    const all = frames(fail);
    const id = ++run;
    cmd.textContent = command(fail);
    const end = () => {
      if (asked) said.textContent = `The run ended in state ${all.at(-1)!.state}, after ${all.at(-1)!.event}.`;
    };
    if (reduced) {
      draw(all, all.length);
      return end();
    }
    let n = 1;
    const tick = () => {
      if (id !== run) return;
      draw(all, n);
      if (n++ < all.length) timer = window.setTimeout(tick, n <= 3 ? 520 : 680);
      else end();
    };
    tick();
  };
  seg(root, "tx-fail", (v) => {
    fail = Number(v);
    play(true);
  });
  replay.addEventListener("click", () => play(true));
  // The first time it comes into view the page's finished run replays from the start, unless the reader got there first.
  seen(root, () => {
    if (!run) play(false);
  });
}
