import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { limitOriginStreams, mountFleetApp } from "../../crates/frankenterm-browser-ui/web/app.mjs";

const OUTPUT_EPOCH = "0123456789abcdef0123456789abcdef";

test("shell, imported modules, WASM and fonts resolve within one package build", () => {
  const sourceRoot = new URL("../../crates/frankenterm-browser-ui/web/", import.meta.url);
  const html = readFileSync(new URL("index.html", sourceRoot), "utf8");
  const module = readFileSync(new URL("app.mjs", sourceRoot), "utf8");
  const css = readFileSync(new URL("app.css", sourceRoot), "utf8");
  const token = "__FT_UI_BUILD_SHA256__";
  const build = "a".repeat(64);
  const refs = [...html.matchAll(/(?:src|href)="(\.\/[^\"]+)"/g)].map((match) => match[1]);
  assert.equal(refs.length, 4, "font, both stylesheets and module are all build-pinned");
  for (const ref of refs) assert.ok(ref.startsWith(`./${token}/`), ref);
  const imports = [...module.matchAll(/(?:from\s+|import\()"(\.\/[^\"]+)"/g)].map((match) => match[1]);
  assert.ok(imports.includes("./pkg/ft_fleet_viewer.js"));
  assert.ok(imports.includes("./pkg/FrankenTerm.js"));
  const font = css.match(/url\("(\.\/[^\"]+)"\)/)[1];
  for (const page of ["http://localhost:4321/ui/", "https://fleet.example/prefix/ui/"]) {
    const expected = new URL(`./${build}/`, page);
    for (const ref of refs) {
      assert.ok(new URL(ref.replace(token, build), page).href.startsWith(expected.href));
    }
    const app = new URL(`./${build}/app.mjs`, page);
    for (const ref of imports) {
      const resolved = new URL(ref, app);
      assert.ok(resolved.href.startsWith(expected.href), resolved.href);
      if (ref.startsWith("./pkg/")) {
        // wasm-bindgen resolves its matching WASM relative to the glue URL.
        const wasm = new URL(resolved.pathname.endsWith("FrankenTerm.js")
          ? "./FrankenTerm_bg.wasm" : "./ft_fleet_viewer_bg.wasm", resolved);
        assert.ok(wasm.href.startsWith(expected.href), wasm.href);
      }
    }
    const stylesheet = new URL(`./${build}/app.css`, page);
    assert.equal(new URL(font, stylesheet).href, new URL(refs[0].replace(token, build), page).href);
    assert.ok(!new URL("panes", new URL("..", page)).pathname.includes(build), "API stays outside asset namespace");
  }
});

const deltaCursor = (id, pane = "7", paneUuid = null) => paneUuid === null
  ? `delta-v2:${OUTPUT_EPOCH}:pane:${pane}:${id}`
  : `delta-v3:${OUTPUT_EPOCH}:pane:${pane}:capture:${paneUuid}:${id}`;

const flush = async () => { for (let n = 0; n < 60; n++) await Promise.resolve(); };
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};
class Events {
  constructor() { this.listeners = new Map(); }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  removeEventListener(type, fn) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter((listener) => listener !== fn));
  }
  emit(type, values = {}) {
    const event = { type, target: this, prevented: false, preventDefault() { this.prevented = true; }, ...values };
    for (const fn of this.listeners.get(type) ?? []) fn(event);
    return event;
  }
}
class Node extends Events {
  constructor(doc, tag = "div") {
    super(); this.doc = doc; this.tag = tag; this.children = []; this.attrs = {}; this.dataset = {};
    this.value = ""; this.text = ""; this.textWrites = 0; this.disabled = false; this.hidden = false;
    this.clientWidth = 800; this.clientHeight = 480; this.scrollHeight = 480; this.scrollTop = 0;
    this.selectionStart = this.selectionEnd = 0; this.checked = false; this.open = false;
  }
  set textContent(value) { this.text = value; this.textWrites += 1; }
  get textContent() { return this.text; }
  set innerHTML(_) { throw new Error("captured data must stay native text"); }
  setAttribute(key, value) { this.attrs[key] = value; }
  removeAttribute(key) { delete this.attrs[key]; }
  append(...children) { for (const child of children) child.parent = this; this.children.push(...children); }
  remove() {
    if (this.parent) this.parent.children = this.parent.children.filter((child) => child !== this);
    this.parent = null;
  }
  replaceChildren(...children) { this.children = []; this.append(...children); }
  contains(node) { return node === this || this.children.some((child) => child.contains(node)); }
  focus() { if (!this.hidden && !this.disabled) this.doc.activeElement = this; }
  showModal() { this.open = true; }
  close() { this.open = false; this.emit("close"); }
  requestSubmit() { this.emit("submit"); }
  setSelectionRange(start, end) { this.selectionStart = start; this.selectionEnd = end; }
}

function fixture(t, options = {}) {
  const doc = new Events();
  doc.visibilityState = options.hidden ? "hidden" : "visible";
  doc.documentElement = { dataset: {} };
  doc.body = new Node(doc, "body"); doc.activeElement = doc.body;
  doc.fonts = { load: async () => [] };
  doc.createElement = (tag) => new Node(doc, tag);
  const nodes = new Map();
  const html = readFileSync(new URL("../../crates/frankenterm-browser-ui/web/index.html", import.meta.url), "utf8");
  for (const [, tag, attrs, id, rest] of html.matchAll(/<([a-z]+)([^>]*?)\bid="([^"]+)"([^>]*)>/g)) {
    const node = new Node(doc, tag);
    node.disabled = /\bdisabled\b/.test(attrs + rest);
    node.hidden = /\bhidden\b/.test(attrs + rest);
    nodes.set(id, node);
  }
  doc.getElementById = (id) => nodes.get(id);
  const get = (id) => nodes.get(id);
  get("history-mode").value = "phrase"; get("history-limit").value = "50";
  get("history-order").value = "relevance";
  get("pane-output-follow").checked = true;
  if (options.hugeViewport) get("fleet-viewport").clientWidth = get("fleet-viewport").clientHeight = 100_000;
  const host = new Events();
  host.navigator = { locks: options.locks };
  host.location = { href: "https://example.test/prefix/ui/" }; host.devicePixelRatio = 1;
  const selection = { isCollapsed: true, rangeCount: 0, anchorNode: null, focusNode: null,
    removeAllRanges() { this.isCollapsed = true; this.rangeCount = 0; this.anchorNode = this.focusNode = null; } };
  host.getSelection = () => selection;
  const frames = new Map(), timers = new Map(), intervals = new Map();
  let handle = 0;
  const sources = [], requests = [], viewers = [], renderers = [], observers = [], notifications = [];
  class Notification {
    static permission = "granted";
    static async requestPermission() { return Notification.permission; }
    constructor(title, config) { this.title = title; this.config = config; this.closed = false; notifications.push(this); }
    close() { this.closed = true; this.onclose?.(); }
  }
  class Source extends Events {
    static CLOSED = 2;
    constructor(url) { super(); this.url = new URL(url); this.readyState = 1; this.closed = false; sources.push(this); }
    close() { this.closed = true; this.readyState = Source.CLOSED; }
    message(type, frame, lastEventId = "") { this.emit(type, { data: JSON.stringify(frame), lastEventId }); }
  }
  class Viewer {
    constructor(cols, rows) {
      this.size = { cols, rows }; this.resizes = []; this.inputs = []; this.pending = [];
      this.selectedUuid = "a".repeat(32); this.selected = "7"; this.view = "panes"; this.revision = 0; this.dirty = true;
      this.drains = 0; this.bodies = []; this.refreshRequested = false; viewers.push(this);
    }
    init() { if (options.modelInitFailure) throw new Error("private WASM failure"); }
    setTime() { this.dirty = true; }
    resize(cols, rows) { this.size = { cols, rows }; this.resizes.push(this.size); this.dirty = true; return true; }
    step() {
      if (this.failStep) throw new Error("private model trap");
      for (const input of this.pending.splice(0)) {
        if (input.key === "ArrowDown") this.selected = "18446744073709551615";
        if (input.key === "ArrowUp" || input.key === "Home") this.selected = "7";
        if (input.key === "End") this.selected = "42";
        if (input.key === "1") this.view = "panes";
        if (input.key === "2") this.view = "detections";
        if (input.key === "r") this.refreshRequested = true;
      }
      const dirty = this.dirty; this.dirty = false;
      if (dirty) this.revision += 1;
      return dirty;
    }
    screenText() { return this.overrideText ?? `${this.view} frame ${this.revision}\nPane ${this.selected} <not-markup>`; }
    selectedPaneId() { return this.selected; }
    selectedPaneUuid() { return this.selectedUuid; }
    selectedDetectionCapture() { return this.detectionCapture || null; }
    pushEncodedInput(json) { const input = JSON.parse(json); this.inputs.push(input); this.pending.push(input); this.dirty = true; return true; }
    takeFlatPatches() { this.drains += 1; return { cells: new Uint32Array([0, 1, 65, 0]), spans: new Uint32Array([0, 1]) }; }
    takeRefreshRequest() { const requested = this.refreshRequested; this.refreshRequested = false; return requested; }
    ingestPanes(body) { this.bodies.push(["panes", body]); this.dirty = true; }
    ingestEvents(body) { this.bodies.push(["events", body]); this.dirty = true; }
    ingestStreamFrame() { this.dirty = true; }
    setStreamState(state) { this.streamState = state; this.dirty = true; }
    reportError(error) { this.error = error; this.dirty = true; }
  }
  const rendererGate = deferred(), modelGate = deferred(), initGate = deferred(), searchGate = deferred();
  class Renderer {
    constructor() { this.fits = []; this.patches = 0; this.renders = 0; this.destroyed = 0; renderers.push(this); }
    apiContract() { return options.badContract ? { apiLine: "other", apiVersion: "9" }
      : { apiLine: "frankenterm-js", apiVersion: "1.0.0" }; }
    async init() {
      this.initialized = true;
      if (options.rendererFailure === "init") throw new Error("private GPU diagnostics");
      if (options.pendingRendererInit) await initGate.promise;
    }
    fitToContainer(width, height) {
      this.fits.push({ width, height });
      return options.badGeometry ? { cols: 1001, rows: 401 }
        : { cols: Math.max(20, Math.floor(width / 8)), rows: Math.max(4, Math.floor(height / 16)) };
    }
    applyPatchBatchFlat() { this.patches += 1; }
    render() { if (this.failRender) throw new Error("private device loss"); this.renders += 1; }
    destroy() { this.destroyed += 1; }
    input(input) { this.inputQueue = [JSON.stringify(input)]; }
    drainEncodedInputs() { return this.inputQueue?.splice(0) ?? []; }
    drainEncodedInputBytes() { return new Uint8Array(); }
    drainImeCompositionJsonl() { return ""; }
  }
  const viewerModule = { default: async () => {}, FleetViewer: Viewer };
  const rendererModule = { default: async () => {}, FrankenTermWeb: Renderer };
  const fetchImpl = async (url, init) => {
    const request = { url: new URL(url), ...init }; requests.push(request);
    if (request.url.pathname.endsWith("/events/capture") && options.captureReply) return options.captureReply(request);
    if (request.url.pathname.endsWith("/events") && options.detectionHistoryReply) return options.detectionHistoryReply(request);
    if (request.url.pathname.endsWith("/captures/context") && options.contextReply) return options.contextReply(request);
    if (request.url.pathname.endsWith("/search") && options.pendingSearch) return searchGate.promise;
    if (request.url.pathname.endsWith("/search")) return new Response(JSON.stringify({ ok: true, data: {
      results: [{ segment_id: 3, pane_id: 7, pane_uuid: options.searchPaneUuid ?? null, score: -0.5,
        captured_at: 1000, content_len: 6, snippet: "needle", capture_cursor: options.searchCursor ?? deltaCursor("2") }], total: 1,
    } }));
    if (options.pendingSnapshots) return new Promise(() => {});
    if (request.url.pathname.endsWith("/events") && options.eventSnapshot) return new Response(options.eventSnapshot);
    if (request.url.pathname.endsWith("/panes") && options.paneSnapshot) return new Response(options.paneSnapshot);
    if (request.url.pathname.endsWith("/panes") && options.directoryReply) return options.directoryReply();
    return new Response('{"ok":true,"data":[]}');
  };
  const mountOptions = {
    document: doc, window: host, fetchImpl, EventSourceImpl: Source,
    NotificationImpl: options.notifications ? Notification : undefined,
    notificationStorage: null,
    verifyNotificationSession: options.verifyNotificationSession ?? (async () => true),
    loadViewer: () => options.pendingModel ? modelGate.promise : options.modelImportFailure
      ? Promise.reject(new Error("private missing model")) : Promise.resolve(viewerModule),
    loadRenderer: () => options.pendingRenderer ? rendererGate.promise : options.rendererFailure === "import"
      ? Promise.reject(new Error("private missing renderer")) : Promise.resolve(rendererModule),
    requestFrame: (fn) => { const id = ++handle; frames.set(id, fn); return id; },
    cancelFrame: (id) => frames.delete(id),
    setTimer: (fn, delay) => { const id = ++handle; timers.set(id, { fn, delay }); return id; },
    clearTimer: (id) => timers.delete(id),
    setRepeating: (fn, delay) => { const id = ++handle; intervals.set(id, { fn, delay }); return id; },
    clearRepeating: (id) => intervals.delete(id),
    ResizeObserverImpl: options.resizeFallback ? null : class {
      constructor(fn) { this.callback = fn; observers.push(this); }
      observe(node) { this.node = node; }
      disconnect() { this.disconnected = true; }
    },
    now: options.now ?? (() => 10_000),
  };
  const app = mountFleetApp(mountOptions);
  t.after(() => app.dispose());
  const frame = () => {
    assert.equal(frames.size, 1);
    const [id, fn] = frames.entries().next().value; frames.delete(id); fn();
  };
  const openPane = (id = "7") => {
    get("pane-output-id").value = id;
    get("pane-output-form").requestSubmit();
    const source = sources.at(-1);
    const cursor = deltaCursor("0", id);
    source.emit("ready", {
      data: `{"schema":"ft.stream.v1","stream":"deltas","kind":"ready","data":{"pane_id":${id},"resume_after_id":0,"cursor":${JSON.stringify(cursor)}}}`,
      lastEventId: cursor,
    });
  };
  return { app, doc, host, get, nodes, sources, requests, viewers, renderers, frames, timers, intervals, observers,
    remount(overrides = {}) {
      const next = mountFleetApp({ ...mountOptions, loadViewer: async () => viewerModule,
        loadRenderer: async () => rendererModule, ...overrides });
      t.after(() => next.dispose());
      return next;
    },
    selection, frame, openPane, notifications, Notification,
    visibility(state) { doc.visibilityState = state; doc.emit("visibilitychange"); },
    resolveSearch: (response) => searchGate.resolve(response),
    resolveModel: () => modelGate.resolve(viewerModule), rejectModel: () => modelGate.reject(new Error("missing model")),
    resolveRenderer: () => rendererGate.resolve(rendererModule), rejectRenderer: () => rendererGate.reject(new Error("missing renderer")),
    resolveRendererInit: () => initGate.resolve(),
    key: (key, target = get("screen-text"), extra = {}) => host.emit("keydown", { target, key, code: key, ...extra }),
    fleetSources: () => sources.filter((source) => source.url.pathname.endsWith("/stream/events")),
  };
}

