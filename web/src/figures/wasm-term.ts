/**
 * Loads ft-term.wasm: FrankenTerm's terminal engine (the `frankenterm-term` crate: its escape parser, terminal state
 * machine and screen model) compiled from the shipped sources (web/wasm/term) for wasm32-wasip1. Bytes fed here go
 * through the same parser and the same screen code as the app; `paint` then draws the resulting screen on a canvas.
 *
 * The module speaks a plain C ABI: `alloc(len) -> ptr`, `dealloc(ptr, len)`, `term_new(cols, rows)`,
 * `term_feed(ptr, len)`, `term_screen()` / `term_title()` (each returns a length; the UTF-8 result is at `out_ptr()`)
 * and `term_bench(ptr, len, iterations) -> microseconds`. Its only imports are WASI preview1 calls, answered by the
 * shim below: clocks, randomness, an empty environment, stderr capture (a panic's message arrives there) and
 * refusals for everything that would touch a file.
 *
 * No dependencies and nothing browser-specific beyond `fetch`, `WebAssembly`, `performance` and `crypto`, so the same
 * file also runs under Bun and Node; only `paint` needs a canvas.
 */

/** A run of `n` cells of width `w` from column `x` in one style. `t` has one code point per cell, except that a cell
 * whose grapheme has several code points (a ZWJ emoji, a flag, a combining mark) is a run of its own with `n` = 1.
 * Absent `fg`/`bg` mean the screen's defaults. */
export interface Run {
  x: number;
  n: number;
  w: number;
  t: string;
  fg?: string;
  bg?: string;
  /** Underline colour, when set apart from the text colour. */
  ul?: string;
  /** `Flag` bits; underline style in bits 9-11 (see `underlineStyle`). */
  f?: number;
}
export interface Cursor {
  x: number;
  y: number;
  visible: boolean;
  shape: "block" | "underline" | "bar";
  blink: boolean;
  fg: string;
  bg: string;
}
export interface Screen {
  cols: number;
  rows: number;
  title: string;
  fg: string;
  bg: string;
  cursor: Cursor;
  /** One array of runs per visible row. Blank, undecorated cells are left out. */
  lines: Run[][];
}
export const Flag = {
  Bold: 1,
  Dim: 2,
  Italic: 4,
  Underline: 8,
  Inverse: 16,
  Strike: 32,
  Invisible: 64,
  Overline: 128,
  Blink: 256,
} as const;
/** 0 none, 1 single, 2 double, 3 curly, 4 dotted, 5 dashed. */
export const underlineStyle = (f = 0) => (f >> 9) & 7;

export interface Bench {
  /** Microseconds spent parsing, summed over the iterations (terminal construction excluded). */
  us: number;
  bytes: number;
  iterations: number;
  /** Decimal megabytes per second. */
  mbps: number;
}
export interface Term {
  /** Replace the current terminal with a fresh one. */
  create(cols: number, rows: number): void;
  /** Advance the terminal with program output, in any chunking. */
  feed(bytes: Uint8Array | string): void;
  screen(): Screen;
  /** The raw JSON `screen()` parses, for byte-for-byte comparisons. */
  screenJson(): string;
  title(): string;
  /** Parse `bytes` `iterations` times, each into a fresh terminal the size of the current one, in 64 KiB feeds. */
  bench(bytes: Uint8Array, iterations: number): Bench;
  /** Everything the module wrote to stdout/stderr (a panic message, if one happened). */
  stderr(): string;
}

interface Exports {
  memory: WebAssembly.Memory;
  _initialize?: () => void;
  alloc(len: number): number;
  dealloc(ptr: number, len: number): void;
  out_ptr(): number;
  term_new(cols: number, rows: number): number;
  term_feed(ptr: number, len: number): number;
  term_screen(): number;
  term_title(): number;
  term_bench(ptr: number, len: number, iterations: number): number;
}

// WASI errno values used below.
const SUCCESS = 0;
const EBADF = 8;
const ESPIPE = 70;
const ENOTCAPABLE = 76;

