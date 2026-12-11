import test from "node:test";
import assert from "node:assert/strict";
import { createDetectionHistory } from "../../crates/frankenterm-browser-ui/web/detection-history.mjs";

const EPOCH = "0123456789abcdef0123456789abcdef";
const SEGMENT_EPOCH = "a123456789abcdef0123456789abcdef";
const CAPTURE = "fedcba9876543210fedcba9876543210";
const OTHER_CAPTURE = "11111111111111111111111111111111";
const I64_MAX = 9_223_372_036_854_775_807n;
const I64_MIN = -9_223_372_036_854_775_808n;
const tick = () => new Promise(resolve => setImmediate(resolve));

// Emit actual JSON integer tokens, including values beyond Number precision.
function wire(value) {
  return JSON.stringify(value, (_key, item) => typeof item === "bigint" ? `INTEGER(${item})` : item)
    .replace(/"INTEGER\((-?[0-9]+)\)"/g, "$1");
}

function event(overrides = {}) {
  const id = overrides.id ?? 7n, paneId = overrides.pane_id ?? 3n;
  return { id, pane_id: paneId, event_cursor: `event-v1:${EPOCH}:all:${id}`, pane_uuid: CAPTURE,
    rule_id: "agent.prompt", event_type: "prompt_required", severity: "warning", confidence: 0.9,
    detected_at: 1000n, matched_text: "Waiting for approval\n", extracted: null,
    annotations: { triage_state: "open", note: "Check the failed build", labels: ["build", "urgent"] },
    ...overrides };
}

function response(rows = [], overrides = {}) {
  return wire({ ok: true, data: { observed_at: 2000n, total: rows.length, events: rows, ...overrides } });
}

function capture(row = event(), overrides = {}) {
  return JSON.stringify({ ok: true, data: { event_epoch: EPOCH, event_id: String(row.id),
    pane_id: String(row.pane_id), pane_uuid: row.pane_uuid, segment_id: "91", captured_at: "999",
    content_len: "128", capture_cursor: `delta-v2:${SEGMENT_EPOCH}:pane:${row.pane_id}:90`, ...overrides } });
}