test("manual output and real history search work before either WASM import settles", async (t) => {
  const f = fixture(t, { pendingModel: true, pendingRenderer: true });
  assert.equal(f.get("pane-output-submit").disabled, false);
  assert.equal(f.get("history-search-open").disabled, false);
  assert.equal(f.get("pane-output-open").disabled, true);
  assert.equal(f.fleetSources().length, 0);
  f.openPane();
  const source = f.sources.at(-1);
  source.message("delta", { schema: "ft.stream.v1", stream: "deltas", kind: "delta", data: {
    pane_id: 7, segment_id: 1, seq: 0, content: "<script>captured text</script>",
  } }, deltaCursor("1"));
  f.frame();
  assert.equal(f.get("pane-output-text").value, "<script>captured text</script>");
  f.get("history-search-open").emit("click");
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit();
  await flush();
  assert.equal(f.requests[0].url.pathname, "/prefix/search");
  assert.equal(f.get("history-results").children.length, 1);
  assert.match(f.get("history-status").textContent, /1 ranked match/);
  f.rejectModel(); f.rejectRenderer(); await f.app.ready;
  assert.equal(f.doc.documentElement.dataset.viewerMode, "capture-only");
  assert.equal(source.closed, false);
  assert.equal(f.get("pane-output-submit").disabled, false);
  assert.doesNotMatch(f.get("fleet-mode").textContent, /private|missing model/);
  f.get("pane-output-close").emit("click");
  assert.equal(f.doc.activeElement, f.get("pane-output-id"));
});

function historicalDetection({ scoped = false } = {}) {
  const id = "9007199254740993", pane = "9007199254740995", uuid = "b".repeat(32);
  const epoch = "c".repeat(32);
  const cursor = `event-v1:${epoch}:${scoped ? `pane:${pane}` : "all"}:${id}`;
  const body = `{"ok":true,"data":{"observed_at":1700000001000,"total":1,"events":[{` +
    `"id":${id},"pane_id":${pane},"pane_uuid":"${uuid}","event_cursor":"${cursor}",` +
    `"rule_id":"agent.waiting","event_type":"input.required","severity":"warning",` +
    `"confidence":0.9,"detected_at":1700000000000,"matched_text":"<b>stored prompt</b>",` +
    `"annotations":{"triage_state":"needs_review","labels":["review"]}}]}}`;
  const capture = JSON.stringify({ ok: true, data: { event_id: id, event_epoch: epoch,
    pane_id: pane, pane_uuid: uuid, segment_id: "900", captured_at: "1000", content_len: "12",
    capture_cursor: deltaCursor("899", pane) } });
  return { id, pane, uuid, cursor, body, capture };
}

function detectionAction(row) {
  if (row.tag === "button" && row.textContent === "Open triggering output") return row;
  for (const child of row.children) {
    const action = detectionAction(child);
    if (action) return action;
  }
  return null;
}

test("stored detection queries and exact triggering output work without either WASM module", async t => {
  const stored = historicalDetection({ scoped: true });
  const f = fixture(t, { modelImportFailure: true, rendererFailure: "import",
    detectionHistoryReply: () => new Response(stored.body),
    captureReply: () => new Response(stored.capture),
  });
  await f.app.ready; await flush();
  assert.equal(f.doc.documentElement.dataset.viewerMode, "capture-only");
  assert.equal(f.get("detection-history-open").disabled, false);
  assert.equal(f.requests.length, 0);
  f.get("detection-history-open").emit("click"); await flush();
  assert.equal(f.requests.length, 0, "opening a dialog must not issue an implicit query");
  f.get("detection-history-pane").value = stored.pane;
  f.get("detection-history-rule").value = "agent.waiting";
  f.get("detection-history-type").value = "input.required";
  f.get("detection-history-triage").value = "needs_review";
  f.get("detection-history-label").value = "review";
  f.get("detection-history-unhandled").checked = true;
  f.get("detection-history-form").requestSubmit(); await flush();
  assert.equal(f.requests.length, 1);
  const query = f.requests[0];
  assert.equal(query.url.pathname, "/prefix/events");
  assert.equal(query.method ?? "GET", "GET");
  assert.equal(query.credentials, "same-origin");
  assert.equal(query.cache, "no-store");
  assert.deepEqual(Object.fromEntries(query.url.searchParams), { pane_id: stored.pane,
    rule_id: "agent.waiting", event_type: "input.required", triage_state: "needs_review",
    label: "review", unhandled: "true", limit: "100" });
  const results = f.get("detection-history-results");
  assert.equal(results.children.length, 1);
  const action = detectionAction(results.children[0]);
  assert.equal(action.disabled, false);
  action.emit("click"); await flush();
  assert.equal(f.requests.length, 2);
  const capture = f.requests[1];
  assert.equal(capture.url.pathname, "/prefix/events/capture");
  assert.equal(capture.method ?? "GET", "GET");
  assert.deepEqual(Object.fromEntries(capture.url.searchParams), {
    cursor: stored.cursor, pane_id: stored.pane, pane_uuid: stored.uuid,
  });
  assert.equal(f.get("detection-history").open, false);
  assert.equal(f.sources.length, 1, "historical inspection opens only its exact finite capture read");
  const source = f.sources[0];
  assert.equal(source.url.searchParams.get("pane_uuid"), stored.uuid);
  assert.equal(source.url.searchParams.get("cursor"), deltaCursor("899", stored.pane));
  readyPinned(source, "899");
  source.emit("delta", { lastEventId: deltaCursor("900", stored.pane, stored.uuid),
    data: `{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":{` +
      `"pane_id":${stored.pane},"pane_uuid":"${stored.uuid}","segment_id":900,"seq":42,` +
      `"captured_at":1000,"content_len":12,"content":"original row"}}` });
  f.frame();
  assert.equal(f.get("pane-output-text").value, "original row");
  assert.equal(source.closed, true);
  f.get("detection-history-open").emit("click");
  assert.equal(results.children.length, 1);
  assert.equal(f.requests.length, 2, "returning to results must reuse only the bounded admitted query");
});

test("page hiding and session disposal retire detection queries and capture lookup replies", async t => {
  for (const phase of ["query", "capture"]) {
    for (const action of ["hide", "dispose"]) {
      const stored = historicalDetection(), query = deferred(), capture = deferred();
      const f = fixture(t, { modelImportFailure: true, rendererFailure: "import",
        detectionHistoryReply: () => phase === "query" ? query.promise : new Response(stored.body),
        captureReply: () => capture.promise,
      });
      await f.app.ready; await flush();
      f.get("detection-history-open").emit("click");
      f.get("detection-history-rule").value = "agent.waiting";
      f.get("detection-history-label").value = "private-label";
      f.get("detection-history-form").requestSubmit(); await flush();
      if (phase === "capture") {
        detectionAction(f.get("detection-history-results").children[0]).emit("click"); await flush();
      }
      const pending = f.requests.at(-1);
      if (action === "hide") f.visibility("hidden");
      else f.app.dispose();
      assert.equal(pending.signal.aborted, true, `${phase} ${action}`);
      assert.equal(f.get("detection-history").open, false);
      assert.equal(f.get("detection-history-rule").value, "");
      assert.equal(f.get("detection-history-label").value, "");
      assert.equal(f.get("detection-history-results").children.length, 0);
      const requestCount = f.requests.length;
      if (phase === "query") query.resolve(new Response(stored.body));
      else capture.resolve(new Response(stored.capture));
      await flush();
      assert.equal(f.sources.length, 0, "retired detection lookup cannot reopen captured output");
      if (action === "hide") {
        f.visibility("visible"); await flush();
        assert.equal(f.get("detection-history-open").disabled, false);
      } else assert.equal(f.get("detection-history-open").disabled, true);
      assert.equal(f.get("detection-history").open, false);
      assert.equal(f.get("detection-history-results").children.length, 0);
      assert.equal(f.requests.length, requestCount, "resuming the page does not resubmit a private query");
      f.app.dispose();
    }
  }
});

test("the pane directory searches the authenticated inventory and opens exact capture lifetimes without WASM", async (t) => {
  const uuid = "b".repeat(32), id = "18446744073709551615";
  const records = Array.from({ length: 29 }, (_, i) => '{"pane_id":' + i + ',"domain":"other"}');
  records.push('{"pane_id":' + id + ',"pane_uuid":"' + uuid + '","title":"<build log>","domain":"Studio","cwd":"/' + "x".repeat(400) + '/project"}');
  const f = fixture(t, { modelImportFailure: true, rendererFailure: "import",
    paneSnapshot: '{"ok":true,"data":{"panes":[' + records.join(",") + ']}}' });
  await f.app.ready;
  assert.equal(f.requests.length, 0, "directory is loaded on demand");
  f.get("pane-directory-open").emit("click"); await flush();
  assert.equal(f.requests[0].url.pathname, "/prefix/panes");
  assert.equal(f.requests[0].credentials, "same-origin");
  const items = f.get("pane-directory-results");
  assert.equal(items.children.length, 25);
  const stale = items.children[0].children[0];
  assert.equal(stale.disabled, true, "legacy numeric IDs cannot silently attach");
  f.get("pane-directory-next").emit("click");
  assert.equal(items.children.length, 5);
  const oldButton = items.children[4].children[0];
  const search = f.get("pane-directory-query");
  search.value = "PROJECT studio BUILD"; search.emit("input");
  assert.equal(items.children.length, 1);
  assert.match(items.children[0].children[0].textContent, /<build log>/);
  assert.doesNotMatch(items.children[0].children[0].textContent, /project/, "long paths remain searchable past the display limit");
  oldButton.emit("click");
  assert.equal(f.sources.length, 0, "retired results cannot select a capture");
  search.value = "18446744073709551614"; search.emit("input");
  assert.equal(items.children.length, 0);
  search.value = id; search.emit("input");
  items.children[0].children[0].emit("click");
  assert.equal(f.get("pane-directory").open, false);
  assert.equal(items.children.length, 0);
  assert.equal(search.value, "");
  const source = f.sources.at(-1);
  assert.equal(source.url.searchParams.get("pane_id"), id);
  assert.equal(source.url.searchParams.get("pane_uuid"), uuid);
  assert.equal(source.url.searchParams.get("recent"), "32");
});

test("remote directory opens the bound capture and disables missing or malformed bindings", async (t) => {
  const uuid = "a".repeat(32), raw = "b".repeat(32), id = "4611686018427387911";
  const records = ['{"pane_id":' + id + ',"pane_uuid":"distributed:build:7:' + raw + '","capture_uuid":"' + uuid + '"}',
    '{"pane_id":4611686018427387912,"pane_uuid":"distributed:build:8:' + raw + '"}',
    '{"pane_id":4611686018427387913,"pane_uuid":"distributed:build:9:' + raw + '","capture_uuid":' + JSON.stringify(uuid + "\n") + '}',
    '{"pane_id":4611686018427387914,"pane_uuid":"distributed:build:10:' + raw + '","capture_uuid":' + JSON.stringify(uuid + "\t") + '}'];
  const f = fixture(t, { modelImportFailure: true, rendererFailure: "import",
    paneSnapshot: '{"ok":true,"data":{"panes":[' + records.join(",") + ']}}' });
  await f.app.ready;
  f.get("pane-directory-open").emit("click"); await flush();
  const rows = f.get("pane-directory-results").children;
  for (const row of rows.slice(1)) assert.equal(row.children[0].disabled, true);
  rows[0].children[0].emit("click");
  const url = f.sources.at(-1).url;
  assert.equal(url.searchParams.get("pane_id"), id);
  assert.equal(url.searchParams.get("pane_uuid"), uuid);
  assert.equal(url.searchParams.get("recent"), "32");
});

test("directory retirement fences late responses and never attaches an ambiguous registration", async (t) => {
  const pending = deferred();
  let response = pending.promise;
  const f = fixture(t, { pendingModel: true, pendingRenderer: true, directoryReply: () => response });
  f.get("pane-directory-open").emit("click");
  const first = f.requests.at(-1);
  f.visibility("hidden");
  assert.equal(first.signal.aborted, true);
  assert.equal(f.get("pane-directory").open, false);
  f.visibility("visible");
  const body = id => JSON.stringify({ ok: true, data: { panes: [{ pane_id: id,
    pane_uuid: "a".repeat(32), title: "private" }] } });
  response = Promise.resolve(new Response(body(8)));
  f.get("pane-directory-open").emit("click"); await flush();
  pending.resolve(new Response(body(7))); await flush();
  const items = f.get("pane-directory-results");
  assert.match(items.children[0].children[0].textContent, /Pane 8/);
  const old = items.children[0].children[0];
  response = Promise.resolve(new Response('{"ok":true,"data":{"panes":[{"pane_id":8},{"pane_id":8}]}}'));
  f.get("pane-directory-refresh").emit("click"); await flush();
  assert.equal(items.children.length, 0);
  assert.match(f.get("pane-directory-status").textContent, /could not be loaded/);
  old.emit("click");
  assert.equal(f.sources.length, 0);
  f.app.dispose();
  assert.equal(f.get("pane-directory-open").disabled, true);
  f.get("pane-directory-open").emit("click");
  assert.equal(f.get("pane-directory").open, false);
});


test("the pane directory preserves omissions through searching and opens only returned identities", async (t) => {
  const uuid = "a".repeat(32);
  const f = fixture(t, { modelImportFailure: true, rendererFailure: "import",
    paneSnapshot: JSON.stringify({ ok: true, data: {
      total: 5000, returned: 1, omitted: 4999, truncated: true,
      panes: [{ pane_id: 7, pane_uuid: uuid, title: "recent worker", domain: "local" }],
    } }),
  }); await f.app.ready;
  f.get("pane-directory-open").emit("click"); await flush();
  const status = f.get("pane-directory-status"), query = f.get("pane-directory-query");
  assert.match(status.textContent, /Showing 1–1 of 1/);
  assert.match(status.textContent, /4999 recorded panes omitted/);
  query.value = "older worker"; query.emit("input");
  assert.match(status.textContent, /No panes match in the loaded inventory/);
  assert.match(status.textContent, /4999 recorded panes omitted.*Search captured history/);
  assert.equal(f.get("pane-directory-results").children.length, 0);
  query.value = "7"; query.emit("input");
  f.get("pane-directory-results").children[0].children[0].emit("click");
  assert.equal(f.sources.at(-1).url.searchParams.get("pane_id"), "7");
  assert.equal(f.sources.at(-1).url.searchParams.get("pane_uuid"), uuid);
});

