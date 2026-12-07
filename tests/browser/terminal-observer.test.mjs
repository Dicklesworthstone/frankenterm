import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createNativeObserver, applyNativeSnapshot, renderNativeScreen, mountNativeObserver, NATIVE_RESPONSE_MAX_BYTES }
  from "../../crates/frankenterm-browser-ui/web/terminal-observer.mjs";

const asset = "a".repeat(64);
const epoch = "1234567890abcdef1234567890abcdef";
const identity = { host: "host-a", pane: "durable-pane-a", incarnation: "mux-a.registration-a" };
const target = { pane_id: "9007199254740993", identity };
const scope = { identity, epoch: "9007199254740995" };
const dimensions = { columns: 4, rows: 1, pixel_width: 32, pixel_height: 16 };
const cursor = { row: 0, column: 2, visible: true, blink: false, shape: "bar" };
const sequence = "9007199254740997";
const style = { foreground: { kind: "rgb", value: [1, 2, 3] }, background: { kind: "default" },
  underline_color: { kind: "default" }, underline: "none", attributes: 0 };
const cells = [
  { column: 0, text: "é", width: 1, style },
  { column: 1, text: "👩‍💻", width: 2, style },
  { column: 2, text: "", width: 0, style },
  { column: 3, text: "界", width: 1, style },
];
const row = { row: 0, stable_row: "9007199254740999", cells };
const metadata = { scope, dimensions, applied_sequence: sequence, recovery: null, pending_chunks: 0,
  cursor, modes: { alternate_screen: true, mouse_tracking: false, bracketed_paste: true } };
const bootstrap = () => ({ schema: "ft.native-observer.v1", host: identity.host, asset,
  panes: [target], refresh_ms: 500, max_response_bytes: NATIVE_RESPONSE_MAX_BYTES });
const frame = (type, payload) => JSON.stringify({ protocol: "ft.terminal.v1", session: "publication-a", message: { type, payload } });
const publication = helloId => ({ schema: "ft.native-observer.v1", frames: [
  frame("welcome", { hello_id: helloId }),
  frame("subscribed", { scope, dimensions, sequence: "0", request_id: helloId }),
  frame("snapshot_start", { scope }), frame("snapshot_chunk", { scope }), frame("snapshot_end", { scope }),
] });
const reply = data => new Response(JSON.stringify({ ok: true, data }), { headers: { "content-type": "application/json" } });
const flush = async () => { for (let n = 0; n < 100; n++) await Promise.resolve(); };
const deferred = () => {
  let resolve; const promise = new Promise(done => { resolve = done; }); return { promise, resolve };
};

// This is a host-boundary fake, not a second wire/model implementation. Tests
// assert how the JS owner uses the WASM API; native wire validation has its own
// Rust tests and still requires a compiled WASM/native integration run.
function modelFactory(models, { rejectAt, screenMetadata = metadata, screenRow = row } = {}) {
  return class {
    constructor(bytes) {
      this.hello = JSON.parse(new TextDecoder().decode(bytes));
      this.calls = ["new"]; this.freed = 0; models.push(this);
    }
    helloFrame() { this.calls.push("hello"); return new TextEncoder().encode(JSON.stringify(this.hello)); }
    acceptWelcome(bytes) {
      assert.equal(JSON.parse(new TextDecoder().decode(bytes)).message.type, "welcome");
      this.calls.push("welcome");
      if (rejectAt === "welcome") throw new Error("private backend detail");
    }
    decodeServer(bytes) { return new TextDecoder().decode(bytes); }
    bindScope(scopeJson, dimsJson, minimum) {
      assert.deepEqual(JSON.parse(scopeJson), scope);
      assert.deepEqual(JSON.parse(dimsJson), dimensions);
      assert.equal(minimum, "0"); this.calls.push("bind");
    }
    applyServer(bytes, time) {
      assert.ok(Number.isFinite(time));
      const type = JSON.parse(new TextDecoder().decode(bytes)).message.type;
      this.calls.push(type);
      if (rejectAt === type) throw new Error("secret snapshot rejected");
      return JSON.stringify(type === "snapshot_end" ? { type: "applied", scope, sequence }
        : { type: "staged", scope });
    }
    screenMetadata() { this.calls.push("metadata"); return JSON.stringify(screenMetadata); }
    screenRow() { this.calls.push("row"); return JSON.stringify({ scope, sequence, line: screenRow }); }
    free() { this.freed++; this.calls.push("free"); }
    takeAppliedAck() { throw new Error("finite snapshot endpoint has no ACK transport"); }
    encodeRequest() { throw new Error("native observer must never generate mutation requests"); }
  };
}

