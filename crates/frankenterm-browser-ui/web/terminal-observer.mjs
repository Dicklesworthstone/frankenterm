// Explicit raw-screen observation. Every finite response is applied by the
// shared Rust terminal model before presentation. This owner sends only Hello;
// it never sends input, geometry changes, control requests or delivery ACKs.
import { createListenerScope } from "./pane-output.mjs";

export const NATIVE_RESPONSE_MAX_BYTES = 4 * 1024 * 1024 + 16 * 1024;
const INVENTORY_MAX_BYTES = 256 * 1024;
const FRAME_MAX_BYTES = 256 * 1024;
const REQUEST_MS = 5_000;
const RETRY_LIMIT = 3;
const SCHEMA = "ft.native-observer.v1";
const PROTOCOL = "ft.terminal.v1";
const encoder = new TextEncoder();
const exactId = value => typeof value === "string" && /^[A-Za-z0-9_.:-]{1,128}$/.test(value);
const decimal = value => typeof value === "string" && /^(?:0|[1-9][0-9]{0,19})$/.test(value)
  && BigInt(value) <= 18_446_744_073_709_551_615n;
const sameIdentity = (a, b) => a?.host === b?.host && a?.pane === b?.pane && a?.incarnation === b?.incarnation;
const sameScope = (a, b) => sameIdentity(a?.identity, b?.identity) && a?.epoch === b?.epoch;
const assetFromModule = () => new URL(import.meta.url).pathname.split("/").at(-2);

class ObserverError extends Error {
  constructor(code) { super(code); this.code = code; }
}
const fail = code => { throw new ObserverError(code); };

function decodeObject(text, maxBytes = FRAME_MAX_BYTES) {
  if (typeof text !== "string" || text.length > maxBytes || encoder.encode(text).length > maxBytes) fail("invalid");
  try { return JSON.parse(text); } catch (_) { fail("invalid"); }
}

// The limit covers decompressed bytes received from Fetch, independently of
// Content-Length. Abort also cancels a reader that never resolves another read.
async function boundedJson(response, limit, signal) {
  const length = response.headers.get("content-length");
  if (length !== null && (!/^[0-9]+$/.test(length) || BigInt(length) > BigInt(limit))) {
    void response.body?.cancel().catch(() => {});
    fail("large");
  }
  if (!response.body?.getReader) fail("invalid");
  const reader = response.body.getReader();
  const decoder = new TextDecoder("utf-8", { fatal: true });
  let total = 0;
  const parts = [];
  let part = "";
  const cancel = () => { void reader.cancel().catch(() => {}); };
  signal.addEventListener("abort", cancel, { once: true });
  try {
    while (true) {
      if (signal.aborted) fail("cancelled");
      let chunk;
      try { chunk = await reader.read(); }
      catch (_) { fail(signal.aborted ? "cancelled" : "transport"); }
      const { done, value } = chunk;
      if (signal.aborted) fail("cancelled");
      if (done) break;
      if (!(value instanceof Uint8Array) || value.length > limit - total) fail("large");
      total += value.length;
      try { part += decoder.decode(value, { stream: true }); }
      catch (_) { fail("invalid"); }
      if (part.length >= 64 * 1024) { parts.push(part); part = ""; }
    }
    let reply;
    try {
      parts.push(part + decoder.decode());
      reply = JSON.parse(parts.join(""));
    } catch (_) { fail("invalid"); }
    if (reply?.ok !== true || reply.data?.schema !== SCHEMA) fail("invalid");
    return reply.data;
  } finally {
    signal.removeEventListener("abort", cancel);
    cancel();
  }
}

function inventory(data, asset) {
  if (!/^[0-9a-f]{64}$/.test(asset) || data.asset !== asset) fail("asset");
  if (!exactId(data.host) || !Array.isArray(data.panes) || data.panes.length > 256
      || data.refresh_ms !== 500 || !Number.isSafeInteger(data.max_response_bytes)
      || data.max_response_bytes < 1 || data.max_response_bytes > NATIVE_RESPONSE_MAX_BYTES) fail("invalid");
  const ids = new Set(), panes = new Set();
  for (const item of data.panes) {
    const identity = item?.identity;
    if (!decimal(item?.pane_id) || !sameIdentity(identity, { ...identity, host: data.host })
        || !exactId(identity?.host) || !exactId(identity?.pane) || !exactId(identity?.incarnation)
        || ids.has(item.pane_id) || panes.has(identity.pane)) fail("invalid");
    ids.add(item.pane_id); panes.add(identity.pane);
  }
  return { host: data.host, asset, refreshMs: data.refresh_ms, maxBytes: data.max_response_bytes,
    panes: data.panes.map(item => ({ pane_id: item.pane_id, identity: { ...item.identity } })) };
}

