import test from "node:test";
import assert from "node:assert/strict";
import { createHistoryLibrary, createHistorySearch } from "../../crates/frankenterm-browser-ui/web/history-search.mjs";

const OUTPUT_EPOCH = "0123456789abcdef0123456789abcdef";
const CAPTURE_UUID = "abcdef0123456789abcdef0123456789";
const captureCursor = (id, pane = "7", epoch = OUTPUT_EPOCH) =>
  `delta-v2:${epoch}:pane:${pane}:${BigInt(id) - 1n}`;

const flush = async () => { for (let n = 0; n < 8; n++) await Promise.resolve(); };
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
};
function hit(segment_id = 3, overrides = {}) {
  return { segment_id, pane_id: 7, score: -0.5, captured_at: 1000, content_len: 24,
    snippet: "synthetic needle", capture_cursor: captureCursor(segment_id, overrides.pane_id ?? 7), ...overrides };
}
const envelope = (rows = [hit()]) => JSON.stringify({ ok: true, data: { results: rows, total: rows.length } });
const pageEnvelope = (rows, cursor, nextCursor = null, limit = 2, fields = {}) => JSON.stringify({
  ok: true, data: { results: rows, total: rows.length, order: "newest", limit,
    page_cursor: cursor, next_cursor: nextCursor, ...fields },
});
function fixture() {
  let next = 0;
  const timers = new Map();
  const calls = [];
  const search = createHistorySearch({
    readBody(path, signal) {
      const reply = deferred();
      calls.push({ url: new URL(path, "http://localhost/"), signal, ...reply });
      return reply.promise;
    },
    setTimer(fn, ms) { const id = ++next; timers.set(id, { fn, ms }); return id; },
    clearTimer(id) { timers.delete(id); },
  });
  return { search, calls, timers };
}
async function answer(input, body) {
  const f = fixture();
  const pending = f.search.search(input);
  await flush();
  assert.equal(f.calls.length, 1);
  f.calls[0].resolve(body);
  const ok = await pending;
  assert.equal(f.timers.size, 0, "completed request releases its deadline");
  return { ...f, ok };
}

test("phrase search uses the real API filters and explicit FTS quoting", async () => {
  const { calls, search, ok } = await answer({ query: 'NOT "panic" & error', paneId: "007", sinceMs: "900", untilMs: "1100", limit: 20 }, envelope());
  assert.equal(ok, true);
  const params = calls[0].url.searchParams;
  assert.equal(calls[0].url.pathname, "/search");
  assert.equal(params.get("q"), '"NOT ""panic"" & error"');
  assert.equal(params.get("pane_id"), "7");
  assert.equal(params.get("since"), "900");
  assert.equal(params.get("until"), "1100");
  assert.equal(params.get("limit"), "20");
  assert.equal(search.snapshot().hits[0].segmentId, "3");
  assert.equal(search.snapshot().hits[0].captureCursor, captureCursor(3));
  assert.equal(search.snapshot().criteria.mode, "phrase");
});

test("raw FTS is opt-in; empty filters are omitted, not coerced to zero", async () => {
  const { calls, ok } = await answer({ query: 'panic OR "usage limit"', mode: "fts" }, envelope([]));
  assert.equal(ok, true);
  assert.equal(calls[0].url.searchParams.get("q"), 'panic OR "usage limit"');
  for (const key of ["pane_id", "since", "until", "offset"]) assert.equal(calls[0].url.searchParams.has(key), false);
});

test("query admission bounds the transmitted FTS text after phrase escaping", async () => {
  for (const query of ["x".repeat(2047), '"'.repeat(1024), 'x'.repeat(2045) + '"']) {
    const f = fixture();
    assert.equal(await f.search.search({ query }), false);
    assert.equal(f.calls.length, 0, "oversized encoded queries never reach the reader");
    assert.match(f.search.snapshot().error, /Shorten the query/);
    assert.match(f.search.snapshot().error, /phrase mode/);
  }
  for (const input of [
    { query: "x".repeat(2046) }, { query: '"'.repeat(1023) },
    { query: " " + "x".repeat(2046) + " " },
    { query: "x".repeat(2048), mode: "fts" },
    { query: "🧪".repeat(1024) }, { query: "界".repeat(2046) },
  ]) {
    const f = await answer(input, envelope([]));
    assert.equal(f.ok, true);
    const transmitted = f.calls[0].url.searchParams.get("q");
    assert.ok([...transmitted].length <= 2048, "the server counts Unicode scalars, not UTF-16 units");
    assert.ok(new TextEncoder().encode(transmitted).byteLength <= 8192);
  }
});