function fixture(t, options = {}) {
  const requests = [], models = [], screens = [], statuses = [], inventories = [], timers = new Map();
  let id = 0, time = 10, clears = 0, hello = 0;
  let responder = async request => request.url.pathname.endsWith("/panes") ? reply(bootstrap())
    : reply(publication(JSON.parse(new TextDecoder().decode(request.body)).message.payload.hello_id));
  const observer = createNativeObserver({
    apiRoot: new URL("https://example.test/prefix/"), asset, sessionEpoch: epoch,
    fetchImpl: async (url, init) => {
      const request = { url: new URL(url), ...init }; requests.push(request); return responder(request);
    },
    makeId: () => `hello-${++hello}`,
    now: () => time,
    loadClient: async () => modelFactory(models, options),
    setTimer(fn, delay) { const handle = ++id; timers.set(handle, { fn, delay }); return handle; },
    clearTimer(handle) { timers.delete(handle); },
    onScreen: screen => screens.push(screen), onStatus: status => statuses.push(status),
    onClear: () => { clears++; }, onInventory: panes => inventories.push(panes),
    ...options,
  });
  t.after(() => observer.dispose());
  const timer = delay => {
    const entry = [...timers].find(([, item]) => item.delay === delay);
    assert.ok(entry, `timer ${delay} exists`);
    timers.delete(entry[0]); entry[1].fn(); return entry[1].fn;
  };
  return { observer, requests, models, screens, statuses, inventories, timers, timer,
    clears: () => clears, setTime(value) { time = value; }, respond(fn) { responder = fn; },
    async list() { observer.resume(); await observer.list(); },
    async attach() { observer.attach(target.pane_id); await flush(); },
  };
}

test("native observation requires an explicit authenticated list and attach, with exact IDs and only Hello POSTs", async t => {
  const f = fixture(t);
  f.observer.resume();
  assert.equal(f.requests.length, 0);
  f.observer.attach(target.pane_id); await flush();
  assert.equal(f.requests.length, 0, "a guessed pane ID cannot attach");
  await f.observer.list();
  assert.equal(f.screens.length, 0, "inventory is not raw screen admission");
  await f.attach();
  assert.equal(f.requests.length, 2);
  const read = f.requests[1];
  assert.equal(read.method, "POST");
  assert.equal(read.url.searchParams.get("pane_id"), "9007199254740993");
  assert.equal(read.url.searchParams.get("incarnation"), identity.incarnation);
  assert.equal(read.headers["x-ft-session-epoch"], epoch);
  assert.equal(read.headers["content-type"], "application/json");
  assert.equal(read.credentials, "same-origin"); assert.equal(read.redirect, "error");
  const hello = JSON.parse(new TextDecoder().decode(read.body));
  assert.deepEqual(hello.message.payload.required, ["terminal_state", "resource_references"]);
  assert.deepEqual(hello.message.payload.optional, []);
  assert.equal(hello.message.payload.asset, asset); assert.equal(hello.session, null);
  assert.equal(f.screens.length, 1); assert.deepEqual(f.screens[0].rows, [row]);
  assert.deepEqual(f.models[0].calls, ["new", "hello", "welcome", "bind", "snapshot_start", "snapshot_chunk", "snapshot_end", "metadata", "row", "free"]);
  assert.match(f.statuses.at(-1).message, /Live native snapshot · read only/);
  assert.equal(f.models[0].freed, 1);
  f.timer(500); await flush();
  assert.equal(f.models.length, 2); assert.equal(f.models[1].freed, 1);
  assert.notEqual(f.models[0].hello.message.payload.hello_id, f.models[1].hello.message.payload.hello_id);
  assert.equal(f.requests.filter(request => request.method === "POST").length, 2);
});

test("unauthenticated capture access cannot start a raw native request", async t => {
  for (const sessionEpoch of [null, "", "bad", "0".repeat(31)]) {
    const f = fixture(t, { sessionEpoch });
    await f.list(); await f.attach();
    assert.equal(f.observer.enabled, false); assert.equal(f.requests.length, 0);
    assert.equal(f.screens.length, 0);
  }
});

test("raw inventory rejects stale assets, rounded IDs, foreign hosts and ambiguous registrations", async t => {
  for (const change of [
    value => { value.asset = "b".repeat(64); },
    value => { value.panes = [{ ...target, pane_id: Number(target.pane_id) }]; },
    value => { value.panes = [{ ...target, identity: { ...identity, host: "foreign" } }]; },
    value => { value.panes = [target, target]; },
    value => { value.panes = [{ ...target, pane_id: "18446744073709551616" }]; },
    value => { value.max_response_bytes = NATIVE_RESPONSE_MAX_BYTES + 1; },
  ]) {
    const f = fixture(t); const data = bootstrap(); change(data);
    f.respond(async () => reply(data)); await f.list(); await f.attach();
    assert.equal(f.requests.length, 1); assert.equal(f.models.length, 0); assert.equal(f.screens.length, 0);
    assert.equal(f.statuses.at(-1).state, "stopped");
  }
});