test("all omitted inventory retains exact counts and never claims that no panes were recorded", async (t) => {
  const f = fixture(t, { modelImportFailure: true, rendererFailure: "import",
    paneSnapshot: '{"ok":true,"data":{"total":9007199254740995,"returned":0,"omitted":9007199254740995,"truncated":true,"panes":[]}}',
  }); await f.app.ready;
  f.get("pane-directory-open").emit("click"); await flush();
  const status = f.get("pane-directory-status").textContent;
  assert.match(status, /No recorded panes fit this inventory's limits/);
  assert.match(status, /9007199254740995 recorded panes omitted/);
  assert.doesNotMatch(status, /No panes have been recorded/);
  assert.equal(f.get("pane-directory-results").children.length, 0);
  assert.equal(f.get("pane-directory-previous").disabled, true);
  assert.equal(f.get("pane-directory-next").disabled, true);
});

test("the directory rejects inconsistent inventory metadata before exposing any row", async (t) => {
  const valid = { total: 3, returned: 1, omitted: 2, truncated: true,
    panes: [{ pane_id: 7, pane_uuid: "a".repeat(32), title: "must not appear" }] };
  for (const [field, value] of [["total", 0], ["returned", 2], ["omitted", 1], ["truncated", false], ["total", "3"], ["total", -1]]) {
    const f = fixture(t, { modelImportFailure: true, rendererFailure: "import",
      paneSnapshot: JSON.stringify({ ok: true, data: { ...valid, [field]: value } }),
    }); await f.app.ready;
    f.get("pane-directory-open").emit("click"); await flush();
    assert.equal(f.get("pane-directory-results").children.length, 0, field);
    assert.match(f.get("pane-directory-status").textContent, /could not be loaded/);
    assert.equal(f.sources.length, 0);
  }
});

test("the inspector scopes full-history search to its admitted capture without a fleet model", async t => {
  const uuid = "b".repeat(32);
  for (const replaced of [false, true]) {
    const f = fixture(t, { pendingModel: true, searchPaneUuid: uuid,
      searchCursor: replaced ? deltaCursor("2").replace(OUTPUT_EPOCH, "d".repeat(32)) : deltaCursor("2") });
    f.host.location.hash = `#watch/${OUTPUT_EPOCH}/7/${uuid}`;
    f.host.emit("hashchange");
    const source = f.sources.at(-1);
    const action = f.get("pane-output-search-capture");
    assert.equal(action.disabled, true, "the link alone is insufficient to authorize its search scope");
    const cursor = deltaCursor("0", "7", uuid);
    source.message("ready", { schema: "ft.stream.v1", stream: "deltas", kind: "ready",
      data: { pane_id: 7, pane_uuid: uuid, recent_segments: 32, resume_after_id: 0, cursor } }, cursor);
    f.frame();
    assert.equal(action.disabled, false);
    f.get("pane-output-search").value = "needle";
    f.get("history-since").value = "2020-01-01T12:00";
    action.emit("click");
    assert.equal(f.get("history-search").open, true);
    assert.equal(f.get("history-query").value, "needle");
    assert.equal(f.get("history-pane").readOnly, true);
    assert.equal(f.get("history-since").value, "");
    f.get("history-search-form").requestSubmit(); await flush();
    const query = f.requests.at(-1).url.searchParams;
    assert.equal(query.get("pane_id"), "7");
    assert.equal(query.get("pane_uuid"), uuid);
    assert.equal(query.get("q"), '"needle"');
    assert.equal(f.get("history-results").children.length, replaced ? 0 : 1);
    if (replaced) assert.match(f.get("history-status").textContent, /capture database changed/);
    f.get("history-close").emit("click");
    f.openPane("8"); f.frame();
    assert.equal(action.disabled, true, "a numeric-only pane selection cannot inherit the former capture identity");
  }
});

test("selected capture search stays bound across later fleet selection and lifetime changes", async (t) => {
  const uuid = "a".repeat(32);
  const f = fixture(t, { searchPaneUuid: uuid }); await f.app.ready; await flush();
  const sourceCount = f.sources.length;
  assert.equal(f.get("history-search-selected").disabled, false);
  f.get("history-search-selected").emit("click");
  assert.equal(f.get("history-search").open, true);
  assert.equal(f.get("history-pane").value, "7");
  assert.equal(f.get("history-pane").readOnly, true);
  f.viewers[0].selected = "42";
  f.viewers[0].selectedUuid = "b".repeat(32);
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit(); await flush();
  const search = f.requests.find((request) => request.url.pathname.endsWith("/search"));
  assert.equal(search.url.searchParams.get("pane_id"), "7");
  assert.equal(search.url.searchParams.get("pane_uuid"), uuid);
  assert.equal(f.get("history-results").children.length, 1);
  assert.equal(f.sources.length, sourceCount, "search does not attach or mutate a terminal");
  f.get("history-scope-clear").emit("click");
  f.get("history-search-form").requestSubmit(); await flush();
  const broad = f.requests.filter((request) => request.url.pathname.endsWith("/search")).at(-1);
  assert.equal(broad.url.searchParams.has("pane_uuid"), false);
  assert.equal(broad.url.searchParams.has("pane_id"), false);
});

test("capture search requires a known identity and is retired with page and session ownership", async (t) => {
  const f = fixture(t, { pendingModel: true, pendingRenderer: true });
  assert.equal(f.get("history-search-selected").disabled, true);
  f.get("history-search-selected").emit("click");
  assert.equal(f.get("history-search").open, false);
  f.resolveModel(); f.resolveRenderer(); await f.app.ready; await flush();
  for (const [paneId, paneUuid] of [["7", null], ["7", "A".repeat(32)], ["9223372036854775808", "a".repeat(32)]]) {
    f.viewers[0].selected = paneId; f.viewers[0].selectedUuid = paneUuid; f.viewers[0].dirty = true;
    f.frame();
    assert.equal(f.get("history-search-selected").disabled, true);
    f.get("history-search-selected").emit("click");
    assert.equal(f.get("history-search").open, false);
  }
  f.viewers[0].selected = "7"; f.viewers[0].selectedUuid = "a".repeat(32); f.viewers[0].dirty = true;
  f.frame();
  f.get("history-search-selected").emit("click");
  assert.equal(f.get("history-pane").readOnly, true);
  f.visibility("hidden");
  assert.equal(f.get("history-search").open, false);
  assert.equal(f.get("history-pane").readOnly, false);
  assert.equal(f.get("history-search-selected").disabled, true);
  f.get("history-search-selected").emit("click");
  assert.equal(f.get("history-search").open, false);
  f.visibility("visible");
  f.get("history-search-selected").emit("click");
  f.app.dispose();
  assert.equal(f.get("history-search-selected").disabled, true);
  assert.doesNotMatch(f.get("history-scope").textContent, /aaaaaaaa/);
  f.get("history-search-selected").emit("click");
  assert.equal(f.get("history-search").open, false);
});

test("an attributed search hit fences historical inspection against another capture reusing the pane", async (t) => {
  const uuid = "a".repeat(32);
  const f = fixture(t, { searchPaneUuid: uuid }); await f.app.ready; await flush();
  f.get("history-search-selected").emit("click");
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit(); await flush();
  f.get("history-results").children[0].children[2].emit("click");
  const source = f.sources.at(-1);
  assert.equal(source.url.searchParams.get("pane_uuid"), uuid);
  const cursor = deltaCursor("2", "7", uuid);
  source.message("ready", { schema: "ft.stream.v1", stream: "deltas", kind: "ready",
    data: { pane_id: 7, pane_uuid: uuid, gap_scope: "unavailable", resume_after_id: 2, cursor } }, cursor);
  source.message("delta", { schema: "ft.stream.v1", stream: "deltas", kind: "delta",
    data: { pane_id: 7, pane_uuid: "b".repeat(32), segment_id: 3, seq: 0,
      captured_at: 1000, content_len: 6, content: "needle" } }, deltaCursor("3", "7", uuid));
  f.frame();
  assert.equal(source.closed, true);
  assert.equal(f.get("pane-output-text").value, "");
  assert.match(f.get("pane-output-status").textContent, /identity changed|unavailable/i);
});

test("a ranked history result carries its epoch through the panel into one finite capture read", async (t) => {
  const f = fixture(t); await f.app.ready; await flush();
  f.get("history-search-open").emit("click");
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit();
  await flush();
  const item = f.get("history-results").children[0];
  assert.equal(item.children[2].textContent, "Open captured segment");
  item.children[2].emit("click");
  const source = f.sources.at(-1);
  const cursor = deltaCursor("2");
  assert.equal(source.url.pathname, "/prefix/stream/deltas");
  assert.equal(source.url.searchParams.get("pane_id"), "7");
  assert.equal(source.url.searchParams.get("cursor"), cursor);
  assert.equal(source.url.searchParams.has("since_id"), false);
  source.message("ready", { schema: "ft.stream.v1", stream: "deltas", kind: "ready",
    data: { pane_id: 7, resume_after_id: 2, cursor } }, cursor);
  source.message("delta", { schema: "ft.stream.v1", stream: "deltas", kind: "delta",
    data: { pane_id: 7, segment_id: 3, seq: 0, captured_at: 1000, content_len: 6, content: "needle" } }, deltaCursor("3"));
  f.frame();
  assert.equal(f.get("pane-output-text").value, "needle");
  assert.match(f.get("pane-output-status").textContent, /Historical capture loaded/);
  assert.equal(source.closed, true);
});

test("renderer import failure leaves one live fleet model with native exact-pane navigation", async (t) => {
  const f = fixture(t, { rendererFailure: "import" }); await f.app.ready; await flush(); f.frame();
  assert.equal(f.viewers.length, 1); assert.equal(f.fleetSources().length, 1);
  assert.equal(f.get("terminal").hidden, true);
  assert.equal(f.get("screen-text").className, "fleet-text");
  assert.match(f.get("screen-text").textContent, /panes frame/);
  f.get("fleet-next").emit("click");
  assert.deepEqual(f.viewers[0].inputs.at(-1), { kind: "key", phase: "down", key: "ArrowDown", code: "", mods: 0, repeat: false });
  assert.match(f.get("fleet-selection").textContent, /18446744073709551615/);
  assert.equal(f.key("Enter").prevented, true);
  const source = f.sources.at(-1);
  assert.equal(source.url.pathname, "/prefix/stream/deltas");
  assert.equal(source.url.searchParams.get("pane_id"), "18446744073709551615");
  f.get("pane-output-close").emit("click");
  assert.equal(f.doc.activeElement, f.get("screen-text"));
  f.viewers[0].selectedUuid = undefined;
  f.key("Enter");
  assert.equal(f.sources.at(-1), source);
  assert.match(f.get("pane-output-hint").textContent, /verified capture identity/);
  f.get("fleet-events").emit("click");
  assert.match(f.get("screen-text").textContent, /detections frame/);
  assert.equal(f.fleetSources().length, 1);
});

test("GPU initialization and API-contract failures release the candidate and keep text usable", async (t) => {
  for (const options of [{ rendererFailure: "init" }, { badContract: true }]) {
    const f = fixture(t, options); await f.app.ready;
    assert.equal(f.renderers[0].destroyed, 1);
    assert.equal(f.doc.documentElement.dataset.viewerMode, "text");
    assert.match(f.get("fleet-mode").textContent, /Canvas rendering is unavailable/);
    assert.doesNotMatch(f.get("fleet-mode").textContent, /private GPU/);
    f.get("fleet-last").emit("click");
    assert.match(f.get("fleet-selection").textContent, /Selected pane 42/);
    assert.equal(f.get("history-search-open").disabled, false);
  }
});

test("model import or initialization failure leaves manual inspection available without a fleet source", async (t) => {
  for (const options of [{ modelImportFailure: true }, { modelInitFailure: true }]) {
    const f = fixture(t, options); await f.app.ready;
    assert.equal(f.doc.documentElement.dataset.viewerMode, "capture-only");
    assert.equal(f.fleetSources().length, 0);
    assert.equal(f.renderers.length, 0);
    assert.equal(f.get("fleet-next").disabled, true);
    assert.equal(f.get("pane-output-open").disabled, true);
    f.openPane("42");
    assert.equal(f.sources.at(-1).url.searchParams.get("pane_id"), "42");
    f.get("history-search-open").emit("click");
    assert.equal(f.get("history-search").open, true);
  }
});

test("a late canvas attaches with a full resize repaint and preserves the one model and stream", async (t) => {
  const f = fixture(t, { pendingRenderer: true }); await flush();
  assert.equal(f.doc.documentElement.dataset.viewerMode, "text");
  f.get("fleet-next").emit("click");
  f.get("pane-output-id").focus();
  const model = f.viewers[0], source = f.fleetSources()[0], resizes = model.resizes.length;
  f.resolveRenderer(); await f.app.ready;
  assert.equal(f.doc.documentElement.dataset.viewerMode, "canvas");
  assert.equal(f.viewers.length, 1); assert.equal(f.viewers[0], model);
  assert.equal(f.fleetSources().length, 1); assert.equal(f.fleetSources()[0], source);
  assert.equal(model.selected, "18446744073709551615");
  assert.ok(model.resizes.length > resizes);
  assert.ok(f.renderers[0].patches > 0); assert.ok(f.renderers[0].renders > 0);
  assert.equal(f.doc.activeElement, f.get("pane-output-id"));
});

test("late rendering keeps an active text reader in place until an explicit canvas toggle", async (t) => {
  const f = fixture(t, { pendingRenderer: true }); await flush();
  f.get("screen-text").focus();
  f.resolveRenderer(); await f.app.ready;
  assert.equal(f.doc.documentElement.dataset.viewerMode, "text");
  assert.equal(f.doc.activeElement, f.get("screen-text"));
  assert.equal(f.get("fleet-text-toggle").disabled, false);
  f.get("fleet-text-toggle").focus();
  f.get("fleet-text-toggle").emit("click");
  assert.equal(f.doc.documentElement.dataset.viewerMode, "canvas");
  assert.equal(f.doc.activeElement, f.get("fleet-text-toggle"));
  f.get("fleet-text-toggle").emit("click");
  assert.equal(f.doc.documentElement.dataset.viewerMode, "text");
  assert.equal(f.fleetSources().length, 1);
});

test("device loss during painting preserves live text, focus and existing network ownership", async (t) => {
  const f = fixture(t); await f.app.ready; await flush();
  const source = f.fleetSources()[0];
  f.get("terminal").focus();
  f.renderers[0].failRender = true; f.viewers[0].dirty = true; f.frame();
  assert.equal(f.doc.documentElement.dataset.viewerMode, "text");
  assert.equal(f.renderers[0].destroyed, 1);
  assert.equal(f.doc.activeElement, f.get("screen-text"));
  assert.equal(source.closed, false); assert.equal(f.fleetSources().length, 1);
  assert.match(f.get("screen-text").textContent, /Pane 7/);
  f.get("fleet-next").emit("click");
  assert.match(f.get("screen-text").textContent, /18446744073709551615/);
});

test("pagehide during imports prevents late startup from opening streams; pageshow has one owner", async (t) => {
  const f = fixture(t, { pendingModel: true, pendingRenderer: true, pendingSnapshots: true });
  f.host.emit("pagehide");
  assert.equal(f.frames.size, 0);
  f.resolveModel(); f.resolveRenderer(); await f.app.ready;
  assert.equal(f.sources.length, 0); assert.equal(f.requests.length, 0);
  assert.equal(f.frames.size, 0); assert.equal(f.intervals.size, 0);
  f.host.emit("pageshow"); f.host.emit("pageshow"); await flush();
  assert.equal(f.fleetSources().length, 1); assert.equal(f.frames.size, 1); assert.equal(f.intervals.size, 1);
  assert.equal(f.requests.length, 2);
  f.host.emit("pagehide"); await flush();
  assert.ok(f.requests.every((request) => request.signal.aborted));
  assert.equal(f.fleetSources()[0].closed, true);
  assert.equal(f.frames.size, 0); assert.equal(f.intervals.size, 0); assert.equal(f.timers.size, 0);
  f.host.emit("pageshow"); f.host.emit("pageshow"); await flush();
  assert.equal(f.fleetSources().length, 2);
  assert.equal(f.fleetSources().filter((source) => !source.closed).length, 1);
  assert.equal(f.frames.size, 1); assert.equal(f.intervals.size, 1);
});

test("pagehide while GPU initialization awaits cannot restart a suspended fleet", async (t) => {
  const f = fixture(t, { pendingRendererInit: true }); await flush();
  assert.equal(f.fleetSources().length, 1);
  f.host.emit("pagehide");
  f.resolveRendererInit(); await f.app.ready;
  assert.equal(f.fleetSources().length, 1); assert.equal(f.fleetSources()[0].closed, true);
  assert.equal(f.frames.size, 0); assert.equal(f.intervals.size, 0);
  f.host.emit("pageshow");
  assert.equal(f.fleetSources().length, 2);
  assert.ok(f.renderers[0].patches > 0);
});

test("native copying holds text steady while draining model frames, then resumes the latest frame", async (t) => {
  const f = fixture(t, { rendererFailure: "import" }); await f.app.ready; await flush(); f.frame();
  const text = f.get("screen-text"), model = f.viewers[0];
  Object.assign(f.selection, { isCollapsed: false, rangeCount: 1, anchorNode: text, focusNode: text });
  f.doc.emit("selectionchange");
  const before = text.textContent, writes = text.textWrites, drains = model.drains;
  model.dirty = true; f.frame();
  assert.equal(text.textContent, before); assert.equal(text.textWrites, writes);
  assert.ok(model.drains > drains);
  assert.match(f.get("fleet-mode").textContent, /held steady/);
  f.selection.removeAllRanges(); f.doc.emit("selectionchange");
  assert.notEqual(text.textContent, before);
  assert.doesNotMatch(f.get("fleet-mode").textContent, /held steady/);
});

test("text mode preserves native shortcuts, composition, Shift selection, Tab and control focus", async (t) => {
  const f = fixture(t, { rendererFailure: "import" }); await f.app.ready;
  for (const [key, target, extra] of [
    ["Tab"], ["c", undefined, { ctrlKey: true }], ["a", undefined, { metaKey: true }],
    ["ArrowDown", undefined, { shiftKey: true }], ["ArrowDown", undefined, { isComposing: true }],
    ["2", f.get("pane-output-id")], ["ArrowUp", f.get("pane-output-text")], ["PageDown"],
  ]) assert.equal(f.key(key, target, extra).prevented, false);
  assert.equal(f.viewers[0].inputs.length, 0);
  assert.equal(f.key("ArrowDown").prevented, true);
  assert.deepEqual(f.viewers[0].inputs.at(-1), { kind: "key", phase: "down", key: "ArrowDown", code: "ArrowDown", mods: 0, repeat: false });
  assert.equal(f.key("Enter", undefined, { repeat: true }).prevented, true);
  assert.equal(f.sources.length, 1, "a repeated Enter must not open output");
});

test("fleet geometry stays bounded and an invalid canvas geometry falls back to readable text", async (t) => {
  for (const options of [{ hugeViewport: true }, { hugeViewport: true, badGeometry: true },
    { hugeViewport: true, rendererFailure: "import" }]) {
    const f = fixture(t, options); await f.app.ready;
    assert.ok(f.viewers[0].resizes.every(({ cols, rows }) => cols <= 240 && rows <= 100));
    assert.ok(f.renderers.every((renderer) => renderer.fits.every(({ width, height }) => width <= 1920 && height <= 1600)));
    if (options.badGeometry) assert.equal(f.doc.documentElement.dataset.viewerMode, "text");
    assert.match(f.get("screen-text").textContent, /Pane 7/);
  }
});

test("a model trap or oversized text frame retires fleet traffic but leaves captured-output tools running", async (t) => {
  for (const fault of ["trap", "oversized"]) {
    const f = fixture(t, { rendererFailure: "import" }); await f.app.ready; await flush();
    if (fault === "trap") f.viewers[0].failStep = true;
    else f.viewers[0].overrideText = "x".repeat(48_101);
    f.viewers[0].dirty = true; f.frame();
    assert.equal(f.doc.documentElement.dataset.viewerMode, "capture-only");
    assert.equal(f.fleetSources()[0].closed, true); assert.equal(f.intervals.size, 0);
    assert.equal(f.frames.size, 1, "manual output still owns its rendering loop");
    assert.ok(f.get("screen-text").textContent.length < 200);
    f.openPane();
    assert.equal(f.sources.at(-1).url.pathname, "/prefix/stream/deltas");
    assert.equal(f.get("history-search-open").disabled, false);
  }
});

test("session disposal clears captured data and cannot resume on pageshow", async (t) => {
  const f = fixture(t); await f.app.ready; await flush(); f.frame();
  f.openPane();
  const outputSource = f.sources.at(-1);
  outputSource.message("delta", { schema: "ft.stream.v1", stream: "deltas", kind: "delta", data: {
    pane_id: 7, segment_id: 1, seq: 0, content: "private captured session output",
  } }, deltaCursor("1"));
  f.frame();
  f.get("history-search-open").emit("click");
  f.get("history-query").value = "private query";
  f.get("history-search-form").requestSubmit(); await flush();
  assert.match(f.get("pane-output-text").value, /private captured/);
  assert.equal(f.get("history-results").children.length, 1);
  const sourceCount = f.sources.length;
  f.app.dispose();
  assert.equal(f.get("pane-output-text").value, "");
  assert.equal(f.get("pane-output-id").value, "");
  assert.equal(f.get("screen-text").textContent, "");
  assert.equal(f.get("history-query").value, "");
  assert.equal(f.get("history-results").children.length, 0);
  assert.ok(f.sources.every((source) => source.closed));
  assert.equal(f.frames.size, 0);
  assert.equal(f.intervals.size, 0);
  assert.equal(f.renderers[0].destroyed, 1);
  f.host.emit("pageshow"); f.app.resume(); await flush();
  assert.equal(f.sources.length, sourceCount);
  assert.equal(f.frames.size, 0);
  assert.equal(f.get("screen-text").textContent, "");
});

test("fleet disposal releases every shared control and pin before remounting the document", async (t) => {
  for (const resizeFallback of [false, true]) {
    const f = fixture(t, { resizeFallback, paneSnapshot: JSON.stringify({ ok: true,
      data: { panes: [{ pane_id: 7, pane_uuid: "a".repeat(32), title: "active pane" }] } }) });
    await f.app.ready; await flush();
    const shared = [f.doc, f.host, ...f.nodes.values()];
    const countListeners = targets => targets.reduce((count, target) => count
      + [...target.listeners.values()].reduce((total, list) => total + list.length, 0), 0);
    const initialCount = countListeners(shared);
    assert.ok(initialCount > 0);
    f.get("pane-output-open").emit("click");
    f.get("pane-output-pin").emit("click");
    const card = pinnedTile(f);
    const descendants = node => [node, ...node.children.flatMap(descendants)];
    const cardTargets = descendants(card.panel);
    assert.ok(countListeners(cardTargets) > 0);
    const retiredCardCallbacks = cardTargets.flatMap(node => [...node.listeners.values()].flat());
    card.remove.emit("click");
    assert.equal(countListeners(cardTargets), 0, "removing a pin releases its controls immediately");
    f.get("pane-output-pin").emit("click");
    const pinnedTargets = descendants(pinnedTile(f).panel);
    f.get("pane-directory-open").emit("click"); await flush();
    const row = f.get("pane-directory-results").children[0].children[0];
    const oldRowCallback = row.listeners.get("click")[0];
    f.get("pane-directory-query").emit("input");
    assert.equal(countListeners([row]), 0, "filtering releases old directory rows");
    const callbacks = [...shared, ...pinnedTargets].flatMap(node => [...node.listeners.values()].flat());
    f.app.dispose();
    assert.equal(countListeners([...shared, ...pinnedTargets]), 0);
    assert.ok(f.observers.every(observer => observer.disconnected));
    assert.ok(f.sources.every(source => source.closed));
    assert.equal(f.frames.size, 0);
    assert.equal(f.intervals.size, 0);
    const next = f.remount(); await next.ready; await flush();
    assert.equal(countListeners(shared), initialCount, "only one mounted owner retains shared listeners");
    const sourceCount = f.sources.length, requestCount = f.requests.length;
    const mode = f.get("fleet-mode").textContent;
    for (const callback of [...callbacks, ...retiredCardCallbacks, oldRowCallback]) callback({ preventDefault() {} });
    f.app.suspend(); f.app.resume(); f.app.dispose(); await flush();
    assert.equal(f.sources.length, sourceCount);
    assert.equal(f.requests.length, requestCount);
    assert.equal(f.get("fleet-mode").textContent, mode);
    assert.equal(f.doc.documentElement.dataset.viewerReady, "1");
    assert.equal(f.frames.size, 1);
    assert.equal(f.intervals.size, 1);
    f.get("pane-output-open").emit("click");
    assert.equal(f.sources.length, sourceCount + 1, "a shared control opens exactly one stream");
    next.dispose();
    assert.equal(countListeners(shared), 0);
  }
});

test("late initialization failure from a disposed app cannot retire a remounted fleet", async (t) => {
  const f = fixture(t, { pendingModel: true, pendingRenderer: true }); await flush();
  f.app.dispose();
  const next = f.remount(); await next.ready; await flush();
  const state = { ready: f.doc.documentElement.dataset.viewerReady,
    mode: f.get("fleet-mode").textContent, text: f.get("screen-text").textContent,
    sources: f.sources.length, requests: f.requests.length };
  f.rejectModel(); f.rejectRenderer(); await f.app.ready; await flush();
  assert.equal(f.doc.documentElement.dataset.viewerReady, state.ready);
  assert.equal(f.get("fleet-mode").textContent, state.mode);
  assert.equal(f.get("screen-text").textContent, state.text);
  assert.equal(f.sources.length, state.sources);
  assert.equal(f.requests.length, state.requests);
  assert.equal(f.viewers.length, 1);
  assert.equal(f.renderers[0].destroyed, 0);
  assert.equal(f.frames.size, 1);
  assert.equal(f.intervals.size, 1);
});

test("session disposal fences late WASM imports and pending GPU initialization", async (t) => {
  const pending = fixture(t, { pendingModel: true, pendingRenderer: true });
  await flush(); pending.app.dispose();
  pending.resolveModel(); pending.resolveRenderer(); await pending.app.ready;
  assert.equal(pending.viewers.length, 0);
  assert.equal(pending.renderers.length, 0);
  assert.equal(pending.sources.length, 0);
  assert.equal(pending.get("screen-text").textContent, "");
  const gpu = fixture(t, { pendingRendererInit: true }); await flush();
  assert.equal(gpu.renderers.length, 1);
  gpu.app.dispose(); gpu.resolveRendererInit(); await gpu.app.ready;
  assert.equal(gpu.renderers[0].destroyed, 1);
  assert.ok(gpu.sources.every((source) => source.closed));
  assert.equal(gpu.get("screen-text").textContent, "");
  assert.equal(gpu.doc.documentElement.dataset.viewerReady, "locked");
});

test("an initially hidden fleet starts no stream, snapshot, interval or painting loop", async (t) => {
  const f = fixture(t, { hidden: true }); await f.app.ready;
  assert.equal(f.sources.length, 0);
  assert.equal(f.requests.length, 0);
  assert.equal(f.frames.size, 0);
  assert.equal(f.intervals.size, 0);
  assert.equal(f.doc.documentElement.dataset.viewerReady, "suspended");
  assert.ok(f.renderers.every((renderer) => renderer.patches === 0 && renderer.renders === 0));
  f.host.emit("pageshow"); f.app.resume();
  assert.equal(f.frames.size, 0, "manual resume cannot override document visibility");
  f.visibility("visible"); f.visibility("visible"); await flush();
  assert.equal(f.fleetSources().length, 1);
  assert.equal(f.requests.length, 2);
  assert.equal(f.frames.size, 1);
  assert.equal(f.intervals.size, 1);
  assert.equal(f.doc.documentElement.dataset.viewerReady, "1");
  assert.ok(f.renderers[0].patches > 0);
});

test("hiding aborts snapshots and search, closes output and rejects late results", async (t) => {
  const f = fixture(t, { pendingSnapshots: true, pendingSearch: true }); await f.app.ready;
  f.openPane();
  const output = f.sources.at(-1);
  output.message("delta", { schema: "ft.stream.v1", stream: "deltas", kind: "delta", data: {
    pane_id: 7, segment_id: 9, seq: 2, content: "retained before hiding",
  } }, deltaCursor("9"));
  f.frame();
  f.get("history-search-open").emit("click");
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit(); await flush();
  assert.equal(f.requests.length, 3);
  const model = f.viewers[0], paints = f.renderers[0].renders;
  f.visibility("hidden"); await flush();
  assert.ok(f.requests.every((request) => request.signal.aborted));
  assert.ok(f.sources.every((source) => source.closed));
  assert.equal(f.frames.size, 0);
  assert.equal(f.intervals.size, 0);
  assert.equal(f.timers.size, 0);
  assert.equal(f.doc.documentElement.dataset.viewerReady, "suspended");
  assert.equal(f.get("history-search").open, false);
  assert.equal(f.get("history-results").children.length, 0);
  output.message("delta", { schema: "ft.stream.v1", stream: "deltas", kind: "delta", data: {
    pane_id: 7, segment_id: 10, seq: 3, content: "late content must not be accepted",
  } }, deltaCursor("10"));
  f.resolveSearch(new Response(JSON.stringify({ ok: true, data: {
    results: [{ segment_id: 3, pane_id: 7, score: -0.5, captured_at: 1000, content_len: 6, snippet: "late needle", capture_cursor: deltaCursor("2") }], total: 1,
  } }))); await flush();
  assert.equal(f.get("pane-output-text").value, "retained before hiding");
  assert.equal(f.get("history-results").children.length, 0);
  assert.equal(f.renderers[0].renders, paints);
  assert.equal(model.bodies.length, 0);
  f.visibility("visible"); await flush();
  assert.equal(f.viewers[0], model);
  const resumedOutput = f.sources.filter((source) => !source.closed && source.url.pathname.endsWith("/stream/deltas"));
  assert.equal(resumedOutput.length, 1);
  assert.equal(resumedOutput[0].url.searchParams.get("cursor"), deltaCursor("9"));
  assert.equal(f.get("pane-output-text").value, "retained before hiding");
  assert.equal(f.frames.size, 1);
  assert.equal(f.intervals.size, 1);
});

test("visibility resume preserves an explicit pane pause and its received cursor", async (t) => {
  const f = fixture(t); await f.app.ready; await flush();
  f.openPane();
  f.sources.at(-1).message("delta", { schema: "ft.stream.v1", stream: "deltas", kind: "delta", data: {
    pane_id: 7, segment_id: 9, seq: 2, content: "paused output",
  } }, deltaCursor("9"));
  f.frame();
  f.get("pane-output-pause").emit("click");
  f.visibility("hidden"); f.visibility("visible"); await flush();
  assert.equal(f.sources.filter((source) => !source.closed && source.url.pathname.endsWith("/stream/deltas")).length, 0);
  assert.equal(f.get("pane-output-pause").textContent, "Resume");
  assert.equal(f.get("pane-output-text").value, "paused output");
  f.get("pane-output-pause").emit("click");
  assert.equal(f.sources.at(-1).url.searchParams.get("cursor"), deltaCursor("9"));
  assert.equal(f.sources.at(-1).closed, false);
});

test("queued old animation and refresh callbacks cannot create work after hide and show", async (t) => {
  const f = fixture(t); await f.app.ready; await flush();
  const staleFrame = [...f.frames.values()][0];
  const staleRefresh = [...f.intervals.values()][0].fn;
  f.visibility("hidden");
  staleFrame(); staleRefresh();
  assert.equal(f.frames.size, 0);
  f.visibility("visible"); await flush();
  const frames = [...f.frames.keys()], requests = f.requests.length;
  const renders = f.renderers[0].renders;
  staleFrame(); staleRefresh(); await flush();
  assert.deepEqual([...f.frames.keys()], frames);
  assert.equal(f.requests.length, requests);
  assert.equal(f.renderers[0].renders, renders);
  assert.equal(f.fleetSources().filter((source) => !source.closed).length, 1);
  assert.equal(f.intervals.size, 1);
  f.frame();
  assert.equal(f.frames.size, 1, "the resumed frame keeps sole scheduling ownership");
});

test("hidden import completion cannot paint and pagehide wins over a visibility event", async (t) => {
  const f = fixture(t, { pendingModel: true, pendingRenderer: true });
  f.visibility("hidden");
  f.resolveModel(); f.resolveRenderer(); await f.app.ready;
  assert.equal(f.requests.length, 0);
  assert.equal(f.sources.length, 0);
  assert.equal(f.frames.size, 0);
  assert.equal(f.doc.documentElement.dataset.viewerReady, "suspended");
  assert.ok(f.renderers.every((renderer) => renderer.patches === 0 && renderer.renders === 0));
  f.host.emit("pagehide");
  f.visibility("visible"); await flush();
  assert.equal(f.requests.length, 0);
  assert.equal(f.frames.size, 0);
  f.host.emit("pageshow"); await flush();
  assert.equal(f.fleetSources().length, 1);
  assert.equal(f.frames.size, 1);
  assert.ok(f.renderers[0].patches > 0);
});


const DETECTION_EPOCH = "0123456789abcdef0123456789abcdef";
function notificationReady(source) {
  const cursor = "event-v1:" + DETECTION_EPOCH + ":all:0";
  source.message("ready", { schema: "ft.stream.v1", stream: "events", kind: "ready",
    data: { channel: "all", pane_id: null, durable_detections: true, cursor } }, cursor);
}
function emitNotificationDetection(source, id = "1", paneUuid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", { detectedAt = 1000, severity = "warning", eventType = "usage", sentAt = null, paneId = "18446744073709551615" } = {}) {
  source.emit("event", {
    data: '{"schema":"ft.stream.v1","stream":"events","kind":"event",'
      + (sentAt === null ? "" : '"ts_ms":' + JSON.stringify(sentAt) + ",")
      + '"data":{"delivery":"durable","detected_at":'
      + JSON.stringify(detectedAt) + ',"event":{"type":"pattern_detected","event_id":' + id + ',"pane_id":' + paneId + ',"pane_uuid":' + JSON.stringify(paneUuid)
      + ',"detection":{"severity":' + JSON.stringify(severity) + ',"event_type":' + JSON.stringify(eventType)
      + ',"matched_text":"secret terminal text"}}}}',
    lastEventId: "event-v1:" + DETECTION_EPOCH + ":all:" + id,
  });
}

test("explicit notifications retain only detections while hidden, then resume one foreground owner", async (t) => {
  const f = fixture(t, { notifications: true }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  f.openPane();
  const pane = f.sources.at(-1);
  const paints = f.renderers[0].renders, requests = f.requests.length;
  f.visibility("hidden"); await flush();
  assert.equal(feed.closed, false);
  assert.equal(pane.closed, true, "notification opt-in never retains pane output");
  assert.equal(f.frames.size, 0);
  assert.equal(f.intervals.size, 0);
  const drains = f.viewers[0].drains;
  emitNotificationDetection(feed);
  assert.equal(f.notifications.length, 1);
  assert.ok(f.viewers[0].drains > drains, "hidden model queues remain bounded without rendering");
  assert.equal(f.renderers[0].renders, paints);
  assert.equal(f.requests.length, requests);
  assert.equal([...f.timers.values()].filter((timer) => timer.delay === 5000).length, 1);
  f.visibility("visible"); await flush();
  assert.equal(f.fleetSources().length, 1, "visibility does not replace the admitted detection stream");
  assert.equal(f.frames.size, 1);
  assert.equal(f.intervals.size, 1);
  f.get("fleet-notifications-toggle").emit("click");
  assert.equal(f.notifications[0].closed, true);
  f.visibility("hidden"); await flush();
  assert.equal(feed.closed, true);
  assert.equal(f.timers.size, 0);
});

test("permission revocation stops a hidden notification feed and closes existing alerts", async (t) => {
  const f = fixture(t, { notifications: true }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  f.visibility("hidden");
  emitNotificationDetection(feed);
  const timer = [...f.timers].find(([, timer]) => timer.delay === 5000);
  f.Notification.permission = "denied";
  f.timers.delete(timer[0]); timer[1].fn();
  assert.equal(feed.closed, true);
  assert.equal(f.notifications[0].closed, true);
  assert.equal(f.timers.size, 0);
  assert.match(f.get("fleet-notifications-status").textContent, /permission was removed/);
});

test("notification click verifies session and exact pane identity without opening a terminal stream", async (t) => {
  let verified = 0;
  const f = fixture(t, { notifications: true,
    verifyNotificationSession: async () => { verified += 1; return true; },
    paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}}',
  }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  emitNotificationDetection(feed);
  const sources = f.sources.length;
  f.notifications[0].onclick(); await flush();
  assert.equal(verified, 1);
  assert.equal(f.get("pane-output-id").value, "18446744073709551615");
  assert.equal(f.viewers[0].view, "detections");
  assert.equal(f.sources.length, sources, "inspection requires the manual Open output action");
  assert.match(f.get("fleet-notifications-status").textContent, /Choose Open output.*may no longer be live/);
  f.get("pane-output-form").requestSubmit();
  const output = f.sources.at(-1);
  readyPinned(output);
  pinnedDelta(output, "1", "from a replacement", "1", "b".repeat(32));
  f.frame();
  assert.equal(output.closed, true);
  assert.equal(f.get("pane-output-text").value, "");
  assert.match(f.get("pane-output-warnings").textContent, /capture/);

  // Typing a numeric ID is a separate operator action.
  f.get("pane-output-id").value = "8";
  f.get("pane-output-id").emit("input");
  f.get("pane-output-form").requestSubmit();
  const manual = f.sources.at(-1);
  readyPinned(manual);
  pinnedDelta(manual, "2", "manual selection");
  f.frame();
  assert.equal(f.get("pane-output-text").value, "manual selection");
});

test("remote notification and attention inspection opens the detection's bound capture", async (t) => {
  const paneId = "4611686018427387911", uuid = "a".repeat(32), rawUuid = "b".repeat(32);
  for (const surface of ["notification", "attention"]) {
    const f = fixture(t, { notifications: surface === "notification",
      paneSnapshot: `{"ok":true,"data":{"panes":[{"pane_id":${paneId},"pane_uuid":"distributed:build:7:${rawUuid}","capture_uuid":"${uuid}"}]}}`,
    }); await f.app.ready; await flush();
    const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
    if (surface === "notification") { f.get("fleet-notifications-toggle").emit("click"); await flush(); }
    emitNotificationDetection(feed, "1", uuid, { paneId }); f.frame();
    const sources = f.sources.length;
    if (surface === "notification") f.notifications[0].onclick();
    else {
      const list = f.get("attention-items");
      list.value = list.children[0].value; list.emit("change");
      f.get("attention-inspect").emit("click");
    }
    await flush();
    assert.equal(f.get("pane-output-id").value, paneId, surface);
    assert.match(f.get(surface === "notification" ? "fleet-notifications-status" : "attention-status").textContent,
      /identity was verified/, surface);
    assert.equal(f.sources.length, sources, "inspection still requires an explicit Open output action");
    f.get("pane-output-form").requestSubmit();
    const output = f.sources.at(-1);
    assert.equal(output.url.searchParams.get("pane_id"), paneId);
    assert.equal(output.url.searchParams.get("pane_uuid"), uuid, "use the capture binding, never the remote registration UUID");
    readyPinned(output);
    pinnedDelta(output, "1", "remote diagnostic", "1", uuid); f.frame();
    assert.equal(f.get("pane-output-text").value, "remote diagnostic");
    pinnedDelta(output, "2", "replacement terminal", "2", "c".repeat(32)); f.frame();
    assert.equal(output.closed, true);
    assert.equal(f.get("pane-output-text").value, "remote diagnostic", "a reused remote pane ID cannot replace the selected capture");
    f.app.dispose();
  }
});

test("remote detection inspection refuses replaced or missing capture bindings", async (t) => {
  const paneId = "4611686018427387911", uuid = "a".repeat(32), rawUuid = "b".repeat(32);
  for (const surface of ["notification", "attention"]) {
    for (const binding of [`,"capture_uuid":"${"c".repeat(32)}"`, ""]) {
      const f = fixture(t, { notifications: surface === "notification",
        paneSnapshot: `{"ok":true,"data":{"panes":[{"pane_id":${paneId},"pane_uuid":"distributed:build:7:${rawUuid}"${binding}}]}}`,
      }); await f.app.ready; await flush();
      const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
      if (surface === "notification") { f.get("fleet-notifications-toggle").emit("click"); await flush(); }
      emitNotificationDetection(feed, "1", uuid, { paneId }); f.frame();
      const sources = f.sources.length;
      if (surface === "notification") f.notifications[0].onclick();
      else {
        const list = f.get("attention-items");
        list.value = list.children[0].value; list.emit("change");
        f.get("attention-inspect").emit("click");
      }
      await flush();
      assert.equal(f.get("pane-output-id").value, "");
      assert.equal(f.sources.length, sources);
      assert.match(f.get(surface === "notification" ? "fleet-notifications-status" : "attention-status").textContent,
        /identity changed/);
      f.app.dispose();
    }
  }
});

test("notification clicks cannot resolve a reused pane or outlive session retirement", async (t) => {
  const verification = deferred();
  const f = fixture(t, { notifications: true, verifyNotificationSession: () => verification.promise,
    paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"reused-pane"}]}}',
  }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  emitNotificationDetection(feed); f.notifications[0].onclick(); await flush();
  f.app.dispose(); const requests = f.requests.length;
  verification.resolve(true); await flush();
  assert.equal(f.requests.length, requests);
  assert.equal(f.get("pane-output-id").value, "");
  assert.equal(f.get("screen-text").textContent, "");

  const reused = fixture(t, { notifications: true,
    paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"reused-pane"}]}}',
  }); await reused.app.ready; await flush();
  const secondFeed = reused.fleetSources()[0]; notificationReady(secondFeed); await flush();
  reused.get("fleet-notifications-toggle").emit("click"); await flush();
  emitNotificationDetection(secondFeed); reused.notifications[0].onclick(); await flush();
  assert.equal(reused.get("pane-output-id").value, "");
  assert.match(reused.get("fleet-notifications-status").textContent, /identity changed/);
});

