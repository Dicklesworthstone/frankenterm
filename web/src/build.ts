import { cpSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { siteData } from "./data";
import { readme, repoRoot, version } from "./facts";
import { home, homeNav } from "./home";
import { origin, shell, type Shell } from "./layout";
import { entries, groupSlug, ref } from "./readme";
import { library, missing, reader, readerDock, search } from "./reader";

const root = resolve(import.meta.dir, "..");
// OUT lets several builds run side by side without deleting each other.
const out = process.env.OUT ? resolve(process.env.OUT) : join(root, "out");
// Pagefind leaves content-addressed shards from previous runs in its output directory.
rmSync(out, { recursive: true, force: true });

function emit(path: string, data: string | Uint8Array) {
  const dest = join(out, path);
  mkdirSync(dirname(dest), { recursive: true });
  writeFileSync(dest, data);
}
const hash = (data: string | Uint8Array) => Bun.hash(data).toString(16).padStart(16, "0").slice(0, 10);

/* ---------- Fonts ---------- */
// Everything under /fonts/ is cached for a year (see _headers), so the stylesheet and the preloads name each font
// with its hash: a changed font gets a new address.
const FONTS: Record<string, string> = {
  "inter-latin.woff2": "node_modules/@fontsource-variable/inter/files/inter-latin-opsz-normal.woff2",
  "inter-greek.woff2": "node_modules/@fontsource-variable/inter/files/inter-greek-opsz-normal.woff2",
  "mono-latin.woff2": "node_modules/@fontsource-variable/jetbrains-mono/files/jetbrains-mono-latin-wght-normal.woff2",
  "mono-greek.woff2": "node_modules/@fontsource-variable/jetbrains-mono/files/jetbrains-mono-greek-wght-normal.woff2",
  "pragmasevka-regular.woff2": "static/fonts/pragmasevka-regular.woff2",
  "pragmasevka-bold.woff2": "static/fonts/pragmasevka-bold.woff2",
};

const versions = new Map<string, string>();
function bytes(file: string): string | Uint8Array {
  if (file === "/home.css") return homeCss;
  if (file === "/site.css") return siteCss;
  const font = file.startsWith("/fonts/") ? FONTS[file.slice("/fonts/".length)] : undefined;
  return readFileSync(join(root, font ?? join("static", file)));
}
/** A static file's address, with its content hash so that a deploy never mixes two versions. */
function asset(file: string) {
  if (!versions.has(file)) versions.set(file, `${file}?v=${hash(bytes(file))}`);
  return versions.get(file)!;
}

/* ---------- Styles ---------- */
const siteCss = readFileSync(join(root, "static/site.css"), "utf8").replace(
  /url\(\/fonts\/([\w.-]+)\)/g,
  (_, font: string) => `url(${asset(`/fonts/${font}`)})`,
);
// home.css is the page's own rules followed by each figure's, kept beside the figure in static/fig/.
const figCss = readdirSync(join(root, "static/fig"))
  .filter((f) => f.endsWith(".css"))
  .sort()
  .map((f) => `/* ---------- ${f} ---------- */\n${readFileSync(join(root, "static/fig", f), "utf8")}`)
  .join("\n");
const homeCss = `${readFileSync(join(root, "static/home.css"), "utf8")}\n${figCss}`;

/* ---------- Data the figures fetch ---------- */
const data = siteData();
const dataUrls: Record<string, string> = {};
for (const [name, value] of Object.entries(data)) {
  const body = JSON.stringify(value);
  const path = `/data/${name}-${hash(body)}.json`;
  emit(path, body);
  dataUrls[name] = path;
}

/* ---------- Scripts ---------- */
const bundle = await Bun.build({
  entrypoints: [join(root, "src/client/home.ts")],
  target: "browser",
  format: "esm",
  splitting: true,
  minify: true,
  naming: { entry: "[name]-[hash].[ext]", chunk: "[name]-[hash].[ext]" },
});
if (!bundle.success) throw new AggregateError(bundle.logs, "The figures did not bundle");
let client = "";
for (const file of bundle.outputs) {
  const path = `/assets/${file.path.replace(/^\.?\//, "")}`;
  if (file.kind === "entry-point") client = path;
  emit(path, new Uint8Array(await file.arrayBuffer()));
}

/* ---------- Pages ---------- */
/** A screenshot of the real app, exported into media/shots/, at an address that changes with its bytes. */
function shot(file: string) {
  const path = `/media/shots/${file}`;
  const disk = join(root, path);
  if (!existsSync(disk)) throw Error(`No screenshot ${path}: export it into web/media/shots first`);
  return `${path}?v=${hash(readFileSync(disk))}`;
}
/** A page's share card, drawn by `bun run stills`. A page without one yet shows the home card. */
function share(id: string, alt: string): Shell["share"] {
  const file = (name: string) => {
    const path = `/media/share/${name}.jpg`;
    const disk = join(root, path);
    return existsSync(disk) ? `${path}?v=${hash(readFileSync(disk))}` : undefined;
  };
  const home = {
    src: file("home")!,
    wide: file("home-wide"),
    alt: "A FrankenTerm.app window running Claude Code, Codex and Gemini, tagged where ft caught an approval prompt and two usage limits, with the iPhone app in front. Headline: Stop babysitting your agents.",
  };
  if (id === "home") return home;
  const src = file(id);
  return src ? { src, alt } : home;
}
const page = (o: Omit<Shell, "version">) => emit(`${o.path}index.html`, shell({ ...o, version: asset }));
// The class is set before the first paint, so that content waits for its entrance only where scripts run.
const js = `<script>document.documentElement.classList.add("js")</script>`;
const fontPreload = `<link rel="preload" href="${asset("/fonts/pragmasevka-regular.woff2")}" as="font" type="font/woff2" crossorigin>`;
page({
  path: "/",
  share: share("home", ""),
  title: "FrankenTerm · A terminal that watches your coding agents",
  body: home({ ref, data: dataUrls, shot, wasm: (file) => asset(`/wasm/${file}`) }),
  nav: homeNav,
  head: `${js}${fontPreload}<link rel="stylesheet" href="${asset("/home.css")}"><link rel="modulepreload" href="${client}"><script type="module" src="${client}" onerror="document.documentElement.classList.remove('js')"></script>`,
});
for (const entry of entries) {
  page({
    path: entry.url,
    share: share(`docs-${groupSlug(entry.group)}`, `${entry.group}, from the FrankenTerm documentation, beside a FrankenTerm.app window drawn by its Metal renderer.`),
    title: entry.title,
    description: entry.summary || undefined,
    body: reader(entry),
    dock: readerDock(entry),
    head: js,
    solid: true,
  });
}
page({
  path: "/docs/",
  share: share("library", "The FrankenTerm documentation, beside a FrankenTerm.app window running three coding agents."),
  title: "Documentation",
  description: `The FrankenTerm README as ${entries.length} pages: a ten-minute tour, every command, Robot Mode, configuration, architecture and the deep dives.`,
  body: library(),
  head: js,
  solid: true,
});
page({
  path: "/search/",
  share: share("search", "Search the FrankenTerm documentation."),
  title: "Search the docs",
  body: search,
  head: js,
  solid: true,
});
emit("404.html", shell({ path: "/404/", share: share("home", ""), title: "Page not found", body: missing, head: js, solid: true, version: asset }));

/* ---------- Files ---------- */
emit("readme.md", readme);
emit("home.css", homeCss);
emit("site.css", siteCss);
// What the search palette can jump to without reading the index: every page and every subsection heading.
const jumps = entries.flatMap((e) => [[e.group, e.title, e.url], ...e.sub.map((s) => [e.title, s.title, `${e.url}#${s.id}`])]);
emit("jump.json", JSON.stringify({ sections: jumps }));
cpSync(join(root, "static"), out, {
  recursive: true,
  // The stylesheets are written above, with hashed font addresses; figure styles are part of home.css.
  filter: (from) => !from.includes("/static/fig") && !from.endsWith("/static/home.css") && !from.endsWith("/static/site.css"),
});
if (existsSync(join(root, "media"))) cpSync(join(root, "media"), join(out, "media"), { recursive: true });
emit("apple-touch-icon.png", readFileSync(join(repoRoot, "assets/icon/terminal.png")));
for (const [name, from] of Object.entries(FONTS)) emit(`fonts/${name}`, readFileSync(join(root, from)));
for (const pkg of ["inter", "jetbrains-mono"]) {
  emit(`fonts/${pkg}-license.txt`, readFileSync(join(root, "node_modules/@fontsource-variable", pkg, "LICENSE")));
}
emit(
  "sitemap.xml",
  `<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${["/", "/docs/", "/search/", ...entries.map((e) => e.url)]
    .map((p) => `<url><loc>${origin}${p}</loc></url>`)
    .join("")}</urlset>`,
);
emit("robots.txt", `User-agent: *\nAllow: /\nSitemap: ${origin}/sitemap.xml\n`);
// Read by hosts that take a headers file. Everything under these paths has a hash in its name, or, for fonts,
// WebAssembly modules and screenshots, in every address the site uses for it.
emit(
  "_headers",
  "/assets/*\n  Cache-Control: public, max-age=31536000, immutable\n/data/*\n  Cache-Control: public, max-age=31536000, immutable\n/fonts/*\n  Cache-Control: public, max-age=31536000, immutable\n/wasm/*\n  Cache-Control: public, max-age=31536000, immutable\n/media/shots/*\n  Cache-Control: public, max-age=31536000, immutable\n",
);
console.log(`Built FrankenTerm ${version}: home, ${entries.length} docs pages, ${Object.keys(dataUrls).length} data files.`);
