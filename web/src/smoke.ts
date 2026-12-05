/**
 * Drives a running site in Chrome: every figure mounts, the controls change what they should, search and the palette
 * work, nothing overflows on a phone, and every share card is an image of the size it claims.
 *
 *   bun run smoke                                  # the local preview (wrangler dev)
 *   bun run smoke https://frankenterm.com          # a deployment
 */
import assert from "node:assert/strict";
import { chromium, type Page } from "playwright-core";

const base = new URL(process.argv[2] ?? "http://localhost:8787").origin;
const browser = await chromium.launch({ channel: "chrome", headless: true });
const errors: string[] = [];
const watch = (page: Page) => {
  page.on("pageerror", (e) => errors.push(`${page.url()}: ${e.message}`));
  page.on("response", (r) => {
    if (r.status() >= 400 && !r.url().endsWith("/no-such-page/")) errors.push(`${r.status()} ${r.url()}`);
  });
  return page;
};
const overflow = (page: Page) => page.evaluate(() => document.documentElement.scrollWidth - innerWidth);
const centre = (page: Page, id: string) =>
  page.evaluate((x) => document.getElementById(x)!.scrollIntoView({ block: "center", behavior: "instant" }), id);

try {
  const page = watch(
    await browser.newPage({
      baseURL: base,
      viewport: { width: 1440, height: 900 },
      permissions: ["clipboard-read", "clipboard-write"],
    }),
  );

  /* The hero: the real app screenshot, loaded, with the three detections over it. */
  await page.goto("/");
  assert.equal(await page.locator(".hero-shot .chip").count(), 3, "The hero lost its detection chips");
  assert(
    await page.locator(".hero-shot img").evaluate((i: HTMLImageElement) => i.decode().then(() => i.naturalWidth > 0)),
    "The hero screenshot did not load",
  );

  /* Every screenshot on the page exists and decodes. */
  const broken = await page.locator("main img").evaluateAll((all) =>
    Promise.all(
      (all as HTMLImageElement[]).map((i) => {
        i.loading = "eager";
        return i.decode().then(
          () => "",
          () => i.currentSrc || i.src,
        );
      }),
    ).then((r) => r.filter(Boolean)),
  );
  assert.deepEqual(broken, [], "Screenshots that do not load");

  /* Every figure mounts when it comes on screen, without an error. */
  const ids = await page.locator("[data-fig]").evaluateAll((all) => all.map((e) => e.id));
  assert.equal(ids.length, 11);
  for (const id of ids) {
    await centre(page, id);
    await page.locator(`#${id}[data-ready]`).waitFor({ timeout: 20_000 }).catch(() => {
      throw Error(`${id} did not mount`);
    });
  }

  /* A few controls do what their labels say. */
  await centre(page, "fig-stories");
  await page.locator('#fig-stories [data-step="1"]').click();
  assert.equal(await page.locator("#fig-stories [data-count]").innerText(), "2 of 6");

  await centre(page, "fig-tester");
  await page.locator("#fig-tester textarea").fill("Conversation compacted 45,678 tokens to 12,345");
  await page.locator("#fig-tester", { hasText: "claude_code.compaction" }).waitFor();

  await centre(page, "fig-rules");
  await page.locator("#fig-rules").getByRole("button", { name: /^Codex/ }).click();
  await page.locator("#fig-rules .rl-count", { hasText: /^Showing \d+ of 42 rules/ }).waitFor();

  await centre(page, "fig-robot");
  await page.locator("#fig-robot").getByRole("button", { name: "TOON", exact: true }).click();
  await page.locator("#fig-robot", { hasText: "--format toon" }).first().waitFor();

  await centre(page, "fig-gate");
  await page.locator("#fig-gate").getByRole("button", { name: "rm -rf /", exact: true }).click();
  assert.equal(await page.locator("#fig-gate [data-label]").innerText(), "Denied");

  assert.equal(new URL(page.url()).pathname, "/");

  // Only the site's chrome is fixed to the window, and every input has a name.
  const fixed = await page.evaluate(() =>
    [...document.querySelectorAll("main *")].filter((e) => getComputedStyle(e).position === "fixed").map((e) => e.className),
  );
  assert.deepEqual(fixed, []);
  const unnamed = await page.evaluate(
    () =>
      [...document.querySelectorAll("input, textarea, select")].filter(
        (e) => !e.getAttribute("aria-label") && !(e as HTMLInputElement).labels?.length,
      ).length,
  );
  assert.equal(unnamed, 0, "Unnamed controls");

  /* The palette, from the keyboard. */
  await page.evaluate(() => (document.activeElement as HTMLElement | null)?.blur());
  await page.keyboard.press("/");
  const palette = page.locator("dialog.palette[open]");
  await palette.waitFor();
  await page.keyboard.type("compaction");
  await palette.locator('[role="option"]').first().waitFor({ timeout: 20_000 });
  await page.keyboard.press("Escape");
  await palette.waitFor({ state: "hidden" });

  /* The library and the search page. */
  await page.goto("/docs/");
  assert((await page.locator('a[href^="/docs/"]').count()) >= 82);
  await page.goto("/search/?q=wait-for");
  const hit = page.locator("#results a").first();
  await hit.waitFor({ timeout: 20_000 });
  // Excerpts, with the query marked, can arrive after the first link when the index comes over a network.
  await page.locator("#results mark").first().waitFor({ timeout: 20_000 });
  await hit.click();
  await page.waitForURL((u) => /^\/docs\/.+/.test(u.pathname));
  const hash = decodeURIComponent(new URL(page.url()).hash.slice(1));
  if (hash) assert(await page.evaluate((id) => !!document.getElementById(id), hash), `No #${hash}`);
  await page.goto('/search/?q="jzqxvfjzqxvf"');
  await page.getByRole("status").filter({ hasText: /no (matching|sections|pages)/i }).waitFor({ timeout: 20_000 });
  const missing = await page.goto("/no-such-page/");
  assert.equal(missing!.status(), 404);

  /* A code block's copy button sits on top of its block (a click on a covered button fails here) and copies it. */
  await page.goto("/docs/robot-mode/");
  const block = page.locator(".code").first();
  await block.locator(".copy").click();
  await block.locator(".copy", { hasText: "Copied" }).waitFor();
  const copied = await page.evaluate(() => navigator.clipboard.readText());
  assert.equal(copied, await block.locator("code").textContent());

  /* Headings step down one level at a time. */
  for (const path of ["/", "/docs/", "/docs/robot-mode/", "/docs/policy-engine/"]) {
    await page.goto(path);
    const skip = await page.evaluate(() => {
      let last = 0;
      for (const h of document.querySelectorAll("main h1, main h2, main h3, main h4, main h5, main h6")) {
        const n = Number(h.tagName[1]);
        if (last && n > last + 1) return `h${last} to h${n}: ${h.textContent}`;
        last = n;
      }
      return "";
    });
    assert.equal(skip, "", `${path} skips a heading level, ${skip}`);
  }

  /* Share cards. */
  for (const path of ["/", "/docs/", "/search/", "/docs/tldr/", "/docs/robot-mode/", "/docs/limitations/"]) {
    await page.goto(path);
    const meta = await page.evaluate(() =>
      Object.fromEntries(
        [...document.querySelectorAll<HTMLMetaElement>('meta[property^="og:"],meta[name^="twitter:"]')].map((m) => [
          m.getAttribute("property") ?? m.name,
          m.content,
        ]),
      ),
    );
    for (const key of ["og:title", "og:description", "og:image:alt", "twitter:title", "twitter:image:alt"])
      assert(meta[key], `${path} has no ${key}`);
    for (const [key, height] of [["og:image", 630], ["twitter:image", path === "/" ? 600 : 630]] as const) {
      const at = new URL(meta[key]!);
      assert(at.searchParams.get("v"), `${path} ${key} has no content hash`);
      const image = await page.evaluate(async (src) => {
        const r = await fetch(src);
        const blob = await r.blob();
        const bitmap = await createImageBitmap(blob);
        return { type: r.headers.get("content-type"), bytes: blob.size, w: bitmap.width, h: bitmap.height };
      }, at.pathname + at.search);
      assert.equal(image.type, "image/jpeg");
      assert(image.bytes > 20_000, `${path} ${key} is ${image.bytes} bytes`);
      assert.deepEqual([image.w, image.h], [1200, height], `${path} ${key}`);
    }
  }

  /* Phones: no sideways scrolling anywhere, the menu opens, and a docs page has its dock. */
  const phone = watch(
    await browser.newPage({ baseURL: base, viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true }),
  );
  for (const path of ["/", "/docs/", "/docs/robot-mode/", "/docs/configuration/", "/search/"]) {
    await phone.goto(path);
    await phone.evaluate(() => document.fonts.ready);
    const end = await phone.evaluate(() => document.documentElement.scrollHeight);
    for (let y = 0; y < Math.min(end, 60_000); y += 2000) {
      await phone.evaluate((to) => scrollTo({ top: to, behavior: "instant" }), y);
      await phone.waitForTimeout(60);
    }
    assert((await overflow(phone)) <= 0, `${path} scrolls sideways by ${await overflow(phone)} px`);
    const reader = /^\/docs\/.+/.test(path);
    assert.equal(await phone.locator(".dock").isVisible(), reader, `${path} dock`);
    await phone.evaluate(() => scrollTo({ top: 0, behavior: "instant" }));
    await phone.locator(".menu summary").click();
    assert(await phone.locator(".menu nav").isVisible());
  }

  /* Without JavaScript the text is all there. */
  const plain = await browser.newContext({ javaScriptEnabled: false, baseURL: base });
  const text = await plain.newPage();
  await text.goto("/");
  assert((await text.locator("main").innerText()).length > 20_000);
  assert(await text.locator(".hero-shot img").isVisible());
  await text.goto("/docs/robot-mode/");
  assert((await text.locator("main").innerText()).length > 4000);
  await plain.close();

  assert.deepEqual(errors, []);
  console.log(`Verified ${ids.length} figures, the palette, search, share cards, headings and phone layout at ${base}`);
} finally {
  await browser.close();
}
