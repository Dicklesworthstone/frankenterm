/**
 * Draws the share cards: a headline beside a real FrankenTerm.app screenshot in its window, with the detections ft
 * made on it and the iPhone app in front. Docs cards show the Metal renderer's test card instead. Chrome renders each
 * card from HTML, with the site's own fonts and the screenshots in media/shots/, and saves it as a JPEG.
 *
 *   bun run build && bun run stills          # cards that are missing
 *   bun run stills --all                     # every card
 */
import { existsSync, mkdirSync, statSync } from "node:fs";
import { join, resolve } from "node:path";
import { chromium } from "playwright-core";
import { escape, mark } from "./layout";
import { groups, groupSlug } from "./readme";

const root = resolve(import.meta.dir, "..");
const out = join(root, "out");
const dir = join(root, "media/share");
mkdirSync(dir, { recursive: true });
const all = process.argv.includes("--all");

const server = Bun.serve({
  port: 0,
  hostname: "127.0.0.1",
  fetch(req) {
    const path = join(out, decodeURIComponent(new URL(req.url).pathname));
    return statSync(path, { throwIfNoEntry: false })?.isFile() ? new Response(Bun.file(path)) : new Response("Not found", { status: 404 });
  },
});
const base = `http://127.0.0.1:${server.port}`;
const browser = await chromium.launch({ channel: "chrome" });

/** What ft caught in the agents screenshot, placed as on the home page's hero (percent of the picture). */
const CHIPS: [left: number, top: number, colour: string, rule: string, sev: string][] = [
  [50.5, 40.6, "#fb7185", "codex.usage.reached", "critical"],
  [13, 55, "#fbbf24", "claude_code.approval_needed", "warning"],
  [22.5, 85.8, "#fb7185", "gemini.usage.reached", "critical"],
];

type Look = "agents" | "render";
const shot = (look: Look) =>
  `<div class="win"><p class="bar"><i></i><i></i><i></i><span>FrankenTerm</span></p><div class="body"><img src="/media/shots/mac-${look}-1200.webp" alt="">${
    look === "agents"
      ? CHIPS.map(
          ([x, y, c, rule, sev]) => `<p class="chip" style="left:${x}%;top:${y}%;--c:${c}"><i></i>${escape(rule)}<em>${sev}</em></p>`,
        ).join("")
      : ""
  }</div></div>${look === "agents" ? `<div class="phone"><img src="/media/shots/ios-terminal-600.webp" alt=""></div>` : ""}`;

const css = `
@font-face{font-family:Inter;src:url(/fonts/inter-latin.woff2) format("woff2");font-weight:100 900}
@font-face{font-family:Prag;src:url(/fonts/pragmasevka-regular.woff2) format("woff2")}
*{box-sizing:border-box;margin:0}
html,body{width:1200px;height:var(--h);background:#030705;color:#e9f2ec;font-family:Inter;overflow:hidden}
.card{position:relative;height:100%;overflow:hidden}
.card::before{content:"";position:absolute;inset:0;background-image:linear-gradient(rgb(134 239 172/.055) 1px,transparent 1px),linear-gradient(90deg,rgb(134 239 172/.055) 1px,transparent 1px);background-size:56px 56px;mask-image:radial-gradient(75% 90% at 20% 15%,#000,transparent 80%)}
.orb{position:absolute;border-radius:50%;filter:blur(110px)}
.copy{position:absolute;left:62px;top:0;bottom:0;width:470px;display:flex;flex-direction:column;justify-content:center;z-index:3}
.brand{display:flex;align-items:center;gap:12px;font-weight:800;font-size:25px;letter-spacing:-.02em}
.mark{width:42px;height:36px}.mark .frame,.mark .seam{fill:none;stroke:#4ade80;stroke-width:2.6}.mark .stitch{stroke:#4ade80;stroke-width:2.2;stroke-linecap:round}.mark .prompt{fill:none;stroke:#4ade80;stroke-width:2.6;stroke-linecap:round;stroke-linejoin:round}.mark .cursor{fill:#4ade80}
h1{margin-top:30px;font-size:68px;line-height:.98;letter-spacing:-.052em;font-weight:800;color:#fff}
h1 em{white-space:nowrap;font-style:normal;background:linear-gradient(96deg,#d7f86a,#86efac 35%,#4ade80 60%,#2dd4bf);-webkit-background-clip:text;color:transparent}
.sub{margin-top:22px;font-size:22px;line-height:1.42;color:#c3d1c9}
.tags{display:flex;gap:9px;margin-top:26px}
.tags span{padding:7px 12px;border:1px solid rgb(74 222 128/.3);border-radius:99px;background:rgb(74 222 128/.08);font:500 14px Prag;color:#bbf7d0}
.url{margin-top:24px;font:500 16px Prag;letter-spacing:.06em;color:#86efac}
.win{position:absolute;left:548px;top:var(--wt);width:790px;border:1px solid rgb(160 190 255/.2);border-radius:14px 0 0 14px;background:#0b131c;overflow:hidden;box-shadow:0 40px 90px -20px #000,0 0 80px -10px rgb(56 140 255/.3);z-index:1}
.bar{position:relative;display:flex;gap:7px;align-items:center;height:28px;padding:0 12px;background:linear-gradient(#1c2430,#131a24);border-bottom:1px solid #000}
.bar i{width:11px;height:11px;border-radius:50%;background:#ff5f57}.bar i:nth-child(2){background:#febc2e}.bar i:nth-child(3){background:#28c840}
.bar span{position:absolute;inset:0;display:grid;place-items:center;font:600 12px Inter;color:rgb(205 215 230/.7)}
.body{position:relative}.body img{display:block;width:100%}
.chip{position:absolute;display:flex;align-items:center;gap:8px;padding:6px 7px 6px 11px;border:1px solid rgb(255 255 255/.18);border-radius:99px;background:rgb(6 10 14/.88);box-shadow:0 12px 28px -10px #000;font:500 13.5px Prag;color:#fff;white-space:nowrap}
.chip i{width:8px;height:8px;border-radius:50%;background:var(--c);box-shadow:0 0 12px var(--c)}
.chip em{padding:4px 8px;border:1px solid color-mix(in srgb,var(--c) 55%,transparent);border-radius:99px;background:color-mix(in srgb,var(--c) 14%,transparent);font-style:normal;font-size:11px;letter-spacing:.08em;text-transform:uppercase;color:var(--c)}
.phone{position:absolute;left:1036px;top:calc(var(--wt) + 302px);width:158px;padding:5px;border:1px solid rgb(255 255 255/.18);border-radius:30px;background:linear-gradient(160deg,#2a2f36,#0d1013 40%,#1a1e23);box-shadow:-20px 30px 60px -10px #000;z-index:2}
.phone img{display:block;width:100%;border-radius:25px}
.rule{position:absolute;left:0;right:0;bottom:0;height:4px;background:linear-gradient(90deg,transparent,#4ade80 20%,#2dd4bf 45%,#6cc8f7 65%,#f472b6 85%,transparent);z-index:4}`;

