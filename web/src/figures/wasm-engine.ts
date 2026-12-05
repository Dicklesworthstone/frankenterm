/**
 * Loads ft-engine.wasm: FrankenTerm's own Rust pattern engine, secret redactor and TOON encoder, compiled from the
 * shipped sources (web/wasm/engine) for wasm32-wasip1. The visitor's browser runs the same `PatternEngine`,
 * `Redactor` and `toon_rust::encode` that `ft` runs, not a JavaScript port.
 *
 * The module speaks a plain C ABI: `alloc(len) -> ptr`, `dealloc(ptr, len)`, and one export per operation taking a
 * UTF-8 JSON request `(ptr, len)` and returning a pointer to a little-endian u32 length followed by UTF-8 JSON. Its
 * only imports are WASI preview1 calls, answered by the small shim below: clocks, randomness, stderr capture (a
 * panic's message arrives there) and refusals for everything that would touch a file.
 *
 * No dependencies and nothing browser-specific beyond `fetch`, `WebAssembly`, `performance` and `crypto`, so the
 * same file also runs under Bun and Node.
 */

export type Agent = "claude_code" | "codex" | "gemini" | "wezterm" | "unknown";
export type Severity = "info" | "warning" | "critical";
export type Span = [number, number];

export interface WasmDetection {
  rule_id: string;
  pack: string | null;
  agent: Agent;
  event_type: string;
  severity: Severity;
  confidence: number;
  matched_text: string;
  /** Named captures; `{}` when the rule extracts nothing. */
  extracted: Record<string, unknown> | null;
  /** Byte offsets into the UTF-8 text. */
  span: Span;
  /** The same span as JavaScript string indices. */
  span_utf16: Span | null;
}
export interface DetectResult {
  detections: WasmDetection[];
  bytes: number;
  elapsed_us: number;
}
export interface WasmRule {
  id: string;
  pack: string | null;
  agent: Agent;
  event_type: string;
  severity: Severity;
  workflow: string | null;
  description: string;
  anchors: string[];
  regex: string | null;
  remediation: string | null;
}
export interface RulesResult {
  rules: WasmRule[];
  packs: { name: string; version: string; rules: number }[];
  /** Time this runtime took to load the packs and compile the index. */
  engine_init_us: number;
}
export interface RedactResult {
  /** What `redact_for_output` returns. */
  text: string;
  count: number;
  /** Secret pattern names hit, in order of first appearance. */
  patterns: string[];
  spans: { pattern: string; span: Span; span_utf16: Span | null }[];
  elapsed_us: number;
}
export interface ToonResult {
  toon: string;
  /** Compact JSON, the form `ft --stats` counts. */
  json: string;
  /** ft's own estimate: max(bytes / 4, words). */
  json_tokens: number;
  toon_tokens: number;
  savings_pct: number;
  elapsed_us: number;
}
export type BenchOp = "detect" | "redact";
export interface BenchResult {
  op: BenchOp;
  iterations: number;
  bytes: number;
  elapsed_us: number;
  /** Decimal megabytes per second. */
  mb_per_s: number;
  found: number;
}

export interface Engine {
  /** With an agent, detection runs as for a pane of that agent (`detect_with_context`); without, `detect`. */
  detect(text: string, agent?: Agent | null): Promise<DetectResult>;
  rules(): Promise<RulesResult>;
  redact(text: string): Promise<RedactResult>;
  /** Encode JSON text as TOON with the options `ft robot --format toon` uses. */
  toon(json: string): Promise<ToonResult>;
  /** Time `iterations` runs of detect or redact over `text` inside the module. */
  bench(text: string, iterations: number, op?: BenchOp, agent?: Agent | null): Promise<BenchResult>;
  /** Any operation with a hand-built request; resolves to the module's response text, `{"error": ...}` included. */
  raw(op: Op, request: unknown): Promise<string>;
}

/** A refusal from the engine (`{"error": ...}`) or a trap; `stderr` holds a panic's message. */
export class EngineError extends Error {
  stderr: string;
  constructor(message: string, stderr = "", cause?: unknown) {
    super(stderr ? `${message}: ${stderr.trim()}` : message, cause === undefined ? undefined : { cause });
    this.name = "EngineError";
    this.stderr = stderr;
  }
}

export type Op = "detect" | "rules" | "redact" | "toon" | "bench";
interface Exports {
  memory: WebAssembly.Memory;
  alloc(len: number): number;
  dealloc(ptr: number, len: number): void;
  detect(ptr: number, len: number): number;
  rules(ptr: number, len: number): number;
  redact(ptr: number, len: number): number;
  toon(ptr: number, len: number): number;
  bench(ptr: number, len: number): number;
  _initialize?: () => void;
}

/* ---------- WASI preview1, the parts a browser can answer ---------- */

const E = { SUCCESS: 0, BADF: 8, NOSYS: 52, SPIPE: 70, NOTCAPABLE: 76 } as const;
const STDERR_LIMIT = 16 * 1024;

class WasiExit extends Error {
  code: number;
  constructor(code: number) {
    super(`ft-engine.wasm exited with status ${code}`);
    this.code = code;
  }
}

