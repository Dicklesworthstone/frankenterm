import test from "node:test";
import assert from "node:assert/strict";
import { createCaptureExport } from "../../crates/frankenterm-browser-ui/web/capture-export.mjs";
import { decodeCaptureContext } from "../../crates/frankenterm-browser-ui/web/pane-output.mjs";

const EPOCH = "0123456789abcdef0123456789abcdef";
const CAPTURE = "fedcba9876543210fedcba9876543210";
const encodedBytes = value => new TextEncoder().encode(JSON.stringify(value)).byteLength;
const tick = () => new Promise(resolve => setImmediate(resolve));
function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function selected(overrides = {}) {
  const capture = { paneId: "7", paneUuid: CAPTURE, segmentId: "50", capturedAt: "1000",
    contentLength: "7", captureCursor: `delta-v2:${EPOCH}:pane:7:49`, ...overrides.capture };
  return { capture, paneUuid: CAPTURE, anchorSequence: "5", anchorContent: "anchor\n",
    anchorTruncated: false, ...overrides, capture };
}

function row(id, seq, content = `row ${id}\n`, extra = {}) {
  return { segment_id: String(id), pane_id: "7", pane_uuid: CAPTURE, seq: String(seq),
    captured_at: String(900 + Number(id)), content_len: String(new TextEncoder().encode(content).byteLength),
    content, truncated: false, ...extra };
}

function anchorRow(target) {
  return row(target.capture.segmentId, target.anchorSequence, target.anchorContent, {
    pane_id: target.capture.paneId, pane_uuid: target.paneUuid,
    captured_at: target.capture.capturedAt, content_len: target.capture.contentLength,
    truncated: target.anchorTruncated,
  });
}

// A finite retained store, independent of the exporter's traversal. Global
// segment IDs interleave other panes; only per-pane sequence proves adjacency.
function serverReply(url, target, storedRows, pageSize = 32) {
  const params = url.searchParams;
  assert.equal(url.pathname, "/captures/context");
  assert.equal(params.get("pane_id"), target.capture.paneId);
  assert.equal(params.get("pane_uuid"), target.paneUuid);
  assert.equal(params.get("anchor_id"), target.capture.segmentId);
  assert.equal(params.get("captured_at"), target.capture.capturedAt);
  assert.equal(params.get("content_len"), target.capture.contentLength);
  assert.equal(params.get("cursor"), target.capture.captureCursor);
  assert.equal(params.has("before_id"), !params.has("after_id"));
  const rows = [...storedRows, anchorRow(target)].sort((a, b) =>
    BigInt(a.segment_id) < BigInt(b.segment_id) ? -1 : 1);
  const direction = params.has("before_id") ? "earlier" : "later";
  const boundaryId = params.get(direction === "earlier" ? "before_id" : "after_id");
  const boundary = rows.find(item => item.segment_id === boundaryId);
  assert.ok(boundary, "a request must continue from an actual retained boundary");
  const horizon = params.has("horizon_id")
    ? rows.find(item => item.segment_id === params.get("horizon_id")) : rows.at(-1);
  assert.ok(horizon);
  const candidates = rows.filter(item => BigInt(item.segment_id) <= BigInt(horizon.segment_id)
    && (direction === "earlier" ? BigInt(item.segment_id) < BigInt(boundaryId) : BigInt(item.segment_id) > BigInt(boundaryId)));
  const limit = Math.min(pageSize, Number(params.get("limit")));
  assert.ok(limit >= 1 && limit <= 32);
  const page = direction === "earlier" ? candidates.slice(-limit) : candidates.slice(0, limit);
  const next = candidates.length > page.length
    ? (direction === "earlier" ? page[0] : page.at(-1)).segment_id : null;
  return { ok: true, data: {
    anchor: { segment_id: target.capture.segmentId, pane_id: target.capture.paneId,
      pane_uuid: target.paneUuid, seq: target.anchorSequence, captured_at: target.capture.capturedAt,
      content_len: target.capture.contentLength, capture_cursor: target.capture.captureCursor },
    direction, before_id: direction === "earlier" ? boundaryId : null,
    after_id: direction === "later" ? boundaryId : null,
    boundary_seq: boundary.seq, horizon_id: horizon.segment_id, horizon_seq: horizon.seq,
    segments: page, next_before_id: direction === "earlier" ? next : null,
    next_after_id: direction === "later" ? next : null,
    has_gaps: false, retained_prefix_missing: false,
  } };
}

