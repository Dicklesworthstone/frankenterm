/**
 * ft's secret redactor, run in the browser. The build reads `SECRET_PATTERNS` out of
 * crates/frankenterm-core/src/redactor.rs, turns each Rust regex into a JavaScript one, and checks the port against
 * the redactor's own coverage corpus before it writes the page. Redaction here works as `Redactor::redact` does: one
 * `replace_all` pass per pattern, in order, each over the text the previous pass left.
 *
 * The secrets below are random. Every one is assembled when the page runs, from a prefix and characters drawn from a
 * seeded generator, so neither this file nor the bundle holds a string a secret scanner would recognise.
 */
import { $, $$, rng, toggle } from "./lib";
import { loadEngine, type Engine } from "./wasm-engine";

export type Pattern = [name: string, source: string, flags: string];

export const MARKER = "[REDACTED]";

export interface Redaction {
  text: string;
  /** For each character of `text`: -1 if it was in the input, otherwise the index of the marker it belongs to. */
  owner: Int32Array;
  /** The pattern behind each marker. */
  markers: string[];
  /** Matches per pattern, by name. */
  hits: Map<string, number>;
}

/** Sequential passes, as `redact_observed` runs them, keeping which characters each marker wrote. */
export function redact(input: string, patterns: [string, RegExp][], names = false): Redaction {
  let text = input;
  let owner = new Int32Array(text.length).fill(-1);
  const markers: string[] = [];
  const hits = new Map<string, number>();
  for (const [name, re] of patterns) {
    const marker = names ? `[REDACTED:${name}]` : MARKER;
    let out = "";
    const parts: Int32Array[] = [];
    let last = 0;
    for (const m of text.matchAll(re)) {
      const at = m.index!;
      if (!m[0].length) continue;
      out += text.slice(last, at) + marker;
      parts.push(owner.subarray(last, at), new Int32Array(marker.length).fill(markers.length));
      markers.push(name);
      hits.set(name, (hits.get(name) ?? 0) + 1);
      last = at + m[0].length;
    }
    if (!hits.has(name)) continue;
    out += text.slice(last);
    parts.push(owner.subarray(last));
    const next = new Int32Array(out.length);
    let o = 0;
    for (const p of parts) {
      next.set(p, o);
      o += p.length;
    }
    text = out;
    owner = next;
  }
  return { text, owner, markers, hits };
}

/**
 * Each pattern compiled. One this browser cannot compile (Unicode \b needs lookbehind, which Safari lacks before
 * 16.4) is left out; the figure says how many.
 */
export function compile(patterns: Pattern[]) {
  const out: [string, RegExp][] = [];
  for (const [name, source, flags] of patterns) {
    try {
      out.push([name, new RegExp(source, flags)]);
    } catch {
      // Counted by the caller as the difference in length.
    }
  }
  return out;
}

const esc = (s: string) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;");

/** The redacted text, with each marker picked out and named for anyone hovering or listening. */
export function html(r: Redaction) {
  let s = "";
  let i = 0;
  while (i < r.text.length) {
    const id = r.owner[i]!;
    let j = i + 1;
    while (j < r.text.length && r.owner[j] === id) j++;
    const run = esc(r.text.slice(i, j));
    s += id < 0 ? run : `<mark title="${r.markers[id]}">${run}</mark>`;
    i = j;
  }
  return s;
}

export function sentence(r: Redaction, total: number) {
  const found = r.markers.length;
  if (!found) return `None of the ${total} patterns matched, so ft keeps the text as it is.`;
  return `${found} ${found === 1 ? "secret" : "secrets"} replaced, by ${r.hits.size} of the ${total} patterns.`;
}

/* ---------- Samples, assembled at run time ---------- */

const UPPER = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
const LOWER = UPPER.toLowerCase();
const DIGITS = "0123456789";
const ALNUM = UPPER + LOWER + DIGITS;
const HEX = DIGITS + "abcdef";
const B64 = ALNUM + "+/";

export const SAMPLES: [id: string, label: string][] = [
  ["env", ".env file"],
  ["agent", "Agent session"],
  ["crash", "Crash log"],
  ["key", "Private key"],
];