test("partial, wrong identity, wrong correlation, reordered and Rust-rejected snapshots never reach presentation", async t => {
  const mutations = [
    value => { value.frames.pop(); },
    value => { const sub = JSON.parse(value.frames[1]); sub.message.payload.scope = { ...scope, identity: { ...identity, incarnation: "replacement" } }; value.frames[1] = JSON.stringify(sub); },
    value => { const sub = JSON.parse(value.frames[1]); sub.message.payload.request_id = "wrong-hello"; value.frames[1] = JSON.stringify(sub); },
    value => { [value.frames[2], value.frames[3]] = [value.frames[3], value.frames[2]]; },
    value => { value.frames.push(frame("snapshot_chunk", { scope })); },
  ];
  for (const mutate of mutations) {
    const f = fixture(t); await f.list();
    f.respond(async request => {
      const data = publication(JSON.parse(new TextDecoder().decode(request.body)).message.payload.hello_id);
      mutate(data); return reply(data);
    });
    await f.attach();
    assert.equal(f.screens.length, 0); assert.equal(f.models[0].freed, 1);
    assert.equal(f.statuses.at(-1).state, "stopped"); assert.equal(f.timers.size, 0);
  }
  for (const rejectAt of ["welcome", "snapshot_chunk", "snapshot_end"]) {
    const f = fixture(t, { rejectAt }); await f.list(); await f.attach();
    assert.equal(f.screens.length, 0); assert.equal(f.models[0].freed, 1);
    assert.ok(!JSON.stringify(f.statuses).includes("secret"));
  }
});

test("model metadata must confirm complete application and exact row identity before rendering", () => {
  for (const altered of [
    { ...metadata, applied_sequence: "0" }, { ...metadata, recovery: "gap" },
    { ...metadata, pending_chunks: 1 }, { ...metadata, dimensions: { columns: 512, rows: 512 } },
  ]) {
    const Model = modelFactory([], { screenMetadata: altered });
    const client = new Model(new TextEncoder().encode("{}"));
    assert.throws(() => applyNativeSnapshot(client, publication("hello"), target, "hello"));
  }
  const Model = modelFactory([], { screenRow: { ...row, row: 1 } });
  assert.throws(() => applyNativeSnapshot(new Model(new TextEncoder().encode("{}")), publication("hello"), target, "hello"));
});

test("detach, hidden page and disposal abort finite reads, erase raw state and fence late responses", async t => {
  for (const action of ["detach", "suspend", "dispose"]) {
    const f = fixture(t); await f.list();
    const held = deferred(); f.respond(() => held.promise);
    f.observer.attach(target.pane_id); await flush();
    const request = f.requests.at(-1), clearBefore = f.clears();
    f.observer[action](); assert.equal(request.signal.aborted, true); assert.ok(f.clears() > clearBefore);
    held.resolve(reply(publication("hello-1"))); await flush();
    assert.equal(f.screens.length, 0); assert.equal(f.models[0].freed, 1); assert.equal(f.timers.size, 0);
    const count = f.requests.length; f.observer.resume(); await flush();
    assert.equal(f.requests.length, count, "returning never silently reattaches raw data");
  }
});

test("late WASM initialization cannot create a model or request after retirement", async t => {
  const held = deferred(), models = [];
  const f = fixture(t, { loadClient: () => held.promise }); await f.list();
  f.observer.attach(target.pane_id); await flush(); f.observer.suspend();
  held.resolve(modelFactory(models)); await flush();
  assert.equal(models.length, 0); assert.equal(f.requests.length, 1); assert.equal(f.screens.length, 0);
});

test("a failed WASM load can recover through explicit listing and attachment without automatic retries", async t => {
  let loads = 0;
  const models = [];
  const f = fixture(t, { loadClient: async () => {
    if (++loads === 1) throw new Error("transient module load failure");
    return modelFactory(models);
  } });
  await f.list(); await f.attach();
  assert.equal(loads, 1); assert.equal(f.requests.length, 1);
  assert.equal(f.screens.length, 0); assert.equal(f.timers.size, 0);
  assert.equal(f.statuses.at(-1).state, "stopped");
  await f.observer.list(); await f.attach();
  assert.equal(loads, 2); assert.equal(f.requests.length, 3);
  assert.equal(f.screens.length, 1); assert.equal(f.statuses.at(-1).state, "live");
  assert.equal(models.length, 1); assert.equal(models[0].freed, 1);
});

test("refresh is serial and each capacity retry is bounded and visibly attached to the same identity", async t => {
  const f = fixture(t); await f.list(); await f.attach();
  const held = deferred(); f.respond(() => held.promise);
  f.timer(500); await flush();
  assert.equal(f.timers.size, 1, "only the request deadline remains while a read waits");
  const count = f.requests.length;
  f.observer.attach(target.pane_id); await flush(); assert.equal(f.requests.length, count);
  held.resolve(new Response("sensitive overload body", { status: 503 })); await flush();
  assert.equal(f.statuses.at(-1).state, "waiting");
  f.respond(async () => new Response("private", { status: 429 }));
  for (const delay of [1000, 2000, 4000]) { f.timer(delay); await flush(); }
  assert.equal(f.statuses.at(-1).state, "stopped"); assert.equal(f.timers.size, 0);
  assert.ok(f.requests.slice(1).every(request => request.url.searchParams.get("incarnation") === identity.incarnation));
  assert.ok(!JSON.stringify(f.statuses).includes("private"));
  assert.ok(f.models.every(model => model.freed === 1));
});

test("monotonic regression stops a read without a late screen or retry", async t => {
  const f = fixture(t); await f.list(); const held = deferred();
  f.respond(() => held.promise); f.observer.attach(target.pane_id); await flush();
  f.setTime(9);
  held.resolve(reply(publication("hello-1"))); await flush();
  assert.equal(f.screens.length, 0); assert.equal(f.timers.size, 0);
  assert.equal(f.models[0].freed, 1); assert.equal(f.statuses.at(-1).state, "stopped");
});