test("a notification absent from a partial inventory remains unknown rather than replaced", async (t) => {
  const f = fixture(t, { notifications: true,
    paneSnapshot: '{"ok":true,"data":{"total":5000,"returned":0,"omitted":5000,"truncated":true,"panes":[]}}',
  }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  emitNotificationDetection(feed);
  const sources = f.sources.length;
  f.notifications[0].onclick(); await flush();
  assert.equal(f.get("pane-output-id").value, "");
  assert.equal(f.sources.length, sources);
  const status = f.get("fleet-notifications-status").textContent;
  assert.match(status, /bounded inventory does not include.*identity could not be verified/);
  assert.doesNotMatch(status, /identity changed|pane is unavailable/);
});

test("a notification click leaves pinned focus so its result can be seen", async (t) => {
  const f = fixture(t, { notifications: true,
    paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}}',
  }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  f.openPane("7"); f.get("pane-output-pin").emit("click");
  pinnedTile(f).focus.emit("click");
  assert.equal(f.get("workspace").dataset.pinnedFocus, "true");
  emitNotificationDetection(feed); f.notifications[0].onclick(); await flush();
  assert.equal(f.get("workspace").dataset.pinnedFocus, "false", "focus mode hides the fleet view and the pane form");
  assert.match(f.get("fleet-notifications-status").textContent, /identity was verified/);
  assert.equal(f.get("pane-output-id").value, "18446744073709551615");
});