test("exact storage identities survive JSON numbers beyond 2^53", async () => {
  // Construct the wire text explicitly; JSON.stringify(Number) would round it.
  const wire = `{"ok":true,"data":{"total":1,"results":[{"segment_id":9223372036854775807,"pane_id":9223372036854775807,"captured_at":9007199254740993,"content_len":9007199254740995,"score":0,"snippet":"literal 123","capture_cursor":"${captureCursor("9223372036854775807", "9223372036854775807")}"}]}}`;
  const { search, ok, calls } = await answer({ query: "literal", paneId: "9223372036854775807", sinceMs: "9007199254740993" }, wire);
  assert.equal(ok, true);
  assert.equal(calls[0].url.searchParams.get("pane_id"), "9223372036854775807");
  assert.deepEqual(search.snapshot().hits[0], {
    segmentId: "9223372036854775807", paneId: "9223372036854775807", paneUuid: null, capturedAt: "9007199254740993",
    contentLength: "9007199254740995",
    captureCursor: captureCursor("9223372036854775807", "9223372036854775807"),
    score: 0, snippet: "literal 123",
  });
});

test("capture-scoped search sends the immutable pane pair and admits only attributed matching results", async () => {
  const input = { query: "needle", paneId: "007", paneUuid: CAPTURE_UUID };
  const f = fixture();
  const pending = f.search.search(input);
  input.paneId = "8"; input.paneUuid = "f".repeat(32);
  await flush();
  assert.equal(f.calls[0].url.searchParams.get("pane_id"), "7");
  assert.equal(f.calls[0].url.searchParams.get("pane_uuid"), CAPTURE_UUID);
  f.calls[0].resolve(envelope([hit(3, { pane_uuid: CAPTURE_UUID })]));
  assert.equal(await pending, true);
  assert.equal(f.search.snapshot().criteria.paneUuid, CAPTURE_UUID);
  assert.equal(f.search.snapshot().hits[0].paneUuid, CAPTURE_UUID);
  assert.throws(() => { f.search.snapshot().criteria.paneUuid = input.paneUuid; }, TypeError);
  assert.throws(() => { f.search.snapshot().hits[0].paneUuid = input.paneUuid; }, TypeError);

  for (const pane_uuid of [undefined, null, "f".repeat(32)]) {
    const denied = await answer({ query: "needle", paneId: "7", paneUuid: CAPTURE_UUID },
      envelope([hit(4, { pane_uuid: CAPTURE_UUID }), hit(3, { pane_uuid })]));
    assert.equal(denied.ok, false, "a matching prefix cannot hide another lifetime or unknown provenance");
    assert.equal(denied.search.snapshot().hits.length, 0);
  }
});

test("capture identity must be canonical and paired with an in-range pane before any request", async () => {
  const invalid = [
    { paneUuid: CAPTURE_UUID }, { paneId: "", paneUuid: CAPTURE_UUID },
    { paneId: "9223372036854775808", paneUuid: CAPTURE_UUID },
    ...["", 123, true, {}, "a".repeat(31), "a".repeat(33), CAPTURE_UUID.toUpperCase(),
      `${CAPTURE_UUID}\n`, ` ${CAPTURE_UUID}`, "abcd-ef01-2345-6789-abcdef0123456789", "g".repeat(32)]
      .map((paneUuid) => ({ paneId: "7", paneUuid })),
  ];
  for (const input of invalid) {
    const f = fixture();
    assert.equal(await f.search.search({ query: "needle", ...input }), false);
    assert.equal(f.calls.length, 0, "an invalid restriction must not become a broad search");
  }
  const general = await answer({ query: "needle", paneId: "7", paneUuid: null }, envelope());
  assert.equal(general.ok, true);
  assert.equal(general.calls[0].url.searchParams.has("pane_uuid"), false);
  assert.equal(general.search.snapshot().hits[0].paneUuid, null);
});

test("unscoped results preserve known capture identities and reject malformed provenance atomically", async () => {
  const f = await answer({ query: "needle" }, envelope([
    hit(5, { pane_uuid: CAPTURE_UUID }), hit(4, { pane_uuid: null }), hit(3),
  ]));
  assert.equal(f.ok, true);
  assert.deepEqual(f.search.snapshot().hits.map((row) => row.paneUuid), [CAPTURE_UUID, null, null]);
  for (const pane_uuid of ["", 123, false, {}, CAPTURE_UUID.toUpperCase(), `${CAPTURE_UUID}\n`, "x".repeat(32)]) {
    const denied = await answer({ query: "needle" }, envelope([hit(4), hit(3, { pane_uuid })]));
    assert.equal(denied.ok, false);
    assert.equal(denied.search.snapshot().hits.length, 0);
  }
});

