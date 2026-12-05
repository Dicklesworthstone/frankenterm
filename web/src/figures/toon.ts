/** The TOON lab: the JSON box, encoded by the real toon_rust encoder as WebAssembly on every edit. */
import { loadEngine } from "./wasm-engine";

const time = (us: number) => (us < 1000 ? `${Math.max(1, Math.round(us))} µs` : `${(us / 1000).toFixed(1)} ms`);

export default async function mount(root: HTMLElement) {
  const input = root.querySelector<HTMLTextAreaElement>("textarea")!;
  const out = root.querySelector<HTMLElement>("[data-toon]")!;
  const badge = root.querySelector<HTMLElement>("[data-real]")!;
  const read = (k: string) => root.querySelector<HTMLElement>(`[data-t="${k}"]`)!;
  const engine = await loadEngine(root.dataset.engine!);
  let generation = 0;
  const run = async () => {
    const mine = ++generation;
    const text = input.value;
    try {
      JSON.parse(text);
    } catch {
      root.classList.add("tl-bad");
      read("save").textContent = "Not JSON yet";
      return;
    }
    const r = await engine.toon(text).catch((error) => {
      // JSON the browser accepts but serde refuses, such as a lone surrogate escape or very deep nesting.
      console.error("The TOON encoder refused this JSON", error);
      return null;
    });
    if (mine !== generation) return;
    if (!r) {
      root.classList.add("tl-bad");
      read("save").textContent = "Can’t encode";
      return;
    }
    root.classList.remove("tl-bad");
    out.textContent = r.toon;
    read("json").textContent = r.json_tokens.toLocaleString("en-US");
    read("toon").textContent = r.toon_tokens.toLocaleString("en-US");
    read("save").textContent = `${r.savings_pct}%`;
    // The browser's clock steps in 100 µs on this page, so a faster encode reads as zero.
    read("time").textContent = r.elapsed_us >= 100 ? time(r.elapsed_us) : "under 0.1 ms";
    badge.dataset.on = "";
  };
  let queued = 0;
  input.addEventListener("input", () => {
    clearTimeout(queued);
    queued = window.setTimeout(() => void run(), 120);
  });
  await run();
}