test("notification click refuses a detection the server could not attribute to a pane lifetime", async (t) => {
  // ft-ddxotx: durable frames carry pane_uuid null when the detection's
  // segment has no capture provenance (older events, or no segment at all).
  const f = fixture(t, { notifications: true, verifyNotificationSession: async () => true,
    paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}}',
  }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  emitNotificationDetection(feed, "1", null);
  assert.equal(f.notifications.length, 1, "an unattributed detection still alerts");
  f.notifications[0].onclick(); await flush();
  assert.equal(f.get("pane-output-id").value, "");
  assert.match(f.get("fleet-notifications-status").textContent, /identity changed/);
});

test("hidden notification click waits for foreground session admission and pagehide closes it", async (t) => {
  let verified = 0;
  const f = fixture(t, { notifications: true, verifyNotificationSession: async () => { verified += 1; return true; },
    paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}}',
  }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  f.visibility("hidden"); emitNotificationDetection(feed);
  f.notifications[0].onclick(); await flush();
  assert.equal(verified, 0);
  assert.equal(f.get("pane-output-id").value, "");
  f.visibility("visible"); await flush();
  assert.equal(verified, 1);
  assert.equal(f.get("pane-output-id").value, "18446744073709551615");
  f.host.emit("pagehide");
  assert.equal(feed.closed, true);
  assert.equal(f.timers.size, 0);
  assert.equal(f.get("fleet-notifications-toggle").attrs["aria-pressed"], "false");
});

test("attention triages admitted warnings and input requests without notification permission", async (t) => {
  let time = 10_000;
  const f = fixture(t, { now: () => time, paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}}' });
  await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed);
  const select = f.get("attention-items"), summary = f.get("attention-summary");
  emitNotificationDetection(feed, "9007199254740993");
  emitNotificationDetection(feed, "9007199254740993"); // already admitted
  emitNotificationDetection(feed, "9007199254740994", null, { severity: "info", eventType: "progress" });
  f.frame();
  assert.equal(select.children.length, 1);
  assert.match(select.children[0].textContent, /Unread · recent · warning.*#9007199254740993/);
  select.value = select.children[0].value;
  select.emit("change"); f.get("attention-review").emit("click");
  assert.equal(summary.textContent, "Attention (0 unread)");
  assert.match(select.children[0].textContent, /Reviewed/);
  emitNotificationDetection(feed, "9007199254740995", null, { severity: "info", eventType: "input.required" });
  time = 42_000; f.frame();
  assert.equal(select.children.length, 2);
  assert.match(select.children[1].textContent, /Reviewed · older/);
  assert.match(select.children[0].textContent, /input.required/);
  assert.equal(select.value, select.children[1].value, "insertion must preserve the exact reviewed event");
  assert.equal(summary.textContent, "Attention (1 unread)");
  assert.doesNotMatch(select.children.map((option) => option.textContent).join(" "), /secret/);
  f.get("attention-inspect").emit("click"); await flush();
  assert.match(f.get("attention-status").textContent, /identity was verified/);
  assert.equal(f.get("pane-output-id").value, "18446744073709551615");
  assert.equal(f.sources.length, 1);
  select.value = select.children[0].value; select.emit("change");
  assert.equal(f.get("attention-inspect").disabled, true);
  assert.equal(f.notifications.length, 0);
  f.app.dispose();
  assert.deepEqual(select.children, []);
});

