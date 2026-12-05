import { escape } from "../layout";
import { chapterClose, chapterOpen, copy, figure, icon, section, type Chapter, type Ctx } from "../parts";

export const why: Chapter = {
  id: "why",
  number: "01",
  label: "The problem",
  short: "Why",
  icon: "terminal",
  colour: "#c6f25a",
  title: "Agents stall where *you aren’t looking*.",
  thesis:
    "A coding agent that hits its usage limit stops quietly. One at a permission prompt waits until someone answers. After a context compaction it may have lost the instructions you gave it. With ten panes open you find out late. FrankenTerm reads every pane, so it finds out first.",
  sections: [
    ["what", "What it does"],
    ["compare", "How it compares"],
    ["stories", "What changes"],
  ],
};

/** Small drawings for the six cards. Strokes take the card's colour. */
const ART = {
  watch: `<svg viewBox="0 0 400 200" aria-hidden="true"><g class="a-frame">${[0, 1, 2]
    .flatMap((c) => [0, 1].map((r) => `<rect x="${34 + c * 114}" y="${26 + r * 80}" width="104" height="70" rx="9"/>`))
    .join("")}</g><g class="a-dim">${[0, 1, 2]
    .flatMap((c) =>
      [0, 1].flatMap((r) => [0, 1, 2].map((l) => `<path d="M${46 + c * 114} ${48 + r * 80 + l * 13}h${[62, 44, 70][(c + r + l) % 3]}"/>`)),
    )
    .join("")}</g><rect class="a-hot" x="148" y="106" width="104" height="70" rx="9"/><path class="a-scan" d="M148 150h104"/></svg>`,
  detect: `<svg viewBox="0 0 400 200" aria-hidden="true"><g class="a-dim"><path d="M60 50h190M60 74h240M60 98h120"/><path d="M60 146h170"/></g><rect class="a-hot" x="56" y="111" width="226" height="24" rx="6"/><path class="a-line" d="M66 123h206"/><path class="a-frame" d="M282 123h22l12-38h40"/><rect class="a-frame" x="306" y="66" width="70" height="26" rx="13"/><text x="341" y="83.500" text-anchor="middle">usage</text></svg>`,
  remember: `<svg viewBox="0 0 400 200" aria-hidden="true"><rect class="a-frame" x="70" y="28" width="260" height="34" rx="17"/><circle class="a-line" cx="94" cy="45" r="7"/><path class="a-line" d="m99 50 6 6"/><path class="a-dim" d="M116 45h120"/>${[0, 1, 2]
    .map((i) => `<rect class="${i === 0 ? "a-hot" : "a-frame"}" x="70" y="${80 + i * 34}" width="260" height="26" rx="7"/><path class="a-dim" d="M86 ${93 + i * 34}h${[150, 120, 170][i]}"/>`)
    .join("")}<rect class="a-mask" x="190" y="87" width="60" height="12" rx="3"/></svg>`,
  drive: `<svg viewBox="0 0 400 200" aria-hidden="true"><path class="a-frame" d="M110 30c-24 0-24 14-24 30v20c0 12-10 20-20 20 10 0 20 8 20 20v20c0 16 0 30 24 30M290 30c24 0 24 14 24 30v20c0 12 10 20 20 20-10 0-20 8-20 20v20c0 16 0 30-24 30"/><g class="a-dim"><path d="M130 62h40M130 100h50M130 138h36"/></g><g class="a-line"><path d="M190 62h80M200 100h60M186 138h90"/></g><circle class="a-hot-dot" cx="182" cy="62" r="4"/></svg>`,
  guard: `<svg viewBox="0 0 400 200" aria-hidden="true"><path class="a-dim" d="M40 70h110M40 130h110"/><path class="a-frame" d="M200 30 160 46v40c0 34 20 58 40 70 20-12 40-36 40-70V46z"/><path class="a-line" d="m184 92 12 12 22-24"/><path class="a-hot" d="M250 70h110"/><path class="a-cross" d="M250 130h40M300 120l20 20M320 120l-20 20"/></svg>`,
  survive: `<svg viewBox="0 0 400 200" aria-hidden="true"><path class="a-dim" d="M40 52h70M150 52h60M250 52h40M330 52h30"/><path class="a-cross" d="M118 42l20 20M138 42l-20 20M298 42l20 20M318 42l-20 20"/><path class="a-frame" d="M40 100h320"/><path class="a-line" d="M40 148h320"/><circle class="a-hot-dot" cx="360" cy="148" r="5"/></svg>`,
  fast: `<svg viewBox="0 0 400 200" aria-hidden="true"><g class="a-dim">${[0, 1, 2, 3, 4, 5]
    .map((r) => `<path d="M60 ${40 + r * 22}h${[180, 140, 200, 120, 170, 150][r]}"/>`)
    .join("")}</g><rect class="a-hot" x="52" y="96" width="220" height="16" rx="4"/><path class="a-frame" d="m292 46-26 58h30l-18 56 52-74h-32l20-40z"/></svg>`,
  everywhere: `<svg viewBox="0 0 400 200" aria-hidden="true"><rect class="a-frame" x="66" y="34" width="190" height="122" rx="10"/><path class="a-frame" d="M48 168h226"/><g class="a-dim"><path d="M86 60h70M86 78h110M86 96h56M86 114h90"/></g><rect class="a-hot" x="290" y="64" width="64" height="112" rx="12"/><g class="a-line"><path d="M302 92h34M302 108h22M302 124h30"/></g><path class="a-link" d="M258 96c16 0 18 0 30 0"/></svg>`,
} as const;