function fixture({ target = selected(), rows = [], pageSize = 32, read, decode = decodeCaptureContext, ...options } = {}) {
  const requests = [], timers = new Map();
  let serial = 0;
  const exporter = createCaptureExport({
    readBody(path, signal) {
      const url = new URL(path, "https://example.test/");
      requests.push({ url, signal });
      return read ? read(url, signal, requests.length)
        : JSON.stringify(serverReply(url, target, rows, pageSize));
    },
    decodeContext: decode,
    setTimer(callback, delay) { const id = ++serial; timers.set(id, { callback, delay }); return id; },
    clearTimer(id) { timers.delete(id); },
    ...options,
  });
  return { exporter, target, rows, requests, timers,
    start: () => exporter.start(target),
    timeout() {
      assert.equal(timers.size, 1, "the whole export owns one deadline");
      const [id, timer] = [...timers][0];
      timers.delete(id); timer.callback();
      return timer.delay;
    },
  };
}

test("one admitted segment still validates its anchor and preserves unknown original completeness", async () => {
  const f = fixture({ maxSegments: 1 });
  assert.equal(await f.start(), true);
  const result = f.exporter.snapshot(), artifact = result.artifact;
  assert.equal(result.status, "ready");
  assert.equal(f.requests.length, 1);
  assert.equal(artifact.schema, "ft.capture-export.v1");
  assert.equal(artifact.content_provenance, "server_redacted");
  assert.deepEqual(artifact.segments.map(item => item.content), ["anchor\n"]);
  assert.deepEqual(artifact.coverage, {
    outcome: "retained_window", limit: null, earlier_exhausted: true, later_exhausted: true,
    original_prefix: "unknown", gap_history: "unavailable", has_gaps: false,
    truncated: false, retained_prefix_missing: false,
  });
  assert.equal(artifact.capture.horizon_id, "50");
  assert.equal(artifact.capture.horizon_seq, "5");
  assert.equal(result.progress.bytes, encodedBytes(artifact));
  assert.ok(result.progress.bytes <= artifact.limits.max_bytes);
  assert.equal(f.timers.size, 0);
});

test("multiple pages on both sides export chronological exact rows with the anchor once", async () => {
  const rows = [row(4, 0), row(9, 1), row(17, 2), row(32, 3), row(41, 4),
    row(61, 6), row(72, 7), row(83, 8), row(94, 9)];
  const f = fixture({ rows, pageSize: 2 });
  assert.equal(await f.start(), true);
  const result = f.exporter.snapshot();
  assert.deepEqual(result.artifact.segments.map(item => item.segment_id), ["4", "9", "17", "32", "41", "50", "61", "72", "83", "94"]);
  assert.deepEqual(result.artifact.segments.map(item => item.seq), Array.from({ length: 10 }, (_, i) => String(i)));
  assert.equal(result.artifact.segments.filter(item => item.segment_id === "50").length, 1);
  assert.equal(result.artifact.segments.map(item => item.content).join(""),
    "row 4\nrow 9\nrow 17\nrow 32\nrow 41\nanchor\nrow 61\nrow 72\nrow 83\nrow 94\n");
  assert.equal(result.artifact.coverage.has_gaps, false, "global ID gaps are other panes, not missing capture sequence");
  assert.deepEqual(f.requests.map(({ url }) => url.searchParams.get("before_id") ?? `after:${url.searchParams.get("after_id")}`),
    ["50", "32", "9", "after:50", "after:72"]);
  assert.ok(f.requests.slice(1).every(({ url }) => url.searchParams.get("horizon_id") === "94"));
  assert.equal(result.progress.bytes, encodedBytes(result.artifact));
  assert.equal(result.progress.segments, 10);
  assert.equal(result.progress.requests, 5);
});

test("new output cannot extend the horizon after the first validated page", async () => {
  const target = selected(), rows = [row(32, 3), row(41, 4), row(61, 6)];
  const f = fixture({ target, read(url, _signal, count) {
    if (count === 2) rows.push(row(99, 7, "arrived during export"));
    return JSON.stringify(serverReply(url, target, rows, 1));
  } });
  assert.equal(await f.start(), true);
  const artifact = f.exporter.snapshot().artifact;
  assert.equal(artifact.capture.horizon_id, "61");
  assert.deepEqual(artifact.segments.map(item => item.segment_id), ["32", "41", "50", "61"]);
  assert.ok(f.requests.slice(1).every(({ url }) => url.searchParams.get("horizon_id") === "61"));
  assert.equal(JSON.stringify(artifact).includes("arrived during export"), false);
});