test("capture lifetime remains bound through pagination and failed cross-lifetime continuations", async () => {
  const tagged = (id, uuid = CAPTURE_UUID) => hit(id, { pane_uuid: uuid });
  const f = await answer({ query: "needle", paneId: "7", paneUuid: CAPTURE_UUID, order: "newest", limit: 2 },
    pageEnvelope([tagged(9), tagged(8)], "scoped:first", "scoped:older"));
  assert.equal(f.ok, true);
  const first = f.search.snapshot();
  const wrong = f.search.nextPage(); await flush();
  assert.equal(f.calls[1].url.searchParams.get("pane_uuid"), CAPTURE_UUID);
  f.calls[1].resolve(pageEnvelope([tagged(7, "f".repeat(32))], "scoped:older"));
  assert.equal(await wrong, false);
  assert.equal(f.search.snapshot().hits, first.hits);
  assert.equal(f.search.snapshot().criteria.paneUuid, CAPTURE_UUID);
  const retry = f.search.nextPage(); await flush();
  f.calls[2].resolve(pageEnvelope([tagged(7)], "scoped:older"));
  assert.equal(await retry, true);
  const back = f.search.previousPage(); await flush();
  assert.equal(f.calls[3].url.searchParams.get("pane_uuid"), CAPTURE_UUID);
  f.calls[3].resolve(pageEnvelope([tagged(9), tagged(8)], "scoped:first", "scoped:older"));
  assert.equal(await back, true);
});

test("changing capture lifetime or returning to all history cancels the prior scoped request", async () => {
  for (const replacement of [{ paneId: "7", paneUuid: "f".repeat(32) }, {}]) {
    const f = fixture();
    const previous = f.search.search({ query: "needle", paneId: "7", paneUuid: CAPTURE_UUID });
    await flush();
    const next = f.search.search({ query: "needle", ...replacement }); await flush();
    assert.equal(f.calls[0].signal.aborted, true);
    f.calls[0].resolve(envelope([hit(3, { pane_uuid: CAPTURE_UUID })]));
    f.calls[1].resolve(envelope([hit(4, { pane_uuid: replacement.paneUuid ?? null })]));
    assert.equal(await previous, false);
    assert.equal(await next, true);
    assert.equal(f.search.snapshot().hits[0].segmentId, "4");
    assert.equal(f.search.snapshot().criteria.paneUuid, replacement.paneUuid ?? null);
  }
});

test("capture provenance is required and cannot retarget a result or admit a partial prefix", async () => {
  const invalid = [
    undefined, null, "", 123, "delta-v1:pane:7:2",
    `delta-v2:${OUTPUT_EPOCH}:all:2`,
    captureCursor(3, 8), captureCursor(2), captureCursor(4),
    captureCursor(3).replace(":pane:7:", ":pane:07:"),
    captureCursor(3).replace(/:2$/, ":02"),
    captureCursor(3, 7, OUTPUT_EPOCH.toUpperCase()),
    captureCursor(3) + "\0", captureCursor(3) + "\n", captureCursor(3) + "\r\n",
    `delta-v2:${OUTPUT_EPOCH}:pane:7:9223372036854775808`,
    "x".repeat(129),
  ];
  for (const cursor of invalid) {
    const { search, ok } = await answer({ query: "needle" },
      envelope([hit(4), hit(3, { capture_cursor: cursor })]));
    assert.equal(ok, false);
    assert.equal(search.snapshot().status, "error");
    assert.equal(search.snapshot().hits.length, 0, "no actionable accepted prefix");
  }
  const { search, ok } = await answer({ query: "needle" }, envelope([hit(1)]));
  assert.equal(ok, true);
  assert.equal(search.snapshot().hits[0].captureCursor, captureCursor(1));
  assert.throws(() => { search.snapshot().hits[0].captureCursor = captureCursor(2); }, TypeError);
});

test("invalid input cancels prior work and never reaches the reader", async () => {
  const invalid = [
    {}, { query: " " }, { query: "a".repeat(2049) }, { query: "a\0b" },
    { query: "a", mode: "unknown" }, { query: "a", paneId: "-1" },
    { query: "a", paneId: "18446744073709551616" }, { query: "a", paneId: 7 },
    { query: "a", paneId: "9223372036854775808" }, { query: "a", paneId: "18446744073709551615" },
    { query: "a", sinceMs: "1e3" }, { query: "a", untilMs: "9223372036854775808" },
    { query: "a", sinceMs: "12", untilMs: "11" }, { query: "a", limit: 201 }, { query: "a", limit: 0.5 },
    { query: "a", order: "oldest" }, { query: "a", order: null },
  ];
  for (const input of invalid) {
    const { search, calls, timers } = fixture();
    assert.equal(await search.search(input), false);
    assert.equal(calls.length, 0);
    assert.equal(timers.size, 0);
    assert.equal(search.snapshot().status, "error");
    assert.equal(search.snapshot().hits.length, 0);
  }
});