interface Host {
  memory(): WebAssembly.Memory;
  stderr: string;
}

function wasi(host: Host): Record<string, (...args: never[]) => number | void> {
  const view = () => new DataView(host.memory().buffer);
  const bytes = () => new Uint8Array(host.memory().buffer);
  const decoder = new TextDecoder();
  const zeroPair = (a: number, b: number) => {
    const v = view();
    v.setUint32(a, 0, true);
    v.setUint32(b, 0, true);
    return E.SUCCESS;
  };
  const isStdio = (fd: number) => fd >= 0 && fd <= 2;
  const fns = {
    // No arguments and no environment: std::env::var sees nothing set.
    args_get: () => E.SUCCESS,
    args_sizes_get: zeroPair,
    environ_get: () => E.SUCCESS,
    environ_sizes_get: zeroPair,
    clock_res_get: (_id: number, out: number) => {
      view().setBigUint64(out, 1000n, true);
      return E.SUCCESS;
    },
    // 0 is the wall clock; the monotonic and CPU clocks (std::time::Instant) read performance.now().
    clock_time_get: (id: number, _precision: bigint, out: number) => {
      const ns = id === 0 ? BigInt(Date.now()) * 1_000_000n : BigInt(Math.round(performance.now() * 1e6));
      view().setBigUint64(out, ns, true);
      return E.SUCCESS;
    },
    random_get: (ptr: number, len: number) => {
      const b = bytes();
      // getRandomValues fills at most 65536 bytes per call.
      for (let at = 0; at < len; at += 65536) crypto.getRandomValues(b.subarray(ptr + at, ptr + Math.min(len, at + 65536)));
      return E.SUCCESS;
    },
    // stdout and stderr are kept (a panic writes its message to stderr before trapping); other descriptors do not exist.
    fd_write: (fd: number, iovs: number, iovsLen: number, written: number) => {
      if (fd !== 1 && fd !== 2) return E.BADF;
      const v = view();
      const b = bytes();
      let total = 0;
      for (let i = 0; i < iovsLen; i++) {
        const ptr = v.getUint32(iovs + i * 8, true);
        const len = v.getUint32(iovs + i * 8 + 4, true);
        if (host.stderr.length < STDERR_LIMIT) host.stderr += decoder.decode(b.subarray(ptr, ptr + len), { stream: true });
        total += len;
      }
      v.setUint32(written, total, true);
      return E.SUCCESS;
    },
    fd_read: (fd: number, _iovs: number, _iovsLen: number, read: number) => {
      if (fd !== 0) return E.BADF;
      view().setUint32(read, 0, true); // stdin is empty
      return E.SUCCESS;
    },
    fd_fdstat_get: (fd: number, out: number) => {
      if (!isStdio(fd)) return E.BADF;
      const v = view();
      for (let i = 0; i < 24; i += 4) v.setUint32(out + i, 0, true);
      v.setUint8(out, 2); // character device
      return E.SUCCESS;
    },
    fd_filestat_get: (fd: number, out: number) => {
      if (!isStdio(fd)) return E.BADF;
      const v = view();
      for (let i = 0; i < 64; i += 4) v.setUint32(out + i, 0, true);
      v.setUint8(out + 16, 2);
      return E.SUCCESS;
    },
    fd_seek: (fd: number) => (isStdio(fd) ? E.SPIPE : E.BADF),
    fd_close: () => E.BADF,
    fd_sync: () => E.BADF,
    fd_readdir: () => E.BADF,
    // No preopened directories, so libc refuses every path before asking; these answer if it ever does.
    fd_prestat_get: () => E.BADF,
    fd_prestat_dir_name: () => E.BADF,
    path_open: () => E.NOTCAPABLE,
    path_filestat_get: () => E.NOTCAPABLE,
    path_readlink: () => E.NOTCAPABLE,
    poll_oneoff: () => E.NOSYS,
    sched_yield: () => E.SUCCESS,
    proc_exit: (code: number): void => {
      throw new WasiExit(code);
    },
  };
  // WebAssembly passes i32 arguments to JavaScript as signed numbers, so a pointer past 2 GiB would arrive negative.
  // Every import here takes pointers, lengths, descriptors or clock ids, all unsigned; the one i64 comes as a BigInt.
  const unsigned = (f: (...args: never[]) => number | void) =>
    (...args: unknown[]) => (f as (...a: unknown[]) => number | void)(...args.map((a) => (typeof a === "number" ? a >>> 0 : a)));
  const table = Object.fromEntries(
    Object.entries(fns as Record<string, (...args: never[]) => number | void>).map(([k, f]) => [k, unsigned(f)]),
  ) as Record<string, (...args: never[]) => number | void>;
  // Anything else preview1 offers is refused, so a rebuilt module with one more import still links.
  return new Proxy(table, {
    get: (target, name) => (typeof name === "string" && name in target ? target[name] : () => E.NOSYS),
  });
}

/* ---------- Requests ---------- */

