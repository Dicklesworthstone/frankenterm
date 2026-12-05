import { command, frames, view, type Frame } from "../figures/tx";
import { escape } from "../layout";
import { figure, icon, seg, type Ctx } from "../parts";

const FAIL = 3;

export default (ctx: Ctx) => {
  const all = frames(FAIL);
  const v = view(all, all.length);
  const phase = (id: Frame["phase"], label: string) => `<li data-phase="${id}" data-on="${v.phases[id]}">${escape(label)}</li>`;
  const body = `<div class="tx-top">
<div class="tx-pick"><span class="micro">Fail at</span>${seg("tx-fail", "Inject a failure at", [["0", "None"], ["1", "Step 1"], ["2", "Step 2"], ["3", "Step 3"], ["4", "Step 4"]], String(FAIL))}</div>
<button type="button" class="tx-replay" data-replay>${icon("redo")}Run again</button>
</div>
<p class="tx-cmd"><span class="dim">$</span> <span data-cmd>${escape(command(FAIL))}</span></p>
<div class="tx-grid">
<div class="tx-left">
<ol class="tx-phases" aria-label="Phases">${phase("prepare", "Prepare")}${phase("commit", "Commit")}${phase("compensate", "Compensate")}</ol>
<p class="tx-state">Contract state <b data-state>${v.state}</b></p><p class="sr" data-said aria-live="polite"></p>
<ol class="tx-steps" aria-label="The four steps">${v.rows}</ol>
</div>
<div class="tx-right">
<div class="term tx-term"><div class="term-bar" aria-hidden="true"><i></i><i></i><i></i><span>Events</span></div><ol class="tx-log term-body" aria-label="Events, in order">${v.log}</ol></div>
<div class="tx-led"><p class="micro">Idempotency ledger</p><ol class="tx-ledger" aria-label="Ledger records">${v.ledger}</ol></div>
</div>
</div>`;
  return figure({
    name: "tx",
    todo: "Inject a failure at any step and watch ft undo what it already did.",
    kind: "example",
    controls: true,
    body,
    note: "Event names, codes and states are ft’s, from `tx_execution.rs`, and `--fail-step` is the real flag for injecting a failure. Each ledger record holds the hash of the one before it.",
    ref: ctx.ref,
  });
};