/** A sample's text. The same seed gives the same characters, so the page reads the same on every visit. */
export function sample(id: string) {
  const r = rng(0x5eed + id.length * 977 + id.charCodeAt(0));
  const draw = (n: number, set = ALNUM) => Array.from({ length: n }, () => set[Math.floor(r() * set.length)]).join("");
  const j = (...parts: string[]) => parts.join("");
  switch (id) {
    case "env":
      return [
        "$ cat .env.local",
        j("ANTHROPIC_API_KEY=", "sk-", "ant-", "api03-", draw(48)),
        j("OPENAI_API_KEY=", "sk-", "proj-", draw(32)),
        j("GITHUB_TOKEN=", "gh", "p_", draw(36)),
        j("AWS_ACCESS_KEY_ID=", "AK", "IA", draw(16, UPPER + DIGITS)),
        j("AWS_SECRET_ACCESS_KEY=", draw(40, B64)),
        j("DATABASE_URL=", "postgres://", "app:", draw(14), "@db.internal:5432/app"),
        j("STRIPE_SECRET_KEY=", "sk", "_test_", draw(24)),
        j("DD_API_KEY=", draw(32, HEX)),
        "LOG_LEVEL=debug",
      ].join("\n");
    case "agent":
      return [
        "⏺ Bash(curl -s https://api.acme.dev/v1/me \\",
        j('    -H "Authorization: ', "Bearer ", draw(40), '")'),
        j('  ⎿ {"user":"ci-bot","session":"', "ey", "J", draw(20), ".ey", "J", draw(36), ".", draw(43), '"}'),
        "⏺ Bash(git remote -v)",
        j("  ⎿ origin https://oauth2:", "gl", "pat-", draw(20), "@gitlab.com/acme/app.git"),
        j("⏺ Exported HF_TOKEN=", "hf", "_", draw(34), " for the model download."),
        j("⏺ Posted the summary to Slack with ", "xo", "xb-", draw(12, DIGITS), "-", draw(24), "."),
        "⏺ Token usage: total=48,210 input=41,077 output=7,133",
      ].join("\n");
    case "crash":
      return [
        'Error: password authentication failed for user "admin"',
        "    at Client.connect (node_modules/pg/lib/client.js:132:17)",
        j("  config: { url: '", "postgresql://", "admin:", draw(16), "@10.0.4.12:5432/prod' }"),
        j("  cache:  ", "redis://", "default:", draw(20), "@cache.internal:6379"),
        j('  retry:  password="', draw(14), '"'),
        j("  mailer: ", "S", "G.", draw(22), ".", draw(43)),
        j("  sms:    ", "A", "C", draw(32, HEX)),
        j("  maps:   ", "AI", "za", draw(35)),
      ].join("\n");
    default: {
      const line = () => draw(70, B64);
      return [
        "$ cat ~/.ssh/id_ed25519",
        ["-----BEGIN", "OPENSSH", "PRIVATE", "KEY-----"].join(" "),
        line(),
        line(),
        line(),
        j(draw(22, B64), "=="),
        ["-----END", "OPENSSH", "PRIVATE", "KEY-----"].join(" "),
        "$ ssh-keygen -lf ~/.ssh/id_ed25519.pub",
        j("256 SHA256:", draw(43, B64), " ci@build (ED25519)"),
      ].join("\n");
    }
  }
}

/* ---------- Behaviour ---------- */