// Each call owns a fresh Rust model. No advertised sequence or partial snapshot
// becomes a screen; the final applied outcome and model metadata must agree.
export function applyNativeSnapshot(client, data, target, helloId, checkpoint = () => 0) {
  if (data?.schema !== SCHEMA || !Array.isArray(data.frames)
      || data.frames.length < 5 || data.frames.length > 132) fail("invalid");
  const bytes = value => {
    if (typeof value !== "string" || value.length > FRAME_MAX_BYTES) fail("large");
    const result = encoder.encode(value);
    if (result.length > FRAME_MAX_BYTES) fail("large");
    return result;
  };
  checkpoint();
  client.acceptWelcome(bytes(data.frames[0]));
  const offered = decodeObject(client.decodeServer(bytes(data.frames[1])));
  const sub = offered?.message?.payload;
  if (offered?.message?.type !== "subscribed" || !sameIdentity(sub?.scope?.identity, target.identity)
      || !decimal(sub?.scope?.epoch) || !decimal(sub?.sequence) || sub.request_id !== helloId) fail("identity");
  const scope = sub.scope, scopeJson = JSON.stringify(scope);
  client.bindScope(scopeJson, JSON.stringify(sub.dimensions), sub.sequence);
  let applied = null;
  for (let i = 2; i < data.frames.length; i++) {
    checkpoint();
    const frame = bytes(data.frames[i]);
    const checked = decodeObject(client.decodeServer(frame));
    const expected = i === 2 ? "snapshot_start" : i === data.frames.length - 1 ? "snapshot_end" : "snapshot_chunk";
    if (checked?.message?.type !== expected || !sameScope(checked.message.payload?.scope, scope)) fail("identity");
    const outcome = decodeObject(client.applyServer(frame, checkpoint()));
    if (!sameScope(outcome.scope, scope) || outcome.type !== (expected === "snapshot_end" ? "applied" : "staged")) fail("invalid");
    if (expected === "snapshot_end") applied = outcome.sequence;
  }
  const metadata = decodeObject(client.screenMetadata(scopeJson));
  const dims = metadata?.dimensions;
  if (!sameScope(metadata?.scope, scope) || metadata.applied_sequence !== applied || !decimal(applied)
      || metadata.recovery !== null || metadata.pending_chunks !== 0
      || !Number.isInteger(dims?.columns) || !Number.isInteger(dims?.rows)
      || dims.columns < 1 || dims.columns > 512 || dims.rows < 1 || dims.rows > 512
      || dims.columns * dims.rows > 65_536) fail("invalid");
  const rows = [];
  let retainedBytes = 0;
  for (let row = 0; row < dims.rows; row++) {
    checkpoint();
    const encoded = client.screenRow(scopeJson, row);
    retainedBytes += typeof encoded === "string" ? encoder.encode(encoded).length : FRAME_MAX_BYTES + 1;
    if (retainedBytes > 8 * 1024 * 1024) fail("large");
    const page = decodeObject(encoded);
    if (!sameScope(page?.scope, scope) || page.sequence !== applied || page.line?.row !== row
        || !Array.isArray(page.line.cells) || page.line.cells.length !== dims.columns) fail("invalid");
    rows.push(page.line);
  }
  checkpoint();
  return { metadata, rows, paneId: target.pane_id };
}