function deferred() {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function fixture({ rows = [], read, ...options } = {}) {
  let serial = 0;
  const requests = [], timers = new Map();
  const history = createDetectionHistory({
    readBody(path, signal) {
      const url = new URL(path, "https://example.test/");
      requests.push({ url, signal });
      return read ? read(url, signal, requests.length) : response(rows);
    },
    setTimer(callback, delay) { const id = ++serial; timers.set(id, { callback, delay }); return id; },
    clearTimer(id) { timers.delete(id); },
    now: () => 0,
    ...options,
  });
  return { history, requests, timers, timeout() {
    assert.equal(timers.size, 1, "each active query or inspection owns one total deadline");
    const [id, timer] = [...timers][0];
    timers.delete(id); timer.callback();
    return timer.delay;
  } };
}

test("initial state and an empty historical response are bounded and immutable", async () => {
  const f = fixture();
  assert.deepEqual(f.history.snapshot(), { status: "idle", version: 0, rows: [], error: null,
    observedAt: null, capped: false, limit: 100, inspection: { status: "idle", error: null, index: null } });
  assert.equal(await f.history.search(), true);
  const state = f.history.snapshot();
  assert.equal(state.status, "ready");
  assert.equal(state.version, 1);
  assert.equal(state.observedAt, "2000");
  assert.equal(state.capped, false);
  assert.equal(f.requests[0].url.pathname, "/events");
  assert.equal(f.requests[0].url.searchParams.get("limit"), "100");
  assert.ok(Object.isFrozen(state) && Object.isFrozen(state.rows) && Object.isFrozen(state.inspection));
  assert.equal(f.timers.size, 0);
});

test("supported filters are encoded exactly with inclusive signed time bounds", async () => {
  const f = fixture({ rows: [event({ pane_id: 0n, detected_at: -5n,
    event_cursor: `event-v1:${EPOCH}:pane:0:7`, rule_id: "rule & + /", event_type: "type?= x" })] });
  assert.equal(await f.history.search({ paneId: "0", ruleId: "rule & + /", eventType: "type?= x",
    triageState: "handled", label: "<label>& #", since: "-5", until: "-5", unhandled: true, limit: 1 }), true);
  const params = f.requests[0].url.searchParams;
  assert.deepEqual(Object.fromEntries(params), { limit: "1", pane_id: "0", rule_id: "rule & + /",
    event_type: "type?= x", triage_state: "handled", label: "<label>& #", since: "-5", until: "-5", unhandled: "true" });
  assert.equal(f.history.snapshot().rows[0].detectedAt, "-5");
  assert.equal(f.history.snapshot().capped, true);
});

test("empty optional fields are omitted and whitespace text filters remain exact", async () => {
  const f = fixture({ rows: [event({ rule_id: "  exact  " })] });
  assert.equal(await f.history.search({ paneId: "", since: "", until: "", ruleId: "  exact  ",
    eventType: "", triageState: "", label: "", unhandled: false }), true);
  assert.deepEqual(Object.fromEntries(f.requests[0].url.searchParams), { limit: "100", rule_id: "  exact  " });
});

test("invalid filters fail locally instead of silently broadening the query", async () => {
  const malformed = [null, [], { unrelated: "ignored?" }, { paneId: 3 }, { paneId: null }, { paneId: "-1" },
    { paneId: "01" }, { paneId: " 1" }, { paneId: "1\n" }, { paneId: "9223372036854775808" },
    { since: "1.0" }, { until: "1e2" }, { since: "-0" }, { since: "-9223372036854775809" },
    { until: "9223372036854775808" }, { since: "2", until: "1" }, { label: null }, { ruleId: 9 },
    { eventType: "x".repeat(257) }, { triageState: "bad\0state" }, { limit: 0 }, { limit: 201 },
    { limit: 1.5 }, { limit: "10" }, { unhandled: "false" }];
  for (const filters of malformed) {
    const f = fixture();
    assert.equal(await f.history.search(filters), false, JSON.stringify(filters));
    assert.equal(f.requests.length, 0);
    assert.equal(f.history.snapshot().status, "error");
    assert.deepEqual(f.history.snapshot().rows, []);
    assert.equal(f.timers.size, 0);
  }
});

test("identities and timestamps preserve exact signed i64 values above Number precision", async () => {
  const rows = [event({ id: I64_MAX, pane_id: I64_MAX, detected_at: I64_MAX }),
    event({ id: I64_MIN, pane_id: 0n, detected_at: I64_MIN, event_cursor: null, pane_uuid: null })];
  const f = fixture({ read: () => response(rows, { observed_at: I64_MAX }) });
  assert.equal(await f.history.search({ since: String(I64_MIN), until: String(I64_MAX) }), true);
  const state = f.history.snapshot();
  assert.equal(state.observedAt, String(I64_MAX));
  assert.equal(state.rows[0].id, String(I64_MAX));
  assert.equal(state.rows[0].paneId, String(I64_MAX));
  assert.equal(state.rows[0].detectedAt, String(I64_MAX));
  assert.equal(state.rows[1].id, String(I64_MIN));
  assert.equal(state.rows[1].detectedAt, String(I64_MIN));
  assert.equal(state.rows[1].epoch, null);
});

test("old events with independently missing cursor or capture UUID remain readable", async () => {
  const rows = [event({ id: 4n, detected_at: 5000n, event_cursor: undefined }),
    event({ id: 3n, detected_at: 5000n, pane_uuid: undefined }),
    event({ id: 0n, detected_at: -1n, event_cursor: null, pane_uuid: null }),
    event({ id: -1n, detected_at: -1n, event_cursor: undefined, pane_uuid: undefined })];
  const f = fixture({ read: () => response(rows, { observed_at: 0n }) });
  assert.equal(await f.history.search(), true, "future saved timestamps need not be below observed_at");
  assert.deepEqual(f.history.snapshot().rows.map(row => [row.id, row.eventCursor !== null, row.paneUuid !== null]),
    [["4", false, true], ["3", true, false], ["0", false, false], ["-1", false, false]]);
  for (let index = 0; index < 4; index += 1) {
    assert.equal(await f.history.inspect(index), null);
    assert.equal(f.history.snapshot().status, "ready");
    assert.equal(f.history.snapshot().inspection.status, "error");
  }
  assert.equal(f.requests.length, 1, "display-only rows never fall back to current pane output");
});

test("server-redacted details stay literal and clipping is explicit without splitting surrogate pairs", async () => {
  const row = event({ matched_text: "x".repeat(16383) + "😀remaining",
    extracted: { nested: "not retained by the history controller" },
    annotations: { triage_state: "open", note: "n".repeat(16384) + "tail",
      labels: Array.from({ length: 70 }, () => "y".repeat(127) + "😀tail") } });
  const f = fixture({ rows: [row] });
  assert.equal(await f.history.search(), true);
  const result = f.history.snapshot().rows[0];
  assert.equal(result.matchedText, "x".repeat(16383));
  assert.equal(result.annotations.note.length, 16384);
  assert.equal(result.annotations.labels.length, 64);
  assert.ok(result.annotations.labels.every(label => label === "y".repeat(127)));
  assert.equal(result.detailsTruncated, true);
  assert.equal("extracted" in result, false);
  assert.ok(Object.isFrozen(result) && Object.isFrozen(result.annotations) && Object.isFrozen(result.annotations.labels));
  const literal = fixture({ rows: [event({ matched_text: "<script>alert('literal')</script>\u001b[31m",
    annotations: { triage_state: null, note: null, labels: [] } })] });
  assert.equal(await literal.history.search(), true);
  assert.equal(literal.history.snapshot().rows[0].matchedText, "<script>alert('literal')</script>\u001b[31m");
  assert.equal(literal.history.snapshot().rows[0].detailsTruncated, false);
});

test("missing annotations and redacted metadata do not invalidate exact server-side filters", async () => {
  for (const annotations of [undefined, null, { triage_state: "[REDACTED]", note: null, labels: ["[REDACTED]"] }]) {
    const f = fixture({ rows: [event({ annotations })] });
    assert.equal(await f.history.search({ triageState: "raw value", label: "raw label" }), true);
    assert.equal(f.history.snapshot().rows[0].annotations === null, annotations == null);
  }
});

test("returned-count caps are truthful and no cursor or fake history pagination is requested", async () => {
  const f = fixture({ rows: [event({ id: 2n }), event({ id: 1n })] });
  assert.equal(await f.history.search({ limit: 2 }), true);
  assert.equal(f.history.snapshot().capped, true);
  assert.equal(await f.history.search({ limit: 200 }), true);
  assert.equal(f.history.snapshot().capped, false, "a lower server cap is unknown, not a fabricated complete result");
  assert.equal(f.requests.length, 2);
  assert.ok(f.requests.every(({ url }) => [...url.searchParams.keys()].every(key => key === "limit")));
  assert.equal("hasMore" in f.history.snapshot(), false);
});

test("a malformed row rejects the whole response without partial history publication", async () => {
  const patches = [{ id: "6" }, { id: 1.5 }, { id: I64_MAX + 1n }, { id: I64_MIN - 1n },
    { pane_id: "3" }, { pane_id: -1n }, { detected_at: "1000" }, { detected_at: I64_MIN - 1n },
    { rule_id: 7 }, { event_type: null }, { severity: "s".repeat(257) }, { confidence: null },
    { matched_text: {} }, { annotations: { labels: [7] } }, { annotations: { labels: null } }];
  for (const patch of patches) {
    const f = fixture({ rows: [event({ id: 9n }), event({ id: 6n, ...patch })] });
    assert.equal(await f.history.search(), false, wire(patch));
    assert.equal(f.history.snapshot().status, "error");
    assert.deepEqual(f.history.snapshot().rows, []);
    assert.equal(f.history.snapshot().observedAt, null);
    assert.equal(f.timers.size, 0);
  }
});

test("numeric identity strings, exponents, negative zero, overflow and malformed envelopes are rejected", async () => {
  const valid = response([event()]);
  const bodies = ["not JSON", JSON.stringify({ ok: false, error: "private backend detail" }),
    response([event()], { observed_at: "2000" }), response([event()], { observed_at: -1n }),
    response([event()], { observed_at: I64_MAX + 1n }), response([event()], { total: 1000 }),
    response([event()], { total: "1" }), response([event()], { events: null }),
    valid.replace('"id":7,', '"id":7e0,'), valid.replace('"pane_id":3,', '"pane_id":-0,'),
    valid.replace('"detected_at":1000,', '"detected_at":1e3,')];
  for (const body of bodies) {
    const f = fixture({ read: () => body });
    assert.equal(await f.history.search(), false);
    assert.deepEqual(f.history.snapshot().rows, []);
    assert.equal(f.history.snapshot().error.includes("private backend detail"), false);
  }
});

test("history rejects duplicate IDs, reversed ordering and returned rows outside exact filters", async () => {
  const cases = [
    { rows: [event(), event()] },
    { rows: [event({ id: 1n }), event({ id: 2n })] },
    { rows: [event({ id: 2n, detected_at: 1n }), event({ id: 1n, detected_at: 2n })] },
    { rows: [event({ event_cursor: `event-v1:${EPOCH}:pane:3:7` })], filters: { paneId: "4" } },
    { rows: [event()], filters: { ruleId: "different" } },
    { rows: [event()], filters: { eventType: "different" } },
    { rows: [event()], filters: { since: "1001" } },
    { rows: [event()], filters: { until: "999" } },
    { rows: [event({ id: 8n }), event()], filters: { limit: 1 } },
  ];
  for (const { rows, filters } of cases) {
    const f = fixture({ rows });
    assert.equal(await f.history.search(filters), false);
    assert.equal(f.history.snapshot().status, "error");
    assert.deepEqual(f.history.snapshot().rows, []);
  }
});

test("present event cursors must match epoch, exact row ID and the current query scope", async () => {
  const malformed = ["", false, `event-v1:${EPOCH}:all:8`, `event-v1:${EPOCH}:all:07`,
    `event-v1:${EPOCH}:pane:4:7`, `event-v1:${EPOCH}:pane:3:7`, `event-v1:${EPOCH}:all:7\n`,
    `event-v1:${EPOCH.toUpperCase()}:all:7`, `event-v1:${EPOCH}:all:9223372036854775808`];
  for (const event_cursor of malformed) {
    const f = fixture({ rows: [event({ event_cursor })] });
    assert.equal(await f.history.search(), false, String(event_cursor));
  }
  const scoped = fixture({ rows: [event()] });
  assert.equal(await scoped.history.search({ paneId: "3" }), false, "scoped requests cannot accept all-feed tokens");
  const mixed = fixture({ rows: [event({ id: 8n }), event({ event_cursor: `event-v1:${SEGMENT_EPOCH}:all:7` })] });
  assert.equal(await mixed.history.search(), false);
  for (const pane_uuid of ["", 3, CAPTURE.toUpperCase(), `${CAPTURE}\n`]) {
    const f = fixture({ rows: [event({ pane_uuid })] });
    assert.equal(await f.history.search(), false);
  }
});

test("response budget is enforced in UTF-8 bytes before JSON parsing", async () => {
  const bodies = [" ".repeat(8 * 1024 * 1024 + 1),
    response([event({ matched_text: "é".repeat(4 * 1024 * 1024) })])];
  assert.ok(bodies[1].length < 8 * 1024 * 1024, "multibyte fixture defeats a character-only limit");
  for (const body of bodies) {
    const f = fixture({ read: () => body });
    assert.equal(await f.history.search(), false);
    assert.deepEqual(f.history.snapshot().rows, []);
  }
});

test("search replacement settles an uncooperative old reader and ignores its late failure", async () => {
  const old = deferred();
  const f = fixture({ read: (_url, _signal, count) => count === 1 ? old.promise : response([event({ id: 22n })]) });
  const first = f.history.search();
  await tick();
  const second = f.history.search({ limit: 5 });
  assert.equal(await first, false);
  assert.equal(await second, true);
  assert.equal(f.requests[0].signal.aborted, true);
  const state = f.history.snapshot();
  old.reject(new Error("stale sensitive backend failure"));
  await tick();
  assert.equal(f.history.snapshot(), state);
  assert.equal(state.rows[0].id, "22");
  assert.equal(state.limit, 5);
  assert.equal(f.timers.size, 0);
});

test("cancel clears retained rows and settles a reader that never honors AbortSignal", async () => {
  const pending = deferred();
  const f = fixture({ read: () => pending.promise });
  const task = f.history.search();
  await tick();
  f.history.cancel();
  assert.equal(await task, false);
  assert.equal(f.history.snapshot().status, "cancelled");
  assert.deepEqual(f.history.snapshot().rows, []);
  assert.equal(f.requests[0].signal.aborted, true);
  assert.equal(f.timers.size, 0);
  const cancelled = f.history.snapshot();
  pending.resolve(response([event()]));
  await tick();
  assert.equal(f.history.snapshot(), cancelled);
});

test("a malformed replacement query retires the previous request before validation", async () => {
  const pending = deferred();
  const f = fixture({ read: () => pending.promise });
  const task = f.history.search();
  await tick();
  assert.equal(await f.history.search({ paneId: "not an integer" }), false);
  assert.equal(await task, false);
  assert.equal(f.history.snapshot().status, "error");
  assert.equal(f.requests.length, 1);
  assert.equal(f.timers.size, 0);
});

test("query deadline settles a hung reader and cannot publish a late result", async () => {
  const pending = deferred();
  const f = fixture({ read: () => pending.promise, timeoutMs: 27 });
  const task = f.history.search();
  await tick();
  assert.equal(f.timeout(), 27);
  assert.equal(await task, false);
  assert.match(f.history.snapshot().error, /timed out/);
  const state = f.history.snapshot();
  pending.resolve(response([event()]));
  await tick();
  assert.equal(f.history.snapshot(), state);
  assert.equal(f.timers.size, 0);
});

test("elapsed monotonic deadline is enforced even when the timer callback is withheld", async () => {
  let clock = 0;
  const f = fixture({ timeoutMs: 10, now: () => clock,
    read: () => { clock = 10; return response([event()]); } });
  assert.equal(await f.history.search(), false);
  assert.match(f.history.snapshot().error, /timed out/);
  assert.deepEqual(f.history.snapshot().rows, []);
  assert.equal(f.timers.size, 0);
});

test("invalid clocks, throwing timer setup and reader failures retire without leaking private errors", async () => {
  const cases = [{ now: () => NaN }, { now: () => -1 }, { setTimer() { throw new Error("private timer detail"); } },
    { read() { throw new Error("private network detail"); } }];
  for (const options of cases) {
    const f = fixture(options);
    assert.equal(await f.history.search(), false);
    assert.equal(f.history.snapshot().status, "error");
    assert.equal(f.history.snapshot().error.includes("private"), false);
    assert.equal(f.timers.size, 0);
  }
  let reads = 0;
  const backwards = fixture({ now: () => ++reads === 1 ? 2 : 1 });
  assert.equal(await backwards.history.search(), false);
  assert.equal(backwards.requests.length, 0);
  assert.equal(backwards.timers.size, 0);
});

test("inspection resolves an exact capture without changing rows or query generation", async () => {
  const selected = event({ id: 9_007_199_254_740_993n, pane_id: 9_007_199_254_740_995n });
  const f = fixture({ read: url => url.pathname === "/events" ? response([selected]) : capture(selected,
    { segment_id: "9007199254740997", captured_at: String(I64_MAX), content_len: String(I64_MAX),
      capture_cursor: `delta-v2:${SEGMENT_EPOCH}:pane:${selected.pane_id}:9007199254740996` }) });
  assert.equal(await f.history.search(), true);
  const before = f.history.snapshot();
  const hit = await f.history.inspect(0);
  assert.deepEqual(hit, { paneId: String(selected.pane_id), paneUuid: CAPTURE,
    segmentId: "9007199254740997", capturedAt: String(I64_MAX), contentLength: String(I64_MAX),
    captureCursor: `delta-v2:${SEGMENT_EPOCH}:pane:${selected.pane_id}:9007199254740996` });
  assert.ok(Object.isFrozen(hit));
  const params = f.requests[1].url.searchParams;
  assert.equal(f.requests[1].url.pathname, "/events/capture");
  assert.equal(params.get("cursor"), selected.event_cursor);
  assert.equal(params.get("pane_id"), String(selected.pane_id));
  assert.equal(params.get("pane_uuid"), CAPTURE);
  assert.equal(f.history.snapshot().version, before.version);
  assert.equal(f.history.snapshot().rows, before.rows);
  assert.deepEqual(f.history.snapshot().inspection, { status: "idle", index: null, error: null });
  assert.equal(f.timers.size, 0);
});

test("inspection preserves a scoped event token and accepts independent segment epoch", async () => {
  const selected = event({ event_cursor: `event-v1:${EPOCH}:pane:3:7` });
  const f = fixture({ read: url => url.pathname === "/events" ? response([selected]) : capture(selected) });
  assert.equal(await f.history.search({ paneId: "3" }), true);
  const hit = await f.history.inspect(0);
  assert.equal(hit.captureCursor, `delta-v2:${SEGMENT_EPOCH}:pane:3:90`);
  assert.equal(f.requests[1].url.searchParams.get("cursor"), selected.event_cursor);
});

test("inspection rejects wrong event, pane lifetime and capture metadata without fallback", async () => {
  const patches = [{ event_id: "8" }, { event_id: 7 }, { event_epoch: SEGMENT_EPOCH }, { pane_id: "4" },
    { pane_uuid: OTHER_CAPTURE }, { segment_id: "0" }, { segment_id: "091" }, { segment_id: 91 },
    { captured_at: "-1" }, { captured_at: 999 }, { content_len: "9223372036854775808" },
    { capture_cursor: `delta-v2:${SEGMENT_EPOCH}:pane:3:91` },
    { capture_cursor: `delta-v2:${SEGMENT_EPOCH}:pane:4:90` },
    { capture_cursor: `delta-v2:${SEGMENT_EPOCH}:pane:3:90\n` }];
  for (const patch of patches) {
    const f = fixture({ read: url => url.pathname === "/events" ? response([event()]) : capture(event(), patch) });
    assert.equal(await f.history.search(), true);
    assert.equal(await f.history.inspect(0), null, JSON.stringify(patch));
    assert.equal(f.history.snapshot().status, "ready");
    assert.equal(f.history.snapshot().rows.length, 1);
    assert.equal(f.history.snapshot().inspection.status, "error");
    assert.equal(f.history.snapshot().inspection.index, 0);
    assert.equal(f.requests.length, 2);
    assert.equal(f.timers.size, 0);
  }
});

test("missing retained source and oversized inspection bodies retain history and show a bounded error", async () => {
  for (const body of [JSON.stringify({ ok: false, error: "private capture unavailable details" }),
    " ".repeat(8193), capture(event(), { ignored: "é".repeat(4096) })]) {
    const f = fixture({ read: url => url.pathname === "/events" ? response([event()]) : body });
    assert.equal(await f.history.search(), true);
    assert.equal(await f.history.inspect(0), null);
    assert.equal(f.history.snapshot().rows.length, 1);
    assert.equal(f.history.snapshot().inspection.error.includes("private"), false);
    assert.equal(f.requests.length, 2);
  }
});

test("invalid inspection indices never read or retarget another row", async () => {
  const f = fixture({ rows: [event()] });
  assert.equal(await f.history.inspect(0), null);
  assert.equal(f.requests.length, 0);
  assert.equal(await f.history.search(), true);
  for (const index of [-1, 0.1, "0", 1, Infinity]) {
    assert.equal(await f.history.inspect(index), null);
    assert.equal(f.history.snapshot().inspection.index, null);
  }
  assert.equal(f.requests.length, 1);
});

test("a replacement inspection settles the first and late completion cannot publish or navigate", async () => {
  const pending = deferred();
  const rows = [event({ id: 8n }), event({ id: 7n })];
  const f = fixture({ read: (url, _signal, count) => url.pathname === "/events" ? response(rows)
    : count === 2 ? pending.promise : capture(rows[1]) });
  assert.equal(await f.history.search(), true);
  const version = f.history.snapshot().version;
  const first = f.history.inspect(0);
  await tick();
  assert.equal(f.history.snapshot().inspection.index, 0);
  const second = f.history.inspect(1);
  assert.equal(await first, null);
  assert.equal((await second).segmentId, "91");
  assert.equal(f.history.snapshot().version, version);
  assert.equal(f.requests[1].signal.aborted, true);
  const state = f.history.snapshot();
  pending.resolve(capture(rows[0]));
  await tick();
  assert.equal(f.history.snapshot(), state);
});

test("a new query retires pending inspection and its late success cannot open a stale capture", async () => {
  const pending = deferred();
  const f = fixture({ read: url => url.pathname === "/events" ? response([event()]) : pending.promise });
  assert.equal(await f.history.search(), true);
  const lookup = f.history.inspect(0);
  await tick();
  assert.equal(await f.history.search(), true);
  assert.equal(await lookup, null);
  const state = f.history.snapshot();
  pending.resolve(capture());
  await tick();
  assert.equal(f.history.snapshot(), state);
  assert.equal(f.requests[1].signal.aborted, true);
});

test("clear, cancel and disposal settle pending inspections and erase retained history", async () => {
  for (const method of ["clear", "cancel", "dispose"]) {
    const pending = deferred();
    const f = fixture({ read: url => url.pathname === "/events" ? response([event()]) : pending.promise });
    assert.equal(await f.history.search(), true);
    const lookup = f.history.inspect(0);
    await tick();
    f.history[method]();
    assert.equal(await lookup, null);
    assert.equal(f.history.snapshot().status, method === "cancel" ? "cancelled" : "idle");
    assert.deepEqual(f.history.snapshot().rows, []);
    assert.equal(f.history.snapshot().inspection.status, "idle");
    assert.equal(f.timers.size, 0);
    const state = f.history.snapshot();
    pending.reject(new Error("stale private lookup"));
    await tick();
    assert.equal(f.history.snapshot(), state);
    if (method === "dispose") {
      assert.equal(await f.history.search(), false);
      assert.equal(await f.history.inspect(0), null);
      f.history.clear(); f.history.cancel(); f.history.dispose();
      assert.equal(f.history.snapshot(), state);
    }
  }
});

test("inspection has its own total deadline while preserving the historical query", async () => {
  const pending = deferred();
  const f = fixture({ timeoutMs: 31,
    read: url => url.pathname === "/events" ? response([event()]) : pending.promise });
  assert.equal(await f.history.search(), true);
  const before = f.history.snapshot();
  const lookup = f.history.inspect(0);
  await tick();
  assert.equal(f.timeout(), 31);
  assert.equal(await lookup, null);
  assert.equal(f.history.snapshot().version, before.version);
  assert.equal(f.history.snapshot().rows, before.rows);
  assert.match(f.history.snapshot().inspection.error, /timed out/);
  const timedOut = f.history.snapshot();
  pending.resolve(capture());
  await tick();
  assert.equal(f.history.snapshot(), timedOut);
});

test("inspection checks elapsed time without depending on timer delivery", async () => {
  let clock = 0;
  const f = fixture({ now: () => clock, timeoutMs: 10, read: url => {
    if (url.pathname === "/events") return response([event()]);
    clock = 10;
    return capture();
  } });
  assert.equal(await f.history.search(), true);
  assert.equal(await f.history.inspect(0), null);
  assert.match(f.history.snapshot().inspection.error, /timed out/);
  assert.equal(f.timers.size, 0);
});

test("dependencies and deadline limits reject invalid construction", () => {
  for (const dependencies of [{}, { readBody: null }, { readBody() {}, now: null },
    { readBody() {}, setTimer: null }, { readBody() {}, clearTimer: false },
    ...[0, 60001, 1.5, Infinity, "1000"].map(timeoutMs => ({ readBody() {}, timeoutMs }))]) {
    assert.throws(() => createDetectionHistory(dependencies));
  }
});