// JSON.stringify writes a lone UTF-16 surrogate (half an emoji, say) as a bare `\udXXX` escape, which serde_json
// refuses, so the whole request would fail. Each one becomes U+FFFD, the character ft's own lossy decode produces;
// it is one code unit for one, so span_utf16 still indexes the caller's string.
const SURROGATES = /[\ud800-\udbff][\udc00-\udfff]|[\ud800-\udfff]/g;
const wellFormed = (_key: string, value: unknown) =>
  typeof value === "string" && value.isWellFormed?.() !== true
    ? value.replace(SURROGATES, (s) => (s.length === 2 ? s : "�"))
    : value;

/* ---------- Loading ---------- */

async function instantiate(source: Response | WebAssembly.Module, imports: WebAssembly.Imports) {
  if (source instanceof WebAssembly.Module) return { module: source, instance: await WebAssembly.instantiate(source, imports) };
  if (!source.ok) throw new EngineError(`ft-engine.wasm: HTTP ${source.status}`);
  const type = (source.headers.get("content-type") ?? "").split(";")[0]!.trim();
  // instantiateStreaming insists on application/wasm; any other server answer is compiled from bytes.
  if (typeof WebAssembly.instantiateStreaming === "function" && type === "application/wasm") {
    return WebAssembly.instantiateStreaming(source, imports);
  }
  return WebAssembly.instantiate(await source.arrayBuffer(), imports);
}

/**
 * Fetch, compile and start the engine. `source` is the module's address (for example
 * `/wasm/ft-engine.wasm?v=<hash>`) or a `Response` already in hand.
 */
/**
 * Figures on one page load the same module by address; they share one instance rather than each compiling the
 * module and building the pattern index again (about 6 MiB and 130 ms apiece). Sharing is safe: every call runs
 * alloc, the export and the read-back synchronously once the instance is ready, so calls never interleave.
 */
const shared = new Map<string, Promise<Engine>>();

export function loadEngine(source: string | URL | Response | PromiseLike<Response>): Promise<Engine> {
  if (typeof source !== "string" && !(source instanceof URL)) return createEngine(source);
  const key = String(source);
  let engine = shared.get(key);
  if (!engine) {
    engine = createEngine(source);
    shared.set(key, engine);
    // A failed load is not cached, so a later figure can try again.
    engine.catch(() => shared.delete(key));
  }
  return engine;
}

async function createEngine(source: string | URL | Response | PromiseLike<Response>): Promise<Engine> {
  const host: Host = {
    memory: () => {
      if (!exports) throw new EngineError("ft-engine.wasm used its memory before it was instantiated");
      return exports.memory;
    },
    stderr: "",
  };
  const imports: WebAssembly.Imports = { wasi_snapshot_preview1: wasi(host) };
  let exports: Exports | undefined;
  let module: WebAssembly.Module;

  const start = async (from: Response | WebAssembly.Module) => {
    const made = await instantiate(from, imports);
    module = made.module;
    exports = made.instance.exports as unknown as Exports;
    exports._initialize?.();
    return exports;
  };
  const response = typeof source === "string" || source instanceof URL ? fetch(source) : source;
  let ready: Promise<Exports> = start(await response);
  await ready;

  const encoder = new TextEncoder();
  const decoder = new TextDecoder();

  async function raw(op: Op, request: unknown): Promise<string> {
    // Calls queued behind one that trapped must not run on the broken instance (its allocator and stack may be
    // mid-update): wait for the replacement instead.
    let current = ready;
    let x = await current;
    while (current !== ready) x = await (current = ready);
    const input = encoder.encode(JSON.stringify(request, wellFormed));
    host.stderr = "";
    let out: number;
    let ptr = 0;
    try {
      ptr = x.alloc(input.length) >>> 0;
      new Uint8Array(x.memory.buffer, ptr, input.length).set(input);
      out = x[op](ptr, input.length) >>> 0;
    } catch (error) {
      // A trap leaves the instance mid-call. The next call gets a fresh one from the compiled module.
      ready = start(module);
      ready.catch(() => {});
      throw new EngineError(`ft-engine.wasm ${op} failed`, host.stderr, error);
    }
    x.dealloc(ptr, input.length);
    // Views are taken after the call: memory may have grown, which replaces the buffer.
    const len = new DataView(x.memory.buffer).getUint32(out, true);
    const json = decoder.decode(new Uint8Array(x.memory.buffer, out + 4, len));
    x.dealloc(out, len + 4);
    return json;
  }

  async function call<T>(op: Op, request: unknown): Promise<T> {
    const value = JSON.parse(await raw(op, request)) as T | { error: string };
    if (value !== null && typeof value === "object" && "error" in value && typeof value.error === "string") {
      throw new EngineError(`ft-engine.wasm ${op}: ${value.error}`);
    }
    return value as T;
  }

  return {
    detect: (text, agent = null) => call<DetectResult>("detect", { text, agent }),
    rules: () => call<RulesResult>("rules", {}),
    redact: (text) => call<RedactResult>("redact", { text }),
    toon: (json) => call<ToonResult>("toon", { json }),
    bench: (text, iterations, op = "detect", agent = null) => call<BenchResult>("bench", { text, iterations, op, agent }),
    raw,
  };
}