test("opening the viewer recovers retained attention without duplicate alerts or numeric ID rounding", async (t) => {
  const id = "9007199254740995", pane = "18446744073709551615", uuid = "a".repeat(32);
  const row = (epoch, cursorId) => `{"id":${id},"pane_id":${pane},"pane_uuid":"${uuid}",
    "event_cursor":"event-v1:${epoch}:all:${cursorId}","severity":"warning","event_type":"usage","detected_at":50}`;
  const rows = [row(DETECTION_EPOCH, id), row("f".repeat(32), id), row(DETECTION_EPOCH, "2")];
  const f = fixture(t, { notifications: true,
    eventSnapshot: `{"ok":true,"data":{"events":[${rows.join(",")}],"observed_at":60000}}` });
  await f.app.ready; await flush();
  const feed = f.fleetSources()[0];
  notificationReady(feed); await flush(); f.frame();
  const list = f.get("attention-items");
  assert.equal(list.children.length, 1);
  assert.match(list.children[0].textContent, /Unread · older · warning · usage/);
  assert.ok(list.children[0].textContent.endsWith(`pane ${pane} · #${id}`));
  list.value = list.children[0].value; list.emit("change"); f.get("attention-review").emit("click");
  f.get("fleet-refresh").emit("click"); await flush();
  emitNotificationDetection(feed, id, uuid);
  f.frame();
  assert.equal(list.children.length, 1);
  assert.match(list.children[0].textContent, /Reviewed/);
  assert.equal(f.notifications.length, 0);
  f.get("attention-capture").emit("click"); await flush();
  const lookup = f.requests.find((r) => r.url.pathname.endsWith("/events/capture"));
  assert.equal(lookup.url.searchParams.get("cursor"), `event-v1:${DETECTION_EPOCH}:all:${id}`);
  assert.equal(lookup.url.searchParams.get("pane_uuid"), uuid);
  assert.equal(lookup.url.searchParams.get("pane_id"), pane);
});

test("triggering output resolves the exact event even after its pane has closed", async (t) => {
  const uuid = "a".repeat(32), pane = "18446744073709551615", event = "9007199254740995";
  const cursor = deltaCursor("899", pane);
  const ref = { event_id: event, event_epoch: DETECTION_EPOCH, pane_id: pane, pane_uuid: uuid,
    segment_id: "900", capture_cursor: cursor, captured_at: "1000", content_len: "12" };
  const f = fixture(t, { paneSnapshot: '{"ok":true,"data":{"panes":[]}}',
    captureReply: () => new Response(JSON.stringify({ ok: true, data: ref })) });
  await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed);
  emitNotificationDetection(feed, event, uuid); f.frame();
  const list = f.get("attention-items"); list.value = list.children[0].value; list.emit("change");
  const button = f.get("attention-capture");
  assert.equal(button.disabled, false);
  button.emit("click"); await flush();
  const req = f.requests.find((r) => r.url.pathname.endsWith("/events/capture"));
  assert.equal(req.url.searchParams.get("cursor"), `event-v1:${DETECTION_EPOCH}:all:${event}`);
  assert.equal(req.url.searchParams.get("pane_uuid"), uuid);
  assert.equal(req.url.searchParams.get("pane_id"), pane);
  const source = f.sources.at(-1);
  assert.equal(source.url.searchParams.get("cursor"), cursor);
  readyPinned(source, "899");
  source.emit("delta", { lastEventId: deltaCursor("900", pane, uuid),
    data: `{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":{"pane_id":${pane},"pane_uuid":"${uuid}","segment_id":900,"seq":42,"captured_at":1000,"content_len":12,"content":"original row"}}` });
  f.frame();
  assert.equal(f.get("pane-output-text").value, "original row");
  assert.equal(source.closed, true);
});

test("a selected historical detection opens its exact segment with no live pane or alert", async (t) => {
  const pane = "18446744073709551615", uuid = "b".repeat(32), id = "9007199254740995";
  const token = `event-v1:${DETECTION_EPOCH}:all:${id}`;
  const cursor = deltaCursor("899", pane);
  const f = fixture(t, { paneSnapshot: '{"ok":true,"data":{"panes":[]}}',
    captureReply: () => new Response(JSON.stringify({ ok: true, data: {
      event_id: id, event_epoch: DETECTION_EPOCH, pane_id: pane, pane_uuid: uuid,
      segment_id: "900", capture_cursor: cursor, captured_at: "1000", content_len: "12",
    } })) });
  await f.app.ready; await flush();
  const model = f.viewers[0], button = f.get("fleet-detection-capture");
  assert.equal(button.disabled, true);
  model.selectedUuid = null;
  model.detectionCapture = [token, pane, uuid]; model.dirty = true; f.frame();
  assert.equal(button.disabled, false);
  assert.equal(f.get("history-search-selected").disabled, true);
  assert.equal(f.get("attention-items").children.length, 0);
  button.emit("click"); await flush();
  const req = f.requests.find((r) => r.url.pathname.endsWith("/events/capture"));
  assert.deepEqual(Object.fromEntries(req.url.searchParams), { cursor: token, pane_id: pane, pane_uuid: uuid });
  assert.equal(f.sources.at(-1).url.searchParams.get("cursor"), cursor);
  assert.match(f.get("fleet-detection-capture-status").textContent, /Opened the triggering capture/);
});

test("clearing or replacing the selected detection cancels an in-flight capture lookup", async (t) => {
  for (const replacement of [null, [`event-v1:${"c".repeat(32)}:all:1`, "7", "a".repeat(32)]]) {
    const pending = deferred(), uuid = "a".repeat(32);
    const f = fixture(t, { captureReply: () => pending.promise });
    await f.app.ready; await flush();
    const model = f.viewers[0], button = f.get("fleet-detection-capture");
    model.detectionCapture = [`event-v1:${DETECTION_EPOCH}:all:1`, "7", uuid]; model.dirty = true; f.frame();
    button.emit("click"); await flush();
    const req = f.requests.find((r) => r.url.pathname.endsWith("/events/capture"));
    assert.ok(req);
    const before = f.sources.length;
    model.detectionCapture = replacement; model.dirty = true; f.frame();
    pending.resolve(new Response(JSON.stringify({ ok: true, data: {
      event_id: "1", event_epoch: DETECTION_EPOCH, pane_id: "7", pane_uuid: uuid,
      segment_id: "3", captured_at: "1000", content_len: "4", capture_cursor: deltaCursor("2", "7"),
    } })));
    await flush();
    assert.equal(f.sources.length, before);
    assert.equal(f.get("pane-output").hidden, true);
    assert.equal(f.get("fleet-detection-capture-status").textContent, "");
    f.app.dispose();
  }
});

test("a triggering-output lookup cannot open a deselected alert", async (t) => {
  const pending = deferred(), uuid = "b".repeat(32);
  const f = fixture(t, { captureReply: () => pending.promise });
  await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed);
  emitNotificationDetection(feed, "1", uuid); f.frame();
  const list = f.get("attention-items"); list.value = list.children[0].value; list.emit("change");
  const before = f.sources.length;
  f.get("attention-capture").emit("click"); await flush();
  list.value = ""; list.emit("change");
  pending.resolve(new Response(JSON.stringify({ ok: true, data: { event_id: "1", event_epoch: DETECTION_EPOCH,
    pane_id: "18446744073709551615", pane_uuid: uuid, segment_id: "3", captured_at: "1000", content_len: "4",
    capture_cursor: deltaCursor("2", "18446744073709551615") } })));
  await flush();
  assert.equal(f.sources.length, before);
  assert.equal(f.get("pane-output").hidden, true);
});

test("attention ages a detection by server time, whether this browser's clock runs ahead or behind", async (t) => {
  for (const start of [50_000_000, 10]) {
    let time = start;
    const f = fixture(t, { now: () => time });
    await f.app.ready; await flush();
    const feed = f.fleetSources()[0]; notificationReady(feed);
    const select = f.get("attention-items");
    // Sent 1 s after detection: recent for 29 s more by this tab's clock.
    emitNotificationDetection(feed, "1", null, { detectedAt: 1_000_000, sentAt: 1_001_000 });
    // Sent a minute after detection, as a replayed backlog is: older on arrival.
    emitNotificationDetection(feed, "2", null, { detectedAt: 1_000_000, sentAt: 1_060_000 });
    f.frame();
    assert.match(select.children[1].textContent, /^Unread · recent · warning.* #1$/, "clock " + start);
    assert.match(select.children[0].textContent, /^Unread · older · warning.* #2$/, "clock " + start);
    time += 28_999; f.frame();
    assert.match(select.children[1].textContent, /recent/, "clock " + start);
    time += 1; f.frame();
    assert.match(select.children[1].textContent, /older/, "clock " + start);
    f.app.dispose();
  }
});

test("attention evicts a selected item without acting on its replacement", async (t) => {
  const verification = deferred();
  const f = fixture(t, { verifyNotificationSession: () => verification.promise });
  await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed);
  emitNotificationDetection(feed); f.frame();
  const list = f.get("attention-items");
  list.value = list.children[0].value; list.emit("change");
  f.get("attention-inspect").emit("click");
  const initialRequests = f.requests.length;
  for (let id = 2; id <= 51; id++) emitNotificationDetection(feed, String(id));
  f.frame();
  assert.equal(list.children.length, 50);
  assert.equal(list.value, "");
  assert.equal(f.get("attention-review").disabled, true);
  assert.match(f.get("attention-summary").textContent, /50 unread.*1 older item/);
  verification.resolve(true); await flush();
  assert.equal(f.requests.length, initialRequests);
  assert.equal(f.get("pane-output-id").value, "");
});

test("a notification state change leaves an attention verification running", async (t) => {
  const verification = deferred();
  const f = fixture(t, { notifications: true, verifyNotificationSession: () => verification.promise,
    paneSnapshot: '{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]}}',
  }); await f.app.ready; await flush();
  const feed = f.fleetSources()[0]; notificationReady(feed); await flush();
  emitNotificationDetection(feed); f.frame();
  const list = f.get("attention-items");
  list.value = list.children[0].value; list.emit("change");
  f.get("attention-inspect").emit("click");
  // Enabling publishes a requesting state while notifications are still off.
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  assert.equal(f.get("fleet-notifications-toggle").attrs["aria-pressed"], "true");
  verification.resolve(true); await flush();
  assert.match(f.get("attention-status").textContent, /identity was verified/);
  assert.equal(f.get("pane-output-id").value, "18446744073709551615");
});

function pinnedTile(f, index = 0) {
  const panel = f.get("pinned-output-grid").children[index];
  const [controls, state, actions, warnings, transcript] = panel.children;
  return { panel, state, warnings, transcript,
    focus: controls.children[1], remove: controls.children[2], inspect: controls.children[3],
    pause: actions.children[0], recent: actions.children[1], history: actions.children[2], follow: actions.children[3].children[0],
    earlier: actions.children[4], later: actions.children[5], contextCancel: actions.children[6], anchor: actions.children[7] };
}

function readyPinned(source, after = "0") {
  const pane = source.url.searchParams.get("pane_id");
  const paneUuid = source.url.searchParams.get("pane_uuid");
  const cursor = deltaCursor(after, pane, paneUuid);
  source.emit("ready", {
    data: `{"schema":"ft.stream.v1","stream":"deltas","kind":"ready","data":{"pane_id":${pane},"pane_uuid":${JSON.stringify(paneUuid)},"gap_scope":${JSON.stringify(paneUuid === null ? "pane" : "unavailable")},"resume_after_id":${after},"cursor":${JSON.stringify(cursor)}}}`,
    lastEventId: cursor,
  });
}

function pinnedDelta(source, id, content, sequence = id, paneUuid = null) {
  const pane = source.url.searchParams.get("pane_id");
  source.emit("delta", {
    data: `{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":{"pane_id":${pane},"segment_id":${id},"seq":${sequence},"pane_uuid":${JSON.stringify(paneUuid)},"content":${JSON.stringify(content)}}}`,
    lastEventId: deltaCursor(id, pane, source.url.searchParams.get("pane_uuid")),
  });
}

test("pinning keeps the displayed transcript and resumes after its admitted segment", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  f.openPane("7");
  const inspector = f.sources.at(-1);
  readyPinned(inspector);
  pinnedDelta(inspector, "9007199254740993", "idle pane", "4");
  f.frame();
  f.get("pane-output-pin").emit("click");
  const pin = f.sources.at(-1);
  assert.notEqual(pin, inspector);
  assert.equal(pin.url.searchParams.get("cursor"), deltaCursor("9007199254740993"));
  assert.equal(pinnedTile(f).transcript.value, "idle pane");
  f.openPane("8");
  readyPinned(pin, "9007199254740993");
  pinnedDelta(pin, "9007199254740994", " resumed", "5");
  f.frame();
  assert.equal(pinnedTile(f).transcript.value, "idle pane resumed");
  assert.equal(f.get("pane-output-text").value, "");
});

test("opening a paused pin in the inspector preserves its text, identity and replay boundary", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  const uuid = "a".repeat(32);
  f.get("pane-output-open").emit("click");
  const initial = f.sources.at(-1);
  readyPinned(initial);
  pinnedDelta(initial, "9007199254740993", "capture A", "7", uuid);
  f.get("pane-output-pin").emit("click");
  const pin = f.sources.at(-1);
  readyPinned(pin, "9007199254740993");
  pinnedDelta(pin, "9007199254740994", " updated", "8", uuid);
  f.frame();
  const tile = pinnedTile(f);
  tile.pause.emit("click");
  f.get("pane-output-id").emit("input");
  f.openPane("8");
  const retired = f.sources.at(-1);
  assert.equal(retired.closed, false);
  tile.focus.emit("click");
  const count = f.sources.length;
  tile.inspect.emit("click");
  assert.equal(retired.closed, true);
  assert.equal(f.sources.length, count, "opening a paused inspection must not start a connection");
  assert.equal(f.get("workspace").dataset.pinnedFocus, "false");
  assert.equal(f.get("pane-output-id").value, "7");
  assert.equal(f.get("pane-output-text").value, "capture A updated");
  assert.equal(f.get("pane-output-pause").textContent, "Resume");
  f.get("pane-output-pause").emit("click");
  const resumed = f.sources.at(-1);
  assert.equal(resumed.url.searchParams.get("cursor"), deltaCursor("9007199254740994", "7", uuid));
  assert.equal(resumed.url.searchParams.get("pane_uuid"), uuid);
  readyPinned(resumed, "9007199254740994");
  pinnedDelta(resumed, "9007199254740995", " inspected", "9", uuid);
  f.frame();
  assert.equal(f.get("pane-output-text").value, "capture A updated inspected");
  assert.equal(tile.transcript.value, "capture A updated");
  assert.equal(tile.pause.textContent, "Resume");
});


