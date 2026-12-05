/**
 * Cuts the web subset of Pragmasevka, the terminal font FrankenTerm ships, from the archive the repository tracks.
 * The result is committed under static/fonts/, so a normal build needs neither fonttools nor the archive.
 *
 *   bun run fonts      # needs `uvx`, which fetches fonttools with brotli
 */
import { copyFileSync, mkdtempSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const web = resolve(import.meta.dir, "..");
const repo = resolve(web, "..");
const work = mkdtempSync(join(tmpdir(), "ft-web-fonts-"));
// Despite its name the archive is a tar file. It is unpacked from a file, not a pipe: bsdtar can stop early on one.
const archive = join(work, "pragmasevka.tar");
writeFileSync(archive, Bun.zstdDecompressSync(readFileSync(join(repo, "crates/frankenterm/assets/Pragmasevka_NF.zip.zst"))));
const untar = Bun.spawnSync(["tar", "-xf", archive, "-C", work]);
if (untar.exitCode !== 0) throw Error(`tar failed: ${untar.stderr.toString()}`);

const files = (dir: string): string[] =>
  readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    return statSync(path).isDirectory() ? files(path) : [path];
  });
const fonts = files(work).filter((f) => /\.ttf$/i.test(f));
const pick = (style: RegExp) => {
  const found = fonts.find((f) => style.test(f.split("/").at(-1)!));
  if (!found) throw Error(`No ${style} in ${fonts.map((f) => f.split("/").at(-1)).join(", ")}`);
  return found;
};

// What the site's terminal panes print: Latin text, the agents' bullets and arrows, box drawing, blocks, spinners.
const unicodes = [
  "U+0020-007E",
  "U+00A0-00FF",
  "U+2010-2027",
  "U+2030-205E",
  "U+2190-21FF",
  "U+2200-22FF",
  "U+2300-23FF",
  "U+2500-25FF",
  "U+2600-26FF",
  "U+2713-2718",
  "U+2770-2775",
  "U+2800-28FF",
].join(",");

for (const [style, name] of [
  [/regular\.ttf$/i, "pragmasevka-regular"],
  [/-bold\.ttf$/i, "pragmasevka-bold"],
] as const) {
  const out = join(web, "static/fonts", `${name}.woff2`);
  const run = Bun.spawnSync([
    "uvx",
    "--from",
    "fonttools[woff]",
    "pyftsubset",
    pick(style),
    `--unicodes=${unicodes}`,
    "--flavor=woff2",
    "--layout-features=kern",
    "--no-hinting",
    `--output-file=${out}`,
  ]);
  if (run.exitCode !== 0) throw Error(`pyftsubset failed for ${name}: ${run.stderr.toString()}`);
  console.log(`${name}.woff2: ${statSync(out).size.toLocaleString("en-US")} bytes`);
}
copyFileSync(join(repo, "apps/ios/FrankenTerm/Fonts/Pragmasevka-LICENSE.md"), join(web, "static/fonts/pragmasevka-license.txt"));
copyFileSync(join(repo, "apps/ios/FrankenTerm/Fonts/NerdFonts-LICENSE.txt"), join(web, "static/fonts/nerd-fonts-license.txt"));
