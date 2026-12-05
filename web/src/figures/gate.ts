/**
 * The policy gate a `send_text` meets, in the order `evaluate_authorization` runs it
 * (crates/frankenterm-core/src/policy.rs), with the default [safety] settings: per-pane limit 30 in 60 s,
 * block_alt_screen, block_recent_gap and require_prompt_active all on, approval codes of 8 characters
 * that expire after 24 hours. Codes and messages are ft's own. Pure parts first, so the markup can
 * draw the same first frame.
 */
import { $, $$, reduced, seg, toggle } from "./lib";

export type Actor = "robot" | "mcp" | "workflow" | "human";
export type Shell = "prompt" | "running" | "unknown";
export type Screen = "normal" | "full" | "unknown";
export type Reservation = "free" | "held" | "unknown";
export interface State {
  actor: Actor;
  text: string;
  shell: Shell;
  screen: Screen;
  reservation: Reservation;
  gap: boolean;
  rate: boolean;
  trauma: boolean;
  kill: boolean;
}
export const INITIAL: State = {
  actor: "robot",
  text: "reset",
  shell: "prompt",
  screen: "normal",
  reservation: "free",
  gap: false,
  rate: false,
  trauma: false,
  kill: false,
};
export const PANE = 7;
/** A reservation's owner is whatever id the agent gave `ft robot reserve --owner-id`. */
const OWNER = "codex-refactor";

export const ACTORS: [Actor, string][] = [
  ["robot", "Robot Mode"],
  ["mcp", "MCP client"],
  ["workflow", "Workflow"],
  ["human", "You, at the CLI"],
];
/** ActorKind::is_trusted: only a person at the CLI. */
const trusted = (s: State) => s.actor === "human";
export const trust = (s: State) =>
  trusted(s)
    ? "Trusted. Unknown pane state doesn’t stop you, but a full-screen program or a running command still does."
    : "Untrusted. Wherever the pane’s state is unknown, the send waits for approval.";

interface Stop {
  verdict: "deny" | "approve";
  rule: string;
  reason: string;
}
const deny = (rule: string, reason: string): Stop => ({ verdict: "deny", rule, reason });
const approve = (rule: string, reason: string): Stop => ({ verdict: "approve", rule, reason });

/** What the command check makes of each text, from the tests in policy.rs and command_guard.rs. */
export const TEXTS: { id: string; text: string; outcome: Stop | string }[] = [
  { id: "prose", text: "please review the diff and proceed", outcome: "Prose, not a shell command" },
  { id: "target", text: "rm -rf target", outcome: "Build output, on the safe list" },
  {
    id: "reset",
    text: "git reset --hard HEAD~1",
    outcome: approve("dcg.core.git:reset-hard", "git reset --hard discards uncommitted changes"),
  },
  { id: "root", text: "rm -rf /", outcome: deny("command.rm_rf_root", "rm -rf targeting root/home — catastrophic data loss") },
];
const said = (s: State) => TEXTS.find((t) => t.id === s.text) ?? TEXTS[0]!;

export const STEPS: { id: string; name: string; check: (s: State) => Stop | string }[] = [
  { id: "kill", name: "Kill switch", check: (s) => (s.kill ? deny("policy.kill_switch", "System kill switch is in emergency halt") : "Not tripped") },
  {
    id: "reservation",
    name: "Reservation",
    check: (s) =>
      s.reservation === "unknown"
        ? deny("policy.reservation_unknown", "Pane reservation authority is unknown; retry after a successful lookup")
        : s.reservation === "held"
          ? deny("policy.pane_reserved", `Pane is reserved by workflow ${OWNER}`)
          : "No one else holds the pane",
  },
  {
    id: "rate",
    name: "Rate limit",
    check: (s) =>
      s.rate
        ? approve(
            "policy.rate_limit",
            `Rate limit exceeded for action 'send_text' on pane ${PANE}: 30/30 in 60s window (per-pane); retry after 12s. Remediation: wait before retrying or reduce concurrency.`,
          )
        : "Under 30 sends in 60 seconds",
  },
  {
    id: "screen",
    name: "Full-screen program",
    check: (s) =>
      s.screen === "full"
        ? trusted(s)
          ? deny("policy.alt_screen", "Cannot send text while in alt-screen mode (vim, less, etc.)")
          : approve("policy.block_alt_screen", "Pane is in the alternate screen (fullscreen app) - approval required before sending")
        : s.screen === "unknown"
          ? trusted(s)
            ? "Unknown, and you are trusted"
            : approve("policy.alt_screen_unknown", "Alt-screen state unknown - approval required before sending")
          : "Normal screen",
  },
  {
    id: "gap",
    name: "Capture gap",
    check: (s) =>
      s.gap
        ? trusted(s)
          ? "A recent gap, and you are trusted"
          : approve("policy.recent_gap", "Recent capture gap detected - approval required before sending")
        : "Capture is continuous",
  },
  {
    id: "prompt",
    name: "Prompt",
    check: (s) =>
      s.shell === "prompt"
        ? "At a prompt"
        : s.shell === "running"
          ? deny("policy.prompt_required", "Refusing to send to running command - wait for prompt")
          : trusted(s)
            ? "No evidence, and you are trusted"
            : approve(
                "policy.prompt_unknown",
                "Pane state unknown - approval required before sending (no OSC 133 prompt evidence for this pane; run `ft setup shell` in the pane's shell to publish prompt markers)",
              ),
  },
  {
    id: "trauma",
    name: "Repeated failures",
    check: (s) =>
      s.trauma
        ? deny(
            "policy.trauma_guard.loop_block",
            "Trauma Guard blocked command after 3 repeated failures. Inspect the failure and change the command, or prefix with FT_BYPASS_TRAUMA=1 to retry once after corrective work.",
          )
        : "No failing loop",
  },
  { id: "command", name: "Command check", check: (s) => said(s).outcome },
  { id: "rules", name: "Your rules", check: () => "None configured" },
];