export function createNativeObserver({
  apiRoot, fetchImpl = globalThis.fetch, sessionEpoch, asset = assetFromModule(),
  loadClient = async () => {
    const module = await import("./pkg/ft_fleet_viewer.js");
    await module.default();
    return module.TerminalWireClient;
  },
  makeId = () => globalThis.crypto.randomUUID(),
  now = () => globalThis.performance.now(),
  setTimer = globalThis.setTimeout, clearTimer = globalThis.clearTimeout,
  onInventory = () => {}, onScreen = () => {}, onClear = () => {}, onStatus = () => {},
} = {}) {
  let active = false, disposed = false, generation = 0, pending = null, timer = null;
  let known = null, target = null, model = null, clientType = null, failures = 0;
  const authorized = typeof sessionEpoch === "string" && /^[0-9a-f]{32}$/.test(sessionEpoch);
  const status = (state, message) => { if (!disposed) onStatus({ state, message }); };
  const clearModel = () => {
    const old = model; model = null;
    try { old?.free?.(); } catch (_) { /* retired models cannot publish */ }
  };
  function retire() {
    generation++;
    if (timer !== null) clearTimer(timer);
    timer = null;
    pending?.abort(); pending = null;
    clearModel();
    onClear();
  }
  function current(expected) { return active && !disposed && generation === expected; }
  function scheduleRefresh(expected, delay) {
    const scheduled = setTimer(() => {
      if (timer !== scheduled) return;
      timer = null;
      if (current(expected)) void refresh();
    }, delay);
    timer = scheduled;
  }
  async function request(path, init, maxBytes, expected, work) {
    if (!current(expected) || pending) fail("cancelled");
    const controller = new AbortController(); pending = controller;
    const started = now();
    let timedOut = false, receiving = false;
    const cancellation = () => new ObserverError(timedOut && receiving ? "timeout" : "cancelled");
    let abortListener;
    const aborted = new Promise((_, reject) => {
      abortListener = () => reject(cancellation());
      controller.signal.addEventListener("abort", abortListener, { once: true });
    });
    const timeout = setTimer(() => { timedOut = true; controller.abort(); }, REQUEST_MS);
    const checkpoint = () => {
      const time = now();
      if (!current(expected)) fail("cancelled");
      if (controller.signal.aborted) throw cancellation();
      if (!Number.isFinite(time) || time < started) fail("invalid");
      if (time - started >= REQUEST_MS) fail(receiving ? "timeout" : "cancelled");
      return time;
    };
    try {
      return await Promise.race([(async () => {
        checkpoint();
        const requestInit = work ? await work(checkpoint) : init;
        checkpoint();
        receiving = true;
        try {
          let response;
          try {
            response = await fetchImpl(new URL(path, apiRoot), {
              ...requestInit, credentials: "same-origin", cache: "no-store", redirect: "error",
              signal: controller.signal,
              headers: { accept: "application/json", "x-ft-session-epoch": sessionEpoch,
                ...(requestInit?.body ? { "content-type": "application/json" } : {}) },
            });
          } catch (_) {
            if (controller.signal.aborted) throw cancellation();
            fail("transport");
          }
          try { checkpoint(); }
          catch (error) { void response.body?.cancel().catch(() => {}); throw error; }
          if (!response.ok) {
            void response.body?.cancel().catch(() => {});
            fail([429, 503].includes(response.status) ? "busy"
              : [401, 403].includes(response.status) ? "denied"
                : response.status === 410 ? "ended" : response.status === 409 ? "replaced"
                  : response.status === 422 ? "unsupported" : response.status === 404 ? "unavailable" : "network");
          }
          const data = await boundedJson(response, maxBytes, controller.signal);
          checkpoint();
          return { data, checkpoint };
        } finally {
          receiving = false;
        }
      })(), aborted]);
    } finally {
      clearTimer(timeout);
      controller.signal.removeEventListener("abort", abortListener);
      if (pending === controller) pending = null;
    }
  }
  function report(error) {
    const code = error instanceof ObserverError ? error.code : "network";
    const messages = {
      asset: "The native viewer build changed. Reload this page before attaching.",
      denied: "Raw native screen viewing is not authorized for this session.",
      replaced: "This pane registration changed. Load available panes and attach again.",
      ended: "The configured native pane registration ended. The operator must restart the observer and explicitly grant a new attachment.",
      unsupported: "This native screen exceeds the observer’s supported features or finite limits.",
      unavailable: "Native screen viewing is unavailable. The operator must enable it for selected panes.",
      large: "The native screen exceeds this viewer’s bounded snapshot limit.",
      invalid: "The native snapshot could not be validated. Load available panes and attach again.",
      identity: "The native pane identity changed. Load available panes and attach again.",
      network: "The native screen could not be read. Load available panes and attach again.",
      transport: "The native screen could not reconnect. Load available panes and attach again.",
      timeout: "The native screen requests kept timing out. Load available panes and attach again.",
      cancelled: "The native screen request timed out. Load available panes and attach again.",
      busy: "Native snapshot capacity is still busy. Load available panes to try again.",
    };
    status(code === "denied" ? "denied" : "stopped", messages[code] ?? messages.network);
  }
  async function refresh() {
    if (!active || disposed || !target || pending) return;
    const expected = generation, selected = target;
    let candidate = null;
    try {
      const helloId = makeId();
      if (!exactId(helloId)) fail("invalid");
      const hello = { protocol: PROTOCOL, session: null, message: { type: "hello", payload: {
        host: known.host, hello_id: helloId, asset: known.asset,
        required: ["terminal_state", "resource_references"], optional: [],
      } } };
      const path = new URL("terminal/snapshot", apiRoot);
      path.searchParams.set("pane_id", selected.pane_id);
      path.searchParams.set("incarnation", selected.identity.incarnation);
      const result = await request(path, null, known.maxBytes, expected, async checkpoint => {
        clientType ??= Promise.resolve().then(loadClient);
        const attempt = clientType;
        let Client;
        try { Client = await attempt; }
        catch (error) {
          // A transient import failure can recover after an explicit attach.
          // A retired waiter cannot discard a newer attempt's cached promise.
          if (clientType === attempt) clientType = null;
          throw error;
        }
        checkpoint();
        if (typeof Client !== "function") fail("invalid");
        candidate = new Client(encoder.encode(JSON.stringify(hello)));
        model = candidate;
        const body = candidate.helloFrame();
        if (!(body instanceof Uint8Array) || body.length > FRAME_MAX_BYTES) fail("invalid");
        return { method: "POST", body };
      });
      result.checkpoint();
      const screen = applyNativeSnapshot(candidate, result.data, selected, helloId, result.checkpoint);
      result.checkpoint();
      onScreen(screen);
      if (!current(expected)) return;
      failures = 0;
      status("live", `Live native snapshot · read only · pane ${selected.pane_id} · ${screen.metadata.dimensions.columns} × ${screen.metadata.dimensions.rows}`);
      scheduleRefresh(expected, known.refreshMs);
    } catch (error) {
      if (!current(expected)) return;
      onClear();
      // Only transport interruption, a transport deadline, or explicit capacity
      // refusal may retry. Protocol/model/auth failures require a new explicit
      // attachment. Never rediscover or substitute a registration while retrying.
      if (error instanceof ObserverError && ["busy", "transport", "timeout"].includes(error.code)
          && ++failures <= RETRY_LIMIT) {
        status(error.code === "busy" ? "waiting" : "reconnecting", error.code === "busy"
          ? "Native snapshot capacity is busy. Retrying this same pane…"
          : `Native screen disconnected. Reconnecting to this same pane (${failures}/${RETRY_LIMIT})…`);
        scheduleRefresh(expected, 1_000 * 2 ** (failures - 1));
      } else { target = null; known = null; onInventory([]); report(error); }
    } finally {
      if (model === candidate) clearModel();
    }
  }
  return {
    enabled: authorized,
    async list() {
      if (!active || disposed || !authorized) return;
      retire(); target = null; known = null; failures = 0; onInventory([]);
      const expected = generation;
      status("loading", "Loading authorized native panes…");
      try {
        const { data } = await request("terminal/panes", { method: "GET" }, INVENTORY_MAX_BYTES, expected);
        if (!current(expected)) return;
        known = inventory(data, asset);
        onInventory(known.panes);
        status("ready", known.panes.length ? "Choose a native pane and attach to view its raw screen."
          : "No native panes are available under this session’s raw viewing grant.");
      } catch (error) { if (current(expected)) report(error); }
    },
    attach(paneId) {
      if (!active || disposed || !authorized || !known || pending) return;
      const selected = known.panes.find(pane => pane.pane_id === paneId);
      if (!selected) return;
      retire(); target = selected; failures = 0;
      status("connecting", "Reading the selected native screen…");
      void refresh();
    },
    detach() {
      if (disposed) return;
      retire(); target = null;
      status("detached", "Native screen detached. The pane continues running.");
    },
    resume() {
      if (disposed || active) return;
      active = true;
      status("ready", authorized ? "Load available panes to explicitly attach a read-only native view."
        : "Native screen viewing requires an authenticated operator session.");
    },
    suspend() {
      if (disposed) return;
      active = false; retire(); target = null; known = null; onInventory([]);
      status("suspended", "Native screen detached while this page is hidden. Attach again after returning.");
    },
    dispose() {
      if (disposed) return;
      active = false; retire(); target = null; known = null; onInventory([]);
      disposed = true;
    },
  };
}