class WasiExit extends Error {
  constructor(readonly code: number) {
    super(`ft-term.wasm exited with ${code}`);
  }
}

/** The 16 wasi_snapshot_preview1 imports ft-term.wasm has, and nothing else. */
function wasi(memory: () => WebAssembly.Memory, log: (fd: number, text: string) => void) {
  const view = () => new DataView(memory().buffer);
  const bytes = () => new Uint8Array(memory().buffer);
  const decoder = new TextDecoder();
  const t0 = typeof performance === "object" ? performance.now() : 0;
  const origin = BigInt(Date.now()) * 1_000_000n;
  return {
    random_get(ptr: number, len: number) {
      const buf = bytes().subarray(ptr, ptr + len);
      for (let i = 0; i < len; i += 65536) crypto.getRandomValues(buf.subarray(i, Math.min(len, i + 65536)));
      return SUCCESS;
    },
    environ_sizes_get(countPtr: number, sizePtr: number) {
      view().setUint32(countPtr, 0, true);
      view().setUint32(sizePtr, 0, true);
      return SUCCESS;
    },
    environ_get() {
      return SUCCESS;
    },
    clock_time_get(id: number, _precision: bigint, out: number) {
      // 0 realtime, 1 monotonic (and the CPU clocks, answered the same way).
      const ns =
        id === 0
          ? BigInt(Date.now()) * 1_000_000n
          : origin + BigInt(Math.round((performance.now() - t0) * 1e6));
      view().setBigUint64(out, ns, true);
      return SUCCESS;
    },
    fd_write(fd: number, iovs: number, iovsLen: number, nwritten: number) {
      const v = view();
      let total = 0;
      let text = "";
      for (let i = 0; i < iovsLen; i++) {
        const ptr = v.getUint32(iovs + i * 8, true);
        const len = v.getUint32(iovs + i * 8 + 4, true);
        text += decoder.decode(bytes().subarray(ptr, ptr + len), { stream: true });
        total += len;
      }
      if (fd !== 1 && fd !== 2) return EBADF;
      log(fd, text);
      v.setUint32(nwritten, total, true);
      return SUCCESS;
    },
    fd_read(fd: number, _iovs: number, _iovsLen: number, nread: number) {
      if (fd !== 0) return EBADF;
      view().setUint32(nread, 0, true);
      return SUCCESS;
    },
    fd_fdstat_get(fd: number, out: number) {
      if (fd > 2) return EBADF;
      const v = view();
      v.setUint8(out, 2); // character device
      v.setUint16(out + 2, 0, true);
      v.setBigUint64(out + 8, 0xffff_ffff_ffff_ffffn, true);
      v.setBigUint64(out + 16, 0xffff_ffff_ffff_ffffn, true);
      return SUCCESS;
    },
    fd_close: () => EBADF,
    fd_seek: () => ESPIPE,
    fd_filestat_get: () => EBADF,
    // No preopened directories, so the parser's Kitty file/temp-file image sources have nothing to open.
    fd_prestat_get: () => EBADF,
    fd_prestat_dir_name: () => EBADF,
    path_open: () => ENOTCAPABLE,
    path_unlink_file: () => ENOTCAPABLE,
    sched_yield: () => SUCCESS,
    proc_exit(code: number) {
      throw new WasiExit(code);
    },
  };
}

async function compile(source: string | URL | ArrayBuffer | Uint8Array | Response): Promise<WebAssembly.Module> {
  if (source instanceof ArrayBuffer || source instanceof Uint8Array) return WebAssembly.compile(source as BufferSource);
  const response = source instanceof Response ? source : await fetch(source);
  if (!response.ok) throw Error(`ft-term.wasm: ${response.status} ${response.statusText}`);
  if (typeof WebAssembly.compileStreaming === "function" && response.headers.get("content-type") === "application/wasm") {
    return WebAssembly.compileStreaming(response);
  }
  return WebAssembly.compile(await response.arrayBuffer());
}