test("malformed, oversized, wrong-scope and duplicate results fail atomically", async () => {
  const invalidBodies = [
    "<html>private proxy failure</html>", "null", "[]", "{1:2}",
    JSON.stringify({ ok: false, error: "private backend detail", data: { results: [], total: 0 } }),
    JSON.stringify({ ok: true, data: { results: [hit()], total: 999 } }),
    envelope([hit(), hit()]), envelope([hit(0)]), envelope([hit(1, { pane_id: 8 })]),
    envelope([hit(1, { captured_at: 899 })]), envelope([hit(1, { captured_at: 1101 })]),
    envelope([hit(1, { snippet: 123 })]), envelope([hit(1, { score: null })]),
    envelope([hit(1, { content_len: -1 })]), envelope([hit(1, { snippet: "x".repeat(16 * 1024 + 1) })]),
    envelope([hit(1)]).replace('"segment_id":1', '"segment_id":1e0'),
    envelope([hit(1)]).replace('"segment_id":1', '"segment_id":"1"'),
    envelope([hit(1)]).replace('"segment_id":1', '"segment_id":9223372036854775808'),
    " ".repeat(8 * 1024 * 1024 + 1),
  ];
  for (const body of invalidBodies) {
    const { search, ok } = await answer({ query: "x", paneId: "7", sinceMs: "900", untilMs: "1100" }, body);
    assert.equal(ok, false);
    assert.equal(search.snapshot().status, "error");
    assert.equal(search.snapshot().hits.length, 0);
    assert.equal(search.snapshot().error.includes("private"), false);
  }
});

test("response count is bounded; missing snippets and unknown fields remain usable", async () => {
  const valid = await answer({ query: "x", limit: 2 }, envelope([hit(4, { snippet: null, future: true }), hit(3)]));
  assert.equal(valid.ok, true);
  assert.deepEqual(valid.search.snapshot().hits.map((row) => row.segmentId), ["4", "3"], "preserve server relevance order");
  assert.equal(valid.search.snapshot().hits[0].snippet, "");
  const invalid = await answer({ query: "x", limit: 1 }, envelope([hit(4), hit(3)]));
  assert.equal(invalid.ok, false);
});

test("replacing a search aborts it and ignores its later successful response", async () => {
  const { search, calls, timers } = fixture();
  const first = search.search({ query: "old" });
  await flush();
  const second = search.search({ query: "new" });
  await flush();
  assert.equal(calls[0].signal.aborted, true);
  assert.equal(timers.size, 1);
  calls[1].resolve(envelope([hit(22)]));
  assert.equal(await second, true);
  calls[0].resolve(envelope([hit(11)]));
  assert.equal(await first, false);
  await flush();
  assert.equal(search.snapshot().criteria.query, "new");
  assert.equal(search.snapshot().hits[0].segmentId, "22");
  assert.equal(timers.size, 0);
});

test("deadline bounds even a reader that never resolves or honors abort", async () => {
  const { search, calls, timers } = fixture();
  const pending = search.search({ query: "x" });
  await flush();
  const timer = [...timers.values()][0];
  assert.equal(timer.ms, 10000);
  timer.fn();
  assert.equal(await pending, false);
  assert.equal(calls[0].signal.aborted, true);
  assert.match(search.snapshot().error, /timed out/);
  assert.equal(timers.size, 0);
});

test("cancel/clear retire stale actions and settle outstanding searches", async () => {
  const { search, calls, timers } = fixture();
  const pending = search.search({ query: "x" });
  await flush();
  search.cancel();
  assert.equal(await pending, false);
  assert.equal(calls[0].signal.aborted, true);
  assert.equal(search.snapshot().status, "cancelled");
  assert.equal(search.snapshot().criteria, null);
  search.clear();
  assert.equal(search.snapshot().status, "idle");
  assert.equal(timers.size, 0);
  calls[0].reject(new Error("late private details"));
  await flush();
  assert.equal(search.snapshot().status, "idle");
});

test("result buttons are version-bound and cannot be retargeted by a new query", async () => {
  const { search } = await answer({ query: "x" }, envelope());
  const old = search.snapshot();
  assert.equal(search.hit(0, old.version).segmentId, "3");
  assert.equal(search.hit(-1, old.version), null);
  assert.equal(search.hit(0.5, old.version), null);
  assert.throws(() => { old.hits[0].paneId = "99"; }, TypeError);
  search.clear();
  assert.equal(search.hit(0, old.version), null);
  assert.equal(search.takeUpdate().status, "idle");
  assert.equal(search.takeUpdate(), null);
});

test("synchronous reader failure is finite and releases its timer", async () => {
  const search = createHistorySearch({ readBody() { throw new Error("private token must not leak"); } });
  assert.equal(await search.search({ query: "x" }), false);
  assert.equal(search.snapshot().error.includes("private"), false);
});