test("all source identities remain exact decimal strings above Number precision", async () => {
  const target = selected({
    capture: { paneId: "9007199254740993", paneUuid: CAPTURE, segmentId: "9007199254741001",
      capturedAt: "9223372036854775807", contentLength: "9007199254740995",
      captureCursor: `delta-v2:${EPOCH}:pane:9007199254740993:9007199254741000` },
    anchorSequence: "9007199254740997",
  });
  const before = row("9007199254740999", "9007199254740996", "previous", {
    pane_id: target.capture.paneId, captured_at: "9007199254740999", content_len: "9007199254740993",
  });
  const f = fixture({ target, rows: [before] });
  assert.equal(await f.start(), true);
  const artifact = f.exporter.snapshot().artifact;
  assert.equal(artifact.capture.pane_id, "9007199254740993");
  assert.equal(artifact.capture.anchor.captured_at, "9223372036854775807");
  assert.equal(artifact.capture.anchor.seq, "9007199254740997");
  assert.equal(artifact.segments[0].segment_id, "9007199254740999");
  assert.equal(artifact.segments[0].content_len, "9007199254740993");
  assert.ok(artifact.segments.every(item => [item.segment_id, item.pane_id, item.seq, item.captured_at, item.content_len]
    .every(value => typeof value === "string")));
});

test("segment budgets retain the nearest earlier rows without skipping to an older page prefix", async () => {
  const f = fixture({ rows: [row(17, 2), row(32, 3), row(41, 4), row(61, 6)], maxSegments: 3 });
  assert.equal(await f.start(), true);
  const result = f.exporter.snapshot();
  assert.deepEqual(result.artifact.segments.map(item => item.segment_id), ["32", "41", "50"]);
  assert.equal(result.artifact.coverage.outcome, "bounded");
  assert.equal(result.artifact.coverage.limit, "segments");
  assert.equal(result.artifact.coverage.earlier_exhausted, false);
  assert.equal(result.artifact.coverage.later_exhausted, false);
  assert.equal(result.progress.segments, 3);
  assert.equal(f.requests.length, 1);
});

test("request budgets return only fully verified retained rows and an explicit bounded outcome", async () => {
  const f = fixture({ rows: [row(17, 2), row(32, 3), row(41, 4), row(61, 6)], pageSize: 1, maxRequests: 1 });
  assert.equal(await f.start(), true);
  const result = f.exporter.snapshot();
  assert.deepEqual(result.artifact.segments.map(item => item.segment_id), ["41", "50"]);
  assert.equal(result.artifact.coverage.limit, "requests");
  assert.equal(result.progress.requests, 1);
  assert.equal(f.requests.length, 1);
});

test("byte budgets count encoded UTF-8 and JSON escapes, and never silently cut a row", async () => {
  for (const content of ["😀".repeat(400), "\u0000".repeat(400), '"'.repeat(1200)]) {
    const f = fixture({ rows: [row(41, 4, content)], maxBytes: 2048 });
    assert.equal(await f.start(), true);
    const result = f.exporter.snapshot();
    assert.equal(result.artifact.coverage.limit, "bytes");
    assert.deepEqual(result.artifact.segments.map(item => item.segment_id), ["50"]);
    assert.equal(result.progress.bytes, encodedBytes(result.artifact));
    assert.ok(result.progress.bytes <= 2048);
    assert.equal(result.artifact.coverage.truncated, false, "budget omission is distinct from source truncation");
  }
  const ascii = fixture({ rows: [row(41, 4, "A".repeat(400))], maxBytes: 2048 });
  assert.equal(await ascii.start(), true);
  assert.equal(ascii.exporter.snapshot().artifact.coverage.limit, null);
  assert.equal(ascii.exporter.snapshot().artifact.segments[0].content, "A".repeat(400));
});