/** Fetch (or take) ft-term.wasm and instantiate it. A terminal of 80x24 exists until `create` is called. */
export async function loadTerm(source: string | URL | ArrayBuffer | Uint8Array | Response): Promise<Term> {
  let exports: Exports | undefined;
  let output = "";
  const log = (fd: number, text: string) => {
    output += text;
    if (fd === 2 && typeof console === "object") console.warn("[ft-term.wasm]", text.trimEnd());
  };
  const imports = { wasi_snapshot_preview1: wasi(() => exports!.memory, log) };
  const module = await compile(source);
  let x!: Exports;
  const boot = (instance: WebAssembly.Instance) => {
    exports = x = instance.exports as unknown as Exports;
    x._initialize?.();
  };
  boot(await WebAssembly.instantiate(module, imports));
  /**
   * A trap (a panic, with panic=abort) leaves the module's allocator and terminal half-updated, so every later call
   * would run on a broken instance. Start a fresh one from the compiled module, then let the caller see the error.
   */
  const guarded = <T>(f: () => T): T => {
    try {
      return f();
    } catch (error) {
      if (error instanceof WebAssembly.RuntimeError || error instanceof WasiExit) {
        try {
          boot(new WebAssembly.Instance(module, imports));
          x.term_new(80, 24);
        } catch {
          void WebAssembly.instantiate(module, imports).then((instance) => {
            boot(instance);
            x.term_new(80, 24);
          });
        }
      }
      throw error;
    }
  };
  const encoder = new TextEncoder();
  const decoder = new TextDecoder();

  const withInput = <T>(data: Uint8Array, f: (ptr: number, len: number) => T): T => {
    const ptr = x.alloc(data.length);
    try {
      new Uint8Array(x.memory.buffer, ptr, data.length).set(data);
      return f(ptr, data.length);
    } finally {
      x.dealloc(ptr, data.length);
    }
  };
  const out = (len: number) => decoder.decode(new Uint8Array(x.memory.buffer, x.out_ptr(), len));
  const check = (code: number, what: string) => {
    if (code !== 0) throw Error(`ft-term.wasm: ${what} failed (${code})`);
  };

  const term: Term = {
    create(cols, rows) {
      guarded(() => check(x.term_new(cols, rows), `term_new(${cols}, ${rows})`));
    },
    feed(data) {
      const bytes = typeof data === "string" ? encoder.encode(data) : data;
      if (bytes.length) guarded(() => check(withInput(bytes, (p, n) => x.term_feed(p, n)), "term_feed"));
    },
    screenJson: () => guarded(() => out(x.term_screen())),
    screen: () => JSON.parse(term.screenJson()) as Screen,
    title: () => guarded(() => out(x.term_title())),
    bench(data, iterations) {
      const us = guarded(() => withInput(data, (p, n) => x.term_bench(p, n, iterations)));
      if (us < 0) throw Error("ft-term.wasm: term_bench failed");
      return { us, bytes: data.length, iterations, mbps: (data.length * iterations) / us };
    },
    stderr: () => output,
  };
  term.create(80, 24);
  return term;
}

/** The site stages recorded sessions as text with `§` for ESC and bare newlines. Played into a pty, the tty's ONLCR
 * turns each `\n` into `\r\n`; this produces those bytes. */
export function decodeSession(text: string): Uint8Array {
  return new TextEncoder().encode(text.replace(/§/g, "\x1b").replace(/\r?\n/g, "\r\n"));
}

/** Concatenate `bytes` until the result is at least `min` bytes long. */
export function repeatTo(bytes: Uint8Array, min: number): Uint8Array {
  const copies = Math.max(1, Math.ceil(min / Math.max(1, bytes.length)));
  const out = new Uint8Array(bytes.length * copies);
  for (let i = 0; i < copies; i++) out.set(bytes, i * bytes.length);
  return out;
}

/**
 * A deterministic stress stream of about `size` bytes for the benchmark, built at runtime rather than shipped:
 * truecolor SGR per character, 256-colour blocks, CJK and emoji (wide, ZWJ, flags, VS16), box drawing, absolute and
 * relative cursor movement with save/restore and erases, scroll regions with insert/delete line, and plain prose.
 */