test("a network interruption clears the screen and reconnects only to the explicitly selected registration", async t => {
  const f = fixture(t); await f.list(); await f.attach();
  const before = f.clears();
  f.respond(async () => { throw new TypeError("private transport address"); });
  f.timer(500); await flush();
  assert.ok(f.clears() > before, "disconnected pixels are immediately cleared");
  assert.equal(f.screens.length, 1);
  assert.equal(f.statuses.at(-1).state, "reconnecting");
  assert.match(f.statuses.at(-1).message, /1\/3/);
  assert.deepEqual(f.inventories.at(-1), [target], "reconnect keeps its existing explicit grant");
  assert.equal(f.timers.size, 1);
  assert.ok(!JSON.stringify(f.statuses).includes("private"));

  f.respond(async request => reply(publication(JSON.parse(new TextDecoder().decode(request.body)).message.payload.hello_id)));
  f.timer(1000); await flush();
  assert.equal(f.screens.length, 2); assert.equal(f.statuses.at(-1).state, "live");
  const reads = f.requests.filter(request => request.method === "POST");
  assert.equal(reads.length, 3);
  assert.ok(reads.every(request => request.url.searchParams.get("pane_id") === target.pane_id
    && request.url.searchParams.get("incarnation") === identity.incarnation
    && request.headers["x-ft-session-epoch"] === epoch));
  const hellos = reads.map(request => JSON.parse(new TextDecoder().decode(request.body)).message.payload);
  assert.equal(new Set(hellos.map(hello => hello.hello_id)).size, 3);
  assert.ok(hellos.every(hello => hello.host === identity.host && hello.asset === asset));
  assert.ok(f.models.every(model => model.freed === 1));
  assert.equal(f.requests.filter(request => request.method === "GET").length, 1, "reconnect never refreshes authority or probes another pane");

  f.respond(async () => { throw new TypeError("another interruption"); });
  f.timer(500); await flush();
  assert.match(f.statuses.at(-1).message, /1\/3/, "a fully applied snapshot resets the retry budget");
  assert.ok([...f.timers.values()].some(item => item.delay === 1000));
});

test("transport deadlines abort waiting Fetch and body reads, fence late replies, and reconnect coherently", async t => {
  for (const waitingBody of [false, true]) {
    const f = fixture(t); await f.list(); await f.attach();
    const held = deferred(); let cancelled = 0;
    f.respond(waitingBody ? async () => new Response(new ReadableStream({
      start(controller) { controller.enqueue(new TextEncoder().encode('{"ok":true,"data":')); },
      cancel() { cancelled++; },
    })) : () => held.promise);
    f.timer(500); await flush();
    const request = f.requests.at(-1);
    f.timer(5000); await flush();
    assert.equal(request.signal.aborted, true);
    assert.equal(f.statuses.at(-1).state, "reconnecting");
    assert.equal(f.screens.length, 1);
    assert.equal(f.models.at(-1).freed, 1);
    if (waitingBody) assert.equal(cancelled, 1);
    else {
      held.resolve(reply(publication("hello-2"))); await flush();
      assert.equal(f.screens.length, 1, "a late timed-out response cannot publish or consume the retry");
      assert.equal(f.timers.size, 1);
    }
    f.respond(async request => reply(publication(JSON.parse(new TextDecoder().decode(request.body)).message.payload.hello_id)));
    f.timer(1000); await flush();
    assert.equal(f.screens.length, 2); assert.equal(f.statuses.at(-1).state, "live");
    assert.ok(f.models.every(model => model.freed === 1));
  }
});

test("a broken response stream can retry, while malformed UTF-8, JSON and model failures cannot", async t => {
  const f = fixture(t); await f.list(); await f.attach();
  f.respond(async () => new Response(new ReadableStream({
    start(controller) { controller.error(new TypeError("private stream failure")); },
  })));
  f.timer(500); await flush();
  assert.equal(f.statuses.at(-1).state, "reconnecting");
  assert.ok(!JSON.stringify(f.statuses).includes("private"));
  for (const body of [new Uint8Array([0xc3, 0x28]), new Uint8Array([0xc3]), '{"ok":true,"data":',
    JSON.stringify({ ok: true, data: { ...publication("hello-1"), schema: "wrong" } })]) {
    const invalid = fixture(t); await invalid.list();
    invalid.respond(async () => new Response(body)); await invalid.attach();
    assert.equal(invalid.statuses.at(-1).state, "stopped");
    assert.equal(invalid.timers.size, 0); assert.equal(invalid.screens.length, 0);
    assert.ok(invalid.models.every(model => model.freed === 1));
  }
});

