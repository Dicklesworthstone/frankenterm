import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { mountCaptureExport } from "../../crates/frankenterm-browser-ui/web/capture-export-panel.mjs";
import { decodeCaptureContext } from "../../crates/frankenterm-browser-ui/web/pane-output.mjs";

const EPOCH = "a".repeat(32);
const UUID = "b".repeat(32);
const IDS = ["pane-output-export", "pane-output-export-cancel", "pane-output-export-download", "pane-output-export-status"];
const flush = async () => { for (let i = 0; i < 30; i++) await Promise.resolve(); };

function selection(overrides = {}) {
  return {
    paneId: "7", paneUuid: UUID, sequence: "15", status: "historical",
    suspended: false, terminal: false, discardedChars: 0, context: null,
    text: "selected diagnostic <script>must remain plain text</script>",
    capture: Object.freeze({ paneId: "7", paneUuid: UUID, segmentId: "12", capturedAt: "9007199254740993",
      contentLength: "99", captureCursor: `delta-v2:${EPOCH}:pane:7:11` }),
    resumeCursor: `delta-v3:${EPOCH}:pane:7:capture:${UUID}:12`,
    gapNotifications: 0, gapScope: "unavailable", retainedPrefixMissing: false,
    ...overrides,
  };
}

class Element {
  constructor(id) {
    this.id = id;
    this.hidden = false;
    this.disabled = false;
    this.textContent = "";
    this.attributes = new Map();
    this.listeners = new Map();
    this.clicks = 0;
  }
  set innerHTML(_) { throw new Error("export text must not be interpreted as markup"); }
  set href(value) { this.attributes.set("href", value); }
  get href() { return this.attributes.get("href") ?? ""; }
  set download(value) { this.attributes.set("download", value); }
  get download() { return this.attributes.get("download") ?? ""; }
  setAttribute(name, value) { this.attributes.set(name, String(value)); }
  getAttribute(name) { return this.attributes.get(name) ?? null; }
  removeAttribute(name) { this.attributes.delete(name); }
  addEventListener(type, listener) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(listener);
  }
  removeEventListener(type, listener) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter(value => value !== listener));
  }
  emit(type, values = {}) {
    const event = { type, target: this, ...values, defaultPrevented: false,
      preventDefault() { this.defaultPrevented = true; } };
    for (const listener of [...(this.listeners.get(type) ?? [])]) listener(event);
    return event;
  }
  click() { this.clicks++; return this.emit("click"); }
}

function fixture(options = {}) {
  const nodes = options.nodes ?? Object.fromEntries(IDS.map(id => [id, new Element(id)]));
  const state = { value: options.state ?? selection() };
  const requests = [];
  const timers = new Map();
  const blobs = new Map();
  const created = [];
  const revoked = [];
  let nextTimer = 0;
  const readBody = (path, signal) => {
    let resolve, reject;
    const result = new Promise((yes, no) => { resolve = yes; reject = no; });
    requests.push({ path, signal, resolve, reject, answered: false });
    return result;
  };
  const createObjectURL = (blob) => {
    if (options.failURL) throw new Error("private local download failure");
    const url = `blob:export-test-${created.length + 1}`;
    blobs.set(url, blob);
    created.push({ url, blob });
    return url;
  };
  const revokeObjectURL = (url) => { revoked.push(url); blobs.delete(url); };
  const panel = mountCaptureExport({
    document: { getElementById: id => nodes[id] }, getState: () => state.value,
    readBody: options.withoutReader ? null : readBody, decodeContext: decodeCaptureContext,
    setTimer: (fn, delay) => { const id = ++nextTimer; timers.set(id, { fn, delay }); return id; },
    clearTimer: id => timers.delete(id), createObjectURL, revokeObjectURL,
    ...(options.BlobImpl ? { BlobImpl: options.BlobImpl } : {}),
  });
  panel.render();
  const [start, cancel, download, status] = IDS.map(id => nodes[id]);
  return { nodes, state, requests, timers, created, revoked, blobs, panel, start, cancel, download, status };
}