export function tortureStream(size = 4 << 20, seed = 0x5eed, cols = 120, rows = 36): Uint8Array {
  let s = seed >>> 0;
  const rand = () => {
    s = (s + 0x6d2b79f5) >>> 0;
    let t = s;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
  const int = (n: number) => Math.floor(rand() * n);
  const pick = <T>(xs: readonly T[]): T => xs[int(xs.length)]!;
  const E = "\x1b";
  const prose = [
    "the parser reads every byte the program writes and keeps the screen model in step",
    "cargo test -p sync -- --nocapture 2>&1 | tee /tmp/sync.log",
    "warning: unused variable `delay` in src/sync/client.rs:118:13",
    "Compiling frankenterm-term v0.1.0 (frankenterm/term)",
    "test result: ok. 41 passed; 0 failed; 0 ignored; finished in 2.31s",
  ];
  const cjk = ["终端模拟器", "端末エミュレータ", "터미널 에뮬레이터", "全角文字の幅は二つ", "漢字かなカナ"];
  const emoji = ["🚀", "✨", "🔥", "👩‍💻", "🧑🏽‍🔬", "🇯🇵", "🇺🇸", "❤️", "✅", "⚠️", "🦀", "é", "ñ"];
  const box = ["─", "│", "┌", "┐", "└", "┘", "├", "┤", "┬", "┴", "┼", "╭", "╮", "╰", "╯", "━", "┃", "═", "║"];
  const blocks = ["█", "▀", "▄", "▌", "▐", "░", "▒", "▓", "▁", "▂", "▃", "▅", "▆", "▇"];

  const truecolor = () => {
    let out = "";
    const n = 20 + int(cols - 20);
    const r0 = int(256), g0 = int(256), b0 = int(256);
    for (let i = 0; i < n; i++) {
      const f = i / n;
      out += `${E}[38;2;${(r0 + 255 * f) & 255};${(g0 + 128 * f) & 255};${b0}m`;
      if (i % 7 === 0) out += `${E}[48;2;${int(64)};${int(64)};${int(96)}m`;
      out += String.fromCharCode(33 + int(94));
    }
    return out + `${E}[0m\r\n`;
  };
  const palette256 = () => {
    let out = "";
    for (let i = 0; i < 40; i++) out += `${E}[48;5;${int(256)};38;5;${int(256)}m${pick(blocks)}${pick(blocks)} `;
    return out + `${E}[0m\r\n`;
  };
  const wide = () => {
    let out = `${E}[1;${pick(["31", "32", "33", "35", "36"])}m`;
    for (let i = 0; i < 12; i++) out += (rand() < 0.5 ? pick(cjk) : pick(emoji)) + " ";
    return out + `${E}[0m\r\n`;
  };
  const panel = () => {
    const w = 20 + int(60);
    const h = 3 + int(6);
    const top = 1 + int(Math.max(1, rows - h - 1));
    const left = 1 + int(Math.max(1, cols - w - 1));
    let out = `${E}7${E}[${top};${left}H${E}[38;5;208m╭${"─".repeat(w - 2)}╮`;
    for (let y = 1; y < h - 1; y++) {
      out += `${E}[${top + y};${left}H│${E}[0m ${pick(prose).slice(0, w - 4).padEnd(w - 3)}${E}[38;5;208m│`;
    }
    out += `${E}[${top + h - 1};${left}H╰${"─".repeat(w - 2)}╯${E}[0m${E}8`;
    return out;
  };
  const moves = () => {
    let out = "";
    for (let i = 0; i < 16; i++) {
      out += pick([
        `${E}[${1 + int(rows)};${1 + int(cols)}H${pick(box)}${pick(box)}${pick(box)}`,
        `${E}[${1 + int(8)}C${pick(blocks)}`,
        `${E}[${1 + int(8)}D`,
        `${E}[${1 + int(4)}A`,
        `${E}[${1 + int(4)}B`,
        `${E}[K`,
        `${E}[1K`,
        `${E}[${1 + int(10)}X`,
        `${E}[${1 + int(3)}@`,
        `${E}[${1 + int(3)}P`,
      ]);
    }
    return out + `\r\n`;
  };
  const region = () => {
    const top = 2 + int(rows / 3);
    const bottom = top + 4 + int(rows / 3);
    let out = `${E}[${top};${bottom}r${E}[${bottom};1H`;
    for (let i = 0; i < 6; i++) out += `${E}[2m${i}${E}[0m ${pick(prose)}\r\n`;
    out += `${E}[${top};1H${E}[2L${E}[1M${E}M${E}D${E}[3S${E}[2T`;
    return out + `${E}[r${E}[${rows};1H\r\n`;
  };
  const plain = () => `${pick(prose)} ${pick(prose)}\r\n`;
  const sgr = () =>
    `${E}[1mbold${E}[0m ${E}[3mitalic${E}[0m ${E}[4munder${E}[0m ${E}[4:3mcurly${E}[0m ${E}[58;2;255;0;0m${E}[4mred-ul${E}[0m ` +
    `${E}[7minverse${E}[0m ${E}[9mstrike${E}[0m ${E}[2mdim${E}[0m ${E}[53mover${E}[0m ${E}]8;;https://frankenterm.com${E}\\link${E}]8;;${E}\\\r\n`;
  const kinds = [truecolor, truecolor, palette256, wide, wide, panel, moves, region, plain, plain, plain, sgr];

  const encoder = new TextEncoder();
  const parts: Uint8Array[] = [];
  let total = 0;
  while (total < size) {
    let chunk = "";
    while (chunk.length < 16384) chunk += pick(kinds)();
    const bytes = encoder.encode(chunk);
    parts.push(bytes);
    total += bytes.length;
  }
  const out = new Uint8Array(total);
  let at = 0;
  for (const p of parts) {
    out.set(p, at);
    at += p.length;
  }
  return out;
}

// ------------------------------------------------------------------------------------------------------------ paint

export interface PaintOptions {
  /** CSS pixels. Default 14. */
  fontSize?: number;
  /** Default `Pragmasevka, "JetBrains Mono", ui-monospace, monospace`. */
  fontFamily?: string;
  /** Row height as a multiple of the font size. Default 1.2. */
  lineHeight?: number;
  /** CSS pixels around the grid. Default 8. */
  padding?: number;
  /** Draw the cursor. Default true. */
  cursor?: boolean;
  /** A focused terminal draws a solid block cursor, an unfocused one a hollow box. Default true. */
  focused?: boolean;
  /** Default `devicePixelRatio`. */
  dpr?: number;
  /** Size the canvas element (attributes and CSS size) to fit the grid. Default true. */
  resize?: boolean;
}

export interface Metrics {
  /** Device pixels. */
  cellWidth: number;
  cellHeight: number;
  padding: number;
  dpr: number;
}

const FAMILY = 'Pragmasevka, "JetBrains Mono", ui-monospace, monospace';

const hexToRgb = (hex: string): [number, number, number] => {
  const n = parseInt(hex.slice(1, 7), 16);
  return [(n >> 16) & 255, (n >> 8) & 255, n & 255];
};
const blend = (a: string, b: string, t: number) => {
  const x = hexToRgb(a);
  const y = hexToRgb(b);
  const c = (i: 0 | 1 | 2) => Math.round(x[i] + (y[i] - x[i]) * t);
  return `rgb(${c(0)},${c(1)},${c(2)})`;
};

// Box drawing as FrankenTerm draws it (from geometry, not the font, so lines meet across rows at any line height):
// weights of the up, right, down and left arms; 1 light, 2 heavy, 3 double.
const BOX: Record<string, string> = {
  "─": "0101", "━": "0202", "│": "1010", "┃": "2020",
  "┌": "0110", "┐": "0011", "└": "1100", "┘": "1001",
  "┏": "0220", "┓": "0022", "┗": "2200", "┛": "2002",
  "├": "1110", "┤": "1011", "┬": "0111", "┴": "1101", "┼": "1111",
  "┣": "2220", "┫": "2022", "┳": "0222", "┻": "2202", "╋": "2222",
  "═": "0303", "║": "3030", "╔": "0330", "╗": "0033", "╚": "3300", "╝": "3003",
  "╠": "3330", "╣": "3033", "╦": "0333", "╩": "3303", "╬": "3333",
  "╴": "0001", "╵": "1000", "╶": "0100", "╷": "0010",
};
const ROUNDED: Record<string, [number, number]> = {
  // Arms joined by a quarter curve: [vertical arm (0 up, 2 down), horizontal arm (1 right, 3 left)].
  "╭": [2, 1], "╮": [2, 3], "╯": [0, 3], "╰": [0, 1],
};

function drawBox(ctx: CanvasRenderingContext2D, ch: string, x: number, y: number, w: number, h: number): boolean {
  const light = Math.max(1, Math.round(w / 8));
  const heavy = light * 2;
  const cx = x + Math.floor((w - light) / 2);
  const cy = y + Math.floor((h - light) / 2);
  const spec = BOX[ch];
  if (spec) {
    const arm = (dir: number, weight: number) => {
      if (weight === 0) return;
      const t = weight === 2 ? heavy : light;
      const off = weight === 2 ? Math.floor((heavy - light) / 2) : 0;
      const lines = weight === 3 ? [-light, light] : [0];
      for (const d of lines) {
        if (dir === 0) ctx.fillRect(cx - off + d, y, t, cy - y + light);
        if (dir === 2) ctx.fillRect(cx - off + d, cy, t, y + h - cy);
        if (dir === 1) ctx.fillRect(cx, cy - off + d, x + w - cx, t);
        if (dir === 3) ctx.fillRect(x, cy - off + d, cx - x + light, t);
      }
    };
    for (let i = 0; i < 4; i++) arm(i, Number(spec[i]));
    return true;
  }
  const round = ROUNDED[ch];
  if (round) {
    const mx = cx + light / 2;
    const my = cy + light / 2;
    const ey = round[0] === 0 ? y : y + h;
    const ex = round[1] === 1 ? x + w : x;
    ctx.save();
    ctx.lineWidth = light;
    ctx.strokeStyle = ctx.fillStyle;
    ctx.beginPath();
    ctx.moveTo(mx, ey);
    const r = Math.min(w, h) / 2;
    ctx.lineTo(mx, my + (round[0] === 0 ? -r : r));
    ctx.quadraticCurveTo(mx, my, mx + (round[1] === 1 ? r : -r), my);
    ctx.lineTo(ex, my);
    ctx.stroke();
    ctx.restore();
    return true;
  }
  const code = ch.codePointAt(0) ?? 0;
  if (code >= 0x2580 && code <= 0x259f) {
    const eighthsH = (n: number) => Math.round((h * n) / 8);
    const eighthsW = (n: number) => Math.round((w * n) / 8);
    if (code === 0x2580) ctx.fillRect(x, y, w, eighthsH(4)); // ▀
    else if (code >= 0x2581 && code <= 0x2588) ctx.fillRect(x, y + h - eighthsH(code - 0x2580), w, eighthsH(code - 0x2580)); // ▁..█
    else if (code >= 0x2589 && code <= 0x258f) ctx.fillRect(x, y, eighthsW(0x2590 - code), h); // ▉..▏
    else if (code === 0x2590) ctx.fillRect(x + eighthsW(4), y, w - eighthsW(4), h); // ▐
    else if (code >= 0x2591 && code <= 0x2593) {
      ctx.save();
      ctx.globalAlpha = (code - 0x2590) / 4; // ░ ▒ ▓
      ctx.fillRect(x, y, w, h);
      ctx.restore();
    } else if (code === 0x2594) ctx.fillRect(x, y, w, eighthsH(1)); // ▔
    else if (code === 0x2595) ctx.fillRect(x + w - eighthsW(1), y, eighthsW(1), h); // ▕
    else return false;
    return true;
  }
  return false;
}

/** Glyph advances in font-size units, per font family, keyed by style bits and text. Emptied whenever web fonts finish
 * loading: a width measured while a face (say the bold one) was still loading is the fallback font's, and kept would
 * squeeze or shift that glyph for the rest of the page's life. */
const widthCache = new Map<string, Map<string, number>>();
if (typeof document === "object" && document.fonts) {
  document.fonts.addEventListener("loadingdone", () => widthCache.clear());
}

/**
 * Draw `screen` on `canvas` with a monospace font, cell by cell on an integer device-pixel grid (crisp at any
 * devicePixelRatio): backgrounds, inverse, dim, bold, italic, invisible, the five underline styles with their own
 * colour, strikethrough, overline, wide characters across two cells, box drawing and block elements from geometry,
 * and the cursor in its shape. Returns the cell metrics so callers can size things around it.
 */
export function paint(canvas: HTMLCanvasElement, screen: Screen, opts: PaintOptions = {}): Metrics {
  const dpr = opts.dpr ?? (typeof devicePixelRatio === "number" ? devicePixelRatio : 1);
  const fontPx = (opts.fontSize ?? 14) * dpr;
  const family = opts.fontFamily ?? FAMILY;
  const pad = Math.round((opts.padding ?? 8) * dpr);
  const ctx = canvas.getContext("2d");
  if (!ctx) throw Error("paint: no 2d context");

  const font = (f: number) => `${f & Flag.Italic ? "italic " : ""}${f & Flag.Bold ? "700" : "400"} ${fontPx}px ${family}`;
  ctx.font = font(0);
  const m = ctx.measureText("M");
  const cw = Math.max(1, Math.round(m.width));
  const ch = Math.max(1, Math.round(fontPx * (opts.lineHeight ?? 1.2)));
  const ascent = m.fontBoundingBoxAscent ?? fontPx * 0.8;
  const descent = m.fontBoundingBoxDescent ?? fontPx * 0.2;
  const baseline = Math.round((ch - (ascent + descent)) / 2 + ascent);

  if (opts.resize ?? true) {
    const W = screen.cols * cw + 2 * pad;
    const H = screen.rows * ch + 2 * pad;
    if (canvas.width !== W) canvas.width = W;
    if (canvas.height !== H) canvas.height = H;
    canvas.style.width = `${W / dpr}px`;
    canvas.style.height = `${H / dpr}px`;
  }
  ctx.setTransform(1, 0, 0, 1, 0, 0);
  ctx.textBaseline = "alphabetic";
  ctx.textAlign = "left";
  ctx.fillStyle = screen.bg;
  ctx.fillRect(0, 0, canvas.width, canvas.height);

  const cursor = screen.cursor;
  const showCursor = (opts.cursor ?? true) && cursor.visible && cursor.y >= 0 && cursor.y < screen.rows;
  const solidCursor = showCursor && cursor.shape === "block" && (opts.focused ?? true);
  // The cell under the cursor: where it starts (the cursor may sit on a wide character's right half) and its width.
  let cursorCell: { col: number; glyph: string; w: number; f: number } | undefined;
  const widths = widthCache.get(family) ?? new Map<string, number>();
  widthCache.set(family, widths);

  const colours = (run: Run) => {
    const f = run.f ?? 0;
    let fg = run.fg ?? screen.fg;
    let bg = run.bg;
    if (f & Flag.Inverse) [fg, bg] = [bg ?? screen.bg, fg];
    const base = bg ?? screen.bg;
    return { fg: f & Flag.Dim ? blend(fg, base, 0.45) : fg, bg, base };
  };

  // Backgrounds first, so a wide glyph or italic overhang is never cut by the next cell's fill.
  screen.lines.forEach((runs, row) => {
    for (const run of runs) {
      const { bg } = colours(run);
      if (!bg) continue;
      ctx.fillStyle = bg;
      ctx.fillRect(pad + run.x * cw, pad + row * ch, run.n * run.w * cw, ch);
    }
  });

  const glyph = (text: string, f: number, x: number, y: number, w: number) => {
    const span = w * cw;
    if (drawBox(ctx, text, x, y, span, ch)) return;
    ctx.font = font(f);
    const key = `${f & (Flag.Bold | Flag.Italic)}${text}`;
    let tw = widths.get(key);
    if (tw === undefined) {
      tw = ctx.measureText(text).width / fontPx;
      widths.set(key, tw);
    }
    const px = tw * fontPx;
    if (px > span * 1.04) {
      // A fallback glyph wider than its cells: squeeze it in, as a terminal must.
      ctx.save();
      ctx.translate(x, 0);
      ctx.scale(span / px, 1);
      ctx.fillText(text, 0, y + baseline);
      ctx.restore();
    } else {
      ctx.fillText(text, x + (span - px) / 2, y + baseline);
    }
  };

  screen.lines.forEach((runs, row) => {
    const y = pad + row * ch;
    for (const run of runs) {
      const f = run.f ?? 0;
      const { fg } = colours(run);
      const chars = [...run.t];
      const cells = chars.length === run.n ? chars : [run.t];
      ctx.fillStyle = fg;
      cells.forEach((text, i) => {
        const col = run.x + i * run.w;
        if (showCursor && row === cursor.y && col <= cursor.x && cursor.x < col + run.w) {
          cursorCell = { col, glyph: text, w: run.w, f };
        }
        if (f & Flag.Invisible || text === " ") return;
        glyph(text, f, pad + col * cw, y, run.w);
      });

      const x0 = pad + run.x * cw;
      const x1 = x0 + run.n * run.w * cw;
      const thick = Math.max(1, Math.round(fontPx / 14));
      const ul = underlineStyle(f);
      if (ul) {
        ctx.save();
        ctx.strokeStyle = run.ul ?? fg;
        ctx.lineWidth = thick;
        const uy = Math.min(y + ch - thick, y + baseline + Math.max(thick, Math.round(descent / 3))) + thick / 2;
        ctx.beginPath();
        if (ul === 3) {
          const amp = Math.max(1, Math.round(fontPx / 12));
          const step = Math.max(2, Math.round(cw / 2));
          ctx.moveTo(x0, uy);
          for (let x = x0, up = true; x < x1; x += step, up = !up) {
            ctx.quadraticCurveTo(x + step / 2, uy + (up ? -amp : amp), Math.min(x1, x + step), uy);
          }
        } else {
          if (ul === 4) ctx.setLineDash([thick, thick * 2]);
          if (ul === 5) ctx.setLineDash([thick * 4, thick * 3]);
          ctx.moveTo(x0, uy);
          ctx.lineTo(x1, uy);
          if (ul === 2) {
            ctx.moveTo(x0, uy - thick * 2);
            ctx.lineTo(x1, uy - thick * 2);
          }
        }
        ctx.stroke();
        ctx.restore();
      }
      if (f & Flag.Strike) ctx.fillRect(x0, y + Math.round(baseline - ascent * 0.32), x1 - x0, thick);
      if (f & Flag.Overline) ctx.fillRect(x0, y, x1 - x0, thick);
    }
  });

  if (showCursor) {
    const x = pad + (cursorCell?.col ?? cursor.x) * cw;
    const y = pad + cursor.y * ch;
    const w = (cursorCell?.w ?? 1) * cw;
    const thick = Math.max(1, Math.round(dpr * 2));
    ctx.fillStyle = cursor.bg;
    if (cursor.shape === "bar") ctx.fillRect(x, y, thick, ch);
    else if (cursor.shape === "underline") ctx.fillRect(x, y + ch - thick, w, thick);
    else if (!solidCursor) {
      // Inset by half the line width so the box's edges land on whole device pixels inside the cell at any width.
      const lw = Math.max(1, Math.round(dpr));
      ctx.strokeStyle = cursor.bg;
      ctx.lineWidth = lw;
      ctx.strokeRect(x + lw / 2, y + lw / 2, w - lw, ch - lw);
    } else {
      ctx.fillRect(x, y, w, ch);
      if (cursorCell && cursorCell.glyph !== " " && !(cursorCell.f & Flag.Invisible)) {
        ctx.fillStyle = cursor.fg;
        glyph(cursorCell.glyph, cursorCell.f, x, y, cursorCell.w);
      }
    }
  }
  return { cellWidth: cw, cellHeight: ch, padding: pad, dpr };
}