test("newest pages keep exact frozen cursors and original filters while replacing the visible page", async () => {
  const f = await answer({ query: 'error OR "usage limit"', mode: "fts", paneId: "007",
    sinceMs: "900", untilMs: "1100", limit: 50, order: "newest" },
  pageEnvelope([hit(9), hit(8)], "frozen:first", "frozen:older", 2));
  assert.equal(f.ok, true);
  const first = f.search.snapshot();
  assert.equal(f.calls[0].url.searchParams.get("order"), "newest");
  assert.equal(f.calls[0].url.searchParams.has("cursor"), false);
  assert.equal(first.paging.pageNumber, 1);
  assert.equal(first.paging.limit, 2, "server may clamp requested page size");
  assert.equal(first.paging.canPrevious, false);

  const next = f.search.nextPage(first.version);
  await flush();
  const params = f.calls[1].url.searchParams;
  assert.equal(params.get("cursor"), "frozen:older");
  assert.equal(params.get("limit"), "50", "keep original request, not effective clamp");
  for (const key of ["q", "pane_id", "since", "until", "order"]) {
    assert.equal(params.get(key), f.calls[0].url.searchParams.get(key), key);
  }
  assert.equal(f.search.hit(0, first.version), null, "old result actions retire before page loading");
  assert.equal(await f.search.nextPage(), false, "one page request owns the cursor");
  f.calls[1].resolve(pageEnvelope([hit(7), hit(6)], "frozen:older", null, 2));
  assert.equal(await next, true);
  assert.deepEqual(f.search.snapshot().hits.map((row) => row.segmentId), ["7", "6"]);
  assert.equal(f.search.snapshot().paging.pageNumber, 2);
  assert.equal(f.search.snapshot().paging.canPrevious, true);
  assert.equal(await f.search.nextPage(), false);

  const back = f.search.previousPage();
  await flush();
  assert.equal(f.calls[2].url.searchParams.get("cursor"), "frozen:first", "first page is re-read at its original boundary");
  f.calls[2].resolve(pageEnvelope([hit(9), hit(8)], "frozen:first", "frozen:older", 2));
  assert.equal(await back, true);
  assert.equal(f.search.snapshot().paging.pageNumber, 1);
  assert.equal(f.search.snapshot().paging.canPrevious, false);
  assert.equal(f.timers.size, 0);
});

test("ranked search never presents unsupported paging as a continuation", async () => {
  const f = await answer({ query: "error" }, envelope([hit(9), hit(8)]));
  assert.equal(f.calls[0].url.searchParams.has("order"), false);
  assert.equal(f.search.snapshot().paging, null);
  assert.equal(await f.search.nextPage(), false);
  assert.equal(await f.search.previousPage(), false);
  assert.equal(f.calls.length, 1);
});

test("paging requires the explicit bounded server contract before accepting any hit", async () => {
  const invalid = [
    envelope([hit(9), hit(8)]),
    pageEnvelope([hit(9), hit(8)], "first", null, 2, { order: "relevance" }),
    pageEnvelope([hit(9), hit(8)], "first", null, 0),
    pageEnvelope([hit(9), hit(8)], "first", null, 3),
    pageEnvelope([hit(9), hit(8)], "first", null, 1),
    pageEnvelope([hit(9), hit(8)], "first", null, 1.5),
    pageEnvelope([hit(9), hit(8)], "first", undefined, 2, { next_cursor: undefined }),
    pageEnvelope([hit(9), hit(8)], "first", "first", 2),
    pageEnvelope([hit(9)], "first", "older", 2),
    pageEnvelope([hit(8), hit(9)], "first", null, 2),
    pageEnvelope([hit(9), hit(8, { captured_at: 1001 })], "first", null, 2),
    pageEnvelope([hit(9), hit(8, { capture_cursor: captureCursor(8, 7, "a".repeat(32)) })], "first", null, 2),
  ];
  for (const cursor of [null, undefined, "", "x".repeat(1025), "private\n", "bad token", "x\0y", 123]) {
    invalid.push(pageEnvelope([hit(9), hit(8)], cursor, null, 2));
    if (cursor !== null) invalid.push(pageEnvelope([hit(9), hit(8)], "first", null, 2, { next_cursor: cursor }));
  }
  for (const body of invalid) {
    const f = await answer({ query: "error", order: "newest", limit: 2 }, body);
    assert.equal(f.ok, false, body.slice(0, 160));
    assert.equal(f.search.snapshot().hits.length, 0);
    assert.equal(f.search.snapshot().paging, null);
    assert.equal(await f.search.nextPage(), false);
  }
});