export default function mount(root: HTMLElement) {
  const all = JSON.parse($(root, "script.rd-patterns").textContent!) as Pattern[];
  const patterns = compile(all);
  const missing = all.length - patterns.length;
  const input = $<HTMLTextAreaElement>(root, ".rd-in textarea");
  const output = $(root, ".rd-out .term-body");
  const say = $(root, "[data-say]");
  const chips = new Map($$<HTMLElement>(root, "[data-p]").map((li) => [li.dataset.p!, li]));
  const buttons = $$<HTMLButtonElement>(root, "[data-sample]");
  let names = false;
  const badge = root.querySelector<HTMLElement>("[data-real]");
  const hitsOn = (hits: Map<string, number>) => {
    for (const [name, li] of chips) {
      const n = hits.get(name) ?? 0;
      li.classList.toggle("on", n > 0);
      li.querySelector("b")!.textContent = n ? `×${n}` : "";
    }
  };
  // FrankenTerm's own redactor, compiled to WebAssembly. Until it loads, the port answers.
  let real: Engine | null = null;
  let generation = 0;
  const port = () => {
    const r = redact(input.value, patterns, names);
    output.innerHTML = html(r);
    say.textContent =
      sentence(r, all.length) + (missing ? ` ${missing} of them cannot run in this browser, which is too old for their syntax.` : "");
    hitsOn(r.hits);
  };
  const run = () => {
    if (!real) return port();
    const mine = ++generation;
    const text = input.value;
    const fallback = (error: unknown) => {
      console.error("The WebAssembly redactor refused this text", error);
      if (mine === generation) port();
      return null;
    };
    void real.redact(text).then((w) => {
      if (!w || mine !== generation) return;
      // The spans are where the real redactor's detect pass found each secret, in the original text. Overlapping
      // finds are drawn as one marker, named after the first.
      const spans = w.spans
        .filter((s) => s.span_utf16)
        .map((s) => [s.span_utf16![0], s.span_utf16![1], s.pattern] as const)
        .sort((a, b) => a[0] - b[0] || b[1] - a[1]);
      const merged: [number, number, string][] = [];
      for (const [a, b, p] of spans) {
        const last = merged.at(-1);
        if (last && a < last[1]) last[1] = Math.max(last[1], b);
        else merged.push([a, b, p]);
      }
      const draw = (named: boolean) => {
        let plain = "";
        let marked = "";
        let at = 0;
        for (const [a, b, p] of merged) {
          const m = named ? `[REDACTED:${p}]` : MARKER;
          plain += text.slice(at, a) + m;
          marked += esc(text.slice(at, a)) + `<mark title="${esc(p)}">${esc(m)}</mark>`;
          at = b;
        }
        return { plain: plain + text.slice(at), marked: marked + esc(text.slice(at)) };
      };
      // The real redactor's own output is the authority: if the spans don't rebuild it exactly, show it as it is.
      const exact = draw(false).plain === w.text;
      output.innerHTML = exact ? draw(names).marked : esc(w.text).replace(/\[REDACTED\]/g, "<mark>[REDACTED]</mark>");
      const hits = new Map<string, number>();
      for (const [, , p] of merged) hits.set(p, (hits.get(p) ?? 0) + 1);
      hitsOn(hits);
      say.textContent = w.count
        ? `${w.count} ${w.count === 1 ? "secret" : "secrets"} replaced, by ${w.patterns.length} of the ${all.length} patterns.`
        : `None of the ${all.length} patterns matched, so ft keeps the text as it is.`;
      if (badge) badge.dataset.on = "";
    }, fallback);
  };
  void loadEngine(root.dataset.engine!)
    .then((e) => {
      real = e;
      run();
    })
    .catch((error) => console.error("The WebAssembly redactor did not load", error));
  const pick = (id: string) => {
    for (const b of buttons) b.setAttribute("aria-pressed", String(b.dataset.sample === id));
    input.value = sample(id);
    run();
  };
  for (const b of buttons) b.addEventListener("click", () => pick(b.dataset.sample!));
  toggle(root, "rd-names", (on) => {
    names = on;
    run();
  });
  let queued = 0;
  input.addEventListener("input", () => {
    for (const b of buttons) b.setAttribute("aria-pressed", "false");
    cancelAnimationFrame(queued);
    queued = requestAnimationFrame(run);
  });
  // Text typed before the script arrived stays; otherwise the first sample is generated and shown.
  if (input.value !== input.defaultValue) {
    for (const b of buttons) b.setAttribute("aria-pressed", "false");
    run();
  } else pick(buttons.find((b) => b.getAttribute("aria-pressed") === "true")?.dataset.sample ?? SAMPLES[0]![0]);
}
