/** The scenarios: one at a time, chosen from the rail, or stepped with the arrows and the arrow keys. */
import { $, $$ } from "./lib";

export default function mount(root: HTMLElement) {
  const links = $$<HTMLAnchorElement>(root, "[data-story]");
  const stories = $$(root, ".story");
  const nav = $(root, ".story-nav");
  const count = $(nav, "[data-count]");
  let now = 0;
  const show = (i: number, focus = false) => {
    now = (i + stories.length) % stories.length;
    stories.forEach((s, j) => {
      s.classList.toggle("on", j === now);
      s.toggleAttribute("inert", j !== now);
    });
    links.forEach((a, j) => (j === now ? a.setAttribute("aria-current", "true") : a.removeAttribute("aria-current")));
    count.textContent = `${now + 1} of ${stories.length}`;
    const link = links[now]!;
    const list = link.closest("ol")!;
    // Keep the chosen story's tab in view on phones, where the rail scrolls sideways.
    const l = link.getBoundingClientRect();
    const b = list.getBoundingClientRect();
    if (l.left < b.left || l.right > b.right) {
      list.scrollBy({ left: l.left - b.left - 16, behavior: matchMedia("(prefers-reduced-motion: reduce)").matches ? "auto" : "smooth" });
    }
    if (focus) link.focus();
  };
  nav.hidden = false;
  for (const [i, a] of links.entries()) {
    a.addEventListener("click", (e) => {
      e.preventDefault();
      show(i);
    });
    a.addEventListener("keydown", (e) => {
      if (e.key !== "ArrowDown" && e.key !== "ArrowUp" && e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
      e.preventDefault();
      show(now + (e.key === "ArrowDown" || e.key === "ArrowRight" ? 1 : -1), true);
    });
  }
  for (const b of $$<HTMLButtonElement>(nav, "[data-step]")) b.addEventListener("click", () => show(now + Number(b.dataset.step)));
  show(0);
}
