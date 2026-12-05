import { escape } from "../layout";
import { chapterClose, chapterOpen, picture, section, type Chapter, type Ctx } from "../parts";

export const fast: Chapter = {
  id: "fast",
  number: "06",
  label: "Rendering",
  short: "Fast",
  icon: "bolt",
  colour: "#f472b6",
  title: "Built for *Apple silicon*.",
  thesis:
    "FrankenTerm owns its terminal engine and its renderer. On a Mac it draws through Metal on a thread of its own for each window, rebuilds only the rows that changed, and stops repainting the windows and tabs nobody can see.",
  sections: [
    ["metal", "The Metal renderer"],
    ["speed", "The numbers"],
  ],
};

/**
 * The path a byte takes to the screen, from crates/frankenterm-gui/src/render_thread.rs,
 * termwindow/metal_render_thread.rs and crates/frankenterm-renderer-metal (lib.rs, frame.rs, atlas.rs).
 */
const STAGES: [name: string, text: string, hot?: true][] = [
  ["PTY reader", "A thread per pane reads the child’s output."],
  ["Parser", "Scans printable runs in bulk, with shortcuts for common escape sequences."],
  ["Grid", "Marks the rows that changed since the last frame."],
  ["Render thread", "One per window. Fills one of three frames in flight with cells and glyph instances.", true],
  ["One draw", "A single instanced draw per frame, sampling grayscale and color glyph atlases drawn by CoreText.", true],
  ["Display link", "Paces each frame to the display’s refresh.", true],
];

/**
 * Measurements. The first two hold for every renderer (CHANGELOG, “A macOS GUI window no longer repaints…” and the
 * background-gradient entry); the rest are Metal runs recorded on ft-yccm0 and its children.
 */
const NUMBERS: [before: string, after: string, label: string, text: string][] = [
  ["340 fps", "0", "for windows out of sight", "In an 11-window setup, a window nobody can see draws nothing."],
  ["256 MiB", "16 MiB", "glyph atlas per window", "On a 5K display, by capping the size of the background gradient the atlas stores."],
  ["87.5", "1", "rows rebuilt per frame", "Metal redraws only the rows that changed, on an idle fleet of about 50 agent panes."],
  ["31.7%", "10.6%", "GUI CPU", "The same fleet, as a share of one core, once Metal redraws only changed rows."],
];

const SPEED: [value: string, label: string, text: string][] = [
  ["9.2 s", "750 MB emoji flood", "Matches or beats Ghostty on the same stress test, in the same session."],
  ["1.32–1.44×", "faster than Ghostty", "On the color-emoji stress test, headless, against a pinned Ghostty on an M4 Mac mini."],
  ["3", "frames in flight", "Triple-buffered, so the CPU fills the next frame while the GPU draws this one."],
];

export const renderFast = (ctx: Ctx) =>
  chapterOpen(fast) +
  section({
    id: "metal",
    eyebrow: "The Metal renderer",
    title: "Every glyph, *one draw call*.",
    kicker:
      "The AppKit main thread only forwards input, resizes and IME to each window’s render thread. That thread owns the Metal device, the frame slots and the glyph atlases. Switch it on with `front_end = \"Metal\"`.",
    more: ["GUI render state", "deep-dive-gui-render-state"],
    body: `<figure class="fig shotfig reveal"><div class="win"><div class="win-bar" aria-hidden="true"><i></i><i></i><i></i><span>FrankenTerm</span></div><div class="win-body">${picture(ctx, {
      name: "mac-render",
      widths: [1200, 2000],
      ratio: 2664 / 1524,
      sizes: "(min-width: 1400px) 1300px, 94vw",
      alt: "A FrankenTerm.app window: on the left, the Metal glyph atlas source in Rust with syntax colors; on the right, a test card of truecolor gradients, the 256-color palette, bold, italic, underline, curly and strike styles, box drawing, Powerline segments, emoji, Japanese, Chinese and Korean text, and combining marks.",
    })}</div></div><figcaption class="fig-foot">FrankenTerm.app on an Apple-silicon Mac, drawn by the Metal renderer: the glyph atlas source beside a test card of truecolor, 256 colors, text styles, box drawing, Powerline, emoji and CJK.</figcaption></figure>
<ol class="pipe reveal" aria-label="From the PTY to the screen">${STAGES.map(
      ([name, text, hot], i) =>
        `<li${hot ? ' class="hot"' : ""}><span class="num">${String(i + 1).padStart(2, "0")}</span><h4>${escape(name)}</h4><p>${escape(text)}</p></li>`,
    ).join("")}</ol>`,
    ref: ctx.ref,
  }) +
  section({
    id: "speed",
    eyebrow: "The numbers",
    title: "Fast, *by the numbers*.",
    kicker:
      "Each figure comes from a recorded run on Apple silicon: before-and-after numbers for idle cost, memory and redraws, and head-to-head runs against Ghostty on the stress tests.",
    more: ["Performance benchmarks", "performance-benchmarks"],
    body: `<ul class="deltas">${NUMBERS.map(
      ([before, after, label, text]) =>
        `<li class="reveal"><p class="dl-pair"><s>${escape(before)}</s><i aria-hidden="true"></i><b>${escape(after)}</b></p><strong>${escape(label)}</strong><span>${escape(text)}</span></li>`,
    ).join("")}</ul><ul class="speeds">${SPEED.map(
      ([v, label, text]) => `<li class="reveal"><b>${escape(v)}</b><strong>${escape(label)}</strong><span>${escape(text)}</span></li>`,
    ).join("")}</ul>`,
    ref: ctx.ref,
  }) +
  chapterClose;