test("empty captured text still consumes metadata bytes and row capacity", async () => {
  const rows = Array.from({ length: 10 }, (_, i) => row(i + 1, i, ""));
  const target = selected({ anchorSequence: "10", anchorContent: "", capture: { contentLength: "0" } });
  const f = fixture({ target, rows, maxBytes: 1600 });
  assert.equal(await f.start(), true);
  const result = f.exporter.snapshot();
  assert.equal(result.artifact.coverage.limit, "bytes");
  assert.ok(result.artifact.segments.length >= 1 && result.artifact.segments.length < 11);
  assert.ok(encodedBytes(result.artifact) <= 1600);
  assert.ok(result.artifact.segments.every(item => item.content === ""));
});

test("source clipping, observed sequence gaps and retained-prefix loss stay explicit", async () => {
  const f = fixture({ target: selected({ hasGaps: true, retainedPrefixMissing: true }),
    rows: [row(17, 1, "prefix kept", { truncated: true, content_len: "99999" }), row(41, 4)] });
  assert.equal(await f.start(), true);
  const artifact = f.exporter.snapshot().artifact;
  assert.equal(artifact.coverage.has_gaps, true);
  assert.equal(artifact.coverage.retained_prefix_missing, true);
  assert.equal(artifact.coverage.truncated, true);
  assert.equal(artifact.coverage.original_prefix, "unknown");
  assert.equal(artifact.coverage.gap_history, "unavailable");
  assert.equal(artifact.segments[0].content_len, "99999");
  assert.equal(artifact.segments[0].content, "prefix kept");
  const observed = fixture({ rows: [row(41, 2)] });
  assert.equal(await observed.start(), true);
  assert.equal(observed.exporter.snapshot().artifact.coverage.has_gaps, true,
    "the shared decoder discovers a sequence gap even if the server flag is false");
});

test("anchor truncation remains explicit even when no neighboring segments exist", async () => {
  const f = fixture({ target: selected({ anchorTruncated: true }) });
  assert.equal(await f.start(), true);
  assert.equal(f.exporter.snapshot().artifact.segments[0].truncated, true);
  assert.equal(f.exporter.snapshot().artifact.coverage.truncated, true);
});

test("an overlarge anchor or invalid target never produces an export or opens unbounded work", async () => {
  const f = fixture({ maxBytes: 100 });
  assert.equal(await f.start(), false);
  assert.equal(f.exporter.snapshot().status, "error");
  assert.equal(f.exporter.snapshot().artifact, null);
  assert.equal(f.requests.length, 0);
  assert.equal(f.timers.size, 0);
  for (const target of [
    selected({ capture: { paneId: "18446744073709551615" } }),
    selected({ capture: { contentLength: "9223372036854775808" } }),
    selected({ capture: { segmentId: "050" } }),
    selected({ capture: { captureCursor: `delta-v2:${EPOCH}:pane:7:48` } }),
    selected({ anchorSequence: 5 }), selected({ paneUuid: "unknown" }),
    selected({ anchorTruncated: "false" }), selected({ hasGaps: "false" }),
  ]) {
    const invalid = fixture({ target });
    assert.equal(await invalid.start(), false);
    assert.equal(invalid.requests.length, 0);
    assert.equal(invalid.exporter.snapshot().artifact, null);
  }
});

test("malformed identity, horizon and continuation responses discard all previously collected content", async () => {
  const changes = [
    data => { data.anchor.pane_uuid = "a".repeat(32); },
    data => { data.anchor.seq = "6"; },
    data => { data.horizon_id = "99"; data.horizon_seq = "9"; },
    data => { data.next_after_id = data.before_id; },
    data => { data.next_before_id = data.before_id; },
    data => { data.segments[0].pane_uuid = "b".repeat(32); },
    data => { data.segments[0].seq = data.boundary_seq; },
    data => { data.segments[0].captured_at = 123; },
    data => { data.segments[0].content = 123; },
  ];
  for (const change of changes) {
    const target = selected(), rows = [row(17, 2), row(32, 3), row(41, 4), row(61, 6)];
    const f = fixture({ target, read(url, _signal, count) {
      const response = serverReply(url, target, rows, 1);
      if (count === 2) change(response.data);
      return JSON.stringify(response);
    } });
    assert.equal(await f.start(), false);
    assert.equal(f.requests.length, 2);
    assert.equal(f.exporter.snapshot().status, "error");
    assert.equal(f.exporter.snapshot().artifact, null);
    assert.equal(f.exporter.snapshot().progress.bytes, 0);
    assert.equal(f.timers.size, 0);
  }
});

