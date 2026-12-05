import { readdirSync } from "node:fs";
import { join } from "node:path";
import { corpus, counts, repoRoot } from "../facts";
import { chapterClose, chapterOpen, copy, n, section, spell, type Chapter, type Ctx } from "../parts";

export const proof: Chapter = {
  id: "proof",
  number: "08",
  label: "Engineering",
  short: "Proof",
  icon: "seal",
  colour: "#fbbf24",
  title: "Claims you can *check*.",
  thesis:
    "Every number on this page traces to a test run, a benchmark or the source, and an attestation manifest ties the README’s claims to their artifacts. Underneath: no unsafe code in the CLI or core, one async runtime enforced by tooling, and formal models where a bug would be expensive.",
  sections: [["engineering", "How it is built"]],
};

/** Files counted in the repository while building, so the practices below cannot drift from it. */
const files = (dir: string, test: RegExp) => readdirSync(join(repoRoot, dir)).filter((f) => test.test(f)).length;
const tlaSpecs = files("docs/specs", /\.tla$/);
const loomTests = files("crates/frankenterm-core/tests", /^loom_.*\.rs$/);

const numbers = (): [string, string][] => [
  [n(counts.tests), "test annotations"],
  [String(counts.fuzzTargets), "fuzz targets"],
  [String(counts.e2eScripts), "end-to-end shell scripts"],
  [String(counts.benches), "Criterion bench files"],
  [String(counts.workspaceCrates), "workspace crates"],
  [`${(counts.coreLines / 1e6).toFixed(2)}M`, "lines of Rust in the core library"],
];

const practices = (): [string, string][] => [
  [
    "No unsafe code in the CLI or core",
    "Both declare `#![forbid(unsafe_code)]`, so the compiler refuses any unsafe block.",
  ],
  [
    "One async runtime, enforced three ways",
    "FrankenTerm’s own code runs on asupersync with explicit cancellation contexts. cargo-deny refuses a direct `tokio` dependency, and a test checks every first-party manifest for one. A sealed `RuntimeProof` trait, with a soundness argument written in Lean, keeps tokio primitives out of the APIs that require it.",
  ],
  [
    "Formal models where they pay",
    `${spell(loomTests, true)} Loom test files explore thread interleavings in the core’s channels and lock-free buffers. ${spell(tlaSpecs, true)} TLA+ specs cover the transaction kill switch, capture fairness, durable checkpoints and more.`,
  ],
  [
    "Fixtures before rule changes",
    `Agent output that a rule misses becomes a corpus fixture first, and the rule changes until the corpus passes. The corpus holds ${corpus.length} fixtures, near-misses included.`,
  ],
];

export const renderProof = (ctx: Ctx) =>
  chapterOpen(proof) +
  section({
    id: "engineering",
    eyebrow: "How it is built",
    title: "Rust, *tested hard*.",
    kicker:
      "`scripts/stamp-readme-counts.sh` writes these counts into the README, and this page reads them from there when it is built.",
    more: ["Engineering discipline", "engineering-discipline"],
    body: `<ul class="numbers">${numbers()
      .map(([v, k]) => `<li class="reveal"><b>${v}</b><span>${k}</span></li>`)
      .join("")}</ul><ul class="practices">${practices()
      .map(([k, v]) => `<li class="reveal"><h4>${k}</h4><p>${copy(v)}</p></li>`)
      .join("")}</ul>`,
    ref: ctx.ref,
  }) +
  chapterClose;
