/** The demo's test card: one labelled row per thing the painter must get right, with `|` rulers to show wide cells
 * line up. Shared by demo.ts (painted) and parity.ts (native vs wasm). */
export function testCard(): string {
  const E = "\x1b";
  const rows: string[] = [`${E}]2;test card${E}\\${E}[1mft-term.wasm test card${E}[0m`, ""];
  const label = (s: string) => `${E}[2m${s.padEnd(14)}${E}[0m`;
  rows.push(
    label("attributes") +
      `${E}[1mbold${E}[0m ${E}[2mdim${E}[0m ${E}[3mitalic${E}[0m ${E}[1;3mbold-italic${E}[0m ${E}[7minverse${E}[0m ` +
      `${E}[9mstrike${E}[0m ${E}[53moverline${E}[0m ${E}[8minvisible${E}[0m<-hidden ${E}[5mblink${E}[0m`,
  );
  rows.push(
    label("underlines") +
      `${E}[4msingle${E}[0m ${E}[4:2mdouble${E}[0m ${E}[4:3mcurly${E}[0m ${E}[4:4mdotted${E}[0m ${E}[4:5mdashed${E}[0m ` +
      `${E}[4:3;58;2;255;80;80mred curly${E}[0m ${E}[4;58;5;45mcyan line${E}[0m`,
  );
  let ansi = label("ansi 0-15");
  for (let i = 0; i < 8; i++) ansi += `${E}[4${i}m  ${E}[0m`;
  for (let i = 0; i < 8; i++) ansi += `${E}[10${i}m  ${E}[0m`;
  ansi += " ";
  for (let i = 0; i < 8; i++) ansi += `${E}[3${i}m${i}${E}[0m`;
  for (let i = 0; i < 8; i++) ansi += `${E}[1;3${i}m${i}${E}[0m`;
  rows.push(ansi + `${E}[2m <- bold brightens${E}[0m`);
  let cube = label("256 colours");
  for (let i = 16; i < 256; i += 3) cube += `${E}[48;5;${i}m ${E}[0m`;
  rows.push(cube);
  let grad = label("truecolour");
  for (let i = 0; i < 100; i++) {
    const t = i / 99;
    grad += `${E}[48;2;${Math.round(255 * t)};${Math.round(80 + 100 * Math.sin(Math.PI * t))};${Math.round(255 * (1 - t))}m ${E}[0m`;
  }
  rows.push(grad);
  const acute = String.fromCodePoint(0x301);
  const tilde = String.fromCodePoint(0x303);
  const diaeresis = String.fromCodePoint(0x308);
  const ring = String.fromCodePoint(0x30a);
  rows.push(label("CJK") + "|终端模拟器|端末エミュレータ|터미널|全角ＡＢＣ|");
  rows.push(label("ruler") + "|0123456789|0123456789012345|012345|0123456789|");
  rows.push(label("emoji") + "|🚀|✨|🔥|👩‍💻|🧑🏽‍🔬|🇯🇵|❤️|✅|⚠️|🦀|");
  rows.push(label("ruler") + "|01|01|01|01|01|01|01|01|01|01|");
  rows.push(
    label("combining") +
      `|e${acute}|n${tilde}|a${diaeresis}|A${ring}|  cafe${acute} man${tilde}ana`,
  );
  rows.push(label("box") + "┌──┬──┐ ┏━━┳━━┓ ╔══╦══╗ ╭────╮ ┌─┐");
  rows.push(label("") + "│ab│cd│ ┃ab┃cd┃ ║ab║cd║ │ ok │ └─┘");
  rows.push(label("") + "├──┼──┤ ┣━━╋━━┫ ╠══╬══╣ ╰────╯");
  rows.push(label("") + "└──┴──┘ ┗━━┻━━┛ ╚══╩══╝");
  rows.push(label("blocks") + "█▀▄▌▐░▒▓ ▁▂▃▄▅▆▇█ ▏▎▍▌▋▊▉█ ▔▕");
  rows.push(label("bg + wide") + `${E}[48;5;24m 漢字 🚀 ${E}[0m ${E}[7m 漢字 ${E}[0m`);
  rows.push(label("cursor") + `bar cursor after this:${E}[6 q `);
  return rows.join("\r\n");
}
