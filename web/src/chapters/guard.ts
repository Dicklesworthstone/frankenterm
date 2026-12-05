import { escape } from "../layout";
import tx from "../markup/tx";
import { chapterClose, chapterOpen, copy, icon, section, type Chapter, type Ctx } from "../parts";

export const guard: Chapter = {
  id: "survive",
  number: "05",
  label: "Crash survival",
  short: "Survive",
  icon: "shield",
  colour: "#fb7185",
  title: "Crash the mux. *Keep every pane.*",
  thesis:
    "With the PTY guardian, your shells and agents outlive the mux server. Upgrade it, roll it back or kill it outright: every process keeps running and every line of history stays put. Scrolled-off output goes to an encrypted store on disk, and a change across several panes runs as a transaction with an undo for each step.",
  sections: [
    ["guardian", "PTY guardian"],
    ["scrollback", "Durable scrollback"],
    ["tx", "Transactions"],
    ["audit", "Audit"],
  ],
};

/**
 * Test results for the guardian, each from the bead or evidence directory that recorded it (native macOS runs):
 * ft-9ojeh.1, 7xqz4.8.12.6, ft-7qcse, ft-gpxow and ft-zy6g7.
 */
const RUNS: [value: string, label: string, text: string][] = [
  ["59/0", "checks passed, none failed", "60 live panes through a mux upgrade, a rollback and two crashes. Every pane kept its process and its history."],
  ["76/0", "checks passed, none failed", "12 panes through six SIGKILLs of the mux in a row."],
  ["98 s", "to restore 2M rows", "50 panes holding 40,000 rows each, back after a SIGKILL, every one with its newest row."],
  ["603/603", "lines, exactly once", "A flood of typed input through an upgrade arrived in order, with no line lost or doubled."],
  ["~1 s", "to reconnect", "FrankenTerm.app keeps the same windows, tabs and panes while the mux under it is replaced."],
];

/** The survival timeline: what each process does while the mux is upgraded, rolled back and killed twice. */
const timeline = () => {
  const events: [at: number, label: string, kind: "swap" | "kill"][] = [
    [18, "upgrade", "swap"],
    [40, "rollback", "swap"],
    [62, "SIGKILL", "kill"],
    [84, "SIGKILL", "kill"],
  ];
  const lanes: [name: string, note: string, cls: string][] = [
    ["mux server", "replaced four times", "mux"],
    ["PTY guardian", "holds every PTY, journals input and output", "guard"],
    ["your 60 panes", "same processes, same pids, same history", "panes"],
    ["FrankenTerm.app", "same windows and tabs", "app"],
  ];
  const gaps = events.map(([at, , kind]) => `<span class="sv-gap ${kind}" style="left:${at}%"></span>`).join("");
  return `<figure class="fig survival reveal" aria-label="Survival timeline"><div class="sv-axis" aria-hidden="true">${events
    .map(([at, label, kind]) => `<span class="sv-event ${kind}" style="left:${at}%"><i></i>${label}</span>`)
    .join("")}</div><ol class="sv-lanes">${lanes
    .map(
      ([name, note, cls]) =>
        `<li class="sv-lane ${cls}"><p><b>${name}</b><span>${note}</span></p><div class="sv-track" aria-hidden="true"><span class="sv-bar"></span>${cls === "mux" ? gaps : cls === "app" ? events.map(([at]) => `<span class="sv-blip" style="left:${at}%"></span>`).join("") : ""}</div></li>`,
    )
    .join("")}</ol><ul class="sv-runs">${RUNS.map(
    ([v, label, text]) => `<li><b>${escape(v)}</b><strong>${escape(label)}</strong><span>${escape(text)}</span></li>`,
  ).join("")}</ul></figure>`;
};

/** How the three processes split the work, from scripts/mux-guardian-host.sh and crates/frankenterm-pty-guardian. */
const roles: [name: string, text: string][] = [
  ["Broker", "Owns the PTYs and the processes in them, so nothing a pane runs belongs to the mux."],
  ["Guardian", "Keeps encrypted journals of each pane’s input and output, with a lease per pane, and replays what a new mux missed."],
  ["Mux server", "Holds terminal state and scrollback, and publishes an encrypted recovery snapshot every 10 seconds."],
];

