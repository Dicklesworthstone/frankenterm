/**
 * What the site says about FrankenTerm, read from the repository while building rather than typed into the copy.
 * The counts come from the README's auto-stamped markers; the rules, tools and commands come from the source. The
 * build stops if a source changes shape, so the site cannot quietly drift from the code it describes.
 */
import { readdirSync, readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import type { Rule } from "./engine";

export const repoRoot = resolve(import.meta.dir, "../..");
const read = (path: string) => readFileSync(join(repoRoot, path), "utf8");

export const readme = read("README.md");

/* ---------- README counts ---------- */
const stamped = new Map<string, number>();
for (const m of readme.matchAll(/<!--count:([a-z0-9_]+)-->([\d,]+)<!--\/count-->/g)) {
  if (!stamped.has(m[1]!)) stamped.set(m[1]!, Number(m[2]!.replaceAll(",", "")));
}
const count = (name: string) => {
  const v = stamped.get(name);
  if (v === undefined) throw Error(`README has no <!--count:${name}--> marker`);
  return v;
};
export const counts = {
  workspaceCrates: count("workspace_members"),
  coreModules: count("core_top_level_modules"),
  coreLines: count("core_loc"),
  tests: count("test_count"),
  testFiles: count("core_rust_test_files"),
  fuzzTargets: count("fuzz_targets"),
  e2eScripts: count("e2e_scripts"),
  benches: count("criterion_bench_files"),
  docs: count("doc_markdown_files"),
  vendoredCrates: count("vendored_members"),
  schemaVersion: count("storage_schema_version"),
};

/* ---------- Version ---------- */
const cargo = read("Cargo.toml");
const pkg = cargo.slice(cargo.indexOf("[workspace.package]"));
export const version = pkg.match(/^version\s*=\s*"([^"]+)"/m)?.[1];
if (!version) throw Error("No [workspace.package] version in Cargo.toml");

/* ---------- Rust string literals ---------- */
/** Reads the Rust string literal that starts at `at`: "…" with escapes, or r"…" / r#"…"#. */
function literal(src: string, at: number): { value: string; end: number } {
  if (src[at] === "r") {
    let hashes = 0;
    let i = at + 1;
    while (src[i] === "#") (hashes++, i++);
    if (src[i] !== '"') throw Error(`Not a raw string at ${at}`);
    const close = '"' + "#".repeat(hashes);
    const end = src.indexOf(close, i + 1);
    return { value: src.slice(i + 1, end), end: end + close.length };
  }
  if (src[at] !== '"') throw Error(`Not a string at ${at}: ${src.slice(at, at + 20)}`);
  let out = "";
  let i = at + 1;
  for (;;) {
    const c = src[i]!;
    if (c === '"') return { value: out, end: i + 1 };
    if (c !== "\\") {
      out += c;
      i++;
      continue;
    }
    const e = src[i + 1]!;
    if (e === "n") out += "\n";
    else if (e === "t") out += "\t";
    else if (e === "r") out += "\r";
    else if (e === "0") out += "\0";
    else if (e === "\\" || e === '"' || e === "'") out += e;
    else if (e === "u") {
      const close = src.indexOf("}", i);
      out += String.fromCodePoint(parseInt(src.slice(i + 3, close), 16));
      i = close + 1;
      continue;
    } else if (e === "x") {
      out += String.fromCharCode(parseInt(src.slice(i + 2, i + 4), 16));
      i += 4;
      continue;
    } else if (e === "\n") {
      // A backslash at the end of a line continues the string past the next line's indentation.
      i += 2;
      while (/\s/.test(src[i]!)) i++;
      continue;
    } else throw Error(`Unknown escape \\${e}`);
    i += 2;
  }
}