test("empty newest result has a real reusable page boundary and no invented next page", async () => {
  const f = await answer({ query: "error", order: "newest" }, pageEnvelope([], "frozen:empty"));
  assert.equal(f.ok, true);
  assert.equal(f.search.snapshot().paging.cursor, "frozen:empty");
  assert.equal(f.search.snapshot().paging.nextCursor, null);
  assert.equal(await f.search.nextPage(), false);
});

test("malformed, overlapping, cross-epoch and wrong-page continuations keep the last admitted page", async () => {
  const invalid = [
    pageEnvelope([hit(7)], "wrong-page", null),
    pageEnvelope([hit(7)], "older", null, 1),
    pageEnvelope([hit(8)], "older"),
    pageEnvelope([hit(9)], "older"),
    pageEnvelope([hit(7, { captured_at: 1001 })], "older"),
    pageEnvelope([hit(7, { capture_cursor: captureCursor(7, 7, "f".repeat(32)) })], "older"),
    pageEnvelope([hit(7), hit(6)], "older", "first"),
    "PRIVATE proxy diagnostics",
  ];
  for (const body of invalid) {
    const f = await answer({ query: "error", order: "newest", limit: 2 }, pageEnvelope([hit(9), hit(8)], "first", "older"));
    const first = f.search.snapshot();
    const pending = f.search.nextPage(); await flush();
    f.calls[1].resolve(body);
    assert.equal(await pending, false);
    const kept = f.search.snapshot();
    assert.equal(kept.status, "ready");
    assert.equal(kept.hits, first.hits);
    assert.equal(kept.paging, first.paging);
    assert.notEqual(kept.version, first.version);
    assert.equal(f.search.hit(0, first.version), null);
    assert.match(kept.error, /current page is kept/);
    assert.doesNotMatch(kept.error, /PRIVATE/);
    const retry = f.search.nextPage(); await flush();
    assert.equal(f.calls[2].url.searchParams.get("cursor"), "older");
    f.calls[2].resolve(pageEnvelope([hit(7)], "older"));
    assert.equal(await retry, true);
    assert.equal(f.search.snapshot().error, null);
  }
});

test("cancellation and deadlines retire a page request without losing its accepted predecessor", async () => {
  for (const action of ["cancel", "timeout"]) {
    const f = await answer({ query: "error", order: "newest", limit: 2 }, pageEnvelope([hit(9), hit(8)], "first", "older"));
    const pending = f.search.nextPage(); await flush();
    if (action === "cancel") f.search.cancel();
    else [...f.timers.values()][0].fn();
    assert.equal(await pending, false);
    assert.equal(f.calls[1].signal.aborted, true);
    assert.equal(f.search.snapshot().status, "ready");
    assert.equal(f.search.snapshot().paging.pageNumber, 1);
    assert.equal(f.search.snapshot().paging.nextCursor, "older");
    assert.equal(f.timers.size, 0);
    f.calls[1].resolve(pageEnvelope([hit(7)], "older")); await flush();
    assert.deepEqual(f.search.snapshot().hits.map((row) => row.segmentId), ["9", "8"]);
  }
});

test("new queries and clearing revoke page cursors and ignore an old continuation", async () => {
  for (const action of ["search", "clear"]) {
    const f = await answer({ query: "old", order: "newest", limit: 2 }, pageEnvelope([hit(9), hit(8)], "first", "older"));
    const pending = f.search.nextPage(); await flush();
    let replacement;
    if (action === "search") replacement = f.search.search({ query: "new" });
    else f.search.clear();
    assert.equal(await pending, false);
    assert.equal(f.calls[1].signal.aborted, true);
    f.calls[1].resolve(pageEnvelope([hit(7)], "older")); await flush();
    if (replacement) { f.calls[2].resolve(envelope([hit(99)])); assert.equal(await replacement, true); }
    assert.equal(f.search.snapshot().paging, null);
    assert.equal(await f.search.previousPage(), false);
    assert.equal(await f.search.nextPage(), false);
  }
});

test("page history stays bounded while next continues past its previous-page window", async () => {
  const f = await answer({ query: "error", order: "newest", limit: 1 }, pageEnvelope([hit(500)], "page:1", "page:2", 1));
  for (let page = 2; page <= 140; page += 1) {
    const pending = f.search.nextPage(); await flush();
    f.calls.at(-1).resolve(pageEnvelope([hit(501 - page)], `page:${page}`, `page:${page + 1}`, 1));
    assert.equal(await pending, true);
    assert.equal(f.search.snapshot().hits.length, 1, "retained hits never accumulate across pages");
  }
  assert.equal(f.search.snapshot().paging.pageNumber, 140);
  assert.equal(f.search.snapshot().paging.previousOmitted, true);
  for (let page = 139; page >= 13; page -= 1) {
    const pending = f.search.previousPage(); await flush();
    assert.equal(f.calls.at(-1).url.searchParams.get("cursor"), `page:${page}`);
    f.calls.at(-1).resolve(pageEnvelope([hit(501 - page)], `page:${page}`, `page:${page + 1}`, 1));
    assert.equal(await pending, true);
  }
  assert.equal(f.search.snapshot().paging.pageNumber, 13);
  assert.equal(f.search.snapshot().paging.canPrevious, false);
  assert.equal(await f.search.previousPage(), false);
  f.search.clear();
  assert.equal(f.timers.size, 0);
});