test("a one-segment budget cannot bypass verification of the first response", async () => {
  const target = selected();
  const f = fixture({ target, maxSegments: 1, read(url) {
    const response = serverReply(url, target, []);
    response.data.anchor.capture_cursor = response.data.anchor.capture_cursor.replace(EPOCH, "f".repeat(32));
    return JSON.stringify(response);
  } });
  assert.equal(await f.start(), false);
  assert.equal(f.requests.length, 1);
  assert.equal(f.exporter.snapshot().artifact, null);
});

test("a page exceeding the requested row limit is rejected before bounded output is offered", async () => {
  const target = selected();
  const f = fixture({ target, maxSegments: 2, read(url) {
    const response = serverReply(url, target, [row(32, 3), row(41, 4)]);
    response.data.segments = [row(32, 3), row(41, 4)];
    response.data.next_before_id = null;
    return JSON.stringify(response);
  } });
  assert.equal(await f.start(), false);
  assert.equal(f.exporter.snapshot().artifact, null);
});

test("one total deadline settles an uncooperative reader without publishing partial or late content", async () => {
  const held = deferred();
  const f = fixture({ read: () => held.promise, timeoutMs: 1234 });
  const pending = f.start(); await tick();
  assert.equal(f.timeout(), 1234);
  assert.equal(await pending, false);
  assert.equal(f.requests[0].signal.aborted, true);
  assert.equal(f.exporter.snapshot().status, "error");
  assert.match(f.exporter.snapshot().error, /timed out/);
  assert.equal(f.exporter.snapshot().artifact, null);
  const settled = f.exporter.snapshot();
  held.resolve(JSON.stringify(serverReply(f.requests[0].url, f.target, [])));
  await tick();
  assert.equal(f.exporter.snapshot(), settled);
  assert.equal(f.requests.length, 1);
});

test("the deadline is not restarted after successful pages", async () => {
  const held = deferred(), target = selected(), rows = [row(32, 3), row(41, 4)];
  const f = fixture({ target, read(url, _signal, count) {
    return count === 1 ? JSON.stringify(serverReply(url, target, rows, 1)) : held.promise;
  } });
  const pending = f.start();
  const firstTimer = [...f.timers][0][0];
  await tick();
  assert.equal(f.requests.length, 2);
  assert.equal([...f.timers][0][0], firstTimer);
  assert.equal(f.exporter.snapshot().progress.segments, 2);
  f.timeout(); assert.equal(await pending, false);
  assert.equal(f.exporter.snapshot().artifact, null);
});

test("elapsed time rejects a late response even when the browser withholds the timer callback", async () => {
  const held = deferred();
  let time = 100;
  const f = fixture({ now: () => time, timeoutMs: 1234, read: () => held.promise });
  const pending = f.start(); await tick();
  time += 1234;
  // Do not run the scheduled timeout: background throttling can delay it.
  held.resolve(JSON.stringify(serverReply(f.requests[0].url, f.target, [])));
  assert.equal(await pending, false);
  assert.equal(f.exporter.snapshot().artifact, null);
  assert.match(f.exporter.snapshot().error, /timed out/);
  assert.equal(f.requests[0].signal.aborted, true);
  assert.equal(f.timers.size, 0);
});

test("decoding time is included in the total deadline and a regressed clock cannot authorize output", async () => {
  for (const nextTime of [50, -1, NaN]) {
    let time = 0;
    const f = fixture({ now: () => time, timeoutMs: 50, decode(...args) {
      const page = decodeCaptureContext(...args);
      time = nextTime;
      return page;
    } });
    assert.equal(await f.start(), false);
    assert.equal(f.exporter.snapshot().artifact, null);
    assert.equal(f.exporter.snapshot().status, "error");
    assert.equal(f.timers.size, 0);
  }
});

test("cancel releases accumulated content and suppresses a stale reader and decoder", async () => {
  const held = deferred(), target = selected(), rows = [row(32, 3), row(41, 4)];
  let decodes = 0;
  const f = fixture({ target, read(url, _signal, count) {
    return count === 1 ? JSON.stringify(serverReply(url, target, rows, 1)) : held.promise;
  }, decode(...args) { decodes++; return decodeCaptureContext(...args); } });
  const pending = f.start(); await tick();
  assert.equal(f.exporter.snapshot().progress.segments, 2);
  f.exporter.cancel();
  assert.equal(await pending, false);
  assert.deepEqual(f.exporter.snapshot().progress, { requests: 0, segments: 0, bytes: 0 });
  assert.equal(f.exporter.snapshot().status, "cancelled");
  assert.equal(f.exporter.snapshot().artifact, null);
  assert.equal(f.timers.size, 0);
  assert.equal(f.requests[1].signal.aborted, true);
  held.resolve(JSON.stringify(serverReply(f.requests[1].url, target, rows, 1))); await tick();
  assert.equal(decodes, 1);
  assert.equal(f.exporter.snapshot().status, "cancelled");
  assert.equal(f.requests.length, 2);
});