const cards: [art: keyof typeof ART, colour: string, verb: string, name: string, text: string, tags: string[]][] = [
  [
    "watch",
    "#4ade80",
    "Watch",
    "It reads every pane",
    "`ft watch` polls every pane every 200 ms by default and stores only the new output.",
    ["ft watch", "ft status"],
  ],
  [
    "detect",
    "#c6f25a",
    "Detect",
    "It knows what agents say",
    "Built-in rules recognize usage limits, rate limits, sign-in requests and session ends from Claude Code, Codex and Gemini, and Claude Code’s approval prompts and compactions.",
    ["ft events", "ft rules"],
  ],
  [
    "remember",
    "#b7a2fb",
    "Remember",
    "It keeps a searchable record",
    "Output is stored in SQLite with secrets redacted, and every read is redacted again. Search by words, by similarity, or both at once.",
    ["ft search", "ft reproduce"],
  ],
  [
    "drive",
    "#6cc8f7",
    "Drive",
    "It answers to code",
    "Robot Mode and the MCP server return JSON or TOON envelopes, so a script or another agent can read panes, wait for text and send input.",
    ["ft robot", "ft mcp"],
  ],
  [
    "guard",
    "#fbbf24",
    "Guard",
    "It refuses risky input",
    "Every send passes a policy gate. It types into a pane that shows a prompt, refuses a busy one, and asks for a one-time code when it cannot tell.",
    ["ft approve", "ft audit"],
  ],
  [
    "survive",
    "#fb7185",
    "Survive",
    "It keeps panes through crashes",
    "With the PTY guardian, the mux can be upgraded, rolled back or killed while every shell and agent keeps running, history intact.",
    ["guardian", "durable scrollback"],
  ],
  [
    "fast",
    "#f472b6",
    "Fast",
    "It draws with Metal",
    "A render thread per window, one instanced draw per frame, and only the rows that changed. Windows nobody can see draw nothing at all.",
    ["Metal", "Apple silicon"],
  ],
  [
    "everywhere",
    "#2dd4bf",
    "Everywhere",
    "It goes in your pocket",
    "The iPhone and iPad app attaches to the same panes over SSH. Your Mac hands it the machines and keys through the camera.",
    ["iPhone", "iPad", "QR transfer"],
  ],
];

