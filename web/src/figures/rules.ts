/** The rule catalogue: filters by agent and severity, and sends a rule's corpus sample to the tester. */
import { $, $$, seg } from "./lib";

export default function mount(root: HTMLElement) {
  const rows = $$(root, ".rl-row");
  const count = $(root, ".rl-count");
  const sevs = $$<HTMLButtonElement>(root, ".rl-sv");
  const more = $<HTMLButtonElement>(root, "[data-more]");
  const region = $(root, ".rl-scroll");
  // On a phone, where the list does not scroll inside itself, it opens with the first six matching rules.
  const FIRST = 6;
  let open = false;
  let agent = "all";
  const on = new Set(sevs.map((b) => b.dataset.sev!));
  const apply = () => {
    let n = 0;
    for (const r of rows) {
      const show = (agent === "all" || r.dataset.agent === agent) && on.has(r.dataset.sev!);
      r.hidden = !show;
      r.classList.toggle("later", show && !open && n >= FIRST);
      if (show) n++;
    }
    more.parentElement!.hidden = open || n <= FIRST;
    more.textContent = `Show the other ${n - FIRST} ${n - FIRST === 1 ? "rule" : "rules"}`;
    count.textContent = n === rows.length ? `Showing all ${n} rules.` : n ? `Showing ${n} of ${rows.length} rules.` : "No rule matches these filters.";
  };
  more.addEventListener("click", () => {
    open = true;
    apply();
    region.focus({ preventScroll: true });
  });
  seg(root, "agent", (v) => {
    agent = v;
    apply();
  });
  for (const b of sevs) {
    b.addEventListener("click", () => {
      const s = b.dataset.sev!;
      if (on.has(s)) on.delete(s);
      else on.add(s);
      b.setAttribute("aria-pressed", String(on.has(s)));
      apply();
    });
  }
  root.addEventListener("click", (e) => {
    const button = (e.target as Element).closest<HTMLButtonElement>(".rl-try");
    if (!button) return;
    const fixture = button.dataset.fixture!;
    const tester = document.getElementById("fig-tester");
    // The tester reads this when it starts, in case its data has not arrived yet.
    if (!tester?.hasAttribute("data-loaded")) document.documentElement.dataset.ftTry = fixture;
    document.dispatchEvent(new CustomEvent("ft:try", { detail: { fixture } }));
    if (!tester?.hasAttribute("data-loaded")) tester?.scrollIntoView({ block: "start" });
  });
}