function terminalColor(color, fallback) {
  if (color?.kind === "default") return fallback;
  if (color?.kind === "rgb" && Array.isArray(color.value) && color.value.length === 3
      && color.value.every(value => Number.isInteger(value) && value >= 0 && value <= 255)) return `rgb(${color.value.join(",")})`;
  if (color?.kind === "indexed" && Number.isInteger(color.value) && color.value >= 0 && color.value < 256) {
    const n = color.value;
    const basic = ["#000000", "#800000", "#008000", "#808000", "#000080", "#800080", "#008080", "#c0c0c0",
      "#808080", "#ff0000", "#00ff00", "#ffff00", "#0000ff", "#ff00ff", "#00ffff", "#ffffff"];
    if (n < 16) return basic[n];
    if (n >= 232) return `rgb(${Array(3).fill(8 + (n - 232) * 10).join(",")})`;
    const value = n - 16, level = index => [0, 95, 135, 175, 215, 255][index];
    return `rgb(${[Math.floor(value / 36), Math.floor(value / 6) % 6, value % 6].map(level).join(",")})`;
  }
  fail("invalid");
}

function validCellText(text) {
  return typeof text === "string" && text.length <= 256 && !/[\u0000-\u001f\u007f-\u009f]/u.test(text);
}

// Native widths determine cell boxes, including the continuation of wide glyphs.
function nativeCellNodes(doc, row, comparableCells, previous) {
  const oldCells = previous && JSON.parse(previous.key);
  let oldSpan = 0;
  const nodes = [];
  for (const [column, cell] of row.cells.entries()) {
    const oldCell = oldCells?.[column];
    const oldNode = oldCell?.width > 0 ? previous.node.children[oldSpan++] : null;
    if (cell.column !== column || ![0, 1, 2].includes(cell.width) || !validCellText(cell.text)) fail("invalid");
    if (cell.width === 0) continue;
    if (oldNode && JSON.stringify(oldCell) === JSON.stringify(comparableCells[column])) {
      nodes.push(oldNode);
      continue;
    }
    const node = doc.createElement("span");
    node.className = `native-terminal-cell native-terminal-width-${cell.width}`;
    const style = cell.style, flags = style?.attributes;
    if (!Number.isInteger(flags) || flags < 0 || flags > 255) fail("invalid");
    let foreground = terminalColor(style.foreground, "#cccccc"), background = terminalColor(style.background, "#0a0a0a");
    if (flags & 16) [foreground, background] = [background, foreground];
    node.style.color = foreground; node.style.backgroundColor = background;
    if (flags & 1) node.style.fontWeight = "bold";
    if (flags & 2) node.style.opacity = "0.6";
    if (flags & 4) node.style.fontStyle = "italic";
    const decorations = [];
    if (style.underline !== "none") decorations.push("underline");
    if (flags & 64) decorations.push("line-through");
    if (flags & 128) decorations.push("overline");
    node.style.textDecorationLine = decorations.join(" ") || "none";
    const underlines = { none: "solid", single: "solid", double: "double", curly: "wavy", dotted: "dotted", dashed: "dashed" };
    if (!Object.hasOwn(underlines, style.underline)) fail("invalid");
    node.style.textDecorationStyle = underlines[style.underline];
    node.style.textDecorationColor = terminalColor(style.underline_color, foreground);
    // Concealed cells remain concealed in native copying/accessibility too.
    node.textContent = flags & 32 ? " ".repeat(cell.width) : cell.text;
    nodes.push(node);
  }
  return nodes;
}