test("a shared pane link opens its capture before WASM loads and waits for a visible session", async (t) => {
  const uuid = "a".repeat(32), pane = "18446744073709551615";
  const fragment = `#watch/${OUTPUT_EPOCH}/${pane}/${uuid}`;
  const f = fixture(t, { hidden: true, pendingModel: true, pendingRenderer: true });
  f.host.location.hash = fragment;
  f.host.emit("hashchange");
  assert.equal(f.sources.length, 0);
  f.visibility("visible");
  const source = f.sources.at(-1);
  assert.equal(source.url.pathname, "/prefix/stream/deltas");
  assert.equal(source.url.searchParams.get("pane_id"), pane);
  assert.equal(source.url.searchParams.get("pane_uuid"), uuid);
  assert.equal(source.url.searchParams.get("recent"), "32");
  assert.equal(f.get("pane-output-attach-link").hidden, true);
  const cursor = deltaCursor("5", pane, uuid);
  source.emit("ready", {
    data: `{"schema":"ft.stream.v1","stream":"deltas","kind":"ready","data":{"pane_id":${pane},"pane_uuid":"${uuid}","recent_segments":32,"resume_after_id":5,"cursor":${JSON.stringify(cursor)}}}`,
    lastEventId: cursor,
  });
  pinnedDelta(source, "6", "idle pane context", "3", uuid);
  f.frame();
  assert.equal(f.get("pane-output-text").value, "idle pane context");
  assert.equal(f.get("pane-output-attach-link").attrs.href, fragment);
  assert.doesNotMatch(f.get("pane-output-warnings").textContent, /Reconnected before/);
  const count = f.sources.length;
  f.host.emit("hashchange");
  assert.equal(f.sources.length, count, "same fragment preserves the admitted stream");
  f.host.location.hash = "#watch/invalid";
  f.host.emit("hashchange");
  assert.equal(f.sources.length, count);
  assert.equal(f.get("pane-output-text").value, "idle pane context");
  assert.match(f.get("pane-output-hint").textContent, /Invalid pane link/);
  f.get("pane-output-close").emit("click");
  assert.equal(f.get("pane-output-attach-link").hidden, true);
  assert.equal(f.get("pane-output-attach-link").attrs.href, undefined);
});


function originLocks() {
  const held = new Set();
  return {
    held,
    async request(name, options, run) {
      assert.deepEqual(options, { ifAvailable: true });
      if (held.has(name)) return run(null);
      held.add(name);
      try { return await run({ name }); }
      finally { held.delete(name); }
    },
  };
}

test("two mounted fleet tabs share five SSE slots and retry the same pane after release", async t => {
  const locks = originLocks();
  const left = fixture(t, { locks }), right = fixture(t, { locks });
  const live = () => [...left.sources, ...right.sources].filter(source => !source.closed);
  async function inspect(tab, pane) {
    tab.get("pane-output-id").value = pane;
    tab.get("pane-output-form").requestSubmit();
    await flush();
  }
  await Promise.all([left.app.ready, right.app.ready]); await flush();
  for (const pane of ["7", "8"]) {
    await inspect(left, pane);
    left.get("pane-output-pin").emit("click"); await flush();
  }
  assert.equal(live().length, 5, "two fleet feeds, two pins and one inspector");
  assert.equal(locks.held.size, 5);
  const before = right.sources.length;
  await inspect(right, "42"); right.frame();
  assert.equal(right.sources.length, before, "no native connection was opened past the origin limit");
  assert.match(right.get("pane-output-warnings").textContent, /stream slots/);
  left.get("pane-output-close").emit("click"); await flush();
  assert.equal(locks.held.size, 4);
  const retry = [...right.timers.values()].find(timer => timer.delay === 1000);
  assert.ok(retry); retry.fn(); await flush();
  assert.equal(live().length, 5);
  assert.equal(right.sources.at(-1).url.searchParams.get("pane_id"), "42");
  left.app.dispose(); right.app.dispose(); await flush();
  assert.equal(locks.held.size, 0);
  assert.equal(live().length, 0);
});

test("a delayed origin slot cannot open a retired source or leak a slot on constructor failure", async () => {
  const gate = deferred();
  let constructed = 0;
  class Source {
    static CLOSED = 2;
    constructor() { constructed++; throw new Error("source unavailable"); }
  }
  const locks = originLocks();
  const Limited = limitOriginStreams(Source, {
    async request(name, options, run) { await gate.promise; return locks.request(name, options, run); },
  });
  const retired = new Limited("retired");
  retired.close();
  const current = new Limited("current");
  let errors = 0;
  current.addEventListener("error", () => { errors++; });
  gate.resolve(); await flush();
  assert.equal(constructed, 1);
  assert.equal(errors, 1);
  assert.equal(current.readyState, Source.CLOSED);
  assert.equal(locks.held.size, 0);
  current.close();
});

test("three pins compare exact independent panes while reserving an HTTP connection for session checks", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  const pinned = [];
  for (const pane of ["7", "8", "18446744073709551615"]) {
    f.openPane(pane);
    f.get("pane-output-pin").emit("click");
    const source = f.sources.at(-1);
    pinned.push(source);
    assert.equal(source.url.searchParams.get("pane_id"), pane);
    assert.equal(source.url.pathname, "/prefix/stream/deltas");
    assert.equal(source.url.searchParams.has("since_id"), false);
    readyPinned(source);
    pinnedDelta(source, "9007199254740993", `<pane ${pane}>`, "0");
  }
  f.frame();
  assert.equal(f.get("pinned-output-title").textContent, "Pinned output (3/3)");
  assert.equal(f.get("workspace").dataset.pinsOpen, "true");
  assert.equal(f.get("pinned-output").hidden, false);
  for (const [index, pane] of ["7", "8", "18446744073709551615"].entries()) {
    assert.equal(pinnedTile(f, index).transcript.value, `<pane ${pane}>`);
    assert.equal(pinnedTile(f, index).transcript.readOnly, true);
  }
  const beforeDuplicate = f.sources.length;
  f.get("pane-output-pin").emit("click");
  assert.equal(f.sources.length, beforeDuplicate, "duplicate pin preserves its cursor and creates no subscription");
  assert.match(f.get("pinned-output-status").textContent, /already pinned/);
  f.openPane("9");
  const beforeCap = f.sources.length;
  f.get("pane-output-pin").emit("click");
  assert.equal(f.sources.length, beforeCap, "pin cap is checked before EventSource construction");
  assert.match(f.get("pinned-output-status").textContent, /Three views/);
  assert.equal(f.sources.filter((source) => !source.closed).length, 5,
    "three pins + one inspector + one fleet feed leave a browser HTTP/1 connection for ordinary requests");
  pinnedDelta(pinned[0], "9007199254740994", " first-only", "1"); f.frame();
  assert.equal(pinnedTile(f).transcript.value, "<pane 7> first-only");
  assert.equal(pinnedTile(f, 1).transcript.value, "<pane 8>");
  assert.equal(f.get("pane-output-id").value, "9", "later navigation cannot retarget pinned output");
});

test("pin pause, history replay, copy stability and Unicode bounds are independent", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  f.openPane("7"); f.get("pane-output-pin").emit("click");
  const first = f.sources.at(-1); readyPinned(first); pinnedDelta(first, "1", "first diagnostic");
  f.openPane("8"); f.get("pane-output-pin").emit("click");
  const second = f.sources.at(-1); readyPinned(second); pinnedDelta(second, "2", "second diagnostic");
  f.frame();
  const a = pinnedTile(f), b = pinnedTile(f, 1);
  a.transcript.setSelectionRange(0, 5);
  // An already-admitted chunk may evict the selected prefix before the UI
  // sees the native selection event. The old displayed text must stay put.
  pinnedDelta(first, "3", "😀".repeat(80_000));
  f.frame();
  assert.equal(first.closed, true);
  assert.equal(a.transcript.value, "first diagnostic");
  assert.match(a.warnings.textContent, /selected text stable/);
  assert.equal(a.pause.textContent, "Resume");
  assert.equal(second.closed, false);
  pinnedDelta(second, "4", " continues"); f.frame();
  assert.equal(b.transcript.value, "second diagnostic continues");
  a.transcript.setSelectionRange(5, 5); a.transcript.emit("pointerup");
  assert.equal(a.transcript.value.length, 128 * 1024);
  assert.ok(a.transcript.value.startsWith("😀") && a.transcript.value.endsWith("😀"));
  assert.match(a.warnings.textContent, /discarded/);
  const beforeResume = f.sources.length;
  a.pause.emit("click");
  assert.equal(f.sources.length, beforeResume + 1);
  const resumed = f.sources.at(-1);
  assert.equal(resumed.url.searchParams.get("cursor"), deltaCursor("3"));
  assert.equal(resumed.url.searchParams.get("pane_id"), "7");
  readyPinned(resumed, "3");
  a.history.emit("click");
  assert.equal(resumed.closed, true);
  assert.equal(f.sources.at(-1).url.searchParams.get("since_id"), "0");
  assert.equal(f.sources.at(-1).url.searchParams.get("pane_id"), "7");
  assert.equal(a.transcript.value, "");
  assert.equal(b.transcript.value, "second diagnostic continues");
});

test("removing a pin retires its retry owner and stale callbacks cannot affect a replacement", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  f.openPane("7"); f.get("pane-output-pin").emit("click");
  const source = f.sources.at(-1); readyPinned(source); pinnedDelta(source, "1", "private diagnostic"); f.frame();
  source.readyState = 2; source.emit("error");
  const pending = [...f.timers.values()].filter((timer) => timer.delay === 1_000);
  assert.equal(pending.length, 1);
  const retired = pinnedTile(f);
  retired.remove.emit("click");
  assert.equal(retired.transcript.value, "");
  assert.equal(f.get("pinned-output-grid").children.length, 0);
  assert.equal(f.get("workspace").dataset.pinsOpen, "false");
  f.get("pane-output-pin").emit("click");
  const replacement = f.sources.at(-1); readyPinned(replacement); pinnedDelta(replacement, "2", "replacement");
  const sourceCount = f.sources.length;
  pending[0].fn();
  pinnedDelta(source, "3", "late secret");
  retired.pause.emit("click"); retired.history.emit("click"); retired.focus.emit("click"); retired.remove.emit("click");
  f.frame();
  assert.equal(f.sources.length, sourceCount);
  assert.equal(pinnedTile(f).transcript.value, "replacement");
  assert.equal(replacement.closed, false);
  assert.equal(f.get("pinned-output-grid").children.length, 1);
});

test("hidden pages suspend every pin and session retirement erases all pinned data", async (t) => {
  const f = fixture(t, { notifications: true });
  await f.app.ready; await flush();
  notificationReady(f.fleetSources()[0]);
  f.get("fleet-notifications-toggle").emit("click"); await flush();
  const sources = [];
  for (const pane of ["7", "8"]) {
    f.openPane(pane); f.get("pane-output-pin").emit("click");
    const source = f.sources.at(-1); sources.push(source);
    readyPinned(source); pinnedDelta(source, pane, `private ${pane}`);
  }
  f.frame();
  const tiles = [pinnedTile(f), pinnedTile(f, 1)];
  tiles[0].pause.emit("click");
  f.visibility("hidden");
  assert.ok(sources.every((source) => source.closed));
  assert.equal(f.fleetSources()[0].closed, false, "only opted-in detections stay active in background");
  const hiddenCount = f.sources.length;
  f.get("pane-output-pin").emit("click");
  tiles[1].pause.emit("click"); tiles[1].history.emit("click");
  assert.equal(f.sources.length, hiddenCount);
  f.visibility("visible");
  const restored = f.sources.slice(hiddenCount).filter((source) => source.url.pathname.endsWith("/stream/deltas"));
  assert.equal(restored.length, 2, "one live pin plus inspector resume; explicitly paused pin stays paused");
  assert.ok(restored.some((source) => source.url.searchParams.get("cursor") === deltaCursor("8", "8")));
  assert.equal(tiles[0].pause.textContent, "Resume");
  pinnedDelta(sources[1], "9", "retired"); f.frame();
  assert.equal(tiles[1].transcript.value, "private 8");
  f.app.dispose();
  assert.equal(f.get("pinned-output-grid").children.length, 0);
  assert.ok(tiles.every((tile) => tile.transcript.value === ""));
  assert.ok(f.sources.every((source) => source.closed));
  await flush(); // The aborted fleet snapshot settles its deadline in finally.
  assert.equal(f.timers.size, 0);
  assert.equal(f.get("pane-output-pin").disabled, true);
  f.app.resume(); tiles[1].pause.emit("click"); f.get("pane-output-pin").emit("click");
  assert.equal(f.sources.length, hiddenCount + restored.length);
});

test("pin focus is a local layout and new inspection restores the full workspace", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  for (const pane of ["7", "8"]) { f.openPane(pane); f.get("pane-output-pin").emit("click"); }
  const a = pinnedTile(f), b = pinnedTile(f, 1);
  const connections = f.sources.length;
  const requests = f.requests.length;
  const inputs = f.viewers[0].inputs.length;
  a.focus.emit("click");
  assert.equal(f.get("workspace").dataset.pinnedFocus, "true");
  assert.equal(a.panel.hidden, false); assert.equal(b.panel.hidden, true);
  assert.equal(a.focus.textContent, "Show all panes");
  assert.equal(a.panel.emit("keydown", { key: "Escape" }).prevented, true);
  assert.equal(b.panel.hidden, false);
  assert.equal(f.get("workspace").dataset.pinnedFocus, "false");
  assert.equal(f.sources.length, connections);
  assert.equal(f.requests.length, requests);
  assert.equal(f.viewers[0].inputs.length, inputs, "focusing capture tiles never sends terminal/model input");
  a.focus.emit("click"); f.openPane("9");
  assert.equal(f.get("workspace").dataset.pinnedFocus, "false");
  b.focus.emit("click"); b.remove.emit("click");
  assert.equal(a.panel.hidden, false);
  assert.equal(f.get("workspace").dataset.pinnedFocus, "false");
  f.get("pinned-output-clear").emit("click");
  assert.equal(f.get("pinned-output").hidden, true);
  assert.equal(f.sources.filter((source) => !source.closed).length, 2, "fleet and inspector retain ownership");
});

test("removing the last pin returns keyboard focus to a visible control after closing the inspector", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  for (const action of ["remove", "clear"]) {
    f.openPane("7"); f.get("pane-output-pin").emit("click");
    const tile = pinnedTile(f);
    f.get("pane-output-close").emit("click");
    assert.equal(f.get("pane-output").hidden, true);
    if (action === "remove") tile.remove.emit("click");
    else f.get("pinned-output-clear").emit("click");
    assert.equal(f.get("pinned-output-grid").children.length, 0);
    assert.equal(f.doc.activeElement, f.get("pane-output-id"));
  }
});