const bento = () =>
  `<ul class="bento">${cards
    .map(
      ([art, colour, verb, name, text, tags]) =>
        `<li class="reveal" style="--art:${colour}"><div class="bento-art">${ART[art]}</div><div class="bento-copy"><p class="micro">${verb}</p><h4>${escape(name)}</h4><p>${copy(text)}</p><p class="tags">${tags.map((t) => `<span class="tag">${escape(t)}</span>`).join("")}</p></div></li>`,
    )
    .join("")}</ul>`;

/** The README's scenarios, each with the commands that handle it, and what is still in progress. */
const stories: [title: string, today: string, after: string, anchor: string][] = [
  [
    "A rate limit in pane 31",
    "One Codex pane hits its usage limit and stops. The screen barely changes, so you notice half an hour later, after the other panes have spent their own quotas.",
    "The rule `codex.usage.reached` fires with the pane and the reset time. `ft watch --auto-handle` starts the usage-limit workflow, and a script can take the same event from `ft robot events --unhandled`.",
    "scenario-1--detect-and-recover-from-rate-limits-across-a-50-pane-swarm",
  ],
  [
    "A permission prompt nobody saw",
    "Claude Code asks before running a command and waits. The pane looks idle, and it stays that way until you happen to scroll past it.",
    "`claude_code.approval_needed` records an event for that pane, and `ft attention next` names the item that needs a person first. Nothing types an answer for you unless a rule and the policy gate both allow it.",
    "scenario-5--drive-one-ai-by-another-safely",
  ],
  [
    "What happened at 2:14 a.m.",
    "An agent ran something destructive overnight. By morning the scrollback has rolled and the process has exited, so there is nothing left to read.",
    "`ft search` reads the stored, redacted output for that pane and hour, and `ft audit` lists every action and policy decision ft recorded. Capture gaps are marked, so you know exactly what the record covers.",
    "scenario-3--reconstruct-what-an-agent-did-six-hours-ago",
  ],
  [
    "A refactor across four panes",
    "A bash script fans the change out to four panes. When step three fails halfway, there is no record of what ran and no way back.",
    "`ft tx run` prepares each step, commits them in order, and runs each step’s undo when one fails. An idempotency ledger keeps a retry from repeating work.",
    "scenario-2--coordinate-a-multi-pane-mission-with-safe-rollback",
  ],
  [
    "One agent driving ten",
    "`tmux send-keys`, regexes over scrollback and sleep loops. Three weeks later it is a 2,000-line script with race conditions.",
    "The lead agent calls `ft robot state`, `wait-for`, `send` and `search`, or the same tools over MCP. Each call returns a typed envelope, and each send passes the policy gate.",
    "scenario-5--drive-one-ai-by-another-safely",
  ],
  [
    "The mux crashed at 3 a.m.",
    "The terminal server dies and takes forty agent sessions with it, mid-task, along with their scrollback.",
    "With the PTY guardian, the panes never belonged to the mux. A new mux picks them up with the same processes and history, and FrankenTerm.app reconnects with the same windows and tabs.",
    "deep-dive-session-persistence-and-restore",
  ],
];

/** Each story at a glance, in the same order: today's cost, and what FrankenTerm turns it into. */
const METRICS: [before: string, beforeLabel: string, after: string, afterLabel: string][] = [
  ["30 min", "until someone notices", "200 ms", "to the next capture"],
  ["Stuck", "until someone scrolls past", "First", "in the attention queue"],
  ["0 lines", "left to read", "Every line", "stored, redacted, searchable"],
  ["No undo", "when step three fails", "Undo", "for every committed step"],
  ["2,000 lines", "of fragile glue", "1 envelope", "per call, every send gated"],
  ["40 sessions", "lost mid-task", "0 panes", "lost"],
];

/** Rows from the README's "How ft Compares" table, with the README's own words for each terminal. */
const COMPARE: [feature: string, ft: string, others: [string, string, string]][] = [
  ["Reacts to agent output", "Built-in rules and workflows", ["Not native", "Not native", "Not native"]],
  ["API for agents", "Robot Mode, MCP and TOON", ["None", "None", "None"]],
  ["Policy gate on input", "Every send checked", ["Not native", "Not native", "Not native"]],
  ["Search over output", "FTS5, semantic and hybrid", ["None", "None", "None"]],
  ["Multi-pane transactions", "Prepare, commit, undo", ["None", "None", "None"]],
  ["Scrollback at scale", "Three tiers and a fleet controller", ["Single tier", "Single tier", "Single tier"]],
  ["Incident bundles", "Events, pane rows, config, git", ["None", "None", "None"]],
];

