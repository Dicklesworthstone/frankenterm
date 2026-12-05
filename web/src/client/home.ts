/** The home page's behaviour: entrances, the chapter marker, the install line, and figures that load as they near. */

const figures: Record<string, () => Promise<{ default: (root: HTMLElement) => void | Promise<void> }>> = {
  stories: () => import("../figures/stories"),
  delta: () => import("../figures/delta"),
  tester: () => import("../figures/tester"),
  rules: () => import("../figures/rules"),
  search: () => import("../figures/search"),
  redact: () => import("../figures/redact"),
  robot: () => import("../figures/robot"),
  gate: () => import("../figures/gate"),
  tx: () => import("../figures/tx"),
  toon: () => import("../figures/toon"),
  live: () => import("../figures/live"),
};

async function mount(el: HTMLElement) {
  const load = figures[el.dataset.fig!];
  if (!load) return;
  // A press on one of the figure's buttons before its script has started is kept, and replayed once it has.
  let early: HTMLElement | null = null;
  const keep = (e: Event) => {
    early = (e.target as Element).closest<HTMLElement>("button") ?? early;
  };
  el.addEventListener("click", keep, true);
  try {
    await (await load()).default(el);
    el.dataset.ready = "";
    el.removeEventListener("click", keep, true);
    (early as HTMLElement | null)?.click();
  } catch (error) {
    el.removeEventListener("click", keep, true);
    console.error(`Figure ${el.dataset.fig} did not start`, error);
    const note = document.createElement("p");
    note.className = "noscript";
    note.textContent = "This didn’t load. Reloading the page usually brings it back.";
    el.append(note);
  }
}

const near = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      near.unobserve(e.target);
      void mount(e.target as HTMLElement);
    }
  },
  { rootMargin: "900px 0px" },
);
for (const el of document.querySelectorAll<HTMLElement>("[data-fig]")) near.observe(el);

// On a phone the MCP tool groups after the first start closed, so the list is a page long and not four.
if (matchMedia("(max-width: 699px)").matches)
  for (const d of document.querySelectorAll<HTMLDetailsElement>(".mcp-area:not(:first-child)")) d.open = false;

const shown = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      shown.unobserve(e.target);
      e.target.classList.add("seen");
    }
  },
  { rootMargin: "0px 0px -6% 0px", threshold: 0.02 },
);
for (const el of document.querySelectorAll(".reveal, .fig")) shown.observe(el);

// Headline numbers count up from zero the first time they come into view. The text is already the final value, so a
// reader without scripts, or with reduced motion, sees the same figure. Each number is a block, so its box keeps its
// size while the digits change.
const counters = new IntersectionObserver(
  (entries) => {
    for (const e of entries) {
      if (!e.isIntersecting) continue;
      counters.unobserve(e.target);
      countUp(e.target as HTMLElement);
    }
  },
  { threshold: 0.6 },
);
function countUp(el: HTMLElement) {
  const final = el.textContent ?? "";
  const m = /^(\D*)([\d,]*\.?\d+)(.*)$/.exec(final);
  if (!m) return;
  const [, pre, digits, post] = m as unknown as [string, string, string, string];
  const target = Number(digits.replace(/,/g, ""));
  const places = digits.includes(".") ? digits.split(".")[1]!.length : 0;
  const commas = digits.includes(",");
  const start = performance.now();
  const ms = 1100;
  const step = (now: number) => {
    const t = Math.min(1, (now - start) / ms);
    const v = target * (1 - (1 - t) ** 3);
    const s = v.toLocaleString("en-US", { minimumFractionDigits: places, maximumFractionDigits: places, useGrouping: commas });
    el.textContent = t < 1 ? `${pre}${s}${post}` : final;
    if (t < 1) requestAnimationFrame(step);
  };
  requestAnimationFrame(step);
}
if (matchMedia("(prefers-reduced-motion: no-preference)").matches)
  for (const el of document.querySelectorAll<HTMLElement>(".numbers b, .opener-stats b, .stats b, .sv-runs b, .store-stats b"))
    counters.observe(el);

// Marks the chapter being read, in the header.
const spies = [...document.querySelectorAll<HTMLElement>("[data-spy]")];
const chapters = [...document.querySelectorAll<HTMLElement>("[data-chapter]")];
let current = "";
let queued = 0;
const spy = () => {
  queued = 0;
  const line = innerHeight * 0.42;
  const hit = chapters.find((c) => {
    const box = c.getBoundingClientRect();
    return box.top <= line && box.bottom > line;
  });
  const id = hit?.dataset.chapter ?? "";
  if (id === current) return;
  current = id;
  for (const a of spies) {
    if (a.dataset.spy === id) a.setAttribute("aria-current", "true");
    else a.removeAttribute("aria-current");
  }
};
addEventListener("scroll", () => (queued ||= requestAnimationFrame(spy)), { passive: true });
spy();

// The install line: one press copies the command.
for (const line of document.querySelectorAll<HTMLElement>("[data-copy]")) {
  const button = line.querySelector<HTMLButtonElement>("[data-copy-button]");
  const text = line.querySelector("code")?.textContent ?? "";
  if (!button || !navigator.clipboard) continue;
  button.hidden = false;
  const label = button.querySelector("span")!;
  let reset = 0;
  button.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(text);
      label.textContent = "Copied";
    } catch {
      label.textContent = "Copy failed";
    }
    clearTimeout(reset);
    reset = window.setTimeout(() => (label.textContent = "Copy"), 1600);
  });
}
