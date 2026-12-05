/**
 * The built-in rule pack, run in JavaScript. The rules themselves are read from patterns.rs while building; this
 * module repeats the engine's order of work in `PatternEngine::detect`: an anchor search, then each candidate rule's
 * confirming regex, one detection per match, in rule-ID order. The build runs it over every fixture in the
 * repository's corpus and compares it with the Rust engine's recorded answers, so the site can say how often it
 * agrees instead of assuming it does.
 */

export type Agent = "claude_code" | "codex" | "gemini" | "wezterm";
export type Severity = "info" | "warning" | "critical";

export interface Rule {
  id: string;
  agent: Agent;
  event: string;
  severity: Severity;
  anchors: string[];
  /** The regex as written in Rust, if the rule has one. */
  regex?: string;
  description: string;
  remediation?: string;
  workflow?: string;
}

/** A rule as the browser receives it: the regex already translated, or the reason it could not be. */
export interface ShippedRule extends Omit<Rule, "regex"> {
  regex?: { source: string; flags: string } | { untranslated: string };
}

/** Rust's ASCII-only POSIX classes, as the inside of a JavaScript class. */
const POSIX: Record<string, string> = {
  alpha: "a-zA-Z",
  digit: "0-9",
  alnum: "a-zA-Z0-9",
  upper: "A-Z",
  lower: "a-z",
  space: "\\t\\n\\v\\f\\r ",
  punct: "!-\\/:-@\\[-`{-~",
  xdigit: "0-9A-Fa-f",
};
/** Rust's Unicode `\w`: Alphabetic, marks, decimal digits, connector punctuation and joiners. */
const WORD = "\\p{Alphabetic}\\p{M}\\p{Nd}\\p{Pc}\\p{Join_Control}";
/** An ASCII letter under Unicode case folding: K also matches the Kelvin sign, and s the long s. */
const fold = (c: string) => {
  const l = c.toLowerCase();
  return `[${l}${l.toUpperCase()}${l === "k" ? "\\u212A" : l === "s" ? "\\u017F" : ""}]`;
};
const BOUNDARY = `(?:(?<=[${WORD}])(?![${WORD}])|(?<![${WORD}])(?=[${WORD}]))`;
const NOT_BOUNDARY = `(?:(?<=[${WORD}])(?=[${WORD}])|(?<![${WORD}])(?![${WORD}]))`;

/**
 * Rust regex syntax (as fancy_regex reads it) to a JavaScript regex with the same meaning. Rust's `\d`, `\s`, `\w`
 * and `\b` are Unicode-aware and JavaScript's are ASCII, so they are spelled out as Unicode properties. Rust's only
 * line break is `\n`, while JavaScript's `.`, `^` and `$` also stop at `\r`, U+2028 and U+2029, so those are spelled
 * out too. Named groups, leading inline flags, `\A`, `\z` and POSIX classes are translated; anything else this does
 * not understand is reported rather than guessed at.
 */
export function translate(rust: string): { source: string; flags: string } | { untranslated: string } {
  let src = rust;
  const flags = new Set<string>();
  // Leading inline flags, possibly repeated: (?i)(?s)…
  for (;;) {
    const m = src.match(/^\(\?([a-zA-Z]+)\)/);
    if (!m) break;
    for (const f of m[1]!) {
      if (!"ims".includes(f)) return { untranslated: `uses the inline flag (?${f})` };
      flags.add(f);
    }
    src = src.slice(m[0].length);
  }
  const lines = flags.has("m");
  const dotAll = flags.has("s");
  let out = "";
  let inClass = false;
  for (let i = 0; i < src.length; i++) {
    const c = src[i]!;
    if (c === "\\") {
      const e = src[i + 1];
      if (e === undefined) return { untranslated: "ends with a backslash" };
      i++;
      if (e === "d") out += "\\p{Nd}";
      else if (e === "D") out += "\\P{Nd}";
      else if (e === "s") out += "\\p{White_Space}";
      else if (e === "S") out += "\\P{White_Space}";
      else if (e === "w") out += inClass ? WORD : `[${WORD}]`;
      else if (e === "W") {
        if (inClass) return { untranslated: "uses \\W inside a class" };
        out += `[^${WORD}]`;
      } else if (e === "b" || e === "B" || e === "A" || e === "z") {
        if (inClass) return { untranslated: `uses \\${e} inside a class` };
        out += e === "b" ? BOUNDARY : e === "B" ? NOT_BOUNDARY : e === "A" ? "(?<![\\s\\S])" : "(?![\\s\\S])";
      } else if (e === "x" && src[i + 1] === "{") {
        const close = src.indexOf("}", i);
        if (close < 0) return { untranslated: "has an unclosed \\x{" };
        out += `\\u{${src.slice(i + 2, close)}}`;
        i = close;
      } else if (/[a-zA-Z0-9]/.test(e) && !"tnrfvxpPu".includes(e)) {
        return { untranslated: `uses the escape \\${e}` };
      } else out += `\\${e}`;
      continue;
    }
    if (inClass) {
      if (c === "[") {
        const posix = src.slice(i).match(/^\[:(\^?)(\w+):\]/);
        if (!posix || posix[1] || !POSIX[posix[2]!]) return { untranslated: "uses a nested or negated class inside a class" };
        out += POSIX[posix[2]!];
        i += posix[0].length - 1;
        continue;
      }
      if ((c === "&" || c === "-" || c === "~") && src[i + 1] === c) return { untranslated: "uses a class set operation" };
      if (c === "]") inClass = false;
      out += c;
      continue;
    }
    if (c === "[") {
      inClass = true;
      out += c;
      if (src[i + 1] === "^") out += src[++i];
      // A ] first in a class is a literal one.
      if (src[i + 1] === "]") {
        out += "\\]";
        i++;
      }
      continue;
    }
    if (c === "(" && src.startsWith("(?P<", i)) {
      out += "(?<";
      i += 3;
      continue;
    }
    // (?i:word), spelled out letter by letter with every character that case-folds to each letter.
    const word = src.slice(i).match(/^\(\?i:([A-Za-z]+)\)/);
    if (word) {
      out += `(?:${[...word[1]!].map(fold).join("")})`;
      i += word[0].length - 1;
      continue;
    }
    if (c === "(" && src[i + 1] === "?" && /[a-zA-Z-]/.test(src[i + 2] ?? "") && src[i + 2] !== "P") {
      return { untranslated: "uses an inline flag group" };
    }
    // Without (?m), ^ and $ are the ends of the text in both engines, as long as the JavaScript m flag stays off.
    if (c === ".") out += dotAll ? "[\\s\\S]" : "[^\\n]";
    else if (c === "^") out += lines ? "(?<![^\\n])" : "^";
    else if (c === "$") out += lines ? "(?![^\\n])" : "$";
    else out += c;
  }
  if (inClass) return { untranslated: "has an unclosed class" };
  const f = `g${flags.has("i") ? "i" : ""}u`;
  try {
    new RegExp(out, f);
    return { source: out, flags: f };
  } catch {
    return { untranslated: "uses syntax this browser's regex engine does not accept" };
  }
}

