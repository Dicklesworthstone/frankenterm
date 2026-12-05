/**
 * The site's two ports of Rust code, checked against the Rust side's own answers: the rule engine against every
 * fixture in crates/frankenterm-core/tests/corpus, and the capture loop's delta search against the literal cases in
 * the unit tests of crates/frankenterm-core/src/ingest.rs.
 */
import { describe, expect, test } from "bun:test";
import { pair } from "./data";
import { Engine, ship, translate, type Rule } from "./engine";
import { corpus, rules } from "./facts";
import { extractDelta, happen, poll, start } from "./figures/delta";
import { refused } from "./figures/search";
import { compact } from "./figures/robot";
import robotData from "./data/robot.json";

const engine = new Engine(ship(rules));

describe("rule engine port", () => {
  test("every rule regex translates", () => {
    const untranslated = ship(rules).filter((r) => r.regex && "untranslated" in r.regex);
    expect(untranslated.map((r) => r.id)).toEqual([]);
  });

  for (const f of corpus) {
    test(`${f.agent}/${f.name}`, () => {
      const got = engine.detect(f.text).detections;
      expect(got.map((d) => d.rule.id).sort()).toEqual(f.expect.map((e) => e.rule_id).sort());
      for (const [e, d] of pair(f.expect, got)) {
        if (e.matched_text !== undefined) expect(d.matched).toBe(e.matched_text);
        if (e.extracted !== undefined) expect(d.extracted).toEqual(e.extracted);
      }
    });
  }

  test("detections come in rule-ID order, one per match", () => {
    const got = engine.detect("Claude Code v1.2.3\nDo you want to proceed?\nAllow write?\nTotal cost: $1.23").detections;
    const ids = got.map((d) => d.rule.id);
    expect(ids).toEqual([...ids].sort());
    expect(ids.filter((id) => id === "claude_code.approval_needed").length).toBe(2);
  });

  test("an anchor-only rule records the anchor occurrence that ends first", () => {
    const got = engine.detect("Waiting for authentication... please authorize this app").detections;
    expect(got.find((d) => d.rule.id === "gemini.auth.oauth_required")?.matched).toBe("Waiting for authentication");
  });
});

/** Rust's regex semantics, as the `regex` crate documents them, which the translation has to keep. */
describe("regex translation", () => {
  const re = (rust: string) => {
    const t = translate(rust);
    if (!("source" in t)) throw Error(t.untranslated);
    return new RegExp(t.source, t.flags);
  };
  test("\\d, \\s and \\w are Unicode classes", () => {
    expect(re("^\\d+$").test("２５")).toBe(true);
    expect(re("a\\sb").test("a b")).toBe(true);
    expect(re("^\\w+$").test("naïve")).toBe(true);
  });
  test("\\b is a Unicode word boundary", () => {
    expect(re("\\bkey").test("密钥key")).toBe(false);
    expect(re("\\bkey").test("密钥 key")).toBe(true);
    expect(re("(?P<n>\\d+)\\b").exec("2,100件")?.groups?.n).toBe("2");
  });
  test("only \\n ends a line", () => {
    expect(re("a.b").test("a\rb")).toBe(true);
    expect(re("a.b").test("a\nb")).toBe(false);
    expect(re("(?s)a.b").test("a\nb")).toBe(true);
    expect(re("(?m)x$").test("x\ry")).toBe(false);
    expect(re("(?m)x$").test("x\ny")).toBe(true);
    expect(re("(?m)^y").test("x\ry")).toBe(false);
    expect(re("(?m)^y").test("x\ny")).toBe(true);
  });
  test("without (?m), ^ and $ are the ends of the text", () => {
    expect(re("x$").test("x\n")).toBe(false);
    expect(re("^y").test("x\ny")).toBe(false);
  });
  test("case folding is Unicode", () => {
    expect(re("(?i)token").test("toKen")).toBe(true);
    expect(re("x(?i:token)").test("xToKen")).toBe(true);
    expect(re("x(?i:secret)").test("xſecret")).toBe(true);
    expect(re("x(?i:token)").test("XTOKEN")).toBe(false);
  });
  test("an empty match where the last match ended is not reported", () => {
    const rule: Rule = { id: "t.x", agent: "wezterm", event: "x", severity: "info", anchors: ["a"], regex: "x*", description: "" };
    const got = new Engine(ship([rule])).detect("axx").detections.map((d) => d.matched);
    expect(got).toEqual(["", "xx"]);
  });
  test("syntax it does not know is reported, not guessed", () => {
    expect(translate("a\\0")).toHaveProperty("untranslated");
    expect(translate("a\\x{41")).toHaveProperty("untranslated");
    expect(translate("(?x) a b")).toHaveProperty("untranslated");
    expect(translate("a(?i:b+)c")).toHaveProperty("untranslated");
    expect(translate("[a-z&&[^aeiou]]")).toHaveProperty("untranslated");
  });
});