test("alternating transport and capacity failures share a bounded retry budget", async t => {
  const f = fixture(t); await f.list(); await f.attach(); let attempt = 0;
  f.respond(async () => {
    if (++attempt % 2) throw new TypeError("offline");
    return new Response("busy", { status: 503 });
  });
  f.timer(500); await flush();
  for (const delay of [1000, 2000, 4000]) { f.timer(delay); await flush(); }
  assert.equal(attempt, 4);
  assert.equal(f.statuses.at(-1).state, "stopped");
  assert.equal(f.screens.length, 1); assert.equal(f.timers.size, 0);
  assert.deepEqual(f.inventories.at(-1), []);
  assert.ok(f.models.every(model => model.freed === 1));
});

test("detach, hidden pages, disposal and explicit relisting cancel reconnects and fence stale timer callbacks", async t => {
  for (const action of ["detach", "suspend", "dispose", "list"]) {
    const f = fixture(t); await f.list(); await f.attach();
    f.respond(async () => { throw new TypeError("offline"); });
    f.timer(500); await flush();
    const stale = [...f.timers.values()].find(item => item.delay === 1000).fn;
    f.respond(async request => request.url.pathname.endsWith("/panes") ? reply(bootstrap())
      : reply(publication(JSON.parse(new TextDecoder().decode(request.body)).message.payload.hello_id)));
    await f.observer[action](); await flush();
    assert.equal(f.timers.size, 0);
    const count = f.requests.length;
    stale(); await flush();
    assert.equal(f.requests.length, count);
    if (action === "list") {
      await f.attach();
      assert.equal(f.timers.size, 1);
      stale(); await flush();
      f.observer.detach();
      assert.equal(f.timers.size, 0, "an obsolete callback cannot hide the replacement attachment's timer");
    } else {
      f.observer.resume(); await flush();
      assert.equal(f.requests.length, count, "returning does not restore raw-screen authority");
    }
  }
});

test("WASM initialization deadlines remain terminal and cannot create reconnect storms", async t => {
  const held = deferred(), models = [];
  const f = fixture(t, { loadClient: () => held.promise }); await f.list();
  f.observer.attach(target.pane_id); await flush();
  f.timer(5000); await flush();
  assert.equal(f.statuses.at(-1).state, "stopped");
  assert.equal(f.timers.size, 0); assert.equal(f.requests.length, 1);
  held.resolve(modelFactory(models)); await flush();
  assert.equal(models.length, 0); assert.equal(f.requests.length, 1);
});

test("response bounds apply before JSON or WASM decoding, with stream cancellation and finite diagnostics", async t => {
  for (const advertised of [true, false]) {
    const f = fixture(t); await f.list(); let cancelled = 0;
    f.respond(async () => new Response(new ReadableStream({
      start(controller) { if (!advertised) controller.enqueue(new Uint8Array(NATIVE_RESPONSE_MAX_BYTES + 1)); },
      cancel() { cancelled++; },
    }), { headers: advertised ? { "content-length": String(NATIVE_RESPONSE_MAX_BYTES + 1) } : {} }));
    await f.attach();
    assert.equal(f.screens.length, 0); assert.equal(cancelled, 1);
    assert.equal(f.models[0].calls.includes("welcome"), false); assert.equal(f.models[0].freed, 1);
    assert.match(f.statuses.at(-1).message, /bounded snapshot limit/);
  }
});

test("raw view refusal and pane replacement clear the prior screen without probing another pane", async t => {
  for (const status of [400, 401, 403, 404, 409, 410, 422, 500, 502, 504]) {
    const f = fixture(t); await f.list(); await f.attach(); const before = f.clears();
    f.respond(async () => new Response("token or terminal detail", { status })); f.timer(500); await flush();
    assert.ok(f.clears() > before); assert.equal(f.screens.length, 1);
    assert.equal(f.timers.size, 0); assert.deepEqual(f.inventories.at(-1), []);
    assert.ok(!JSON.stringify(f.statuses).includes("terminal detail"));
    assert.equal(f.requests.length, 3);
    if (status === 410) assert.match(f.statuses.at(-1).message, /operator must restart/);
    if (status === 422) assert.match(f.statuses.at(-1).message, /supported features or finite limits/);
  }
});

test("authorization refusal during reconnection retires the old grant without further attempts", async t => {
  const f = fixture(t); await f.list(); await f.attach();
  f.respond(async () => { throw new TypeError("offline"); }); f.timer(500); await flush();
  f.respond(async () => new Response("private authorization body", { status: 403 }));
  f.timer(1000); await flush();
  assert.equal(f.statuses.at(-1).state, "denied");
  assert.equal(f.screens.length, 1); assert.deepEqual(f.inventories.at(-1), []);
  assert.equal(f.timers.size, 0);
  f.observer.attach(target.pane_id); await flush();
  assert.equal(f.requests.length, 4); assert.equal(f.timers.size, 0);
});