/** The durable scrollback store, from frankenterm/config and the mux server's writer, and its crash and write tests. */
const store: [value: string, label: string][] = [
  ["10,749", "simulated crash points, every one recovered to an exact committed prefix"],
  ["15×", "fewer disk writes on a seq flood: write amplification down from 71.8× to 4.66×"],
  ["250 ms", "or 8 MiB per group commit, written on a thread of its own so output never waits for the disk"],
];

/** From the README’s Safety Guarantees list. */
const guarantees: [Parameters<typeof icon>[0], string, string][] = [
  ["eye", "Watching does not type", "By default `ft watch` captures and stores, and sends no input. Sending and `--auto-handle` workflows are separate, gated and audited."],
  ["list", "No silent gaps", "When capture loses continuity, a gap is recorded and shows up in events and diagnostics."],
  ["lock", "Gated reads", "`get-text` and `search` pass policy checks and return redacted text."],
  ["check", "Single-use approvals", "An approval code allows one action, on one pane, for one fingerprint of the request."],
  ["seal", "Hash-chained decisions", "The policy engine links its recent decisions in a SHA-256 chain, so an edited entry breaks it."],
  ["shield", "Evidence before “safe”", "Safety checks say “safe” only once real measurements exist."],
];

export const renderGuard = (ctx: Ctx) =>
  chapterOpen(guard) +
  section({
    id: "guardian",
    eyebrow: "PTY guardian",
    title: "Replace the mux *while it runs*.",
    kicker:
      "The guardian moves every PTY out of the mux server. A new mux, or the same one after a crash, picks up the panes where the last one stopped: the same processes, pane IDs and history, with nothing read twice. Set it up with `mux-guardian-host.sh install`, from the repository’s `scripts/` folder.",
    more: ["Session persistence", "deep-dive-session-persistence-and-restore"],
    body:
      timeline() +
      `<ol class="sv-roles">${roles
        .map(([k, v], i) => `<li class="reveal"><span class="num">${i + 1}</span><h4>${k}</h4><p>${escape(v)}</p></li>`)
        .join("")}</ol>`,
    ref: ctx.ref,
  }) +
  section({
    id: "scrollback",
    eyebrow: "Durable scrollback",
    title: "History that *outlives the process*.",
    kicker:
      "Rows that scroll off a mux-hosted pane are written to disk as they go, on by default. Each segment is sealed with XChaCha20-Poly1305, so the store is encrypted at rest, and after a crash it comes back to its last commit.",
    more: ["Three-tier scrollback", "deep-dive-three-tier-scrollback"],
    layout: "split",
    body: `<div class="store reveal"><div class="store-flow" aria-label="How a row reaches the disk"><span>row scrolls off</span><i aria-hidden="true"></i><span>writer thread</span><i aria-hidden="true"></i><span>group commit</span><i aria-hidden="true"></i><span class="seal">XChaCha20-Poly1305 segment</span></div><ul class="store-stats">${store
      .map(([v, k]) => `<li><b>${v}</b><span>${escape(k)}</span></li>`)
      .join("")}</ul></div>`,
    ref: ctx.ref,
  }) +
  section({
    id: "tx",
    eyebrow: "Transactions",
    title: "Plan *the undo* first.",
    kicker:
      "`ft tx run` takes a contract of steps, each with its undo. Prepare checks every step before any runs, commit runs them in order, and a failure runs the undo for each committed step, newest first. An idempotency ledger keeps a retried step from running twice.",
    more: ["Transactional execution", "deep-dive-transactional-mission-execution"],
    body: tx(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "audit",
    eyebrow: "Audit",
    title: "A trail you *can query*.",
    kicker:
      "Every action and policy decision lands in the `audit_actions` table. `ft audit` filters by pane, actor, action, decision and time, and `ft audit tail --follow` streams new ones as they happen.",
    more: ["Safety guarantees", "safety-guarantees"],
    body: `<ul class="guarantees">${guarantees
      .map(([i, k, v]) => `<li class="reveal"><span class="g-icon">${icon(i)}</span><h4>${k}</h4><p>${copy(v)}</p></li>`)
      .join("")}</ul>`,
    ref: ctx.ref,
  }) +
  chapterClose;