export type Status = "pass" | "deny" | "approve" | "idle";
export interface Result {
  steps: { id: string; status: Status; note: string }[];
  verdict: "allow" | "deny" | "approve";
  stop?: Stop;
}
export function evaluate(s: State): Result {
  let stop: Stop | undefined;
  const steps = STEPS.map((step) => {
    if (stop) return { id: step.id, status: "idle" as Status, note: "Not reached" };
    const r = step.check(s);
    if (typeof r === "string") return { id: step.id, status: "pass" as Status, note: r };
    stop = r;
    return { id: step.id, status: r.verdict as Status, note: r.rule };
  });
  return { steps, verdict: stop ? stop.verdict : "allow", stop };
}

/* ---------- The approval payload ---------- */

// SHA-256, small and synchronous, so the hash shows without a secure context. Constants from the primes.
const PRIMES: number[] = [];
for (let n = 2; PRIMES.length < 64; n++) if (PRIMES.every((p) => n % p)) PRIMES.push(n);
const frac = (x: number) => ((x - Math.floor(x)) * 2 ** 32) >>> 0;
const K = PRIMES.map((p) => frac(Math.cbrt(p)));
const H0 = PRIMES.slice(0, 8).map((p) => frac(Math.sqrt(p)));
const ror = (x: number, n: number) => (x >>> n) | (x << (32 - n));
export function sha256(text: string) {
  const data = new TextEncoder().encode(text);
  const block = new Uint8Array(((data.length + 9 + 63) >> 6) << 6);
  block.set(data);
  block[data.length] = 0x80;
  const view = new DataView(block.buffer);
  view.setUint32(block.length - 8, Math.floor((data.length * 8) / 2 ** 32));
  view.setUint32(block.length - 4, (data.length * 8) >>> 0);
  const h = [...H0];
  const w = new Array<number>(64);
  for (let i = 0; i < block.length; i += 64) {
    for (let t = 0; t < 16; t++) w[t] = view.getUint32(i + t * 4);
    for (let t = 16; t < 64; t++) {
      const a = w[t - 15]!;
      const b = w[t - 2]!;
      w[t] = (w[t - 16]! + (ror(a, 7) ^ ror(a, 18) ^ (a >>> 3)) + w[t - 7]! + (ror(b, 17) ^ ror(b, 19) ^ (b >>> 10))) | 0;
    }
    let [a, b, c, d, e, f, g, k] = h as [number, number, number, number, number, number, number, number];
    for (let t = 0; t < 64; t++) {
      const t1 = (k + (ror(e, 6) ^ ror(e, 11) ^ ror(e, 25)) + ((e & f) ^ (~e & g)) + K[t]! + w[t]!) | 0;
      const t2 = ((ror(a, 2) ^ ror(a, 13) ^ ror(a, 22)) + ((a & b) ^ (a & c) ^ (b & c))) | 0;
      k = g;
      g = f;
      f = e;
      e = (d + t1) | 0;
      d = c;
      c = b;
      b = a;
      a = (t1 + t2) | 0;
    }
    [a, b, c, d, e, f, g, k].forEach((v, j) => (h[j] = (h[j]! + v) | 0));
  }
  return h.map((v) => (v >>> 0).toString(16).padStart(8, "0")).join("");
}

/** generate_allow_once_code: eight draws from the 62 alphanumerics, upper-cased. */
export function newCode() {
  const set = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
  const pick = new Uint32Array(8);
  crypto.getRandomValues(pick);
  return [...pick].map((n) => set[n % 62]!.toUpperCase()).join("");
}

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");
const str = (s: string) => `<span class="s">${esc(JSON.stringify(s))}</span>`;
const key = (k: string) => `<span class="key">"${k}"</span>: `;

/** The PolicyDecision as serde writes it (tagged by `decision`), without its `context`. One block per line,
 * carrying its indent, so that a long value wraps under itself (see .ln in gate.css). */
