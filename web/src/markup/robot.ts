import robotData from "../data/robot.json";
import { badge, paint, stats, typed, verdict, type Capture } from "../figures/robot";
import { escape } from "../layout";
import { figure, read, seg, type Ctx } from "../parts";

/** What each recorded or example response is called on its button. A capture without a name stops the build. */
const LABELS: Record<string, string> = {
  usage: "rules test: usage limit",
  compaction: "rules test: compaction",
  why: "why",
  help: "help",
  state: "state",
  text: "get-text",
};

/** The envelope's fields, as the RobotResponse struct in crates/frankenterm/src/main.rs serializes them. */
const FIELDS: [string, string][] = [
  ["ok", "true, or false with the error fields"],
  ["data", "the answer"],
  ["error", "what went wrong, when ok is false"],
  ["error_code", "a stable code for it"],
  ["hint", "what to try next"],
  ["elapsed_ms", "time taken"],
  ["version", "the ft that answered"],
  ["now", "epoch milliseconds"],
  ["schema_version", "the envelope's own version"],
];

export default (ctx: Ctx) => {
  const captures = robotData.captures as Capture[];
  for (const c of captures) if (!LABELS[c.id]) throw Error(`The robot figure has no label for capture ${c.id}`);
  // The figure opens on a recorded help response, where TOON's saving is plain to see.
  const first = captures.find((c) => c.id === "help") ?? captures[0]!;
  const s = stats(first);
  const body = `<div class="rb-controls">
<div class="rb-ctl"><p class="micro">Command</p>${seg("rb-cmd", "Command", captures.map((c) => [c.id, LABELS[c.id]!]), first.id)}</div>
<div class="rb-ctl"><p class="micro">Format</p>${seg("rb-fmt", "Format", [["json", "JSON"], ["toon", "TOON"]], "json")}</div>
</div>
<div class="rb-grid">
<div class="rb-term"><div class="rb-bar" aria-hidden="true"><i></i><i></i><i></i><span>stdout, with --stats on stderr</span></div>
<div class="rb-head"><p class="rb-line"><span class="rb-ps" aria-hidden="true">$ </span><span data-cmd>${escape(typed(first, "json"))}</span></p><p class="rb-line rb-err" data-stat>${escape(s.line)}</p></div>
<pre class="rb-out" data-out tabindex="0" role="region" aria-label="The response">${paint(first, "json")}</pre></div>
<div class="rb-side">
<p class="rb-badge${first.recorded ? "" : " rb-example"}" data-badge>${escape(badge(first, robotData.version))}</p>
<p class="rb-note" data-note>${escape(first.note)}</p>
<div class="rb-reads">${read("json", "JSON", String(s.json), "tokens")}${read("toon", "TOON", String(s.toon), "tokens")}${read("saved", "Saved", `${s.saved < 0 ? "−" : ""}${Math.abs(s.saved)}%`, "by TOON")}</div>
<p class="rb-verdict" data-verdict aria-live="polite">${escape(verdict(first))}</p>
<div class="rb-env"><p class="micro">The envelope, on every command</p><dl>${FIELDS.map(([k, v]) => `<div><dt>${k}</dt><dd>${escape(v)}</dd></div>`).join("")}</dl></div>
</div>
</div>`;
  return figure({
    name: "robot",
    todo: "Pick a command, then switch between JSON and TOON.",
    kind: "live",
    body,
    data: { robot: ctx.data.robot!, first: first.id },
    note: "Recorded `ft robot` responses. Token counts use the same estimate `--stats` prints.",
    ref: ctx.ref,
  });
};