const card = (headline: string, sub: string, look: Look, tags: string[], h: number) =>
  `<!doctype html><html><head><meta charset="utf-8"><style>:root{--h:${h}px;--wt:${look === "agents" ? 92 : 110}px}${css}</style></head><body><div class="card"><span class="orb" style="left:-220px;top:-260px;width:720px;height:720px;background:#1f8a4c;opacity:.3"></span><span class="orb" style="right:-240px;top:40px;width:640px;height:560px;background:#1d4ed8;opacity:.22"></span><div class="copy"><p class="brand">${mark}FrankenTerm</p><h1>${escape(headline).replace(/\*(.+?)\*/g, "<em>$1</em>")}</h1><p class="sub">${escape(sub)}</p>${
    tags.length ? `<p class="tags">${tags.map((t) => `<span>${escape(t)}</span>`).join("")}</p>` : ""
  }<p class="url">frankenterm.com</p></div>${shot(look)}<span class="rule"></span></div></body></html>`;

const HOME_SUB = "Knows the moment Claude Code, Codex or Gemini stops for a usage limit or an approval, and lets your scripts answer.";
const HOME_TAGS = ["Mac", "iPhone", "Metal", "MCP"];

/** Every card is 1200 by 630, except the home page's Twitter card, which is 2:1. */
const cards: [id: string, headline: string, sub: string, look: Look, tags: string[], h?: number][] = [
  ["home", "Stop babysitting *your agents*.", HOME_SUB, "agents", HOME_TAGS],
  ["home-wide", "Stop babysitting *your agents*.", HOME_SUB, "agents", HOME_TAGS, 600],
  ["library", "The *documentation*.", "Commands, Robot Mode, configuration and every deep dive, as pages you can search.", "agents", []],
  ["search", "Search *the docs*.", "Every command, flag and deep dive in the FrankenTerm documentation.", "agents", []],
  ...groups.map((g): [string, string, string, Look, string[]] => [
    `docs-${groupSlug(g)}`,
    `${g.replace(/^(\S+)/, "*$1*")}.`,
    "From the FrankenTerm docs: the terminal that runs your fleet of AI coding agents.",
    "render",
    [],
  ]),
];

const page = await browser.newPage({ viewport: { width: 1200, height: 630 }, deviceScaleFactor: 1 });
for (const [id, headline, sub, look, tags, h = 630] of cards) {
  const path = join(dir, `${id}.jpg`);
  if (!all && existsSync(path)) continue;
  await page.goto(`${base}/404.html`);
  await page.setViewportSize({ width: 1200, height: h });
  await page.setContent(card(headline, sub, look, tags, h), { waitUntil: "load" });
  await page.evaluate(async () => {
    await document.fonts.ready;
    await Promise.all([...document.images].map((i) => i.decode()));
  });
  await page.screenshot({ path, type: "jpeg", quality: 88 });
  console.log("card", id, `${(statSync(path).size / 1024).toFixed(0)} KB`);
}
await browser.close();
server.stop();