// Leaving retained text attached keeps browser Range endpoints on those nodes.
// Rows may scroll and a changed wide cell can add or remove a visible span.
function reconcileChildren(parent, nodes) {
  const retained = new Set(nodes);
  for (const old of Array.from(parent.children)) {
    if (!retained.has(old)) parent.removeChild(old);
  }
  nodes.forEach((node, index) => {
    const atIndex = parent.children[index];
    if (atIndex !== node) parent.insertBefore(node, atIndex ?? null);
  });
}

// Keep a browser selection anchored to the original text nodes across polls.
// Every publication has a fresh wire epoch. DOM reuse is scoped to the pane
// registration and buffer, and requires identical contents and stable row ID.
export function renderNativeScreen(doc, container, screen, previous = null) {
  const { metadata, rows } = screen;
  const identity = metadata.scope.identity;
  const alternate = metadata.modes?.alternate_screen;
  const columns = metadata.dimensions.columns;
  const reuse = previous && sameIdentity(identity, previous.identity)
    && screen.paneId === previous.paneId && alternate === previous.alternate
    && columns === previous.columns && rows.length === previous.lines.length;
  const previousByRow = reuse && new Map(previous.lines.map(line => [line.stableRow, line]));
  const pendingCells = new Map();
  const lines = rows.map(row => {
    // Keep concealed source text out of the retained presentation cache.
    const cells = row.cells.some(cell => cell.style?.attributes & 32)
      ? row.cells.map(cell => {
        if (!(cell.style?.attributes & 32)) return cell;
        if (!validCellText(cell.text)) fail("invalid");
        return { ...cell, text: "" };
      }) : row.cells;
    const key = JSON.stringify(cells);
    const old = reuse && previousByRow.get(row.stable_row);
    if (old && old.key === key) return old;
    const spans = nativeCellNodes(doc, row, cells, old);
    const node = old ? old.node : doc.createElement("div");
    if (old) pendingCells.set(node, spans);
    else {
      node.className = "native-terminal-row";
      for (const span of spans) node.append(span);
    }
    return { stableRow: row.stable_row, key, node };
  });
  let cursorNode = null, cursorClass = null;
  const cursor = metadata.cursor;
  if (cursor?.visible) {
    if (!["block", "bar", "underline"].includes(cursor.shape)) fail("invalid");
    const cells = rows[cursor.row]?.cells;
    if (!cells || !Number.isInteger(cursor.column) || cursor.column < 0 || cursor.column >= cells.length) fail("invalid");
    let span = 0;
    for (const cell of cells) {
      if (cell.width === 0) continue;
      if (cursor.column < cell.column + cell.width) {
        const line = lines[cursor.row].node;
        cursorNode = (pendingCells.get(line) ?? line.children)[span];
        break;
      }
      span++;
    }
    if (!cursorNode) fail("invalid");
    cursorClass = `native-terminal-cursor-${cursor.shape}`;
  }

  // Build and validate every changed row before touching the live screen.
  for (const [node, spans] of pendingCells) reconcileChildren(node, spans);
  const nodes = lines.map(line => line.node);
  if (!reuse) container.replaceChildren(...nodes);
  else reconcileChildren(container, nodes);
  if (cursorNode !== previous?.cursorNode || cursorClass !== previous?.cursorClass) {
    previous?.cursorNode?.classList.remove(previous.cursorClass);
    cursorNode?.classList.add(cursorClass);
  }
  return { identity, paneId: screen.paneId, alternate, columns, lines, cursorNode, cursorClass };
}