const compare = () =>
  `<div class="cmp reveal" tabindex="0" role="region" aria-label="How FrankenTerm compares"><table><thead><tr><th scope="col"><span class="sr">Feature</span></th><th scope="col" class="us">FrankenTerm</th><th scope="col">WezTerm</th><th scope="col">Zellij</th><th scope="col">Ghostty</th></tr></thead><tbody>${COMPARE.map(
    ([f, us, others]) =>
      `<tr><th scope="row">${escape(f)}</th><td class="us"><span class="yes">${icon("check")}</span>${escape(us)}</td>${others
        .map((o, i) => `<td${i === 0 ? ' class="o1"' : ""}><span class="no" aria-hidden="true"></span>${escape(o)}</td>`)
        .join("")}</tr>`,
  ).join("")}</tbody></table></div>`;

const storyFigure = (ctx: Ctx) =>
  figure({
    name: "stories",
    todo: "",
    className: "storyfig",
    body: `<div class="story-rail"><ol class="story-list" aria-label="Scenarios">${stories
      .map(
        ([t], i) =>
          `<li><a href="#story-${i + 1}" data-story="${i}"${i === 0 ? ' aria-current="true"' : ""}><span class="num">${String(i + 1).padStart(2, "0")}</span><b>${escape(t)}</b></a></li>`,
      )
      .join("")}</ol></div><div class="story-stage">${stories
      .map(
        ([t, today, after, anchor], i) =>
          `<article class="story${i === 0 ? " on" : ""}" id="story-${i + 1}" aria-labelledby="story-${i + 1}-title"><h4 id="story-${i + 1}-title">${escape(t)}</h4><div class="ba"><div class="before"><p class="micro">Today</p><p class="ba-big"><b>${escape(METRICS[i]![0])}</b><span>${escape(METRICS[i]![1])}</span></p><p>${copy(today)}</p></div><div class="after"><p class="micro">With FrankenTerm</p><p class="ba-big"><b>${escape(METRICS[i]![2])}</b><span>${escape(METRICS[i]![3])}</span></p><p>${copy(after)}</p></div></div><a class="more" href="${ctx.ref(anchor)}">The commands for it${icon("right")}</a></article>`,
      )
      .join("")}<p class="story-nav"><button type="button" class="btn sm" data-step="-1" aria-label="Previous scenario">${icon("left")}</button><span data-count>1 of ${stories.length}</span><button type="button" class="btn sm" data-step="1" aria-label="Next scenario">${icon("right")}</button></p></div>`,
  });

export const renderWhy = (ctx: Ctx) =>
  chapterOpen(why) +
  section({
    id: "what",
    eyebrow: "What it does",
    title: "What *ft* does.",
    kicker:
      "`ft` is the command line and control plane, FrankenTerm.app is the Mac terminal, and both talk to the same mux server. Together they replace the bash glue people write around tmux.",
    more: ["The 10-minute tour", "10-minute-tour"],
    body: bento(),
    ref: ctx.ref,
  }) +
  section({
    id: "compare",
    eyebrow: "How it compares",
    title: "Built for *fleets of agents*.",
    kicker: "Other terminals draw panes well. FrankenTerm also reads them, answers for them and keeps their history.",
    more: ["How ft compares", "how-ft-compares"],
    body: compare(),
    ref: ctx.ref,
  }) +
  section({
    id: "stories",
    eyebrow: "Before and after",
    title: "What changes *for you*.",
    kicker: "Six situations every agent operator knows, and what FrankenTerm does about each.",
    more: ["All scenarios", "real-world-scenarios"],
    body: storyFigure(ctx),
    ref: ctx.ref,
  }) +
  chapterClose;