function contextResponse(request, state = selection()) {
  const params = new URL(request.path, "https://example.test/api/").searchParams;
  const earlier = params.has("before_id");
  const anchor = state.capture;
  const boundary = params.get(earlier ? "before_id" : "after_id");
  assert.equal(boundary, anchor.segmentId, "each side starts independently from the admitted anchor");
  assert.equal(params.get("cursor"), anchor.captureCursor);
  assert.equal(params.get("pane_uuid"), state.paneUuid);
  if (!earlier) assert.equal(params.get("horizon_id"), "14", "new output must not move the retained horizon");
  const rows = earlier ? [{ id: "11", seq: "14", text: "before [REDACTED]\n" }]
    : [{ id: "13", seq: "16", text: "\nafter" }, { id: "14", seq: "17", text: "\nlast retained row" }];
  return JSON.stringify({ ok: true, data: {
    anchor: { segment_id: anchor.segmentId, pane_id: anchor.paneId, pane_uuid: state.paneUuid,
      captured_at: anchor.capturedAt, content_len: anchor.contentLength, capture_cursor: anchor.captureCursor, seq: state.sequence },
    direction: earlier ? "earlier" : "later", before_id: earlier ? boundary : null, after_id: earlier ? null : boundary,
    boundary_seq: state.sequence, horizon_id: "14", horizon_seq: "17",
    next_before_id: null, next_after_id: null, has_gaps: false, retained_prefix_missing: false,
    segments: rows.map(row => ({ segment_id: row.id, pane_id: anchor.paneId, pane_uuid: state.paneUuid,
      seq: row.seq, captured_at: "9007199254740994", content_len: String(new TextEncoder().encode(row.text).byteLength),
      content: row.text, truncated: false })),
  } });
}

async function answerHistory(f, state = selection()) {
  for (let i = 0; i < 8; i++) {
    await flush();
    const request = f.requests.find(request => !request.answered);
    if (!request) break;
    request.answered = true;
    request.resolve(contextResponse(request, state));
  }
  await flush();
  f.panel.render();
}

test("capture export prepares verified chronological JSON for an explicit download", async () => {
  const f = fixture();
  assert.equal(f.start.disabled, false);
  assert.equal(f.download.hidden, true);
  f.start.emit("click");
  await flush();
  assert.equal(f.requests.length, 1);
  assert.equal(f.cancel.hidden, false);
  assert.equal(f.start.disabled, true);
  assert.equal(f.download.getAttribute("href"), null);
  await answerHistory(f);
  assert.equal(f.created.length, 1);
  assert.equal(f.download.hidden, false);
  assert.equal(f.download.href, f.created[0].url);
  assert.equal(f.download.clicks, 0, "completion must never auto-download");
  assert.match(f.download.download, /^[a-z0-9._-]+\.json$/i);
  assert.equal(f.download.download, `frankenterm-capture-7-${UUID}-12.json`);
  assert.doesNotMatch(f.download.download, /script|diagnostic|REDACTED/);
  assert.match(f.created[0].blob.type, /^application\/json(?:;|$)/);
  const artifact = JSON.parse(await f.created[0].blob.text());
  assert.equal(artifact.schema, "ft.capture-export.v1");
  assert.equal(artifact.content_provenance, "server_redacted");
  assert.equal(artifact.capture.anchor.captured_at, "9007199254740993");
  assert.equal(artifact.capture.pane_uuid, UUID);
  assert.deepEqual(artifact.segments.map(row => row.segment_id), ["11", "12", "13", "14"]);
  assert.deepEqual(artifact.segments.map(row => row.seq), ["14", "15", "16", "17"]);
  assert.equal(artifact.segments[1].content, f.state.value.text);
  assert.equal(artifact.segments[1].content_len, "99", "stored length is not inferred from redacted content");
  assert.equal(artifact.coverage.original_prefix, "unknown");
  assert.equal(artifact.coverage.gap_history, "unavailable");
  assert.equal(artifact.coverage.outcome, "retained_window");
  assert.equal(f.download.emit("click").defaultPrevented, false);
  assert.equal(f.timers.size, 0);
  f.panel.dispose();
  assert.deepEqual(f.revoked, [f.created[0].url]);
});