export function mountNativeObserver({ document: doc, ...options }) {
  const listeners = createListenerScope();
  const panel = doc.getElementById("native-observer"), open = doc.getElementById("native-observer-open");
  const list = doc.getElementById("native-observer-panes"), load = doc.getElementById("native-observer-load");
  const attach = doc.getElementById("native-observer-attach"), detach = doc.getElementById("native-observer-detach");
  const close = doc.getElementById("native-observer-close"), status = doc.getElementById("native-observer-status");
  const screen = doc.getElementById("native-observer-screen"), details = doc.getElementById("native-observer-details");
  let active = false, disposed = false, busy = false, attached = false;
  const read = doc.getElementById("native-observer-read"), text = doc.getElementById("native-observer-text");
  const readingStatus = "Reading a fixed snapshot. Return to the live screen for new output.";
  let reading = false;
  let presentation = null;
  const update = () => {
    open.disabled = !active || !observer.enabled;
    load.disabled = !active || busy || !observer.enabled;
    list.disabled = !active || busy || list.children.length === 0;
    attach.disabled = !active || busy || !list.value || attached;
    detach.disabled = !active || !attached;
    read.disabled = !active || !attached || (!presentation && !reading);
    read.textContent = reading ? "Return to live screen" : "Read snapshot as text";
  };
  const observer = createNativeObserver({ ...options,
    onInventory(panes) {
      list.replaceChildren(...panes.map(pane => {
        const option = doc.createElement("option"); option.value = pane.pane_id;
        option.textContent = `Native pane ${pane.pane_id}`;
        return option;
      }));
      list.value = "";
      update();
    },
    onScreen(snapshot) {
      if (reading) return;
      presentation = renderNativeScreen(doc, screen, snapshot, presentation);
      const cursor = snapshot.metadata.cursor;
      details.textContent = `${snapshot.metadata.modes?.alternate_screen ? "Alternate" : "Primary"} screen`
        + (cursor?.visible ? ` · cursor row ${cursor.row + 1}, column ${cursor.column + 1}` : " · cursor hidden");
      screen.hidden = false;
    },
    onClear() {
      reading = false; presentation = null;
      text.textContent = ""; text.hidden = true;
      screen.replaceChildren(); screen.hidden = true; details.textContent = "";
    },
    onStatus(value) {
      busy = ["loading", "connecting"].includes(value.state);
      attached = ["connecting", "live", "waiting", "reconnecting"].includes(value.state);
      const message = reading && value.state === "live" ? readingStatus : value.message;
      if (status.textContent !== message) status.textContent = message;
      update();
    },
  });
  listeners.listen(open, "click", () => {
    if (!active || disposed || !observer.enabled) return;
    panel.showModal();
    load.focus();
  });
  listeners.listen(load, "click", () => { if (active) void observer.list(); });
  listeners.listen(list, "change", update);
  listeners.listen(attach, "click", () => { if (!attach.disabled) observer.attach(list.value); });
  listeners.listen(detach, "click", () => observer.detach());
  listeners.listen(read, "click", () => {
    if (read.disabled) return;
    if (reading) {
      reading = false;
      text.textContent = ""; text.hidden = true; details.textContent = "";
      status.textContent = "Waiting for the next live screen…";
    } else {
      // Use the rendered glyphs. Wide continuations have no node and concealed
      // cells already contain spaces. No raw snapshot history is retained.
      const displayed = presentation.lines.map(({ node }) =>
        Array.from(node.children, cell => cell.textContent).join("")).join("\n");
      // A direction override confined to one terminal cell must not reorder
      // adjacent text when that cell is copied into a plain-text paragraph.
      text.textContent = displayed.replace(/\p{Bidi_Control}/gu, "\uFFFD");
      details.textContent = `Pane ${presentation.paneId} · ${details.textContent}`;
      reading = true; presentation = null;
      screen.replaceChildren(); screen.hidden = true;
      text.hidden = false; status.textContent = readingStatus; text.focus();
    }
    update();
  });
  const closePanel = () => { observer.detach(); if (panel.open) panel.close(); };
  listeners.listen(close, "click", closePanel);
  listeners.listen(panel, "close", () => observer.detach());
  listeners.listen(panel, "cancel", closePanel);
  update();
  return {
    resume() { if (!disposed) { active = true; observer.resume(); update(); } },
    suspend() {
      if (disposed) return;
      active = false; observer.suspend();
      if (panel.open) panel.close();
      update();
    },
    dispose() {
      if (disposed) return;
      active = false; disposed = true; listeners.dispose(); observer.dispose();
      if (panel.open) panel.close();
      status.textContent = ""; update();
    },
  };
}