describe("capture delta port (ingest.rs unit cases)", () => {
  test("no change", () => expect(extractDelta("abc", "abc", 1024)).toEqual({ kind: "none" }));
  test("append only", () => expect(extractDelta("hello\n", "hello\nworld\n", 1024)).toEqual({ kind: "content", text: "world\n" }));
  test("multibyte append", () => expect(extractDelta("hello", "hello world 🌍", 1024)).toEqual({ kind: "content", text: " world 🌍" }));
  test("sliding window", () =>
    expect(extractDelta("line1\nline2\nline3\n", "line2\nline3\nline4\n", 1024)).toEqual({ kind: "content", text: "line4\n" }));
  test("ft-r5xkf: a single shared newline is a gap", () =>
    expect(extractDelta("history line A\nhistory line B\n", "\n$ fresh\n", 4096)).toEqual({
      kind: "gap",
      reason: "overlap_implausible",
      text: "\n$ fresh\n",
    }));
  test("ft-r5xkf: a whitespace-only overlap is a gap", () =>
    expect(extractDelta("output done\n\n", "\n\n$ next\n", 4096).kind).toBe("gap"));
  test("ft-r5xkf: short overlaps with content stay deltas", () => {
    const cases: [string, string, string][] = [
      ["hello world", "world peace", " peace"],
      ["ab│─", "│─cd", "cd"],
      ["x🚀", "🚀y", "y"],
      ["head aaa", "aaa tail", " tail"],
      ["00 alpha\n01 beta\n", "01 beta\n02 gamma\n", "02 gamma\n"],
    ];
    for (const [a, b, d] of cases) expect(extractDelta(a, b, 4096)).toEqual({ kind: "content", text: d });
  });
  test("ft-li2hc: a scrolled snapshot at scrollback size is a delta", () => {
    const lines = Array.from({ length: 141 }, (_, i) => `line${String(i).padStart(4, "0")} ${`payload-${i}`.padStart(50)}\n`);
    const previous = lines.slice(0, 140).join("");
    const current = lines.slice(1).join("");
    expect(extractDelta(previous, current)).toEqual({ kind: "content", text: lines[140]! });
    expect(extractDelta(previous, current, 4096)).toEqual({ kind: "gap", reason: "overlap_window_exhausted", text: current });
  });
  test("ft-li2hc: window exhaustion and no border are different reasons", () => {
    expect(extractDelta("L1\nL2\nL3\n", "L2\nL3\nL4\n", 3)).toMatchObject({ kind: "gap", reason: "overlap_window_exhausted" });
    expect(extractDelta("abc", "xyz", 1024)).toMatchObject({ kind: "gap", reason: "overlap_not_found" });
  });
});

describe("robot figure", () => {
  test("compacts JSON as serde does, numbers as written", () => {
    expect(compact('{\n  "a": 1.0,\n  "b": "x y\\" z",\n  "c": [1, 2]\n}')).toBe('{"a":1.0,"b":"x y\\" z","c":[1,2]}');
  });
  test("every recorded capture compacts to the same JSON a parser reads", () => {
    for (const c of robotData.captures) expect(JSON.parse(compact(c.json))).toEqual(JSON.parse(c.json));
  });
});

describe("search figure", () => {
  // Each answer is what SQLite's FTS5 did with the same MATCH string (a syntax or column error, or a result).
  test("refuses the queries FTS5 refuses", () => {
    for (const q of ["rate-limit", "can't", "v1.2", "foo:bar", '"rate limit', "src/api", "rate,", "rate?", "$rate", "NOT rate"]) {
      expect([q, refused(q)]).toEqual([q, true]);
    }
    for (const q of ["rate+limit", "(rate)", "^rate", "rat*", '"rate-limit"', "DROP TABLE", "rate OR x", "ünïcode", "under_score", "rate and limit"]) {
      expect([q, refused(q)]).toEqual([q, false]);
    }
  });
});

describe("capture figure", () => {
  test("each scenario produces the result the figure describes", () => {
    const outcome = (what: Parameters<typeof happen>[1]) => {
      const s = start();
      happen(s, what);
      poll(s);
      return s.polls.at(-1)!;
    };
    expect(outcome("steady").delta.kind).toBe("content");
    expect(outcome("steady").fresh.length).toBe(2);
    expect(outcome("burst").delta).toMatchObject({ kind: "gap", reason: "overlap_not_found" });
    expect(outcome("burst").missed.length).toBe(3);
    expect(outcome("clear").delta).toMatchObject({ kind: "gap", reason: "overlap_implausible" });
    expect(outcome("idle").delta.kind).toBe("none");
  });
});
