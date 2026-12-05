import { mcpTools, robotFamilies } from "../facts";
import gate from "../markup/gate";
import mcp from "../markup/mcp";
import robot from "../markup/robot";
import toon from "../markup/toon";
import { chapterClose, chapterOpen, section, spell, type Chapter, type Ctx } from "../parts";

export const drive: Chapter = {
  id: "drive",
  number: "04",
  label: "Control from code",
  short: "Drive",
  icon: "wheel",
  colour: "#6cc8f7",
  title: "Your panes, *as an API*.",
  thesis: `Robot Mode gives scripts and agents the view you have: pane state, recent text, events and search, in ${spell(robotFamilies.length)} command families that answer in JSON or TOON with stable error codes. The MCP server brings Robot Mode’s core commands to any MCP client. One agent can run ten others without scraping a screen.`,
  stats: [
    [String(robotFamilies.length), "command families"],
    [String(mcpTools.length), "MCP tools"],
    ["2", "output formats"],
  ],
  sections: [
    ["robot", "Robot Mode"],
    ["toon", "TOON"],
    ["mcp", "MCP"],
    ["gate", "The policy gate"],
  ],
};

export const renderDrive = (ctx: Ctx) =>
  chapterOpen(drive) +
  section({
    id: "robot",
    eyebrow: "Robot Mode",
    title: "Every answer, *one envelope*.",
    kicker:
      "Every `ft robot` command answers with the same envelope: `ok`, then `data` on success or an error code and hint on failure, plus the time taken and the version. `ft robot why` looks up what an error code means. `--format toon` switches to TOON, an encoding built to spend fewer tokens, and `--stats` prints how the two compare on that response.",
    more: ["Robot Mode", "robot-mode-json-api"],
    body: robot(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "toon",
    eyebrow: "TOON",
    title: "Fewer tokens, *same data*.",
    kicker:
      "`--format toon` turns any reply into TOON: arrays of records become tables, and quotes and braces go wherever they aren’t needed. An agent that reads ten panes a minute pays for every one of those tokens.",
    more: ["TOON encoding", "deep-dive-toon-encoding"],
    body: toon(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "mcp",
    eyebrow: "MCP",
    title: `${spell(mcpTools.length, true)} tools *over MCP*.`,
    kicker:
      "`ft mcp serve` offers Robot Mode’s core commands as MCP tools over stdio, plus mission and steering tools of its own, for Claude Code, Codex or any other MCP client. Replies come in the same envelope shape, and sends meet the same policy gate.",
    more: ["What MCP covers", "mcp-model-context-protocol"],
    body: mcp(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "gate",
    eyebrow: "The policy gate",
    title: "It types only *at a prompt*.",
    kicker:
      "Before any send, the gate checks the kill switch, the pane’s reservation and the rate limit. Next it confirms that no full-screen program is open, capture is continuous, the pane is at a prompt and the same command has not failed three times running. The command itself comes last. A shell set up with `ft setup shell` counts as a prompt, and so does a Codex or Claude Code composer at rest. When a check fails, the send is refused or held for a one-time approval code.",
    more: ["The policy engine", "deep-dive-policy-engine"],
    body: gate(ctx),
    ref: ctx.ref,
  }) +
  chapterClose;