const saved = (overrides = {}) => ({ id: "saved-errors", name: "Build failures", query: "error OR panic",
  pane_id: 7, limit: 37, since_mode: "fixed", since_ms: 1001, enabled: true, ...overrides });
const bookmark = (overrides = {}) => ({ pane_id: 7, alias: "build", tags: ["prod"], description: "Build host", ...overrides });
const collection = (key, rows) => JSON.stringify({ ok: true, data: { [key]: rows, total: rows.length } });
function libraryFixture() {
  let next = 0;
  const timers = new Map(), calls = [];
  const library = createHistoryLibrary({
    readBody(path, signal) { const reply = deferred(); calls.push({ path, signal, ...reply }); return reply.promise; },
    setTimer(fn, ms) { const id = ++next; timers.set(id, { fn, ms }); return id; },
    clearTimer(id) { timers.delete(id); },
  });
  return { library, calls, timers };
}
async function loadLibrary(savedBody = collection("saved_searches", [saved()]), bookmarkBody = collection("bookmarks", [bookmark()])) {
  const f = libraryFixture();
  const pending = f.library.load();
  await flush();
  assert.deepEqual(f.calls.map((call) => call.path), ["saved-searches", "bookmarks"]);
  f.calls[0].resolve(savedBody); f.calls[1].resolve(bookmarkBody);
  const ok = await pending;
  assert.equal(f.timers.size, 0);
  return { ...f, ok };
}

test("saved items retain exact pane identities and the real fixed or last-run search boundary", async () => {
  const wire = collection("saved_searches", [saved(), saved({ id: "last", since_mode: "last_run", since_ms: 9999, last_run_at: 2002 }),
    saved({ id: "never", since_mode: "last_run", pane_id: null, last_run_at: null })])
    .replace('"pane_id":7', '"pane_id":18446744073709551615');
  const bookmarks = collection("bookmarks", [bookmark()]).replace('"pane_id":7', '"pane_id":9007199254740993');
  const f = await loadLibrary(wire, bookmarks);
  assert.equal(f.ok, true);
  const state = f.library.snapshot();
  assert.equal(state.savedSearches.items[0].paneId, "18446744073709551615");
  assert.equal(state.savedSearches.items[0].limit, "37");
  assert.equal(state.savedSearches.items[0].sinceMs, "1001");
  assert.equal(state.savedSearches.items[1].sinceMs, "2002", "last_run takes precedence over since_ms");
  assert.equal(state.savedSearches.items[2].sinceMs, null);
  assert.equal(state.savedSearches.items[2].paneId, null);
  assert.equal(state.bookmarks.items[0].paneId, "9007199254740993");
  assert.throws(() => { state.bookmarks.items[0].tags.push("changed"); }, TypeError);
  assert.equal(f.library.savedSearch(0, state.version).query, "error OR panic");
  assert.equal(f.library.bookmark(-1, state.version), null);
  assert.equal(f.library.savedSearch(0.5, state.version), null);
});

test("unsupported saved settings are retained with an explicit refusal instead of broadening scope", async () => {
  const f = await loadLibrary(collection("saved_searches", [
    saved({ since_mode: "relative" }), saved({ id: "large", limit: 201 }),
    saved({ id: "manual", enabled: false }), saved({ id: "out-of-range" }),
  ]).replace('"id":"out-of-range","name":"Build failures","query":"error OR panic","pane_id":7',
    '"id":"out-of-range","name":"Build failures","query":"error OR panic","pane_id":9223372036854775808'));
  assert.equal(f.ok, true);
  assert.match(f.library.snapshot().savedSearches.items[0].unavailable, /time mode/);
  assert.match(f.library.snapshot().savedSearches.items[1].unavailable, /201/);
  assert.equal(f.library.snapshot().savedSearches.items[2].unavailable, null, "disabled schedules can still be searched manually");
  assert.match(f.library.snapshot().savedSearches.items[3].unavailable, /captured-history limit/);
  assert.equal(f.library.snapshot().savedSearches.items[3].paneId, "9223372036854775808", "unsupported identity remains exact for diagnosis");
});

