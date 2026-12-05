import { drive, renderDrive } from "./chapters/drive";
import { everywhere, renderEverywhere } from "./chapters/everywhere";
import { fast, renderFast } from "./chapters/fast";
import { guard, renderGuard } from "./chapters/guard";
import { proof, renderProof } from "./chapters/proof";
import { remember, renderRemember } from "./chapters/remember";
import { renderWatch, watch } from "./chapters/watch";
import { renderWhy, why } from "./chapters/why";
import { counts, install, mcpTools, repo, robotFamilies, rules, rulesByAgent, version } from "./facts";
import { escape } from "./layout";
import live from "./markup/live";
import { icon, n, picture, section, spell, title, type Ctx } from "./parts";

export const chapters = [why, watch, remember, drive, guard, fast, everywhere, proof];

export const homeNav = chapters
  .map(
    (c) =>
      `<a href="#${c.id}" data-spy="${c.id}" style="--chapter:${c.colour}"><span class="joint" aria-hidden="true"></span>${c.short}</a>`,
  )
  .join("");

/** Headline numbers. The counts are read from the source while building; each opens the part of the page that shows it. */
const stats = (): [n: string, label: string, note: string, to: string][] => [
  [String(rules.length), "detection rules", `For Claude Code, Codex and Gemini, and ${spell(rulesByAgent.wezterm)} for any shell.`, "#rules"],
  ["0", "panes lost", "A 60-pane fleet through an upgrade, a rollback and two crashes of its mux.", "#guardian"],
  ["9.2 s", "750 MB emoji flood", "Matches or beats Ghostty on the same run.", "#metal"],
  [String(mcpTools.length), "MCP tools", `Plus ${robotFamilies.length} Robot Mode command families.`, "#mcp"],
  [n(counts.tests), "tests", `${counts.fuzzTargets} fuzz targets and ${counts.e2eScripts} end-to-end scripts.`, "#engineering"],
];

/** What ft caught in the hero screenshot: where it sits on the picture, in percent, and how it reads. */
const CHIPS: [left: number, top: number, sev: "critical" | "warning", rule: string, value: string][] = [
  [53.5, 40.6, "critical", "codex.usage.reached", "10:30 AM UTC"],
  [14, 55, "warning", "claude_code.approval_needed", "action=make"],
  [23.5, 85.8, "critical", "gemini.usage.reached", "Pro models"],
];

const hero = (ctx: Ctx) => `
<section class="hero" aria-labelledby="hero-title"><div class="lattice" aria-hidden="true"></div><span class="glow" style="width:46rem;height:46rem;left:-18rem;top:-20rem;background:#1f8a4c" aria-hidden="true"></span><span class="glow" style="width:52rem;height:40rem;right:-16rem;top:2rem;background:#1d4ed8" aria-hidden="true"></span>
<div class="wrap hero-grid"><div class="hero-copy"><p class="pill"><span class="joint on" aria-hidden="true"></span>Source available<i></i>Rust<i></i>ft ${version}</p>
<h1 class="d1" id="hero-title">${title("Stop babysitting *your agents*.")}</h1>
<p class="lede">FrankenTerm is a terminal built for running a fleet of AI coding agents. It reads every pane as the output arrives, knows the moment Claude Code, Codex or Gemini stops for a usage limit or an approval, and gives your scripts and agents a safe way to answer.</p>
<div class="cta"><a class="btn go" href="#install">Install${icon("down")}</a><a class="btn" href="/docs/10-minute-tour/">Take the 10-minute tour${icon("right")}</a></div></div>
<div class="hero-shot"><div class="win"><div class="win-bar" aria-hidden="true"><i></i><i></i><i></i><span>FrankenTerm</span></div><div class="win-body">${picture(ctx, {
  name: "mac-agents",
  widths: [1200, 2000],
  ratio: 2664 / 1722,
  sizes: "(min-width: 1100px) 62vw, 100vw",
  alt: "A FrankenTerm.app window with four panes. Claude Code waits at an edit approval, Codex and Gemini have hit their usage limits, and in the fourth pane ft lists all three detections and refuses to type into a pane that is still running a command.",
  eager: true,
})}${CHIPS.map(
  ([x, y, sev, rule, value]) =>
    `<span class="chip ${sev}" style="left:${x}%;top:${y}%" aria-hidden="true"><i></i><code>${rule}</code><b>${value}</b><em>${sev}</em></span>`,
).join("")}</div></div></div></div>
<div class="wrap"><ul class="stats">${stats()
  .map(([v, label, note, to]) => `<li><a href="${to}"><b>${v}</b> <strong>${label}</strong> <span>${note}</span></a></li>`)
  .join("")}</ul><p class="hero-note">Every app picture on this page is a real screenshot of FrankenTerm.app or the FrankenTerm iPhone app.</p></div></section>`;