export function decisionJson(s: State, r: Result, code: string, expires: number) {
  const rows: [indent: number, html: string][] = [[0, "{"]];
  const fields: [number, string][] = [];
  if (!r.stop) fields.push([2, `${key("decision")}${str("allow")}`]);
  else {
    fields.push(
      [2, `${key("decision")}${str(r.stop.verdict === "deny" ? "deny" : "require_approval")}`],
      [2, `${key("reason")}${str(r.stop.reason)}`],
      [2, `${key("rule_id")}${str(r.stop.rule)}`],
    );
  }
  if (r.stop?.verdict === "approve") {
    rows.push(...fields.map(([i, h]): [number, string] => [i, `${h},`]), [2, `${key("approval")}{`]);
    const inner: [number, string][] = [
      [4, `${key("allow_once_code")}<span class="code">${str(code)}</span>`],
      [4, `${key("allow_once_full_hash")}${str(`sha256:${sha256(code)}`)}`],
      [4, `${key("expires_at")}<span class="n">${expires}</span>`],
      [4, `${key("summary")}${str(`send_text pane ${PANE}: ${said(s).text}`)}`],
      [4, `${key("command")}${str(`ft approve ${code}`)}`],
    ];
    rows.push(...inner.map(([i, h], j): [number, string] => [i, j < inner.length - 1 ? `${h},` : h]), [2, "}"]);
  } else {
    rows.push(...fields.map(([i, h], j): [number, string] => [i, j < fields.length - 1 ? `${h},` : h]));
  }
  rows.push([0, "}"]);
  return rows.map(([i, h]) => `<span class="ln" style="--i:${i}">${h}</span>`).join("");
}

export const LABEL = { allow: "Allowed", deny: "Denied", approve: "Needs approval" } as const;
export const sentence = (r: Result) =>
  r.verdict === "allow"
    ? `The text goes to pane ${PANE}.`
    : r.verdict === "deny"
      ? `Nothing is sent. A deny comes with no approval code; the pane’s state has to change.`
      : `Nothing is sent until a person approves this exact request.`;
export const strip = (r: Result) => (r.stop ? `${LABEL[r.verdict]} · ${r.stop.rule}` : `${LABEL.allow} · every check passed`);
export const next = (s: State, code: string) =>
  `<span class="ps">$ </span>ft approve ${code}\n<span class="dim"># the same text to pane ${PANE} now goes through, once</span>`;

export default function mount(root: HTMLElement) {
  const state: State = { ...INITIAL };
  const items = new Map($$(root, "[data-step]").map((li) => [li.dataset.step!, li]));
  const panel = $(root, "[data-decision]");
  const label = $(panel, "[data-label]");
  const say = $(panel, "[data-say]");
  const json = $(panel, "[data-json]");
  const after = $(panel, "[data-next]");
  const afterCli = $(after, "pre");
  const bar = $(root, "[data-strip]");
  const trustNote = $(root, "[data-trust]");
  // Each refused request issues a new code that expires a day later; the same refusal keeps its code and expiry.
  const keyOf = (r: ReturnType<typeof evaluate>) =>
    r.stop?.verdict === "approve" ? `${r.stop.rule}|${state.text}|${state.actor}` : "";
  let code = root.dataset.code!;
  let expires = Number(root.dataset.expires);
  let stopKey = keyOf(evaluate(state));
  let timers: number[] = [];

  const draw = () => {
    const r = evaluate(state);
    const key = keyOf(r);
    if (key && key !== stopKey) {
      code = newCode();
      expires = Date.now() + 86_400_000;
    }
    stopKey = key;
    for (const t of timers) clearTimeout(t);
    timers = [];
    r.steps.forEach((step, i) => {
      const li = items.get(step.id)!;
      const paint = () => {
        li.dataset.status = step.status;
        $(li, ".gs-note").textContent = step.note;
      };
      if (reduced) paint();
      else timers.push(window.setTimeout(paint, i * 45));
    });
    panel.dataset.verdict = r.verdict;
    bar.dataset.verdict = r.verdict;
    label.textContent = LABEL[r.verdict];
    say.textContent = sentence(r);
    json.innerHTML = decisionJson(state, r, code, expires);
    after.hidden = r.verdict !== "approve";
    afterCli.innerHTML = next(state, code);
    $(bar, "span").textContent = strip(r);
    trustNote.textContent = trust(state);
  };

  seg(root, "gate-actor", (v) => ((state.actor = v as Actor), draw()));
  seg(root, "gate-text", (v) => ((state.text = v), draw()));
  seg(root, "gate-shell", (v) => ((state.shell = v as Shell), draw()));
  seg(root, "gate-screen", (v) => ((state.screen = v as Screen), draw()));
  seg(root, "gate-reservation", (v) => ((state.reservation = v as Reservation), draw()));
  for (const name of ["gap", "rate", "trauma", "kill"] as const) toggle(root, `gate-${name}`, (on) => ((state[name] = on), draw()));
}