test("only the admitted original historical segment can start an export", async () => {
  const unavailable = [
    { status: "loading" }, { status: "unavailable" }, { status: "connected", capture: null },
    { paneUuid: null }, { sequence: null }, { suspended: true }, { terminal: true },
    { discardedChars: 1 }, { context: { status: "loading", pageLoaded: false } },
    { context: { pageLoaded: true }, text: "context text is not the anchor" },
  ];
  for (const change of unavailable) {
    const f = fixture({ state: selection(change) });
    assert.equal(f.start.disabled, true, JSON.stringify(change));
    f.start.emit("click");
    await flush();
    assert.equal(f.requests.length, 0);
    assert.equal(f.created.length, 0);
    f.panel.dispose();
  }
  const noReader = fixture({ withoutReader: true });
  assert.equal(noReader.start.disabled, true);
  noReader.start.emit("click"); await flush();
  assert.equal(noReader.created.length, 0);
  noReader.panel.dispose();
});

test("cancel and timeout release a hung export even when the reader ignores abort", async () => {
  for (const action of ["cancel", "timeout"]) {
    const f = fixture();
    f.start.emit("click"); await flush();
    const request = f.requests[0];
    assert.ok(request);
    if (action === "cancel") f.cancel.emit("click");
    else {
      assert.equal(f.timers.size, 1);
      [...f.timers.values()][0].fn();
    }
    await flush(); f.panel.render();
    assert.equal(request.signal.aborted, true);
    assert.equal(f.timers.size, 0);
    assert.equal(f.created.length, 0);
    assert.equal(f.download.hidden, true);
    assert.equal(f.start.disabled, false);
    assert.equal(f.cancel.hidden, true);
    assert.doesNotMatch(f.status.textContent, /private/);
    request.resolve(contextResponse(request)); await flush(); f.panel.render();
    assert.equal(f.created.length, 0, "late response after retirement cannot publish a download");
    assert.equal(f.requests.length, 1);
    f.panel.dispose();
  }
});

test("selection changes, context navigation and view retirement fence pending exports", async () => {
  for (const action of ["selection", "context", "sequence", "text", "clear", "suspend", "close", "dispose"]) {
    const f = fixture();
    f.start.emit("click"); await flush();
    const request = f.requests[0];
    const original = f.state.value;
    if (action === "selection") f.state.value = selection({ capture: Object.freeze({ ...original.capture,
      segmentId: "13", captureCursor: `delta-v2:${EPOCH}:pane:7:12` }), sequence: "16" });
    if (action === "context") f.state.value = selection({ context: { pageLoaded: true }, text: "earlier context" });
    if (action === "sequence") f.state.value = { ...original, sequence: "16" };
    if (action === "text") f.state.value = { ...original, text: "new admitted bytes" };
    if (action === "close") f.state.value = { ...original, paneId: null, capture: null, status: "closed", text: "" };
    if (action === "clear") f.panel.clear();
    if (action === "suspend") f.panel.suspend();
    if (action === "dispose") f.panel.dispose();
    f.panel.render(); await flush();
    assert.equal(request.signal.aborted, true, action);
    assert.equal(f.timers.size, 0, action);
    request.resolve(contextResponse(request, original)); await flush(); f.panel.render();
    assert.equal(f.created.length, 0, action);
    assert.equal(f.download.getAttribute("href"), null, action);
    assert.equal(f.download.hidden, true, action);
    if (action === "suspend") {
      f.panel.restore(); await flush();
      assert.equal(f.requests.length, 1, "restore must not silently restart export");
    }
    f.panel.dispose();
  }
});

test("completed object URLs are revoked when their capture or session is retired", async () => {
  for (const action of ["selection", "context", "clear", "suspend", "close", "dispose"]) {
    const f = fixture();
    f.start.emit("click"); await answerHistory(f);
    assert.equal(f.created.length, 1);
    const url = f.created[0].url;
    if (action === "selection") f.state.value = selection({ paneUuid: "c".repeat(32) });
    if (action === "context") f.state.value = selection({ context: { pageLoaded: true }, text: "different context" });
    if (action === "close") f.state.value = selection({ capture: null, paneId: null, status: "closed" });
    if (action === "clear") f.panel.clear();
    if (action === "suspend") f.panel.suspend();
    if (action === "dispose") f.panel.dispose();
    f.panel.render();
    assert.deepEqual(f.revoked, [url], action);
    assert.equal(f.blobs.size, 0, action);
    assert.equal(f.download.getAttribute("href"), null, action);
    assert.equal(f.download.hidden, true, action);
    f.panel.dispose();
    assert.deepEqual(f.revoked, [url], "retirement is idempotent");
  }
});