/**
 * A translated regex, or undefined where this browser cannot compile it: Unicode \b and (?m) need lookbehind, which
 * Safari lacks before 16.4. Such a rule is then shown as not run, and the rest of the pack still works.
 */
export function compile(r: { source: string; flags: string }) {
  try {
    return new RegExp(r.source, r.flags);
  } catch {
    return undefined;
  }
}

export const ship = (rules: Rule[]): ShippedRule[] =>
  rules.map(({ regex, ...rest }) => (regex === undefined ? rest : { ...rest, regex: translate(regex) }));

/** A rule whose anchor appears in the text, and what its confirming regex did. */
export interface Candidate {
  rule: ShippedRule;
  /** The anchor occurrence the engine recorded for the rule: the one that ends first. */
  anchor: string;
  /** There is no regex, it matched, it missed, or it could not run here. */
  regex: "none" | "match" | "miss" | "skipped";
}

export interface Detection {
  rule: ShippedRule;
  matched: string;
  extracted: Record<string, string>;
  /** 0.95 for a regex match, 0.6 for a rule decided by its anchor alone, as in Rust. */
  confidence: number;
}

export interface Result {
  /** False when no anchor of any rule appears, so the text never reaches a regex. */
  passed: boolean;
  candidates: Candidate[];
  detections: Detection[];
}

export class Engine {
  private readonly compiled: { rule: ShippedRule; re?: RegExp }[];
  /** Every anchor in the pack. */
  readonly anchors: string[];
  constructor(readonly rules: ShippedRule[]) {
    // The engine merges its packs into one list sorted by rule ID, and evaluates candidates in that order.
    this.compiled = [...rules]
      .sort((a, b) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0))
      .map((rule) => ({ rule, re: rule.regex && "source" in rule.regex ? compile(rule.regex) : undefined }));
    this.anchors = [...new Set(rules.flatMap((r) => r.anchors))];
  }

  detect(text: string): Result {
    const passed = this.anchors.some((a) => text.includes(a));
    if (!passed) return { passed, candidates: [], detections: [] };
    const candidates: Candidate[] = [];
    const detections: Detection[] = [];
    for (const { rule, re } of this.compiled) {
      // Aho-Corasick reports overlapping matches in the order they end, and the first one recorded for a rule
      // stays. Where two of its anchors end at the same place, the longer is reported first.
      let anchor: string | undefined;
      let end = Infinity;
      for (const a of rule.anchors) {
        const at = text.indexOf(a);
        if (at < 0) continue;
        const e = at + a.length;
        if (e < end || (e === end && a.length > anchor!.length)) {
          end = e;
          anchor = a;
        }
      }
      if (anchor === undefined) continue;
      if (!rule.regex) {
        candidates.push({ rule, anchor, regex: "none" });
        detections.push({ rule, matched: anchor, extracted: {}, confidence: 0.6 });
        continue;
      }
      if (!re) {
        candidates.push({ rule, anchor, regex: "skipped" });
        continue;
      }
      let found = false;
      // Like Rust's regex, an empty match right where the previous match ended is not reported.
      let last = -1;
      for (const m of text.matchAll(re)) {
        if (!m[0] && m.index === last) continue;
        last = m.index + m[0].length;
        found = true;
        const extracted: Record<string, string> = {};
        for (const [k, v] of Object.entries(m.groups ?? {})) if (v !== undefined) extracted[k] = v;
        detections.push({ rule, matched: m[0], extracted, confidence: 0.95 });
      }
      candidates.push({ rule, anchor, regex: found ? "match" : "miss" });
    }
    return { passed, candidates, detections };
  }
}