test("invalid saved-search responses fail as a whole while bookmarks remain usable", async () => {
  const invalid = ["private upstream diagnostics", "null", collection("bookmarks", []),
    collection("saved_searches", [saved(), saved()]),
    collection("saved_searches", [saved({ query: 123 })]),
    collection("saved_searches", [saved({ query: "x".repeat(2049) })]),
    collection("saved_searches", [saved({ name: "" })]),
    collection("saved_searches", [saved({ limit: 0 })]),
    collection("saved_searches", [saved({ enabled: "true" })]),
    collection("saved_searches", [saved({ since_ms: -1 })]),
    collection("saved_searches", [saved({ last_run_at: "1000" })]),
    collection("saved_searches", [saved()]).replace('"pane_id":7', '"pane_id":7e0'),
    collection("saved_searches", [saved()]).replace('"pane_id":7', '"pane_id":18446744073709551616'),
    collection("saved_searches", [saved()]).replace('"total":1', '"total":2'),
    collection("saved_searches", Array.from({ length: 501 }, (_, n) => saved({ id: String(n) }))),
    " ".repeat(8 * 1024 * 1024 + 1),
  ];
  for (const body of invalid) {
    const f = await loadLibrary(body);
    assert.equal(f.ok, false);
    assert.equal(f.library.snapshot().savedSearches.status, "error");
    assert.equal(f.library.snapshot().savedSearches.items.length, 0);
    assert.doesNotMatch(f.library.snapshot().savedSearches.error, /private/);
    assert.equal(f.library.snapshot().bookmarks.items[0].paneId, "7");
  }
});

test("malformed bookmarks cannot become actionable numeric identities or an accepted prefix", async () => {
  for (const rows of [[bookmark(), bookmark()], [bookmark({ pane_id: "7" })], [bookmark({ pane_id: 1.5 })],
    [bookmark({ tags: "prod" })], [bookmark({ tags: Array(65).fill("prod") })], [bookmark({ tags: [123] })],
    [bookmark({ description: 123 })], [bookmark({ description: "x".repeat(4097) })], [bookmark({ alias: "\0bad" })]]) {
    const f = await loadLibrary(collection("saved_searches", [saved()]), collection("bookmarks", rows));
    assert.equal(f.ok, false);
    assert.equal(f.library.snapshot().bookmarks.items.length, 0);
    assert.equal(f.library.snapshot().bookmarks.status, "error");
    assert.equal(f.library.snapshot().savedSearches.items.length, 1);
  }
});

test("a saved-items deadline preserves the answered endpoint and bounds an uncooperative reader", async () => {
  const f = libraryFixture();
  const pending = f.library.load(); await flush();
  f.calls[0].resolve(collection("saved_searches", [saved()])); await flush();
  const timer = [...f.timers.values()][0];
  assert.equal(timer.ms, 10000);
  timer.fn();
  assert.equal(await pending, false);
  assert.equal(f.calls[1].signal.aborted, true);
  assert.equal(f.library.snapshot().savedSearches.items.length, 1);
  assert.match(f.library.snapshot().bookmarks.error, /timed out/);
  assert.equal(f.timers.size, 0);
});

test("refresh, cancellation and session clearing retire saved actions and late response callbacks", async () => {
  const f = await loadLibrary();
  const oldVersion = f.library.snapshot().version;
  const first = f.library.load(); await flush();
  const second = f.library.load(); await flush();
  assert.equal(f.calls[2].signal.aborted, true);
  assert.equal(await first, false);
  assert.equal(f.library.savedSearch(0, oldVersion), null);
  f.calls[4].resolve(collection("saved_searches", [saved({ id: "new" })]));
  f.calls[5].resolve(collection("bookmarks", []));
  assert.equal(await second, true);
  f.calls[2].resolve(collection("saved_searches", [saved({ id: "old" })]));
  f.calls[3].reject(new Error("late private failure")); await flush();
  assert.equal(f.library.snapshot().savedSearches.items[0].id, "new");
  const pending = f.library.load(); await flush();
  f.library.cancel();
  assert.equal(await pending, false);
  assert.equal(f.library.snapshot().status, "cancelled");
  assert.equal(f.library.snapshot().savedSearches.items.length, 0);
  f.library.clear();
  f.calls[6].resolve(collection("saved_searches", [saved()]));
  f.calls[7].resolve(collection("bookmarks", [bookmark()])); await flush();
  assert.equal(f.library.snapshot().status, "idle");
  assert.equal(f.timers.size, 0);
});

test("synchronous saved-items failures produce finite errors without leaking backend text", async () => {
  const library = createHistoryLibrary({ readBody() { throw new Error("private credential"); } });
  assert.equal(await library.load(), false);
  assert.doesNotMatch(library.snapshot().savedSearches.error, /private|credential/);
  assert.doesNotMatch(library.snapshot().bookmarks.error, /private|credential/);
});