class Element {
  constructor(tag) {
    this.tag = tag; this.style = {}; this.children = []; this.textContent = "";
    this.listeners = new Map(); this.value = ""; this.open = false;
    this.classList = {
      add: name => { this.className += ` ${name}`; },
      remove: name => { this.className = this.className.split(" ").filter(value => value !== name).join(" "); },
    };
  }
  append(child) { this.children.push(child); }
  replaceChildren(...children) { this.children = children; }
  removeChild(child) {
    const index = this.children.indexOf(child);
    assert.notEqual(index, -1);
    this.children.splice(index, 1);
  }
  insertBefore(node, before) {
    if (this.children.includes(node)) this.removeChild(node);
    const index = before === null ? this.children.length : this.children.indexOf(before);
    assert.notEqual(index, -1);
    this.children.splice(index, 0, node);
  }
  addEventListener(type, listener) {
    if (!this.listeners.has(type)) this.listeners.set(type, new Set());
    this.listeners.get(type).add(listener);
  }
  removeEventListener(type, listener) { this.listeners.get(type)?.delete(listener); }
  emit(type) { for (const listener of this.listeners.get(type) ?? []) listener({ preventDefault() {} }); }
  showModal() { this.open = true; }
  close() { this.open = false; this.emit("close"); }
  focus() { this.focused = true; }
  set innerHTML(_) { throw new Error("raw screen data must remain text"); }
}
const doc = { createElement: tag => new Element(tag) };

test("native presentation preserves full graphemes and server widths, masks concealment and never follows resource links", () => {
  const screen = new Element("div");
  const hidden = { ...cells[3], text: "<", hyperlink: "9", image: "10", style: { ...style, attributes: 32 } };
  renderNativeScreen(doc, screen, { metadata, rows: [{ ...row, cells: [...cells.slice(0, 3), hidden] }] });
  assert.equal(screen.children.length, 1);
  const spans = screen.children[0].children;
  assert.equal(spans.length, 3);
  assert.deepEqual(spans.map(span => span.textContent), ["é", "👩‍💻", " "]);
  assert.match(spans[1].className, /width-2/);
  assert.match(spans[1].className, /cursor-bar/);
  assert.equal(spans[0].style.color, "rgb(1,2,3)");
  assert.ok(spans.every(span => span.tag === "span" && span.href === undefined && span.src === undefined));
  const before = screen.children;
  assert.throws(() => renderNativeScreen(doc, screen, { metadata, rows: [{ ...row, cells: [
    { ...cells[0], text: "\u001b]52;secret" }, ...cells.slice(1),
  ] }] }));
  assert.equal(screen.children, before, "an invalid candidate cannot partially replace a screen");
});

test("native polling preserves selected text nodes on unaffected rows and cursor-only updates", () => {
  const screen = new Element("div");
  const second = { ...structuredClone(row), row: 1, stable_row: "9007199254741000" };
  const snap = { paneId: target.pane_id, metadata: { ...metadata, dimensions: { ...dimensions, rows: 2 } }, rows: [row, second] };
  const first = renderNativeScreen(doc, screen, snap);
  const selectedRow = screen.children[0];
  const selected = selectedRow.children[1];
  const other = screen.children[1];
  assert.match(selected.className, /cursor-bar/);
  const refresh = structuredClone(snap);
  refresh.metadata.scope.epoch = "9007199254740996";
  refresh.metadata.cursor = { ...cursor, shape: "block", row: 1 };
  const next = renderNativeScreen(doc, screen, refresh, first);
  assert.equal(screen.children[0], selectedRow);
  assert.equal(screen.children[0].children[1], selected);
  assert.equal(screen.children[1], other);
  assert.doesNotMatch(selected.className, /cursor/);
  assert.match(other.children[1].className, /cursor-block/);
  const output = structuredClone(refresh);
  output.rows[1].cells[0].text = "x";
  const changed = renderNativeScreen(doc, screen, output, next);
  assert.equal(screen.children[0].children[1], selected);
  assert.equal(screen.children[1], other);
  assert.equal(screen.children[1].children[0].textContent, "x");
  assert.match(screen.children[1].children[1].className, /cursor-block/);

  const invalid = structuredClone(output);
  invalid.rows[0].cells[0].text = "z";
  invalid.rows[1].cells[0].text = "\n";
  const original = [...screen.children];
  assert.throws(() => renderNativeScreen(doc, screen, invalid, changed));
  assert.equal(screen.children[0], original[0]); assert.equal(screen.children[1], original[1]);
  assert.equal(screen.children[0].children[0].textContent, "é");
});

test("scrolling retains attached selection endpoints on surviving rows in both directions", () => {
  const screen = new Element("div");
  const snapshot = ids => ({
    paneId: target.pane_id,
    metadata: { ...metadata, dimensions: { ...dimensions, rows: ids.length } },
    rows: ids.map((id, index) => ({ ...structuredClone(row), row: index, stable_row: String(9007199254740993n + BigInt(id)) })),
  });
  let previous = renderNativeScreen(doc, screen, snapshot([1, 2, 3, 4]));
  const [a, b] = screen.children.slice(1, 3);
  const remove = screen.removeChild.bind(screen);
  screen.removeChild = child => {
    assert.ok(child !== a && child !== b, "detaching a selected row collapses a browser Range");
    remove(child);
  };
  for (const ids of [[2, 3, 4, 5], [0, 1, 2, 3]]) {
    previous = renderNativeScreen(doc, screen, snapshot(ids), previous);
    assert.equal(screen.children.length, ids.length);
    assert.equal(screen.children[ids.indexOf(2)], a);
    assert.equal(screen.children[ids.indexOf(3)], b);
    assert.match(screen.children[0].children[1].className, /cursor-bar/);
    for (const other of screen.children.slice(1)) assert.doesNotMatch(other.children[1].className, /cursor-bar/);
  }

  screen.removeChild = remove;
  const retained = screen.children[1];
  const originalGlyph = a.children[1], originalStyle = b.children[1];
  const changed = snapshot([1, 2, 3, 4]);
  changed.rows[1].cells[1].text = "🧑‍🚀";
  changed.rows[2].cells[1].style = { ...style, underline: "double" };
  renderNativeScreen(doc, screen, changed, previous);
  assert.equal(screen.children[0], retained);
  assert.equal(screen.children[1], a);
  assert.equal(screen.children[2], b);
  assert.notEqual(a.children[1], originalGlyph);
  assert.notEqual(b.children[1], originalStyle);
  assert.equal(screen.children[1].children[1].textContent, "🧑‍🚀");
  assert.equal(screen.children[2].children[1].style.textDecorationStyle, "double");
});