test("download publication checks identity without waiting for the next animation frame", async () => {
  const f = fixture();
  f.start.emit("click"); await flush();
  const first = f.requests[0];
  first.answered = true; first.resolve(contextResponse(first)); await flush();
  const last = f.requests[1];
  assert.ok(last);
  f.state.value = selection({ context: { pageLoaded: true }, text: "unrendered replacement context" });
  last.resolve(contextResponse(last));
  await flush();
  assert.equal(f.created.length, 0, "completion must sample current identity before creating any Blob URL");
  assert.equal(f.download.getAttribute("href"), null);
  f.panel.dispose();
});

test("malformed context and local download failures never expose an incomplete or private artifact", async () => {
  for (const failure of ["identity", "reader", "url", "blob"]) {
    class ThrowingBlob { constructor() { throw new Error("private local blob failure"); } }
    const f = fixture({ failURL: failure === "url", ...(failure === "blob" ? { BlobImpl: ThrowingBlob } : {}) });
    f.start.emit("click"); await flush();
    if (failure === "identity") {
      const response = JSON.parse(contextResponse(f.requests[0]));
      response.data.anchor.pane_uuid = "c".repeat(32);
      f.requests[0].resolve(JSON.stringify(response));
    } else if (failure === "reader") f.requests[0].reject(new Error("private transport diagnostic"));
    else await answerHistory(f);
    await flush(); f.panel.render();
    assert.equal(f.created.length, 0, failure);
    assert.equal(f.download.hidden, true, failure);
    assert.equal(f.download.getAttribute("href"), null, failure);
    assert.equal(f.start.disabled, false, "an explicit retry remains possible");
    assert.equal(f.cancel.hidden, true);
    assert.equal(f.timers.size, 0);
    assert.doesNotMatch(f.status.textContent, /private|transport diagnostic|local blob|local download/);
    assert.ok(f.status.textContent, "failure must be visible to the operator");
    f.panel.dispose();
  }
});

test("retired control callbacks cannot mutate a remounted export panel", async () => {
  const old = fixture();
  old.start.emit("click"); await flush();
  const callbacks = Object.values(old.nodes).flatMap(node => [...node.listeners.values()].flat());
  const oldRequest = old.requests[0];
  old.panel.dispose();
  assert.ok(Object.values(old.nodes).every(node => [...node.listeners.values()].every(list => list.length === 0)));
  const fresh = fixture({ nodes: old.nodes });
  fresh.start.emit("click"); await answerHistory(fresh);
  const freshURL = fresh.download.href;
  const freshStatus = fresh.status.textContent;
  for (const callback of callbacks) callback({ preventDefault() {}, target: old.start });
  oldRequest.resolve(contextResponse(oldRequest)); await flush();
  old.panel.render(); old.panel.clear(); old.panel.suspend(); old.panel.restore(); old.panel.dispose();
  assert.equal(old.created.length, 0);
  assert.equal(fresh.download.href, freshURL);
  assert.equal(fresh.status.textContent, freshStatus);
  assert.equal(fresh.revoked.length, 0);
  fresh.panel.dispose();
  assert.deepEqual(fresh.revoked, [freshURL]);
});

test("page and packaged browser assets include the export controls and modules", () => {
  const html = readFileSync(new URL("../../crates/frankenterm-browser-ui/web/index.html", import.meta.url), "utf8");
  for (const id of IDS) assert.ok(new RegExp(`id=["']${id}["']`).test(html), `page must include ${id}`);
  const build = readFileSync(new URL("../../scripts/build-browser-ui.sh", import.meta.url), "utf8");
  for (const file of ["capture-export.mjs", "capture-export-panel.mjs"]) {
    assert.ok(build.includes(`$crate_dir/web/${file}`), `${file} must reach the packaged browser assets`);
  }
});