/** Every string literal in a span of Rust, skipping comments. */
function literals(src: string): string[] {
  const found: string[] = [];
  let i = 0;
  while (i < src.length) {
    if (src.startsWith("//", i)) {
      i = src.indexOf("\n", i);
      if (i < 0) break;
      continue;
    }
    if (src[i] === '"' || (src[i] === "r" && /^r#*"/.test(src.slice(i, i + 4)) && !/\w/.test(src[i - 1] ?? ""))) {
      const { value, end } = literal(src, i);
      found.push(value);
      i = end;
      continue;
    }
    i++;
  }
  return found;
}

/** The span from an opening bracket to its partner, ignoring brackets inside strings and comments. */
function block(src: string, open: number) {
  const o = src[open]!;
  const c = ({ "{": "}", "[": "]", "(": ")" } as Record<string, string>)[o];
  if (!c) throw Error(`No bracket at ${open}`);
  let depth = 0;
  let i = open;
  while (i < src.length) {
    if (src.startsWith("//", i)) {
      i = src.indexOf("\n", i);
      continue;
    }
    if (src[i] === '"' || (src[i] === "r" && /^r#*"/.test(src.slice(i, i + 4)) && !/\w/.test(src[i - 1] ?? ""))) {
      i = literal(src, i).end;
      continue;
    }
    if (src[i] === o) depth++;
    else if (src[i] === c && --depth === 0) return src.slice(open, i + 1);
    i++;
  }
  throw Error("Unbalanced braces");
}

/** Drops leading whitespace and line comments. */
function lead(src: string) {
  let s = src.trimStart();
  while (s.startsWith("//")) s = s.slice(s.indexOf("\n") + 1).trimStart();
  return s;
}

/* ---------- The built-in rule pack ---------- */
const patterns = read("crates/frankenterm-core/src/patterns.rs");
const constants = new Map<string, string>();
for (const m of patterns.matchAll(/^const ([A-Z0-9_]+): &str =\s*/gm)) {
  constants.set(m[1]!, literal(patterns, m.index! + m[0].length).value);
}
const AGENT: Record<string, Rule["agent"]> = {
  Codex: "codex",
  ClaudeCode: "claude_code",
  Gemini: "gemini",
  Wezterm: "wezterm",
};
function pack(fn: string): Rule[] {
  const start = patterns.indexOf(`\nfn ${fn}() -> PatternPack {`);
  if (start < 0) throw Error(`patterns.rs has no ${fn}`);
  const body = block(patterns, patterns.indexOf("{", start));
  const rules: Rule[] = [];
  for (const m of body.matchAll(/RuleDef \{/g)) {
    const def = block(body, m.index! + m[0].length - 1);
    const field = (name: string) => {
      const at = def.search(new RegExp(`\\n\\s*${name}: `));
      if (at < 0) throw Error(`A rule in ${fn} has no ${name}`);
      return lead(def.slice(def.indexOf(":", at) + 1));
    };
    const str = (name: string) => {
      const v = field(name);
      return literal(v, 0).value;
    };
    const opt = (name: string) => {
      const v = field(name);
      if (v.startsWith("None")) return undefined;
      const inner = lead(v.slice("Some(".length));
      if (/^[A-Z0-9_]+\./.test(inner)) {
        const name2 = inner.match(/^[A-Z0-9_]+/)![0];
        const c = constants.get(name2);
        if (c === undefined) throw Error(`Unknown constant ${name2}`);
        return c;
      }
      return literal(inner, 0).value;
    };
    const anchorsSrc = field("anchors");
    const agent = AGENT[field("agent_type").match(/^AgentType::(\w+)/)?.[1] ?? ""];
    if (!agent) throw Error(`Unknown agent in ${fn}: ${field("agent_type").slice(0, 40)}`);
    const severity = field("severity").match(/^Severity::(\w+)/)?.[1]?.toLowerCase();
    if (severity !== "info" && severity !== "warning" && severity !== "critical") throw Error(`Bad severity in ${fn}`);
    rules.push({
      id: str("id"),
      agent,
      event: str("event_type"),
      severity,
      anchors: literals(block(anchorsSrc, anchorsSrc.indexOf("["))),
      regex: opt("regex"),
      description: str("description"),
      remediation: opt("remediation"),
      workflow: opt("workflow"),
    });
  }
  return rules;
}
export const rules: Rule[] = [
  ...pack("builtin_codex_pack"),
  ...pack("builtin_claude_code_pack"),
  ...pack("builtin_gemini_pack"),
  ...pack("builtin_wezterm_pack"),
];
if (rules.length < 30 || new Set(rules.map((r) => r.id)).size !== rules.length) {
  throw Error(`The built-in pack parsed to ${rules.length} rules; check the parser against patterns.rs`);
}
for (const r of rules) {
  if (!r.anchors.length) throw Error(`${r.id} has no anchors`);
  if (!r.id.startsWith(r.agent + ".")) throw Error(`${r.id} does not start with its agent`);
}
export const rulesByAgent = Object.fromEntries(
  (["claude_code", "codex", "gemini", "wezterm"] as const).map((a) => [a, rules.filter((r) => r.agent === a).length]),
) as Record<Rule["agent"], number>;

/* ---------- The detection corpus ---------- */
export interface Fixture {
  agent: string;
  name: string;
  text: string;
  expect: { rule_id: string; matched_text?: string; extracted?: Record<string, string> }[];
}
const corpusDir = "crates/frankenterm-core/tests/corpus";
export const corpus: Fixture[] = readdirSync(join(repoRoot, corpusDir), { withFileTypes: true })
  .filter((d) => d.isDirectory())
  .flatMap((d) =>
    readdirSync(join(repoRoot, corpusDir, d.name))
      .filter((f) => f.endsWith(".txt"))
      .sort()
      .map((f) => ({
        agent: d.name,
        name: f.replace(/\.txt$/, ""),
        text: read(`${corpusDir}/${d.name}/${f}`),
        expect: JSON.parse(read(`${corpusDir}/${d.name}/${f.replace(/\.txt$/, ".expect.json")}`)),
      })),
  );
if (corpus.length < 100) throw Error(`Only ${corpus.length} corpus fixtures were found`);

/* ---------- Machine surfaces ---------- */
const mcp = read("crates/frankenterm-core/src/mcp_tools.rs");
export const mcpTools = [...new Set([...mcp.matchAll(/name: "(wa\.[a-z_]+)"/g)].map((m) => m[1]!))].sort();
if (mcpTools.length < 25) throw Error(`Only ${mcpTools.length} MCP tools were found`);

const main = read("crates/frankenterm/src/main.rs");
/** The variants of a top-level clap enum in main.rs. */
function variants(name: string) {
  const at = main.search(new RegExp(`\\nenum ${name} \\{|\\npub enum ${name} \\{`));
  if (at < 0) throw Error(`main.rs has no enum ${name}`);
  const body = block(main, main.indexOf("{", at));
  return [...body.matchAll(/^ {4}([A-Z][A-Za-z0-9]*)\s*(?:[{(,]|$)/gm)].map((m) => m[1]!);
}
export const commands = variants("Commands");
export const robotFamilies = variants("RobotCommands");
if (commands.length < 40 || robotFamilies.length < 30) {
  throw Error(`Parsed ${commands.length} commands and ${robotFamilies.length} robot families; check main.rs`);
}

export const repo = "https://github.com/Dicklesworthstone/frankenterm";
export const install = "curl -fsSL https://raw.githubusercontent.com/Dicklesworthstone/frankenterm/main/install.sh | bash";