test("updates to other cells on a selected row preserve text nodes across wide-cell transitions", () => {
  const screen = new Element("div");
  const wide = { paneId: target.pane_id, metadata, rows: [row] };
  let previous = renderNativeScreen(doc, screen, wide);
  const line = screen.children[0], left = line.children[0], right = line.children[2];
  const remove = line.removeChild.bind(line);
  line.removeChild = child => {
    assert.ok(child !== left && child !== right, "range endpoints must remain attached");
    remove(child);
  };

  const narrow = structuredClone(wide);
  narrow.rows[0].cells[1] = { ...cells[1], text: "a", width: 1 };
  narrow.rows[0].cells[2] = { ...cells[2], text: "b", width: 1 };
  previous = renderNativeScreen(doc, screen, narrow, previous);
  assert.equal(screen.children[0], line);
  assert.equal(line.children[0], left); assert.equal(line.children[3], right);
  assert.deepEqual(line.children.map(cell => cell.textContent), ["é", "a", "b", "界"]);
  assert.match(line.children[2].className, /cursor-bar/);
  assert.doesNotMatch(line.children[1].className, /cursor-bar/);

  renderNativeScreen(doc, screen, wide, previous);
  assert.equal(screen.children[0], line);
  assert.equal(line.children[0], left); assert.equal(line.children[2], right);
  assert.deepEqual(line.children.map(cell => cell.textContent), ["é", "👩‍💻", "界"]);
  assert.match(line.children[1].className, /cursor-bar/);
});

test("native row reuse is fenced by registration, buffer, geometry, and stable row identity", () => {
  for (const update of [
    next => { next.metadata.scope.identity.incarnation = "replacement"; },
    next => { next.metadata.modes.alternate_screen = false; },
    next => { next.metadata.dimensions.columns = 5; next.rows[0].cells.push({ ...cells[0], column: 4 }); },
    next => { next.rows[0].stable_row = "9007199254741001"; },
  ]) {
    const screen = new Element("div");
    const snap = { metadata, rows: [row], paneId: target.pane_id };
    const previous = renderNativeScreen(doc, screen, snap);
    const original = screen.children[0];
    const next = structuredClone(snap); update(next);
    renderNativeScreen(doc, screen, next, previous);
    assert.notEqual(screen.children[0], original);
  }
});

test("styled cells preserve reverse, underline, decorations and custom RGB through text-only spans", () => {
  const screen = new Element("div");
  renderNativeScreen(doc, screen, { metadata: { ...metadata, cursor: { ...cursor, visible: false } }, rows: [{ ...row,
    cells: cells.map(cell => ({ ...cell, style: { ...style, attributes: 1 | 2 | 4 | 16 | 64 | 128,
      background: { kind: "rgb", value: [4, 5, 6] }, underline: "curly" } })),
  }] });
  const span = screen.children[0].children[0];
  assert.equal(span.style.color, "rgb(4,5,6)"); assert.equal(span.style.backgroundColor, "rgb(1,2,3)");
  assert.equal(span.style.fontWeight, "bold"); assert.equal(span.style.fontStyle, "italic");
  assert.equal(span.style.textDecorationLine, "underline line-through overline");
  assert.equal(span.style.textDecorationStyle, "wavy");
});

