import { readFileSync } from "node:fs";
import { join } from "node:path";
import { mcpTools, repoRoot } from "../facts";
import { escape } from "../layout";
import type { Ctx } from "../parts";

/** Every tool's description, as its definition in mcp_tools.rs gives it, Rust line continuations joined. */
function descriptions() {
  const src = readFileSync(join(repoRoot, "crates/frankenterm-core/src/mcp_tools.rs"), "utf8");
  const found = new Map<string, string>();
  const re = /name: "(wa\.[a-z_]+)"\.to_string\(\),\s*description: Some\(\s*((?:"(?:[^"\\]|\\[\s\S])*"\s*)+)\.to_string\(\)/g;
  for (const m of src.matchAll(re)) {
    if (found.has(m[1]!)) continue;
    const text = [...m[2]!.matchAll(/"((?:[^"\\]|\\[\s\S])*)"/g)]
      .map((s) => s[1]!.replace(/\\\n\s*/g, "").replace(/\\"/g, '"'))
      .join("");
    found.set(m[1]!, text);
  }
  return found;
}

/**
 * The source's wording, cut to its first clause, without the "(robot parity)" notes. The definitions apply
 * those unevenly: the mission pause, resume and abort tools carry one, though `ft robot help` lists no such
 * commands. A colon past the 25th character ends the clause too, and a clause still longer than 70
 * characters is cut at its first comma past the 25th.
 */
function short(s: string) {
  let t = s
    .replace(/\s*\((?:robot parity[^)]*|CLI\/robot\/MCP contract)\)/g, "")
    .split(/(?<=\.)\s|;\s/)[0]!
    .trim();
  const colon = t.indexOf(": ");
  if (colon >= 25) t = t.slice(0, colon);
  t = t.replace(/\.$/, "");
  const comma = t.indexOf(", ", 25);
  if (t.length > 70 && comma > 0) t = t.slice(0, comma);
  return t;
}

/** Where each tool sits. A tool missing from this map stops the build, so a new one is placed on purpose. */
const AREAS: [area: string, tools: string[]][] = [
  ["Panes", ["wa.state", "wa.get_text", "wa.dom", "wa.wait_for", "wa.send", "wa.reservations", "wa.reserve", "wa.release"]],
  ["Events", ["wa.events", "wa.await_event", "wa.events_annotate", "wa.events_triage", "wa.events_label", "wa.attention"]],
  ["Rules and search", ["wa.rules_list", "wa.rules_test", "wa.search", "wa.cass_search", "wa.cass_view", "wa.cass_status"]],
  ["Workflows and transactions", ["wa.workflow_run", "wa.workflow_status", "wa.tx_plan", "wa.tx_show", "wa.tx_run", "wa.tx_rollback"]],
  [
    "Missions and planning",
    [
      "wa.mission_objective_plan",
      "wa.mission_state",
      "wa.mission_explain",
      "wa.mission_pause",
      "wa.mission_resume",
      "wa.mission_abort",
      "wa.steer_plan",
      "wa.rehearsal_score",
      "wa.operating_envelope",
    ],
  ],
  ["Accounts", ["wa.accounts", "wa.accounts_refresh"]],
];

export default (_ctx: Ctx) => {
  const text = descriptions();
  const placed = AREAS.flatMap(([, tools]) => tools);
  for (const t of mcpTools) {
    if (!placed.includes(t)) throw Error(`The MCP list has no area for ${t}`);
    if (!text.has(t)) throw Error(`No description was found for ${t} in mcp_tools.rs`);
  }
  for (const t of placed) if (!mcpTools.includes(t)) throw Error(`${t} is no longer an MCP tool`);
  const areas = AREAS.map(
    ([area, tools]) =>
      `<details class="mcp-area reveal" open><summary><h4>${escape(area)}<span>${tools.length}</span></h4></summary><ul>${tools
        .map((t) => `<li><code>${t}</code><span>${escape(short(text.get(t)!))}</span></li>`)
        .join("")}</ul></details>`,
  ).join("");
  return `<div class="mcp">
<div class="mcp-start reveal"><div class="mcp-step"><p class="micro">Start the server</p><pre class="mcp-cli"><span class="ps">$ </span>ft mcp serve</pre></div>
<div class="mcp-step"><p class="micro">Or name it in an MCP client’s config</p><pre class="mcp-cli">{ <span class="key">"mcpServers"</span>: { <span class="key">"frankenterm"</span>: { <span class="key">"command"</span>: <span class="s">"ft"</span>, <span class="key">"args"</span>: [<span class="s">"mcp"</span>, <span class="s">"serve"</span>] } } }</pre></div></div>
<div class="mcp-areas">${areas}</div></div>`;
};
