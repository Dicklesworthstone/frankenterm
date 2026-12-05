import { render, SCENARIOS, start, WINDOW } from "../figures/delta";
import { figure, icon, seg, type Ctx } from "../parts";

export default (ctx: Ctx) =>
  figure({
    name: "delta",
    todo: "Choose what the pane does before the next poll, and watch what ft stores.",
    kind: "live",
    body: `<div class="dl-controls"><div class="dl-pick"><p class="dl-ask" id="dl-ask">Before the next poll, the pane</p>${seg(
      "between",
      "Before the next poll, the pane",
      SCENARIOS,
      "steady",
    )}</div><div class="dl-buttons"><button type="button" class="btn sm" data-poll disabled>${icon("redo")}<span>Poll again</span></button><button type="button" class="btn sm ghost" data-reset disabled>Start over</button></div></div>
<div class="dl-view">${render(start())}</div><p class="sr" data-said aria-live="polite"></p>`,
    note: `A miniature of \`extract_delta\` in ingest.rs, reading the pane’s last ${WINDOW} lines. \`ft watch\` runs it on every pane, every 200 ms by default.`,
    ref: ctx.ref,
  });
