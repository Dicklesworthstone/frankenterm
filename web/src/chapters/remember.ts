import redact, { PATTERNS } from "../markup/redact";
import searchFigure from "../markup/search";
import { chapterClose, chapterOpen, copy, section, term, type Chapter, type Ctx } from "../parts";

export const remember: Chapter = {
  id: "remember",
  number: "03",
  label: "Record and search",
  short: "Remember",
  icon: "archive",
  colour: "#b7a2fb",
  title: "A record you can *search*.",
  thesis:
    "What `ft` captures is redacted and stored in a local SQLite database. Search every pane by words, by similarity or both, and gather a whole incident into one bundle when something breaks.",
  stats: [
    [String(PATTERNS.length), "secret patterns"],
    ["3", "search modes"],
    ["100%", "on your machine"],
  ],
  sections: [
    ["search", "Search"],
    ["redaction", "Redaction"],
    ["incidents", "Incidents"],
  ],
};

// `ft search` and `ft audit` take --since as epoch milliseconds (an i64 in crates/frankenterm/src/main.rs);
// `ft history` also reads phrases like "6 hours ago". 1796349600000 is 2026-12-04 02:00 UTC.
const incidentTerm = () =>
  term(
    "Reconstructing pane 7",
    `<span class="dim"># what pane 7 printed after 02:00</span>
ft search "DROP TABLE" --pane 7 --since 1796349600000

<span class="dim"># what ft did to it: actions, undo records, workflows</span>
ft history --pane 7 --since "6 hours ago"

<span class="dim"># the policy decision behind each action</span>
ft audit --pane 7 --since 1796349600000

<span class="dim"># one directory to hand a reviewer</span>
ft reproduce export --kind crash --out ./incident`,
    "inc-term",
  );

/** What `ft reproduce export` collects today, from the README’s Incident Bundles section. */
const bundle: [string, string, string?][] = [
  ["Recent events", "The last 50 events ft recorded."],
  ["Audit tail", "Recent policy decisions and their results from `audit_actions`."],
  ["Pane rows", "Pane and mux state from the stored rows."],
  ["Database metadata", "Journal mode, size, schema version and row counts."],
  ["Config and git", "Your configuration with secrets redacted, and the repository’s git status."],
  ["Crash report", "The latest crash report ft wrote."],
  ["Beads snapshot", "The coordination state in `.beads/issues.jsonl`."],
  ["Process tree", "A bounded, redacted `ps` snapshot.", "--process-sample"],
];

export const renderRemember = (ctx: Ctx) =>
  chapterOpen(remember) +
  section({
    id: "search",
    eyebrow: "Search",
    title: "Ask *the whole fleet*.",
    kicker:
      "`ft search` runs SQLite FTS5 over everything captured. `--mode semantic` compares 128-dimension hash embeddings built from three- and four-character fragments, and `--mode hybrid` merges both rankings with reciprocal rank fusion. All of it runs on your machine, with no model to download.",
    more: ["Search modes", "deep-dive-search-modes--lexical-semantic-hybrid"],
    body: searchFigure(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "redaction",
    eyebrow: "Redaction",
    title: "Secrets stay *out of the record*.",
    kicker: `Captured text is redacted before it is stored, and again before \`get-text\`, \`search\`, the web streams or MCP return it. The ${PATTERNS.length} built-in patterns cover keys from Anthropic, OpenAI, GitHub, GitLab, AWS, Stripe, SendGrid, Datadog and more, as well as JWTs, private keys, Twilio account SIDs and database URLs.`,
    more: ["Safety guarantees", "safety-guarantees"],
    body: redact(ctx),
    ref: ctx.ref,
  }) +
  section({
    id: "incidents",
    eyebrow: "Incidents",
    title: "One bundle *per incident*.",
    kicker:
      "`ft reproduce export` gathers what a reviewer needs into one portable directory: events, policy decisions, pane state, configuration and the latest crash report, with secrets redacted.",
    more: ["Incident bundles", "incident-bundles"],
    layout: "split",
    body: `<div class="incident inc">${incidentTerm()}<dl class="bundle inc-bundle">${bundle
      .map(
        ([k, v, flag]) =>
          `<div${flag ? ' class="opt"' : ""}><dt>${k}${flag ? `<span class="inc-flag">add <code>${flag}</code></span>` : ""}</dt><dd>${copy(v)}</dd></div>`,
      )
      .join("")}</dl></div>`,
    ref: ctx.ref,
  }) +
  chapterClose;
