/**
 * Records what `ft robot` prints, for the Robot Mode figure. Each recording is the real output of the installed
 * `ft` binary, run with an empty HOME so that it never reaches a live mux or a real database. Two example payloads
 * (a pane list and a pane read) are shaped like the README's examples and encoded with the same TOON library.
 *
 *   bun run captures     # needs `ft` and `toon` on PATH; writes src/data/robot.json, which is committed
 *
 * A rules recording is kept only when the binary's answer equals the corpus expectation, so an older binary
 * cannot put an outdated answer on the page.
 */
import { mkdirSync, mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { corpus } from "./facts";

const home = mkdtempSync(join(tmpdir(), "ft-web-captures-"));
for (const dir of ["home", "config", "data", "run"]) mkdirSync(join(home, dir));
const env = {
  PATH: process.env.PATH ?? "",
  HOME: join(home, "home"),
  XDG_CONFIG_HOME: join(home, "config"),
  XDG_DATA_HOME: join(home, "data"),
  XDG_RUNTIME_DIR: join(home, "run"),
  FT_OUTPUT_FORMAT: "",
  TOON_DEFAULT_FORMAT: "",
};
function run(cmd: string[], input?: string) {
  const p = Bun.spawnSync(cmd, { env, cwd: join(home, "home"), stdin: input === undefined ? "ignore" : Buffer.from(input) });
  if (p.exitCode !== 0) throw Error(`${cmd.join(" ")} exited ${p.exitCode}: ${p.stderr.toString()}`);
  return p.stdout.toString().replace(/\n$/, "");
}
const versionLine = run(["ft", "--version"]);
const version = versionLine.match(/^ft (\S+)/)?.[1] ?? versionLine;

export interface Capture {
  id: string;
  /** The command as a person would type it. */
  command: string;
  /** What it shows about the envelope, in one line. */
  note: string;
  json: string;
  toon: string;
  /** True when both outputs came from `ft` itself; false for an example payload encoded with the TOON library. */
  recorded: boolean;
}

const captures: Capture[] = [];
/**
 * The two encodings come from two runs of the same command, which differ only in their timing. The TOON run's
 * top-level `elapsed_ms` and `now` are set to the JSON run's, so the page shows one response in two formats.
 */
function oneResponse(json: string, toon: string) {
  const env = JSON.parse(json) as { elapsed_ms: number; now: number };
  const fixed = toon.replace(/^elapsed_ms: \d+$/m, `elapsed_ms: ${env.elapsed_ms}`).replace(/^now: \d+$/m, `now: ${env.now}`);
  if (fixed === toon && !toon.includes(`elapsed_ms: ${env.elapsed_ms}`)) throw Error("The TOON output has no top-level elapsed_ms");
  return fixed;
}
const quote = (s: string) => (/^[\w./:-]+$/.test(s) ? s : `"${s.replaceAll("\\", "\\\\").replaceAll('"', '\\"')}"`);
function robot(id: string, note: string, args: string[]) {
  const json = run(["ft", "robot", "--format", "json", ...args]);
  captures.push({
    id,
    command: `ft robot ${args.map(quote).join(" ")}`,
    note,
    json,
    toon: oneResponse(json, run(["ft", "robot", "--format", "toon", ...args])),
    recorded: true,
  });
}

/** One line of a corpus fixture, checked against the corpus expectation before it is recorded. */
function rulesTest(id: string, fixture: string, note: string) {
  const f = corpus.find((c) => `${c.agent}/${c.name}` === fixture);
  if (!f) throw Error(`No corpus fixture ${fixture}`);
  const text = f.text.trim();
  const json = run(["ft", "robot", "--format", "json", "rules", "test", text]);
  const got = (JSON.parse(json).data.matches as { rule_id: string }[]).map((m) => m.rule_id).sort();
  const want = f.expect.map((e) => e.rule_id).sort();
  if (got.join() !== want.join()) {
    console.warn(`Skipped ${fixture}: ft ${version} answers [${got}], the corpus expects [${want}]`);
    return;
  }
  captures.push({
    id,
    command: `ft robot rules test ${quote(text.replace(/\s+/g, " "))}`,
    note,
    json,
    toon: oneResponse(json, run(["ft", "robot", "--format", "toon", "rules", "test", text])),
    recorded: true,
  });
}

rulesTest("usage", "codex/usage_reached", "A rule match: the rule, its severity, and the reset time pulled out of the text.");
rulesTest("compaction", "claude_code/compaction", "Numbers captured by the rule's regex arrive as named fields.");
robot("why", "An agent can look up what an error code means and what to try next.", ["why", "robot.pane_not_found"]);
robot("help", "The whole command surface, as data. Wide lists like this are where TOON saves the most.", ["help"]);

/* Example payloads in the shape of the README's examples, encoded with the TOON library ft links. */
const envelope = (data: unknown) => ({ ok: true, data, elapsed_ms: 4, version, now: 1_796_400_000_000, schema_version: 1 });
const agents = ["claude-code", "codex", "claude-code", "gemini", "codex", "claude-code", "codex", "claude-code"];
const state = envelope(
  agents.map((title, i) => ({
    pane_id: i,
    pane_uuid: null,
    tab_id: Math.floor(i / 4),
    window_id: 0,
    domain: "local",
    title,
    cwd: `file:///work/${["api", "web", "infra", "docs"][i % 4]}`,
    observed: true,
  })),
);
// Pane 2 is a Claude Code pane in the state example above, and this is Claude Code's output.
const tail = "running 412 tests\ntest result: ok. 412 passed; 0 failed\n✻ Baked for 2m 14s";
const text = envelope({
  pane_id: 2,
  text: tail,
  tail_lines: 3,
  escapes_included: false,
  truncated: true,
  // ft reports the UTF-8 length of the text it returns.
  truncation_info: { original_bytes: 48210, returned_bytes: Buffer.byteLength(tail), original_lines: 1290, returned_lines: 3 },
});
for (const [id, command, note, payload] of [
  ["state", "ft robot state", "Eight panes as one table. The keys are written once, then a row per pane.", state],
  ["text", "ft robot get-text 2 --tail 3", "A read is mostly pane text, so the two formats come out close.", text],
] as const) {
  const json = JSON.stringify(payload, null, 2);
  captures.push({ id, command, note, json, toon: run(["toon"], json), recorded: false });
}

const out = resolve(import.meta.dir, "data/robot.json");
mkdirSync(resolve(import.meta.dir, "data"), { recursive: true });
writeFileSync(out, JSON.stringify({ version, captures }, null, 2) + "\n");
console.log(`Recorded ${captures.length} responses from ft ${version} into ${out}`);