test("historical pins read the exact capture once and cannot turn into live pane subscriptions", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  f.get("history-search-open").emit("click");
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit(); await flush();
  f.get("history-results").children[0].children[2].emit("click");
  const original = f.sources.at(-1);
  const beforeLoaded = f.sources.length;
  f.get("pane-output-pin").emit("click");
  assert.equal(f.sources.length, beforeLoaded, "unreceived historical captures are not pinnable");
  readyPinned(original, "2");
  const frame = { schema: "ft.stream.v1", stream: "deltas", kind: "delta",
    data: { pane_id: 7, segment_id: 3, seq: 0, captured_at: 1000, content_len: 6, content: "needle" } };
  original.message("delta", frame, deltaCursor("3")); f.frame();
  assert.equal(f.get("pane-output-pin").textContent, "Pin this capture");
  f.get("pane-output-pin").emit("click");
  assert.equal(f.sources.length, beforeLoaded, "pinning an admitted segment does not reread storage");
  const pinned = original;
  const tile = pinnedTile(f);
  assert.equal(tile.transcript.value, "needle");
  assert.match(tile.state.textContent, /historical.*one historical capture/);
  assert.equal(tile.pause.disabled, true); assert.equal(tile.history.hidden, true);
  assert.equal(pinned.closed, true);
  const count = f.sources.length;
  tile.pause.emit("click"); tile.history.emit("click");
  pinnedDelta(pinned, "4", "later private capture"); f.frame();
  assert.equal(f.sources.length, count);
  assert.equal(tile.transcript.value, "needle");
  f.openPane("8"); f.get("pane-output-close").emit("click");
  assert.equal(tile.transcript.value, "needle");
  const beforeInspect = f.sources.length;
  tile.inspect.emit("click");
  assert.equal(f.sources.length, beforeInspect, "the retained pin is readable with no network slot");
  assert.equal(f.get("pane-output-text").value, "needle");
  assert.equal(f.get("pane-output-history").disabled, true, "a legacy capture with no identity still cannot follow");
  f.visibility("hidden"); f.visibility("visible");
  assert.equal(f.sources.filter((source) => !source.closed && source.url.pathname.endsWith("/stream/deltas")).length, 0);
});

test("a clipped historical pin keeps its own bound and opens the exact original in the larger inspector", async t => {
  const f = fixture(t);
  await f.app.ready; await flush();
  const body = "x" + "😀".repeat(70_000);
  const storedBytes = new TextEncoder().encode(body).byteLength;
  f.host.location.hash = `#capture/${OUTPUT_EPOCH}/7/${OUTPUT_EPOCH}/3/1000/${storedBytes}`;
  f.host.emit("hashchange");
  const original = f.sources.at(-1);
  const capture = { schema: "ft.stream.v1", stream: "deltas", kind: "delta", data: {
    pane_id: 7, pane_uuid: OUTPUT_EPOCH, segment_id: 3, seq: 2, captured_at: 1000,
    content_len: storedBytes, content: body,
  } };
  readyPinned(original, "2");
  original.message("delta", capture, deltaCursor("3", "7", OUTPUT_EPOCH)); f.frame();
  assert.equal(f.get("pane-output-text").value, body);
  const count = f.sources.length;
  f.get("pane-output-pin").emit("click");
  const tile = pinnedTile(f);
  assert.equal(f.sources.length, count);
  assert.equal(tile.transcript.value, "😀".repeat(65536));
  assert.match(tile.warnings.textContent, /bounded suffix/);
  tile.inspect.emit("click");
  assert.equal(f.sources.length, count + 1);
  const reread = f.sources.at(-1);
  assert.equal(reread.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
  assert.equal(reread.url.searchParams.get("cursor"), deltaCursor("2"));
  readyPinned(reread, "2"); reread.message("delta", capture, deltaCursor("3", "7", OUTPUT_EPOCH)); f.frame();
  assert.equal(f.get("pane-output-text").value, body);
  assert.equal(tile.transcript.value.length, 128 * 1024);
});

test("pinned historical context uses the existing bounded reader and retires with its tile", async (t) => {
  let resolve;
  const reply = () => new Promise((yes) => { resolve = yes; });
  const f = fixture(t, { contextReply: reply });
  await f.app.ready; await flush();
  f.get("history-search-open").emit("click");
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit(); await flush();
  f.get("history-results").children[0].children[2].emit("click");
  const capture = { schema: "ft.stream.v1", stream: "deltas", kind: "delta",
    data: { pane_id: 7, pane_uuid: OUTPUT_EPOCH, segment_id: 3, seq: 2, captured_at: 1000, content_len: 6, content: "needle" } };
  const original = f.sources.at(-1);
  readyPinned(original, "2"); original.message("delta", capture, deltaCursor("3")); f.frame();
  f.get("pane-output-pin").emit("click");
  assert.equal(f.sources.at(-1), original, "the pin retains the UUID admitted on the original read");
  const tile = pinnedTile(f);
  assert.equal(tile.earlier.disabled, false);
  tile.earlier.emit("click"); await flush();
  const request = f.requests.find((r) => r.url.pathname.endsWith("/captures/context"));
  assert.equal(request.credentials, "same-origin");
  assert.equal(request.cache, "no-store");
  assert.equal(request.url.searchParams.get("cursor"), deltaCursor("2"));
  assert.equal(request.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
  const body = { ok: true, data: {
    anchor: { segment_id: "3", pane_id: "7", pane_uuid: OUTPUT_EPOCH, seq: "2",
      captured_at: "1000", content_len: "6", capture_cursor: deltaCursor("2") },
    direction: "earlier", before_id: "3", after_id: null, boundary_seq: "2", horizon_id: "3", horizon_seq: "2",
    next_before_id: "2", next_after_id: null, has_gaps: false, retained_prefix_missing: false,
    segments: [{ segment_id: "2", pane_id: "7", pane_uuid: OUTPUT_EPOCH, seq: "1", captured_at: "900",
      content_len: "18", content: "<earlier context>", truncated: false }],
  } };
  resolve(new Response(JSON.stringify(body))); await flush(); f.frame();
  assert.equal(tile.transcript.value, "<earlier context>");
  assert.equal(f.get("pane-output-text").value, "needle", "the inspector and pin retain independent pages");
  assert.match(tile.state.textContent, /Captured segments 2–2/);
  assert.equal(tile.anchor.hidden, false);
  assert.equal(tile.later.disabled, false);
  tile.later.emit("click"); await flush();
  const laterRequest = f.requests.at(-1);
  assert.equal(laterRequest.url.searchParams.get("after_id"), "2");
  assert.equal(laterRequest.url.searchParams.has("before_id"), false);
  assert.equal(laterRequest.url.searchParams.get("horizon_id"), "3");
  assert.equal(laterRequest.credentials, "same-origin");
  assert.equal(laterRequest.cache, "no-store");
  assert.equal(tile.contextCancel.hidden, false);
  const laterBody = { ok: true, data: { ...body.data, direction: "later", before_id: null, after_id: "2",
    boundary_seq: "1", next_before_id: null, next_after_id: null,
    segments: [{ segment_id: "3", pane_id: "7", pane_uuid: OUTPUT_EPOCH, seq: "2", captured_at: "1000",
      content_len: "6", content: "needle", truncated: false }],
  } };
  resolve(new Response(JSON.stringify(laterBody))); await flush(); f.frame();
  assert.equal(tile.transcript.value, "needle");
  assert.equal(tile.later.disabled, true);
  assert.equal(tile.earlier.disabled, false);
  assert.match(tile.state.textContent, /Captured segments 3–3 · selected segment 3 · retained boundary 3/);
  assert.match(tile.warnings.textContent, /retained boundary/);
  const connectionCount = f.sources.length;
  tile.anchor.emit("click");
  assert.equal(f.sources.length, connectionCount + 1);
  const anchorSource = f.sources.at(-1);
  assert.equal(anchorSource.url.searchParams.get("cursor"), deltaCursor("2"));
  assert.equal(anchorSource.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
  readyPinned(anchorSource, "2"); anchorSource.message("delta", capture, deltaCursor("3", "7", OUTPUT_EPOCH)); f.frame();
  tile.later.emit("click"); await flush();
  const latestRead = f.requests.at(-1);
  assert.equal(latestRead.url.searchParams.get("after_id"), "3");
  assert.equal(latestRead.url.searchParams.has("horizon_id"), false, "returning to the selected segment starts a new context view");
  tile.remove.emit("click");
  assert.equal(latestRead.signal.aborted, true);
  resolve(new Response(JSON.stringify(body))); await flush();
  assert.equal(f.get("pinned-output-grid").children.length, 0);
  assert.equal(tile.transcript.value, "");
  assert.ok(f.requests.every((r) => r.method === undefined || r.method === "GET"));
});

test("a pinned capture interrupted by a hidden page or a failed read is read again", async (t) => {
  const f = fixture(t);
  await f.app.ready; await flush();
  f.get("history-search-open").emit("click");
  f.get("history-query").value = "needle";
  f.get("history-search-form").requestSubmit(); await flush();
  f.get("history-results").children[0].children[2].emit("click");
  const original = f.sources.at(-1);
  readyPinned(original, "2");
  const frame = { schema: "ft.stream.v1", stream: "deltas", kind: "delta",
    data: { pane_id: 7, pane_uuid: OUTPUT_EPOCH, segment_id: 3, seq: 0, captured_at: 1000, content_len: 6, content: "needle" } };
  original.message("delta", frame, deltaCursor("3")); f.frame();
  f.get("pane-output-pin").emit("click");
  const tile = pinnedTile(f);
  // An explicit return from a context read revalidates the segment in storage.
  tile.earlier.emit("click"); await flush(); f.frame();
  tile.anchor.emit("click");
  const interrupted = f.sources.at(-1);
  f.visibility("hidden");
  assert.equal(interrupted.closed, true);
  f.visibility("visible"); await flush();
  const captureReads = () => f.sources.filter((source) => !source.closed
    && source.url.searchParams.get("cursor") === deltaCursor("2"));
  assert.equal(captureReads().length, 1, "restore reads the interrupted capture again");
  const [resumed] = captureReads();
  assert.notEqual(resumed, interrupted);
  // The tile has no retry control, so pinning the failed capture again retries it.
  resumed.emit("error", {}); f.frame();
  assert.match(tile.state.textContent, /^unavailable/);
  f.get("pane-output-pin").emit("click");
  assert.match(f.get("pinned-output-status").textContent, /again/);
  assert.equal(captureReads().length, 1);
  const [retried] = captureReads();
  assert.notEqual(retried, resumed);
  readyPinned(retried, "2"); retried.message("delta", frame, deltaCursor("3", "7", OUTPUT_EPOCH)); f.frame();
  assert.equal(tile.transcript.value, "needle");
  assert.match(tile.state.textContent, /^historical/);
});

function watchSegment(source, id, at, content, { uuid = source.url.searchParams.get("pane_uuid"), length = content.length } = {}) {
  const pane = source.url.searchParams.get("pane_id"), scope = source.url.searchParams.get("pane_uuid");
  source.emit("delta", { lastEventId: deltaCursor(id, pane, scope),
    data: '{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":{"pane_id":' + pane
      + ',"pane_uuid":' + JSON.stringify(uuid) + ',"seq":' + id + ',"segment_id":' + id
      + ',"captured_at":' + at + ',"content_len":' + JSON.stringify(length) + ',"content":' + JSON.stringify(content) + '}}' });
}

test("combined pinned activity merges distinct captures, preserves replay identity and opens the exact stored segment", async t => {
  const f = fixture(t); await f.app.ready; await flush();
  const huge = "18446744073709551615", segment = "9007199254740993";
  const uuid = "a".repeat(32), second = "b".repeat(32);
  function inspect(pane, scope) {
    f.viewers[0].selected = pane; f.viewers[0].selectedUuid = scope;
    f.get("pane-output-open").emit("click");
    const source = f.sources.at(-1); readyPinned(source); return source;
  }
  const first = inspect(huge, uuid);
  watchSegment(first, segment, 2000, "<needle> first"); f.frame();
  f.get("pane-output-pin").emit("click");
  const tile1 = f.sources.at(-1); readyPinned(tile1, segment);
  watchSegment(tile1, segment, 2000, "duplicate");
  inspect("7", second); f.get("pane-output-pin").emit("click");
  const tile2 = f.sources.at(-1); readyPinned(tile2);
  watchSegment(tile2, "8", 1000, "needle second");
  const activity = f.get("pinned-activity"), rows = f.get("pinned-activity-list");
  activity.open = true; activity.emit("toggle"); f.frame();
  assert.deepEqual(rows.children.map(o => o.textContent.split(" · ").slice(1).join(" ")),
    ["Pane " + huge + " #" + segment + " <needle> first", "Pane 7 #8 needle second"]);
  const selected = rows.children[0].value;
  rows.value = selected; rows.emit("change");
  const count = f.sources.length;
  watchSegment(tile2, "9", 3000, "unrelated"); f.frame();
  assert.equal(rows.value, selected, "newer content does not retarget the selected capture");
  const query = f.get("pinned-activity-filter"); query.value = "needle"; query.emit("input");
  assert.equal(rows.children.length, 2); assert.equal(f.sources.length, count);
  f.get("pinned-activity-inspect").emit("click");
  const historical = f.sources.at(-1), before = "9007199254740992";
  assert.equal(historical.url.searchParams.get("pane_uuid"), uuid);
  assert.equal(historical.url.searchParams.get("cursor"), deltaCursor(before, huge));
  readyPinned(historical, before); watchSegment(historical, segment, 2000, "<needle> first"); f.frame();
  assert.equal(f.get("pane-output-text").value, "<needle> first");
  assert.equal(historical.closed, true);
  pinnedTile(f).remove.emit("click"); assert.equal(rows.children.length, 1);
  assert.equal(f.get("pinned-activity-inspect").disabled, true);
  f.app.dispose();
  assert.equal(rows.children.length, 0); assert.equal(query.value, ""); assert.equal(activity.open, false);
});

test("pinned activity bounds previews and excludes unscoped, malformed and recycled capture identities", async t => {
  const f = fixture(t); await f.app.ready; await flush();
  f.get("pane-output-open").emit("click"); f.get("pane-output-pin").emit("click");
  const tile = f.sources.at(-1); readyPinned(tile);
  const uuid = tile.url.searchParams.get("pane_uuid");
  for (let id = 1; id <= 40; id++) watchSegment(tile, String(id), 1000, "line " + id);
  watchSegment(tile, "41", 1001, "x".repeat(511) + "😀secret");
  watchSegment(tile, "42", 1002, "malformed metadata", { length: "18" });
  watchSegment(tile, "43", 1003, "reassigned", { uuid: "c".repeat(32) });
  assert.equal(tile.closed, true);
  f.openPane("11"); f.get("pane-output-pin").emit("click");
  const numeric = f.sources.at(-1); readyPinned(numeric); watchSegment(numeric, "51", 1010, "unscoped", { uuid });
  const activity = f.get("pinned-activity"), rows = f.get("pinned-activity-list");
  activity.open = true; activity.emit("toggle"); f.frame();
  assert.equal(rows.children.length, 32);
  assert.match(rows.children[0].textContent, /#41.*x…$/);
  assert.match(rows.children.at(-1).textContent, /line 10$/);
  const query = f.get("pinned-activity-filter"); query.value = "secret"; query.emit("input");
  assert.equal(rows.children.length, 0);
  f.visibility("hidden"); assert.equal(rows.children.length, 0);
});