test("mounted native controls require selection, render only after Attach, and clear on close or session disposal", async t => {
  const nodes = new Map(), models = [], requests = [], timers = new Map();
  let timerId = 0, disconnected = false;
  const document = { createElement: tag => new Element(tag), getElementById(id) {
    if (!nodes.has(id)) nodes.set(id, new Element("div"));
    return nodes.get(id);
  } };
  const get = document.getElementById;
  const liveRow = { ...row, cells: cells.map(cell => ({ ...cell })) };
  liveRow.cells[0].text = "e\u0301\u202e";
  liveRow.cells[3] = { ...cells[3], text: "secret", style: { ...style, attributes: 32 } };
  const mounted = mountNativeObserver({ document, asset, sessionEpoch: epoch,
    apiRoot: new URL("https://example.test/prefix/"), makeId: () => "mounted-hello",
    now: () => 10, loadClient: async () => modelFactory(models, { screenRow: liveRow }),
    setTimer(fn, delay) { const handle = ++timerId; timers.set(handle, { fn, delay }); return handle; },
    clearTimer(handle) { timers.delete(handle); },
    fetchImpl: async (url, init) => {
      requests.push({ url: new URL(url), ...init });
      if (disconnected) throw new TypeError("offline");
      return reply(new URL(url).pathname.endsWith("/panes") ? bootstrap() : publication("mounted-hello"));
    },
  });
  t.after(() => mounted.dispose());
  assert.equal(get("native-observer-open").disabled, true);
  mounted.resume(); get("native-observer-open").emit("click");
  assert.equal(get("native-observer").open, true); assert.equal(requests.length, 0);
  get("native-observer-load").emit("click"); await flush();
  assert.equal(requests.length, 1); assert.equal(get("native-observer-attach").disabled, true);
  get("native-observer-panes").value = target.pane_id; get("native-observer-panes").emit("change");
  assert.equal(get("native-observer-attach").disabled, false);
  get("native-observer-attach").emit("click"); await flush();
  assert.equal(requests.length, 2); assert.equal(get("native-observer-screen").hidden, false);
  assert.equal(get("native-observer-screen").children[0].children[1].textContent, "👩‍💻");
  assert.match(get("native-observer-details").textContent, /Alternate screen · cursor row 1, column 3/);
  const read = get("native-observer-read"), text = get("native-observer-text");
  const tick = async () => {
    const [handle, { fn }] = [...timers].find(([, item]) => item.delay === 500);
    timers.delete(handle); fn(); await flush();
  };
  assert.equal(read.disabled, false);
  read.emit("click");
  const held = text.textContent;
  assert.equal(held, "e\u0301\uFFFD👩‍💻 ", "copy only displayed glyphs, masking concealed cells and direction controls");
  liveRow.cells[0].text = "x";
  assert.equal(text.hidden, false);
  assert.equal(get("native-observer-screen").children.length, 0);
  await tick();
  assert.equal(text.textContent, held);
  assert.match(get("native-observer-status").textContent, /fixed snapshot/);
  assert.equal(get("native-observer-screen").hidden, true);
  read.emit("click");
  assert.equal(text.textContent, "");
  assert.equal(text.hidden, true);
  await tick();
  assert.equal(get("native-observer-screen").hidden, false);
  assert.equal(get("native-observer-screen").children[0].children[0].textContent, "x");
  read.emit("click");
  disconnected = true;
  const refresh = [...timers].find(([, item]) => item.delay === 500);
  timers.delete(refresh[0]); refresh[1].fn(); await flush();
  assert.match(get("native-observer-status").textContent, /Reconnecting/);
  assert.equal(text.hidden, true);
  assert.equal(text.textContent, "", "a disconnected snapshot is retired immediately");
  assert.equal(read.disabled, true);
  assert.equal(get("native-observer-screen").hidden, true);
  assert.equal(get("native-observer-screen").children.length, 0);
  assert.equal(get("native-observer-details").textContent, "");
  assert.equal(get("native-observer-detach").disabled, false, "reconnection remains explicitly detachable");
  assert.equal(get("native-observer-attach").disabled, true, "a retry cannot overlap another attachment");
  get("native-observer-detach").emit("click");
  assert.equal(timers.size, 0); assert.equal(get("native-observer-detach").disabled, true);
  get("native-observer-close").emit("click");
  assert.equal(get("native-observer").open, false); assert.equal(get("native-observer-screen").children.length, 0);
  assert.equal(timers.size, 0);
  get("native-observer-open").emit("click");
  assert.equal(requests.length, 5, "reopening does not reattach");
  mounted.suspend(); mounted.resume();
  assert.equal(get("native-observer-panes").children.length, 0);
  mounted.dispose();
  assert.equal(get("native-observer-status").textContent, "");
  assert.ok([...nodes.values()].every(node => [...node.listeners.values()].every(set => set.size === 0)));
  get("native-observer-open").emit("click"); assert.equal(get("native-observer").open, false);
});

test("the actual viewer imports and packages the observer, with explicit controls and no raw auto-attach URL", () => {
  const root = new URL("../../", import.meta.url);
  const app = readFileSync(new URL("crates/frankenterm-browser-ui/web/app.mjs", root), "utf8");
  const html = readFileSync(new URL("crates/frankenterm-browser-ui/web/index.html", root), "utf8");
  const build = readFileSync(new URL("scripts/build-browser-ui.sh", root), "utf8");
  assert.match(app, /import \{ mountNativeObserver \} from "\.\/terminal-observer\.mjs"/);
  assert.match(app, /nativeSessionEpoch: appEpoch/);
  for (const lifecycle of ["resume", "suspend", "dispose"]) assert.ok(app.includes(`nativeObserver.${lifecycle}()`));
  assert.match(html, /id="native-observer-attach"[^>]*>Attach read-only/);
  assert.match(html, /id="native-observer-read"[^>]*>Read snapshot as text/);
  assert.match(html, /<pre id="native-observer-text"[^>]*hidden/);
  assert.match(build, /cp "\$crate_dir\/web\/terminal-observer\.mjs" "\$out\/site\/"/);
});