/** Where to go next, by what brought you here. Each step is a README heading. */
const roles: [name: string, steps: [string, string][], text: string][] = [
  ["You run agents", [["Tour", "10-minute-tour"], ["Commands", "commands"], ["Playbook", "operator-playbook-excerpts"], ["FAQ", "faq"]], "Install, watch your panes, and handle what the rules find."],
  ["You build meta-agents", [["Robot Mode", "robot-mode-json-api"], ["TOON", "deep-dive-toon-encoding"], ["Policy", "deep-dive-policy-engine"], ["Workflows", "deep-dive-workflow-engine"]], "Drive panes from code, and know exactly what the gate allows."],
  ["You operate at scale", [["Scrollback", "deep-dive-three-tier-scrollback"], ["Memory", "deep-dive-fleet-memory-controller"], ["Transactions", "deep-dive-transactional-mission-execution"], ["Incidents", "incident-bundles"]], "Scrollback tiers, memory control, rollbacks and incident bundles."],
  ["You want the internals", [["Architecture", "architecture"], ["Render state", "deep-dive-gui-render-state"], ["Engineering", "engineering-discipline"], ["Threat model", "deep-dive-threat-model"]], "How the engine, the renderer and the safety model fit together."],
];

const close = (ctx: Ctx) => `
<section class="libcta" id="install" aria-labelledby="install-title"><div class="lattice" aria-hidden="true"></div><div class="wrap"><div class="install-grid"><div class="reveal"><p class="kick"><span class="joint on" aria-hidden="true"></span>Install</p><h2 class="d2" id="install-title">${title("Start with *one command*.")}</h2><p class="lede">On an Apple-silicon Mac, one command installs <code>ft</code>, the mux server, the PTY guardian and FrankenTerm.app. It checks the release’s SHA-256 sum and minisign signature first, so run <code>brew install minisign</code> beforehand. On Linux, <code>--from-source</code> builds <code>ft</code>, the mux server and the PTY guardian on your machine.</p></div>
<div class="reveal"><div class="copyline" data-copy><code>${escape(install)}</code><button type="button" class="btn sm" data-copy-button hidden>${icon("copy")}<span>Copy</span></button></div>
<pre class="steps-term" aria-label="The first commands to run"><span class="dim"># check the install and the mux it found</span>
ft doctor
<span class="dim"># start watching, and let the built-in workflows respond</span>
ft watch --foreground --auto-handle
<span class="dim"># in another shell: what the rules have seen</span>
ft robot events --limit 5</pre>
<div class="cta"><a class="btn go" href="/docs/10-minute-tour/">Take the 10-minute tour${icon("right")}</a><a class="btn" href="${repo}">${icon("star")}Star on GitHub</a><a class="btn" href="${repo}/releases/latest">Mac app and exporter${icon("out")}</a></div></div></div>
<div class="paths">${roles
  .map(
    ([name, steps, text]) =>
      `<div class="path reveal"><h3>${name}</h3><p>${text}</p><p class="steps">${steps.map(([l, a]) => `<a class="tag" href="${ctx.ref(a)}">${l}</a>`).join("")}</p></div>`,
  )
  .join("")}</div></div></section>`;

/** The two engines, running in the visitor's tab, before anything is explained. */
const liveBand = (ctx: Ctx) =>
  section({
    id: "live",
    eyebrow: "Running in your browser",
    title: "The real engines, *right here*.",
    kicker:
      "Six agent sessions replay through FrankenTerm’s own terminal emulator while its detection engine reads every line, much as `ft watch` does. Both are the shipped Rust, compiled to WebAssembly and running in this tab.",
    more: ["How the engine works", "deep-dive-pattern-engine-architecture"],
    body: live(ctx),
    ref: ctx.ref,
    level: 2,
  });

export function home(o: Ctx) {
  return (
    hero(o) +
    liveBand(o) +
    renderWhy(o) +
    renderWatch(o) +
    renderRemember(o) +
    renderDrive(o) +
    renderGuard(o) +
    renderFast(o) +
    renderEverywhere(o) +
    renderProof(o) +
    close(o)
  );
}