test("a replacement export owns its result when an earlier request finishes late", async () => {
  const held = deferred(), first = selected();
  const second = selected({ capture: { paneId: "8", captureCursor: `delta-v2:${EPOCH}:pane:8:49` },
    anchorContent: "second\n" });
  const f = fixture({ read(url) {
    return url.searchParams.get("pane_id") === "7" ? held.promise : JSON.stringify(serverReply(url, second, []));
  } });
  const obsolete = f.exporter.start(first); await tick();
  assert.equal(await f.exporter.start(second), true);
  assert.equal(await obsolete, false);
  const result = f.exporter.snapshot();
  held.resolve(JSON.stringify(serverReply(f.requests[0].url, first, []))); await tick();
  assert.equal(f.exporter.snapshot(), result);
  assert.equal(result.artifact.capture.pane_id, "8");
  assert.equal(result.artifact.segments[0].content, "second\n");
  assert.equal(f.timers.size, 0);
});

test("start copies admitted identity and text without mutating the caller's inspection", async () => {
  const held = deferred(), target = selected(), original = structuredClone(target);
  const f = fixture({ target, read: () => held.promise });
  const pending = f.start(); await tick();
  target.capture.segmentId = "99"; target.anchorContent = "changed inspector";
  held.resolve(JSON.stringify(serverReply(f.requests[0].url, original, [])));
  assert.equal(await pending, true);
  const artifact = f.exporter.snapshot().artifact;
  assert.equal(artifact.capture.anchor.segment_id, "50");
  assert.equal(artifact.segments[0].content, "anchor\n");
  assert.equal(target.capture.segmentId, "99");
  assert.ok(Object.isFrozen(artifact) && Object.isFrozen(artifact.segments) && Object.isFrozen(artifact.segments[0]));
});

test("clear and dispose retire prepared data, owned timers, and queued callbacks", async () => {
  const f = fixture();
  assert.equal(await f.start(), true);
  f.exporter.clear();
  assert.equal(f.exporter.snapshot().status, "idle");
  assert.equal(f.exporter.snapshot().artifact, null);
  const held = deferred(), suspended = fixture({ read: () => held.promise });
  const pending = suspended.start(); await tick();
  const callback = [...suspended.timers][0][1].callback;
  suspended.exporter.dispose();
  assert.equal(await pending, false);
  const state = suspended.exporter.snapshot();
  callback();
  assert.equal(await suspended.start(), false);
  assert.equal(suspended.exporter.snapshot(), state);
  assert.equal(state.artifact, null);
  assert.equal(suspended.requests.length, 1);
  assert.equal(suspended.timers.size, 0);
});

test("transport errors and malformed bodies expose finite diagnostics without retained content", async () => {
  for (const read of [() => { throw new Error("private query and terminal output"); },
    () => Promise.reject(new Error("private response")), () => "not JSON"] ) {
    const f = fixture({ read });
    assert.equal(await f.start(), false);
    const result = f.exporter.snapshot();
    assert.equal(result.status, "error"); assert.equal(result.artifact, null);
    assert.equal(JSON.stringify(result).includes("private"), false);
    assert.equal(f.timers.size, 0);
  }
});

test("export bounds and dependencies reject invalid configuration before any request", () => {
  for (const key of ["maxBytes", "maxSegments", "maxRequests", "timeoutMs"]) {
    for (const value of [0, -1, NaN, Infinity, 1.5, Number.MAX_SAFE_INTEGER, "2"]) {
      assert.throws(() => createCaptureExport({ readBody() {}, decodeContext: decodeCaptureContext, [key]: value }));
    }
  }
  for (const dependencies of [{}, { readBody() {} }, { readBody() {}, decodeContext: null },
    { readBody() {}, decodeContext: decodeCaptureContext, setTimer: null }]) {
    assert.throws(() => createCaptureExport(dependencies));
  }
});
