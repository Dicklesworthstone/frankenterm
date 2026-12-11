import test from "node:test";
import assert from "node:assert/strict";
import { createPaneOutput, mountPaneOutput, paneLinkFragment, paneLinkTarget } from "../../crates/frankenterm-browser-ui/web/pane-output.mjs";
import { handleFleetKey } from "../../crates/frankenterm-browser-ui/web/app.mjs";
import { readFileSync } from "node:fs";

const OUTPUT_EPOCH = "0123456789abcdef0123456789abcdef";
const OTHER_OUTPUT_EPOCH = "ffffffffffffffffffffffffffffffff";
const deltaCursor = (id, pane = "7", epoch = OUTPUT_EPOCH, paneUuid = null) => paneUuid === null
  ? `delta-v2:${epoch}:pane:${pane}:${id}`
  : `delta-v3:${epoch}:pane:${pane}:capture:${paneUuid}:${id}`;

function assertResume(source, id, pane = "7", paneUuid = null) {
  assert.equal(source.url.searchParams.get("cursor"), deltaCursor(id, pane, OUTPUT_EPOCH, paneUuid));
  assert.equal(source.url.searchParams.has("since_id"), false);
}

function fixture(options = {}) {
  const sources = [];
  const timers = new Map();
  let nextTimer = 0;
  const setTimer = (fn, delay) => { const id = ++nextTimer; timers.set(id, { fn, delay }); return id; };
  const clearTimer = (id) => timers.delete(id);
  class Source {
    static CLOSED = 2;
    constructor(url) {
      this.url = new URL(url);
      this.readyState = 1;
      this.defaultPaneUuid = options.defaultPaneUuid;
      this.closed = false;
      this.handlers = new Map();
      sources.push(this);
    }
    addEventListener(type, handler) {
      const list = this.handlers.get(type) ?? [];
      list.push(handler);
      this.handlers.set(type, list);
    }
    close() { this.closed = true; this.readyState = Source.CLOSED; }
    emit(type, data, lastEventId) {
      if (type === "ready") {
        this.serverReady = true;
        lastEventId ??= JSON.parse(data).data.cursor;
      }
      lastEventId ??= "";
      for (const handler of this.handlers.get(type) ?? []) handler({ type, data, lastEventId });
    }
    fail(permanent = true) {
      this.serverReady = false;
      this.readyState = permanent ? Source.CLOSED : 0;
      this.emit("error");
    }
  }
  const output = createPaneOutput({
    apiRoot: new URL("https://example.test/prefix/"), EventSourceImpl: Source,
    setTimer, clearTimer, ...options,
  });
  return {
    output, sources, timers, setTimer, clearTimer,
    latest: () => sources.at(-1),
    retry() {
      assert.equal(timers.size, 1);
      const [id, { fn, delay }] = timers.entries().next().value;
      timers.delete(id); fn(); return delay;
    },
  };
}

// The server writes resume_after_id as an integer token, even above 2^53.
function readyPayload(pane, resume, epoch = OUTPUT_EPOCH, paneUuid = null) {
  const cursor = deltaCursor(resume, pane, epoch, paneUuid);
  return `{"schema":"ft.stream.v1","stream":"deltas","kind":"ready","data":{"pane_id":${pane},"pane_uuid":${JSON.stringify(paneUuid)},"gap_scope":${JSON.stringify(paneUuid === null ? "pane" : "unavailable")},"resume_after_id":${resume},"cursor":${JSON.stringify(cursor)}}}`;
}

function control(source, kind, data = { pane_id: 7 }, inheritedId) {
  if (kind === "ready") {
    const token = source.url.searchParams.get("cursor");
    const after = source.lastDelta ?? token?.split(":").at(-1) ?? source.url.searchParams.get("since_id") ?? "0";
    const epoch = source.lastEpoch ?? token?.split(":")[1] ?? OUTPUT_EPOCH;
    source.emit(kind, readyPayload(data.pane_id, after, epoch, source.url.searchParams.get("pane_uuid")), inheritedId);
    return;
  }
  source.emit(kind, JSON.stringify({ schema: "ft.stream.v1", stream: "deltas", kind, data }), inheritedId);
}

function beginDelivery(source) {
  if (!source.serverReady) control(source, "ready", { pane_id: source.url.searchParams.get("pane_id") });
}

// The server's capture UUID for a delta; left out unless a test names one,
// as older servers send it.
function paneUuidField(overrides) {
  return overrides.paneUuid === undefined ? "" : `,"pane_uuid":${JSON.stringify(overrides.paneUuid)}`;
}

function delta(source, id, content, pane = "7", overrides = {}) {
  beginDelivery(source);
  const payload = `{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":` +
    `{"pane_id":${pane},"segment_id":${id},"seq":${overrides.sequence ?? id}${paneUuidField({ paneUuid: source.defaultPaneUuid, ...overrides })},` +
    `"content":${JSON.stringify(content)}}}`;
  source.lastDelta = id;
  source.lastEpoch = overrides.epoch ?? OUTPUT_EPOCH;
  source.emit("delta", overrides.payload ?? payload,
    overrides.cursor ?? deltaCursor(id, pane, source.lastEpoch, source.url.searchParams.get("pane_uuid")));
}

test("selection opens one pane-scoped, read-only live stream", () => {
  const f = fixture();
  f.output.select("7");
  assert.equal(f.sources.length, 1);
  assert.equal(f.latest().url.pathname, "/prefix/stream/deltas");
  assert.equal(f.latest().url.searchParams.get("pane_id"), "7");
  assert.equal(f.latest().url.searchParams.get("max_hz"), "50");
  assert.equal(f.latest().url.searchParams.has("since_id"), false);
  assert.equal(f.output.snapshot().status, "connecting");
  control(f.latest(), "ready");
  assert.equal(f.output.snapshot().status, "connected");
  assert.equal(f.output.snapshot().cursor, "0");
});

test("fresh ready checkpoints survive quiet reconnect, pause and suspension with exact identities", () => {
  const pane = "18446744073709551615";
  for (const baseline of ["0", "9007199254740993", "9223372036854775806"]) {
    for (const action of ["native", "replacement", "pause", "suspend"]) {
      const f = fixture(); f.output.select(pane);
      const first = f.latest();
      first.emit("ready", readyPayload(pane, baseline));
      assert.equal(f.output.snapshot().status, "connected");
      assert.equal(f.output.snapshot().cursor, baseline);
      assert.equal(f.output.snapshot().sequence, null);
      assert.equal(f.output.snapshot().text, "");
      assert.equal(f.timers.size, 0);
      if (action === "native") first.fail(false);
      else if (action === "replacement") { first.fail(); f.retry(); }
      else if (action === "pause") { f.output.pause(); f.output.resume(); }
      else { f.output.suspend(); f.output.restore(); }
      if (action === "native") assert.equal(f.sources.length, 1);
      else assertResume(f.latest(), baseline, pane);
      assert.equal(f.output.snapshot().unanchored, false);
      f.latest().emit("ready", readyPayload(pane, baseline));
      const next = (BigInt(baseline) + 1n).toString();
      delta(f.latest(), next, "after quiet disconnect", pane, { sequence: "0" });
      assert.equal(f.output.snapshot().cursor, next);
      assert.equal(f.output.snapshot().text, "after quiet disconnect");
      assert.equal(f.output.snapshot().sequenceDiscontinuities, 0);
      assert.equal(f.output.snapshot().retainedPrefixMissing, false);
      assert.equal(f.timers.size, 0);
    }
  }
});

test("a pin resumes the exact capture and preserves retention and loss evidence", () => {
  const uuid = OTHER_OUTPUT_EPOCH;
  const f = fixture({ defaultPaneUuid: uuid });
  f.output.select("7", { paneUuid: uuid });
  const live = f.latest();
  delta(live, "9007199254740992", "first", "7", { sequence: "1" });
  delta(live, "9007199254740993", "A😀BC", "7", { sequence: "3" });
  const pin = f.output.forkLive({ maxChars: 5, maxChunks: 1 });
  const resumed = f.latest();
  assert.notEqual(resumed, live);
  assertResume(resumed, "9007199254740993", "7", uuid);
  assert.equal(pin.snapshot().text, "A😀BC");
  assert.equal(pin.snapshot().discardedChars, 5);
  assert.equal(pin.snapshot().sequenceDiscontinuities, 1);
  delta(resumed, "9007199254740993", "overlap", "7", { sequence: "3" });
  assert.equal(pin.snapshot().text, "A😀BC");
  f.output.close();
  delta(resumed, "9007199254740994", "next", "7", { sequence: "4" });
  assert.equal(pin.snapshot().text, "next");
  assert.equal(pin.snapshot().sequenceDiscontinuities, 1);
  assert.equal(pin.snapshot().discardedChars, 10);
  assert.equal(f.output.snapshot().text, "");
});

test("a paused pin keeps the last accepted position even for an idle pane", () => {
  const f = fixture();
  f.output.select("7");
  const live = f.latest();
  live.emit("ready", readyPayload("7", "9007199254740993"));
  f.output.pause();
  const pin = f.output.forkLive({ maxChars: 1024, maxChunks: 2 });
  assert.equal(f.sources.length, 1);
  assert.equal(pin.snapshot().status, "paused");
  assert.equal(pin.snapshot().text, "");
  pin.resume();
  assertResume(f.latest(), "9007199254740993");
  delta(f.latest(), "9007199254740994", "first visible output");
  assert.equal(pin.snapshot().text, "first visible output");
  assert.equal(f.output.snapshot().status, "paused");
});

test("capture-bound output keeps its UUID and exact v3 checkpoint across every reconnect path", () => {
  const pane = "18446744073709551615", baseline = "9223372036854775806";
  for (const action of ["native", "replacement", "pause", "suspend"]) {
    const f = fixture({ defaultPaneUuid: OUTPUT_EPOCH });
    f.output.select(pane, { paneUuid: OUTPUT_EPOCH });
    const first = f.latest();
    assert.equal(first.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
    first.emit("ready", readyPayload(pane, baseline, OUTPUT_EPOCH, OUTPUT_EPOCH));
    assert.equal(f.output.snapshot().resumeCursor, deltaCursor(baseline, pane, OUTPUT_EPOCH, OUTPUT_EPOCH));
    if (action === "native") first.fail(false);
    else if (action === "replacement") { first.fail(); f.retry(); }
    else if (action === "pause") { f.output.pause(); f.output.resume(); }
    else { f.output.suspend(); f.output.restore(); }
    const resumed = f.latest();
    assert.equal(resumed.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
    if (action !== "native") assertResume(resumed, baseline, pane, OUTPUT_EPOCH);
    resumed.emit("ready", readyPayload(pane, baseline, OUTPUT_EPOCH, OUTPUT_EPOCH));
    delta(resumed, "9223372036854775807", "selected capture", pane, { sequence: "80" });
    assert.equal(f.output.snapshot().text, "selected capture");
    assert.equal(f.output.snapshot().cursor, "9223372036854775807");
    assert.equal(f.output.snapshot().paneUuid, OUTPUT_EPOCH);
    assert.equal(f.output.snapshot().status, "connected");
  }
});

test("a scoped ready must confirm both the requested capture and a capture-bound cursor", () => {
  for (const change of [
    (data) => { delete data.pane_uuid; },
    (data) => { data.pane_uuid = null; },
    (data) => { data.pane_uuid = OTHER_OUTPUT_EPOCH; },
    (data) => { data.pane_uuid = `${OUTPUT_EPOCH}\n`; },
    (data) => { data.cursor = deltaCursor("9"); },
    (data) => { data.cursor = deltaCursor("9", "7", OUTPUT_EPOCH, OTHER_OUTPUT_EPOCH); },
  ]) {
    const f = fixture(); f.output.select("7", { paneUuid: OUTPUT_EPOCH });
    const payload = JSON.parse(readyPayload("7", "9", OUTPUT_EPOCH, OUTPUT_EPOCH));
    change(payload.data);
    f.latest().emit("ready", JSON.stringify(payload), payload.data.cursor);
    assert.equal(f.latest().closed, true);
    assert.equal(f.output.snapshot().resumeCursor, null);
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.output.snapshot().terminal, true);
  }
  const f = fixture(); f.output.select("7");
  f.latest().emit("ready", readyPayload("7", "9", OUTPUT_EPOCH, OUTPUT_EPOCH));
  assert.equal(f.output.snapshot().terminal, true, "numeric-only selection cannot silently acquire a capture scope");
  assert.equal(f.output.snapshot().resumeCursor, null);
});

test("capture scope is applied to recent and full history before any output is admitted", () => {
  for (const recentHistory of [false, true]) {
    for (const paneUuid of [OUTPUT_EPOCH, OTHER_OUTPUT_EPOCH, null]) {
      const f = fixture();
      f.output.select("7", { paneUuid: OUTPUT_EPOCH, recentHistory, retainedHistory: !recentHistory });
      const source = f.latest();
      assert.equal(source.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
      assert.equal(source.url.searchParams.get(recentHistory ? "recent" : "since_id"), recentHistory ? "32" : "0");
      const payload = JSON.parse(readyPayload("7", recentHistory ? "40" : "0", OUTPUT_EPOCH, OUTPUT_EPOCH));
      if (recentHistory) payload.data.recent_segments = 32;
      source.emit("ready", JSON.stringify(payload));
      delta(source, "41", "older selected capture", "7", { sequence: "850", paneUuid });
      if (paneUuid === OUTPUT_EPOCH) {
        assert.equal(f.output.snapshot().text, "older selected capture");
        assert.equal(f.output.snapshot().retainedPrefixMissing, false,
          "a later registration can begin at a nonzero per-pane sequence");
        f.output.pause(); f.output.resume();
        assertResume(f.latest(), "41", "7", OUTPUT_EPOCH);
        assert.equal(f.latest().url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
        assert.equal(f.latest().url.searchParams.has("recent"), false);
      } else {
        assert.equal(f.output.snapshot().text, "");
        assert.equal(f.output.snapshot().terminal, true,
          "a scoped server must not advance through another lifetime before its first match");
        assert.equal(f.output.snapshot().cursor, recentHistory ? "40" : "0");
      }
    }
  }
});

test("bound streams reject cursor downgrades and capture switches without changing accepted output", () => {
  for (const scope of [null, OTHER_OUTPUT_EPOCH]) {
    for (const kind of ["ready", "delta", "gap", "lag", "error", "cursor_discontinuity"]) {
      const f = fixture({ defaultPaneUuid: OUTPUT_EPOCH });
      f.output.select("7", { paneUuid: OUTPUT_EPOCH });
      const source = f.latest(); delta(source, "9", "keep this capture", "7", { sequence: "4" });
      const wrong = deltaCursor("9", "7", OUTPUT_EPOCH, scope);
      if (kind === "ready") {
        source.fail(false);
        const payload = JSON.parse(readyPayload("7", "9", OUTPUT_EPOCH, OUTPUT_EPOCH));
        payload.data.cursor = wrong;
        source.emit(kind, JSON.stringify(payload), wrong);
      } else if (kind === "delta") {
        delta(source, "10", "untrusted content", "7", { sequence: "5", cursor: deltaCursor("10", "7", OUTPUT_EPOCH, scope) });
      } else if (kind === "cursor_discontinuity") {
        control(source, kind, { code: "delta_cursor_discontinuity", terminal: true,
          reason: "high_water_regressed", resume_cursor: wrong });
      } else control(source, kind, { pane_id: 7, code: "storage_error" }, wrong);
      assert.equal(source.closed, true, `${kind}:${scope}`);
      assert.equal(f.output.snapshot().terminal, true);
      assert.equal(f.output.snapshot().text, "keep this capture");
      assert.equal(f.output.snapshot().resumeCursor, deltaCursor("9", "7", OUTPUT_EPOCH, OUTPUT_EPOCH));
      assert.equal(f.output.snapshot().sequence, "4");
      assert.equal(f.timers.size, 0);
    }
  }
});

test("fresh ready rejects missing, inconsistent, malformed and wrong-scope checkpoints", () => {
  const valid = readyPayload("7", "9007199254740993");
  const cases = [
    [readyPayload("7", "null"), deltaCursor("0")],
    [readyPayload("7", '"9007199254740993"'), deltaCursor("9007199254740993")],
    [readyPayload("7", "9223372036854775808"), deltaCursor("9223372036854775808")],
    [valid, ""], [valid, "1"], [valid, `delta-v2:${OUTPUT_EPOCH}:all:9007199254740993`],
    [valid, deltaCursor("9007199254740993", "8")],
    [valid, deltaCursor("9007199254740992")],
    [valid.replace('"cursor":', '"ignored_cursor":'), deltaCursor("9007199254740993")],
  ];
  for (const [payload, cursor] of cases) {
    const f = fixture(); f.output.select("7");
    f.latest().emit("ready", payload, cursor);
    assert.equal(f.latest().closed, true);
    assert.equal(f.output.snapshot().cursor, null);
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.output.snapshot().status, "retrying");
    f.retry();
    assert.equal(f.latest().url.searchParams.has("since_id"), false);
  }
});

test("ready-only reconnect cannot jump ahead of its validated checkpoint", () => {
  const f = fixture(); f.output.select("7");
  const first = f.latest();
  first.emit("ready", readyPayload("7", "9007199254740993"));
  first.fail(false);
  first.emit("ready", readyPayload("7", "9007199254740994"));
  assert.equal(first.closed, true);
  assert.equal(f.output.snapshot().cursor, "9007199254740993");
  assert.equal(f.output.snapshot().text, "");
  f.retry();
  assertResume(f.latest(), "9007199254740993");
});

test("a changed epoch in ready, delta or inherited control IDs stops without replacing accepted output", () => {
  for (const kind of ["ready", "delta", "gap", "lag", "error"]) {
    const f = fixture(); f.output.select("7");
    const source = f.latest();
    delta(source, "9007199254740993", "original history", "7", { sequence: "4" });
    if (kind === "ready") {
      source.fail(false);
      source.emit("ready", readyPayload("7", "9007199254740994", OTHER_OUTPUT_EPOCH));
    } else if (kind === "delta") {
      delta(source, "9007199254740994", "replacement database", "7", { epoch: OTHER_OUTPUT_EPOCH });
    } else {
      control(source, kind, { pane_id: 7, code: "storage_error" }, deltaCursor("9007199254740993", "7", OTHER_OUTPUT_EPOCH));
    }
    const state = f.output.snapshot();
    assert.equal(state.status, "discontinuous", kind);
    assert.equal(state.terminal, true);
    assert.equal(state.cursor, "9007199254740993");
    assert.equal(state.resumeCursor, deltaCursor("9007199254740993"));
    assert.equal(state.text, "original history");
    assert.equal(state.sequence, "4");
    assert.equal(source.closed, true);
    assert.equal(f.timers.size, 0);
    f.output.pause(); f.output.resume(); f.output.suspend(); f.output.restore();
    source.fail(); delta(source, "9007199254740995", "late");
    assert.equal(f.sources.length, 1);
    assert.equal(f.timers.size, 0);
    assert.equal(f.output.snapshot().status, "discontinuous");
    assert.equal(f.output.snapshot().text, "original history");

    // Only a deliberate new selection can choose the replacement history.
    f.output.select("7", { retainedHistory: true });
    assert.equal(f.latest().url.searchParams.get("since_id"), "0");
    assert.equal(f.latest().url.searchParams.has("cursor"), false);
    f.latest().emit("ready", readyPayload("7", "0", OTHER_OUTPUT_EPOCH));
    delta(f.latest(), "1", "explicit recovery", "7", { epoch: OTHER_OUTPUT_EPOCH, sequence: "0" });
    assert.equal(f.output.snapshot().terminal, false);
    assert.equal(f.output.snapshot().status, "connected");
    assert.equal(f.output.snapshot().resumeCursor, deltaCursor("1", "7", OTHER_OUTPUT_EPOCH));
    assert.equal(f.output.snapshot().text, "explicit recovery");
  }
});

test("terminal discontinuities before ready preserve the original token and fence watchdogs", () => {
  for (const reason of ["cursor_epoch_mismatch", "cursor_ahead_of_high_water", "high_water_regressed"]) {
    const f = fixture(); f.output.select("7");
    delta(f.latest(), "9", "keep this history");
    f.latest().fail(); f.retry();
    const source = f.latest();
    assertResume(source, "9");
    const deadline = f.timers.values().next().value.fn;
    control(source, "cursor_discontinuity", {
      code: "delta_cursor_discontinuity", terminal: true, reason,
      resume_cursor: deltaCursor("9"), message: "PRIVATE storage detail",
    });
    deadline();
    assert.equal(source.closed, true);
    assert.equal(f.output.snapshot().status, "discontinuous");
    assert.equal(f.output.snapshot().cursor, "9");
    assert.equal(f.output.snapshot().resumeCursor, deltaCursor("9"));
    assert.equal(f.output.snapshot().text, "keep this history");
    assert.match(f.output.snapshot().error, new RegExp(reason));
    assert.doesNotMatch(f.output.snapshot().error, /PRIVATE/);
    f.output.suspend(); f.output.restore(); f.output.resume();
    assert.equal(f.timers.size, 0);
    assert.equal(f.sources.length, 2);
  }
});

test("malformed terminal diagnostics halt without adopting or displaying their cursor or text", () => {
  for (const change of [
    (data) => { data.code = "PRIVATE"; },
    (data) => { data.reason = "PRIVATE"; },
    (data) => { data.terminal = false; },
    (data) => { data.resume_cursor = deltaCursor("10"); },
    (data) => { data.resume_cursor = deltaCursor("9", "8"); },
    (data) => { data.resume_cursor = deltaCursor("9", "7", OTHER_OUTPUT_EPOCH); },
    () => "PRIVATE malformed JSON",
  ]) {
    const f = fixture(); f.output.select("7"); delta(f.latest(), "9", "accepted");
    const data = { code: "delta_cursor_discontinuity", terminal: true,
      reason: "cursor_epoch_mismatch", resume_cursor: deltaCursor("9") };
    const raw = change(data);
    f.latest().emit("cursor_discontinuity", raw ?? JSON.stringify({
      schema: "ft.stream.v1", stream: "deltas", kind: "cursor_discontinuity", data,
    }), deltaCursor("99", "7", OTHER_OUTPUT_EPOCH));
    assert.equal(f.output.snapshot().terminal, true);
    assert.equal(f.output.snapshot().resumeCursor, deltaCursor("9"));
    assert.equal(f.output.snapshot().text, "accepted");
    assert.match(f.output.snapshot().error, /invalid capture history discontinuity/);
    assert.doesNotMatch(f.output.snapshot().error, /PRIVATE/);
    assert.equal(f.timers.size, 0);
  }
});

test("control frames cannot advance the native reconnect cursor beyond accepted output", () => {
  const f = fixture(); f.output.select("7"); delta(f.latest(), "9", "accepted");
  control(f.latest(), "gap", { pane_id: 7 }, deltaCursor("10"));
  assert.equal(f.latest().closed, true);
  assert.equal(f.output.snapshot().cursor, "9");
  assert.equal(f.output.snapshot().text, "accepted");
  f.retry(); assertResume(f.latest(), "9");
});

test("a hanging initial output connection is replaced without accepting a late pane response", () => {
  const f = fixture({ readyTimeoutMs: 25 });
  f.output.select("7");
  const first = f.latest();
  assert.equal(f.retry(), 25);
  assert.equal(first.closed, true);
  assert.equal(f.output.snapshot().status, "retrying");
  assert.match(f.output.snapshot().error, /timed out before becoming ready/);
  assert.equal(f.output.snapshot().unanchored, true);
  control(first, "ready");
  delta(first, "99", "late");
  assert.equal(f.output.snapshot().cursor, null);
  assert.equal(f.output.snapshot().text, "");
  assert.equal(f.retry(), 1000);
  assert.equal(f.sources.length, 2);
  assert.equal(f.latest().url.searchParams.has("since_id"), false);
  control(f.latest(), "ready");
  assert.equal(f.timers.size, 0, "an admitted quiet stream is not subject to an idle timeout");
  delta(f.latest(), "100", "recovered");
  assert.equal(f.output.snapshot().text, "recovered");
});

test("native reconnect grace cannot be renewed by repeated errors and preserves exact received identity", () => {
  const f = fixture({ readyTimeoutMs: 25 });
  f.output.select("7");
  const first = f.latest();
  delta(first, "9007199254740993", "before", "7", { sequence: "9007199254740992" });
  first.fail(false);
  const deadline = f.timers.values().next().value;
  for (let i = 0; i < 20; i += 1) first.fail(false);
  assert.equal(f.timers.size, 1);
  assert.equal(f.timers.values().next().value, deadline);
  assert.equal(f.retry(), 25);
  assert.equal(first.closed, true);
  assert.equal(f.retry(), 1000);
  assertResume(f.latest(), "9007199254740993");
  delta(first, "9007199254740994", "late");
  delta(f.latest(), "9007199254740994", "after", "7", { sequence: "9007199254740993" });
  assert.equal(f.output.snapshot().text, "beforeafter");
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 0);
  assert.equal(f.timers.size, 0);
});

test("a confirmed replay boundary fences queued watchdogs before new or overlapping deltas", () => {
  for (const response of ["ready", "delta", "duplicate"]) {
    const f = fixture({ readyTimeoutMs: 25 });
    f.output.select("7");
    const first = f.latest();
    const initialDeadline = f.timers.values().next().value.fn;
    delta(first, "4", "before");
    initialDeadline();
    assert.equal(first.closed, false);
    first.fail(false);
    const reconnectDeadline = f.timers.values().next().value.fn;
    initialDeadline();
    assert.equal(f.timers.values().next().value.fn, reconnectDeadline);
    if (response === "ready") control(first, "ready");
    else delta(first, response === "duplicate" ? "4" : "5", response === "duplicate" ? "duplicate" : "after");
    reconnectDeadline();
    assert.equal(first.closed, false);
    assert.equal(f.timers.size, 0);
    assert.equal(f.output.snapshot().status, "connected");
    assert.equal(f.output.snapshot().text, response === "delta" ? "beforeafter" : "before");
  }
});

test("pane retirement fences pending ready callbacks before new selection or resume", () => {
  for (const action of ["close", "switch", "pause", "suspend"]) {
    const f = fixture({ readyTimeoutMs: 25 });
    f.output.select("7");
    const first = f.latest();
    const oldDeadline = f.timers.values().next().value.fn;
    if (action === "switch") f.output.select("8");
    else f.output[action]();
    oldDeadline();
    control(first, "ready");
    delta(first, "8", "stale");
    assert.equal(first.closed, true);
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.timers.size, action === "switch" ? 1 : 0);
    if (action === "pause") f.output.resume();
    if (action === "suspend") f.output.restore();
    oldDeadline();
    assert.equal(f.sources.length, action === "close" ? 1 : 2);
    if (action !== "close") {
      assert.equal(f.latest().closed, false);
      assert.equal(f.timers.size, 1, "the new pane/resume owns its own readiness budget");
    }
    f.output.close();
    assert.equal(f.timers.size, 0);
  }
});

test("repeated handshake timeouts use the existing bounded backoff until new output arrives", () => {
  const f = fixture({ readyTimeoutMs: 25 });
  f.output.select("7", { retainedHistory: true });
  const delays = [];
  for (let i = 0; i < 7; i += 1) {
    assert.equal(f.retry(), 25);
    delays.push(f.retry());
    assert.equal(f.latest().url.searchParams.get("since_id"), "0");
  }
  assert.deepEqual(delays, [1000, 2000, 4000, 8000, 16000, 30000, 30000]);
  delta(f.latest(), "1", "delivered", "7", { sequence: "0" });
  f.latest().fail();
  assert.equal(f.retry(), 1000);
  f.output.close();
});

test("retained history is explicit and resumes from the accepted row", () => {
  const f = fixture();
  f.output.select("7", { retainedHistory: true });
  assert.equal(f.latest().url.searchParams.get("since_id"), "0");
  delta(f.latest(), "12", "old output");
  f.latest().fail();
  assert.equal(f.retry(), 1000);
  assertResume(f.latest(), "12");
  assert.equal(f.output.snapshot().text, "old output");
  assert.equal(f.output.snapshot().unanchored, false);
});

test("u64 pane and i64 segment identities never round through Number", () => {
  const f = fixture();
  const pane = "18446744073709551615";
  const id = "9223372036854775807";
  f.output.select(pane);
  delta(f.latest(), id, "exact", pane);
  assert.equal(f.output.snapshot().cursor, id);
  assert.equal(f.output.snapshot().text, "exact");
  f.latest().fail(); f.retry();
  assert.equal(f.latest().url.searchParams.get("pane_id"), pane);
  assertResume(f.latest(), id, pane);
});

test("neighboring large numeric identities cannot masquerade as the selected pane", () => {
  const f = fixture();
  f.output.select("9007199254740992");
  delta(f.latest(), "9007199254740993", "wrong", "9007199254740993", {
    cursor: deltaCursor("9007199254740993", "9007199254740992"),
  });
  assert.equal(f.output.snapshot().text, "");
  assert.equal(f.output.snapshot().cursor, "0");
  assert.equal(f.latest().closed, true);
});

test("duplicate and older replay rows cannot append twice or regress the cursor", () => {
  const f = fixture(); f.output.select("7");
  delta(f.latest(), "10", "A", "7", { sequence: "4" });
  delta(f.latest(), "10", "duplicate", "7", { sequence: "99" });
  delta(f.latest(), "9", "older", "7", { sequence: "0" });
  delta(f.latest(), "13", "B", "7", { sequence: "5" });
  assert.equal(f.output.snapshot().text, "AB");
  assert.equal(f.output.snapshot().cursor, "13");
  assert.equal(f.output.snapshot().sequence, "5");
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 0);
  assert.equal(f.output.snapshot().sequenceRestarted, false);
});

test("other panes can consume global segment IDs without breaking this pane's sequence", () => {
  const f = fixture(); f.output.select("7");
  delta(f.latest(), "10", "A", "7", { sequence: "4" });
  delta(f.latest(), "100", "B", "7", { sequence: "5" });
  delta(f.latest(), "1000", "C", "7", { sequence: "6" });
  const state = f.output.snapshot();
  assert.equal(state.text, "ABC");
  assert.equal(state.cursor, "1000");
  assert.equal(state.sequence, "6");
  assert.equal(state.sequenceDiscontinuities, 0);
  assert.equal(state.retainedPrefixMissing, false);
});

test("retention omissions remain visible after native or replacement reconnects and later output", () => {
  for (const permanent of [false, true]) {
    const f = fixture(); f.output.select("7");
    delta(f.latest(), "100", "before", "7", { sequence: "10" });
    f.latest().fail(permanent);
    if (permanent) {
      f.retry();
      assertResume(f.latest(), "100");
    }
    control(f.latest(), "ready");
    // No gap event survives the disconnect; only retained rows can expose it.
    delta(f.latest(), "200", "after", "7", { sequence: "13" });
    assert.equal(f.output.snapshot().sequenceDiscontinuities, 1);
    assert.equal(f.output.snapshot().gapNotifications, 0);
    assert.equal(f.output.snapshot().text, "beforeafter");
    f.output.pause(); f.output.resume();
    assertResume(f.latest(), "200");
    control(f.latest(), "ready");
    assert.equal(f.output.snapshot().sequenceDiscontinuities, 1);
    delta(f.latest(), "300", " next", "7", { sequence: "14" });
    f.output.suspend(); f.output.restore();
    assertResume(f.latest(), "300");
    control(f.latest(), "ready");
    delta(f.latest(), "400", " final", "7", { sequence: "15" });
    const state = f.output.snapshot();
    assert.equal(state.sequenceDiscontinuities, 1);
    assert.equal(state.sequenceRestarted, false);
    assert.equal(state.sequence, "15");
    assert.equal(state.text, "beforeafter next final");
    assert.equal(state.error, null);
  }
});

test("pause and page suspension retain the sequence needed to detect pruning while away", () => {
  for (const suspend of [false, true]) {
    const f = fixture(); f.output.select("7");
    delta(f.latest(), "100", "before", "7", { sequence: "10" });
    const old = f.latest();
    if (suspend) f.output.suspend();
    else f.output.pause();
    delta(old, "110", "late", "7", { sequence: "11" });
    if (suspend) f.output.restore();
    else f.output.resume();
    assertResume(f.latest(), "100");
    delta(f.latest(), "200", "after", "7", { sequence: "13" });
    assert.equal(f.output.snapshot().text, "beforeafter");
    assert.equal(f.output.snapshot().sequenceDiscontinuities, 1);
  }
});

test("retained history reports a missing prefix but a fresh live tail has no invented baseline", () => {
  for (const retainedHistory of [false, true]) {
    for (const sequence of ["0", "37"]) {
      const f = fixture(); f.output.select("7", { retainedHistory });
      control(f.latest(), "ready");
      assert.equal(f.output.snapshot().sequence, null);
      assert.equal(f.output.snapshot().retainedPrefixMissing, false);
      delta(f.latest(), "100", "first retained row", "7", { sequence });
      const state = f.output.snapshot();
      assert.equal(state.retainedPrefixMissing, retainedHistory && sequence !== "0");
      assert.equal(state.sequenceDiscontinuities, 0);
      assert.equal(state.unanchored, false);
      f.latest().fail(); f.retry();
      delta(f.latest(), "200", " next", "7", { sequence: (BigInt(sequence) + 1n).toString() });
      assert.equal(f.output.snapshot().retainedPrefixMissing, state.retainedPrefixMissing);
    }
  }
});

test("new global rows with repeated or reset pane sequences expose a capture-history boundary", () => {
  const f = fixture(); f.output.select("7");
  delta(f.latest(), "100", "old", "7", { sequence: "9" });
  delta(f.latest(), "110", "repeated sequence", "7", { sequence: "9" });
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 1);
  assert.equal(f.output.snapshot().sequenceRestarted, true);
  delta(f.latest(), "120", "reset", "7", { sequence: "0" });
  delta(f.latest(), "130", "next", "7", { sequence: "1" });
  const state = f.output.snapshot();
  assert.equal(state.sequenceDiscontinuities, 2);
  assert.equal(state.sequenceRestarted, true);
  assert.equal(state.cursor, "130");
  assert.equal(state.sequence, "1");
  assert.equal(state.text, "oldrepeated sequenceresetnext");
});

test("sequence adjacency is exact beyond Number precision and through the u64 boundary", () => {
  const f = fixture(); f.output.select("7");
  delta(f.latest(), "1", "A", "7", { sequence: "9007199254740992" });
  delta(f.latest(), "2", "B", "7", { sequence: "9007199254740993" });
  assert.equal(f.output.snapshot().sequence, "9007199254740993");
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 0);
  delta(f.latest(), "3", "C", "7", { sequence: "9007199254740995" });
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 1);

  f.output.select("7");
  delta(f.latest(), "4", "D", "7", { sequence: "18446744073709551614" });
  delta(f.latest(), "5", "E", "7", { sequence: "18446744073709551615" });
  assert.equal(f.output.snapshot().sequence, "18446744073709551615");
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 0);
  delta(f.latest(), "6", "F", "7", { sequence: "0" });
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 1);
  assert.equal(f.output.snapshot().sequenceRestarted, true);
  assert.equal(f.output.snapshot().text, "DEF");
});

test("malformed sequence metadata cannot append, advance a cursor, or erase continuity evidence", () => {
  for (const sequence of [undefined, '"11"', "-1", "-0", "1.5", "1e0", "null", "true", "{}", "[]", "18446744073709551616"]) {
    const f = fixture(); f.output.select("7");
    delta(f.latest(), "100", "A", "7", { sequence: "8" });
    delta(f.latest(), "101", "B", "7", { sequence: "10" });
    const metadata = sequence === undefined ? "" : `,"seq":${sequence}`;
    const payload = '{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":' +
      '{"pane_id":7,"segment_id":102' + metadata + ',"content":"rejected"}}';
    delta(f.latest(), "102", "", "7", { payload });
    const state = f.output.snapshot();
    assert.equal(state.text, "AB", String(sequence));
    assert.equal(state.cursor, "101");
    assert.equal(state.sequence, "10");
    assert.equal(state.sequenceDiscontinuities, 1);
    assert.equal(f.latest().closed, true);
    f.retry();
    assertResume(f.latest(), "101");
    delta(f.latest(), "103", "C", "7", { sequence: "11" });
    assert.equal(f.output.snapshot().sequenceDiscontinuities, 1);
    assert.equal(f.output.snapshot().text, "ABC");
  }
});

test("control frames preserve received cursor and capture-gap evidence", () => {
  const f = fixture(); f.output.select("7");
  delta(f.latest(), "10", "A");
  control(f.latest(), "gap", { pane_id: 7 }, deltaCursor("10"));
  control(f.latest(), "lag", { missed_count: 99 });
  control(f.latest(), "ready", { pane_id: 7 });
  const state = f.output.snapshot();
  assert.equal(state.cursor, "10"); assert.equal(state.gapNotifications, 2);
  assert.equal(state.text, "A");
});

test("retiring a pane clears its transcript and ignores old source callbacks", () => {
  const f = fixture(); f.output.select("7"); const old = f.latest();
  delta(old, "1", "private pane seven");
  f.output.select("8");
  assert.equal(old.closed, true);
  delta(old, "2", "late pane seven"); old.fail(); control(old, "gap");
  assert.equal(f.timers.size, 1, "only the newly selected pane's ready deadline remains");
  assert.equal(f.output.snapshot().text, "");
  assert.equal(f.output.snapshot().cursor, null);
  delta(f.latest(), "3", "pane eight", "8");
  assert.equal(f.output.snapshot().text, "pane eight");
});

test("invalid selection has no effect on an existing stream", () => {
  const f = fixture(); f.output.select("7"); const first = f.latest();
  for (const id of ["", "-1", "1.5", "1e3", " 7", "x", "18446744073709551616", 7, null]) {
    assert.throws(() => f.output.select(id), /invalid pane id/);
  }
  assert.equal(f.latest(), first); assert.equal(first.closed, false);
  f.output.select("0007"); assert.equal(f.output.snapshot().paneId, "7");
});

test("bad frame, wrong scope, and overflowing cursor fail closed before admission", () => {
  const cases = [
    { cursor: "1" }, { cursor: "delta-v1:pane:7:2" },
    { cursor: `delta-v2:${OUTPUT_EPOCH}:all:2` }, { cursor: deltaCursor("2", "8") },
    { cursor: deltaCursor("9223372036854775808") }, { cursor: deltaCursor("0") },
    { cursor: deltaCursor("3") }, { cursor: deltaCursor("02") },
    { cursor: deltaCursor("2", "07") }, { cursor: deltaCursor("2", "7", OUTPUT_EPOCH.toUpperCase()) },
    { payload: "not JSON" }, { payload: '{1:2}' },
    { payload: '{"schema":"other","stream":"deltas","kind":"delta","data":{}}' },
    { payload: '{"schema":"ft.stream.v1","stream":"events","kind":"delta","data":{}}' },
    { payload: '{"schema":"ft.stream.v1","stream":"deltas","kind":"ready","data":{}}' },
    { payload: '{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":{"pane_id":7,"segment_id":2,"seq":2,"content":42}}' },
  ];
  for (const invalid of cases) {
    const f = fixture(); f.output.select("7");
    delta(f.latest(), "1", "accepted"); delta(f.latest(), "2", "rejected", "7", invalid);
    assert.equal(f.output.snapshot().cursor, "1");
    assert.equal(f.output.snapshot().text, "accepted");
    assert.equal(f.latest().closed, true);
    f.retry(); assertResume(f.latest(), "1");
  }
});

test("integer-token decoding leaves quoted, escaped, and Unicode content intact", () => {
  const f = fixture(); f.output.select("7");
  const content = '123 -5 1.2 1e3 "9" \\42 {"pane_id":8} λ😀\n';
  delta(f.latest(), "1", content);
  assert.equal(f.output.snapshot().text, content);
});

test("the transcript is text, including inert HTML and terminal control sequences", () => {
  const f = fixture(); f.output.select("7");
  const text = '<script>alert(1)</script>\u001b]52;c;secret\u0007';
  delta(f.latest(), "1", text);
  assert.equal(f.output.snapshot().text, text);
});

test("oversized messages are rejected without acknowledging their id", () => {
  const f = fixture({ maxFrameChars: 200 }); f.output.select("7");
  delta(f.latest(), "1", "ok");
  delta(f.latest(), "2", "a".repeat(201));
  assert.equal(f.output.snapshot().text, "ok"); assert.equal(f.output.snapshot().cursor, "1");
  assert.equal(f.timers.size, 1);
});

test("the rolling transcript keeps a suffix across segment boundaries", () => {
  const f = fixture({ maxChars: 8 }); f.output.select("7");
  delta(f.latest(), "1", "12345678"); delta(f.latest(), "2", "9");
  assert.equal(f.output.snapshot().text, "23456789");
  delta(f.latest(), "3", "ABCDEFGHIJK");
  assert.equal(f.output.snapshot().text, "DEFGHIJK");
  assert.equal(f.output.snapshot().discardedChars, 12);
  assert.equal(f.output.snapshot().cursor, "3");
});

test("the segment-count budget also bounds floods of tiny chunks", () => {
  const f = fixture({ maxChunks: 3, maxChars: 100 }); f.output.select("7");
  for (let i = 1; i <= 50; i++) delta(f.latest(), String(i), "x");
  assert.equal(f.output.snapshot().text, "xxx");
  assert.equal(f.output.snapshot().discardedChars, 47);
  assert.equal(f.output.snapshot().cursor, "50");
});

test("empty segments acknowledge progress without consuming the chunk budget", () => {
  const f = fixture({ maxChunks: 1 }); f.output.select("7");
  delta(f.latest(), "1", "kept"); delta(f.latest(), "2", "");
  assert.equal(f.output.snapshot().text, "kept"); assert.equal(f.output.snapshot().cursor, "2");
  assert.equal(f.output.snapshot().discardedChars, 0);
});

test("truncation never produces a lone low surrogate", () => {
  const f = fixture({ maxChars: 3 }); f.output.select("7");
  delta(f.latest(), "1", "x😀ab");
  assert.equal(f.output.snapshot().text, "ab");
  assert.equal(f.output.snapshot().discardedChars, 3);
  f.output.select("7"); delta(f.latest(), "2", "😀a"); delta(f.latest(), "3", "b");
  assert.equal(f.output.snapshot().text, "ab");
});

test("pause closes transport and resume uses the cursor without clearing output", () => {
  const f = fixture(); f.output.select("7"); const old = f.latest();
  delta(old, "12", "before"); f.output.pause(); f.output.pause();
  assert.equal(old.closed, true); assert.equal(f.output.snapshot().status, "paused");
  delta(old, "13", "late"); f.output.resume(); f.output.resume();
  assert.equal(f.sources.length, 2);
  assertResume(f.latest(), "12");
  delta(f.latest(), "13", "after"); assert.equal(f.output.snapshot().text, "beforeafter");
});

test("page suspension preserves an explicit pause", () => {
  const f = fixture(); f.output.select("7"); f.output.pause();
  f.output.suspend(); f.output.restore();
  assert.equal(f.sources.length, 1); assert.equal(f.output.snapshot().paused, true);
  f.output.resume(); assert.equal(f.sources.length, 2);
});

test("page suspension cancels replacement timer and rejects its stale callback", () => {
  const f = fixture(); f.output.select("7"); delta(f.latest(), "4", "A"); f.latest().fail();
  const pending = f.timers.values().next().value.fn;
  f.output.suspend(); assert.equal(f.timers.size, 0);
  pending(); assert.equal(f.sources.length, 1);
  f.output.restore(); f.output.restore();
  assert.equal(f.sources.length, 2); assertResume(f.latest(), "4");
});

test("close clears captured text, identity, retry timer and received cursor", () => {
  const f = fixture(); f.output.select("7"); delta(f.latest(), "5", "private"); f.latest().fail();
  const callback = f.timers.values().next().value.fn;
  f.output.close(); callback(); f.output.restore();
  assert.equal(f.timers.size, 0); assert.equal(f.sources.length, 1);
  assert.equal(f.output.snapshot().paneId, null); assert.equal(f.output.snapshot().text, "");
  assert.equal(f.output.snapshot().cursor, null); assert.equal(f.output.snapshot().status, "closed");
});

test("retry is bounded and ready alone does not reset a failing loop", () => {
  const f = fixture(); f.output.select("7");
  const delays = [];
  for (let i = 0; i < 7; i++) {
    const old = f.latest(); control(old, "ready"); old.fail(); old.fail();
    assert.equal(f.timers.size, 1); delays.push(f.retry());
  }
  assert.deepEqual(delays, [1000, 2000, 4000, 8000, 16000, 30000, 30000]);
  delta(f.latest(), "1", "delivered"); f.latest().fail(); assert.equal(f.retry(), 1000);
});

test("server error diagnostics are finite and persist until actual delivery", () => {
  const f = fixture(); f.output.select("7"); delta(f.latest(), "1", "A");
  control(f.latest(), "error", { code: "storage_error", message: "private detail" });
  assert.equal(f.output.snapshot().error, "output: storage_error");
  f.retry(); control(f.latest(), "ready");
  assert.equal(f.output.snapshot().error, "output: storage_error");
  delta(f.latest(), "2", "B"); assert.equal(f.output.snapshot().error, null);
  control(f.latest(), "error", { code: "<secret>" });
  assert.equal(f.output.snapshot().error, "output: invalid server error frame");
});

test("transient EventSource reconnects do not create replacement owners", () => {
  const f = fixture(); f.output.select("7"); delta(f.latest(), "1", "A");
  f.latest().fail(false);
  assert.equal(f.sources.length, 1); assert.equal(f.timers.size, 1);
  assert.equal(f.latest().closed, false); assert.equal(f.output.snapshot().status, "connecting");
  control(f.latest(), "ready"); delta(f.latest(), "2", "B");
  assert.equal(f.output.snapshot().text, "AB");
  assert.equal(f.timers.size, 0);
});

test("native reconnect must confirm the accepted replay boundary before returning to live output", () => {
  const id = "9007199254740992", next = "9007199254740993";
  for (const reported of ["null", next, `"${id}"`, "1.5"]) {
    const f = fixture(); f.output.select("7");
    const original = f.latest();
    delta(original, id, "A"); original.fail(false);
    original.emit("ready", readyPayload("7", reported));
    assert.equal(original.closed, true, reported);
    assert.equal(f.output.snapshot().status, "retrying");
    delta(original, next, "stale");
    f.retry();
    assertResume(f.latest(), id);
    f.latest().emit("ready", readyPayload("7", "9007199254740991"));
    assert.equal(f.output.snapshot().status, "connected", "overlapping replay is safe");
    delta(f.latest(), id, "duplicate"); delta(f.latest(), next, "B");
    assert.equal(f.output.snapshot().text, "AB");
    assert.equal(f.output.snapshot().cursor, next);
  }
});

test("data before ready cannot enter a fresh, historical, or natively reconnecting transcript", () => {
  for (const mode of ["fresh", "capture", "reconnecting"]) {
    const f = fixture();
    if (mode === "capture") f.output.selectCapture(captureHit());
    else f.output.select("7");
    const source = f.latest();
    if (mode === "reconnecting") {
      delta(source, "5", "A");
      source.fail(false);
    }
    source.emit("delta", '{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":{"pane_id":7,"segment_id":12,"seq":1,"captured_at":1000,"content_len":90,"content":"B"}}', deltaCursor("12"));
    assert.equal(source.closed, true, mode);
    assert.equal(f.output.snapshot().cursor, mode === "reconnecting" ? "5" : null);
    assert.equal(f.output.snapshot().text, mode === "reconnecting" ? "A" : "");
    assert.equal(f.output.snapshot().status, mode === "capture" ? "unavailable" : "retrying");
  }
});

test("retained history starting at zero cannot degrade into an empty live tail", () => {
  const f = fixture(); f.output.select("7", { retainedHistory: true });
  f.latest().emit("ready", readyPayload("7", "null"));
  assert.equal(f.latest().closed, true);
  f.retry();
  assert.equal(f.latest().url.searchParams.get("since_id"), "0");
  control(f.latest(), "ready");
  assert.equal(f.output.snapshot().status, "connected");
});

test("reconnecting before the first fresh cursor reports the unanchored boundary", () => {
  const f = fixture(); f.output.select("7"); f.latest().fail(); f.retry();
  assert.equal(f.output.snapshot().unanchored, true);
  assert.equal(f.latest().url.searchParams.has("since_id"), false);
  delta(f.latest(), "1", "later"); assert.equal(f.output.snapshot().unanchored, true);
});

test("constructor failures back off and can be stopped", () => {
  const f = fixture({ EventSourceImpl: class { constructor() { throw new Error("private"); } } });
  f.output.select("7"); assert.equal(f.timers.size, 1);
  assert.equal(f.output.snapshot().error, "output connection could not be opened");
  assert.equal(f.retry(), 1000); assert.equal(f.timers.size, 1);
  f.output.close(); assert.equal(f.timers.size, 0);
});

test("flooded updates coalesce for frame-paced rendering", () => {
  const f = fixture(); f.output.takeUpdate(); assert.equal(f.output.takeUpdate(), null);
  f.output.select("7");
  for (let id = 1; id <= 100; id++) delta(f.latest(), String(id), "x");
  assert.equal(f.output.takeUpdate().text.length, 100);
  assert.equal(f.output.takeUpdate(), null);
});

test("invalid bounds are rejected before a source can be opened", () => {
  for (const options of [{ maxChars: 0 }, { maxChunks: -1 }, { maxFrameChars: Infinity },
    { maxChars: 1.5 }, { maxChars: 9 * 1024 * 1024 }, { maxChunks: 32769 },
    { readyTimeoutMs: 0 }, { readyTimeoutMs: -1 }, { readyTimeoutMs: 0.5 },
    { readyTimeoutMs: 60_001 }, { readyTimeoutMs: Infinity }, { readyTimeoutMs: NaN }]) {
    assert.throws(() => fixture(options), /invalid transcript limit/);
  }
});


test("pane links accept only a complete canonical storage epoch and capture lifetime", () => {
  const epoch = "0123456789abcdef".repeat(2), paneUuid = "abcdef0123456789".repeat(2);
  const link = (paneId) => `#watch/${epoch}/${paneId}/${paneUuid}`;
  for (const paneId of ["0", "9007199254740993", "18446744073709551615"]) {
    assert.deepEqual(paneLinkTarget(link(paneId)), { epoch, paneId, paneUuid });
  }
  const good = link("7");
  for (const bad of [undefined, null, 7, {}, "", "watch/7", "#watch", "#watch/", "#watch/7",
    link("-1"), link("+7"), link("07"), link("7.0"), link("1e2"), link("18446744073709551616"),
    link("%37"), link("7?cursor=0"), link("7/../8"), link("７"), link("7".repeat(256)),
    good.toUpperCase(), good.slice(0, -1), good + "0", good + "\n", good + "\u0000",
    good + "?session_epoch=other", good + "#another", good.replace("#watch/", "#watch//"),
    good.replace(epoch, "f".repeat(31)), good.replace(paneUuid, "g".repeat(32))]) {
    assert.equal(paneLinkTarget(bad), null);
  }
});

test("pane links are issued only from the confirmed scope and carry no output or token", () => {
  const epoch = "a".repeat(32), paneUuid = "b".repeat(32), paneId = "9007199254740993";
  const state = { paneId, paneUuid, capture: null, terminal: false, text: "private output",
    resumeCursor: `delta-v3:${epoch}:pane:${paneId}:capture:${paneUuid}:0` };
  const fragment = paneLinkFragment(state);
  assert.equal(fragment, `#watch/${epoch}/${paneId}/${paneUuid}`);
  assert.deepEqual(paneLinkTarget(fragment), { epoch, paneId, paneUuid });
  for (const change of [{ capture: {} }, { terminal: true }, { paneUuid: null },
    { paneId: "9007199254740992" }, { paneUuid: "c".repeat(32) }, { resumeCursor: null },
    { resumeCursor: "unconfirmed" }, { resumeCursor: `delta-v2:${epoch}:pane:${paneId}:0` }]) {
    assert.equal(paneLinkFragment({ ...state, ...change }), null);
  }
});

test("a pane link opens the bounded recent window and resumes only the named lifetime and epoch", () => {
  const uuid = OTHER_OUTPUT_EPOCH;
  const f = fixture({ defaultPaneUuid: uuid });
  const fragment = `#watch/${OUTPUT_EPOCH}/7/${uuid}`;
  const target = paneLinkTarget(fragment);
  f.output.select(target.paneId, { paneUuid: target.paneUuid, epoch: target.epoch, recentHistory: true });
  const source = f.latest();
  assert.equal(source.url.searchParams.get("recent"), "32");
  assert.equal(source.url.searchParams.get("pane_uuid"), uuid);
  const ready = (epoch) => readyPayload("7", "40", epoch, uuid).replace('"resume_after_id":', '"recent_segments":32,"resume_after_id":');
  source.emit("ready", ready(OUTPUT_EPOCH));
  assert.equal(paneLinkFragment(f.output.snapshot()), fragment);
  delta(source, "41", "retained tail", "7", { sequence: "8" });
  f.output.pause(); f.output.resume();
  assertResume(f.latest(), "41", "7", uuid);
  delta(f.latest(), "42", " and new output", "7", { sequence: "9" });
  assert.equal(f.output.snapshot().text, "retained tail and new output");
  f.output.select(target.paneId, { paneUuid: target.paneUuid, epoch: target.epoch, recentHistory: true });
  const replaced = f.latest();
  replaced.emit("ready", ready(OTHER_OUTPUT_EPOCH));
  delta(replaced, "41", "replacement database", "7", { epoch: OTHER_OUTPUT_EPOCH, sequence: "8" });
  assert.equal(f.output.snapshot().terminal, true);
  assert.equal(f.output.snapshot().text, "");
  assert.equal(f.output.snapshot().resumeCursor, null);
  assert.equal(paneLinkFragment(f.output.snapshot()), null);
});

const CONTROL_IDS = [
  "workspace", "pane-output", "pane-output-title", "pane-output-status", "pane-output-warnings",
  "pane-output-text", "pane-output-follow", "pane-output-pause", "pane-output-history", "pane-output-recent",
  "pane-output-earlier", "pane-output-later", "pane-output-context-cancel", "pane-output-anchor",
  "pane-output-export", "pane-output-export-cancel", "pane-output-export-download", "pane-output-export-status",
  "pane-output-attach-link", "pane-output-close", "pane-output-pin", "pane-output-open", "pane-output-id", "pane-output-form", "pane-output-submit",
  "pane-output-hint", "pane-output-search", "pane-output-find-form", "pane-output-previous",
  "pane-output-find-status", "pane-output-search-capture", "terminal",
];

function panelFixture(options = {}) {
  const f = fixture({ defaultPaneUuid: OUTPUT_EPOCH, ...options });
  let focused = null;
  let selected = "7";
  class Element {
    constructor(id) {
      this.id = id; this.dataset = {}; this.hidden = false; this.disabled = true;
      this.value = ""; this.checked = id === "pane-output-follow";
      this.selectionStart = this.selectionEnd = this.scrollTop = 0;
      this.scrollHeight = 1000; this.clientHeight = 100;
      this.handlers = new Map(); this.attributes = {}; this.writes = 0; this.text = "";
    }
    set textContent(value) { this.text = value; this.writes++; }
    get textContent() { return this.text; }
    set innerHTML(_) { throw new Error("capture content must never enter innerHTML"); }
    addEventListener(type, handler) {
      if (!this.handlers.has(type)) this.handlers.set(type, []);
      this.handlers.get(type).push(handler);
    }
    removeEventListener(type, handler) {
      this.handlers.set(type, (this.handlers.get(type) ?? []).filter((fn) => fn !== handler));
    }
    setAttribute(name, value) { this.attributes[name] = value; }
    removeAttribute(name) { delete this.attributes[name]; }
    focus() { focused = this.id; }
    setSelectionRange(start, end) { this.selectionStart = start; this.selectionEnd = end; }
    emit(type, values = {}) {
      const event = { ...values, prevented: false, preventDefault() { this.prevented = true; } };
      for (const handler of this.handlers.get(type) ?? []) handler(event);
      return event;
    }
  }
  const nodes = Object.fromEntries(CONTROL_IDS.map((id) => [id, new Element(id)]));
  const document = { getElementById: (id) => nodes[id] };
  const mount = (output = f.output) => mountPaneOutput({
    document, output, getSelectedPane: () => ({ paneId: selected, paneUuid: OUTPUT_EPOCH }),
    readBody: options.readBody, setTimer: options.setTimer ?? f.setTimer, clearTimer: options.clearTimer ?? f.clearTimer,
    createObjectURL: options.createObjectURL, revokeObjectURL: options.revokeObjectURL,
  });
  const panel = mount();
  return { ...f, panel, mount, nodes, focused: () => focused, selectRow: (id) => { selected = id; } };
}

test("inspector disposal retires controls and streams before remounting shared elements", () => {
  const f = panelFixture(); f.panel.openSelected();
  const source = f.latest(); delta(source, "1", "old capture"); f.panel.render();
  const callbacks = Object.values(f.nodes).flatMap(node => [...node.handlers.values()].flat());
  const focused = f.focused();
  f.panel.dispose();
  assert.equal(f.focused(), focused, "terminal teardown does not move shared focus");
  assert.equal(source.closed, true);
  assert.equal(f.nodes["pane-output-text"].value, "");
  assert.ok(Object.values(f.nodes).every(node => [...node.handlers.values()].every(list => list.length === 0)));
  const current = fixture({ defaultPaneUuid: OUTPUT_EPOCH });
  const next = f.mount(current.output);
  f.nodes["pane-output-open"].emit("click");
  assert.equal(current.sources.length, 1);
  delta(current.latest(), "3", "current capture"); next.render();
  const count = f.sources.length;
  for (const callback of callbacks) callback({ preventDefault() {} });
  delta(source, "2", "retired capture");
  f.panel.openSelected(); f.panel.close(); f.panel.suspend(); f.panel.restore(); f.panel.dispose(); f.panel.render(true);
  assert.equal(f.sources.length, count);
  assert.equal(current.sources.length, 1);
  assert.equal(current.latest().closed, false);
  assert.equal(f.nodes["pane-output-text"].value, "current capture");
  next.dispose();
});

test("panel opens the selected pane, renders literal text, and is frame paced", () => {
  const f = panelFixture();
  assert.equal(f.nodes["pane-output"].hidden, true);
  assert.equal(f.nodes["pane-output-open"].disabled, false);
  f.nodes["pane-output-open"].emit("click");
  assert.equal(f.nodes.workspace.dataset.outputOpen, "true");
  assert.equal(f.nodes["pane-output-title"].textContent, "Pane 7 — captured output");
  assert.equal(f.focused(), "pane-output-text");
  delta(f.latest(), "1", "<b>not HTML</b>");
  assert.equal(f.nodes["pane-output-text"].value, "");
  f.panel.render();
  assert.equal(f.nodes["pane-output-text"].value, "<b>not HTML</b>");
});

test("changing fleet selection cannot retarget an already opened transcript", () => {
  const f = panelFixture(); f.panel.openSelected(); const first = f.latest();
  f.selectRow("8"); f.panel.render();
  assert.equal(f.sources.length, 1);
  delta(first, "1", "seven"); f.panel.render();
  assert.equal(f.nodes["pane-output-title"].textContent, "Pane 7 — captured output");
  f.panel.openSelected();
  assert.equal(first.closed, true);
  assert.equal(f.nodes["pane-output-text"].value, "");
  assert.equal(f.latest().url.searchParams.get("pane_id"), "8");
});

test("manual pane form preserves exact IDs and rejects invalid input without retargeting", () => {
  const f = panelFixture();
  f.nodes["pane-output-id"].value = "18446744073709551615";
  assert.equal(f.nodes["pane-output-form"].emit("submit").prevented, true);
  assert.equal(f.latest().url.searchParams.get("pane_id"), "18446744073709551615");
  const first = f.latest();
  f.nodes["pane-output-id"].value = "bad"; f.nodes["pane-output-form"].emit("submit");
  assert.equal(f.latest(), first); assert.equal(first.closed, false);
  assert.match(f.nodes["pane-output-hint"].textContent, /valid unsigned pane ID/);
});

test("an empty selected row does not accidentally open an all-pane stream", () => {
  const f = panelFixture(); f.selectRow(undefined); f.panel.openSelected();
  assert.equal(f.sources.length, 0); assert.match(f.nodes["pane-output-hint"].textContent, /Select a pane/);
});

test("history button restarts only the pinned pane with explicit replay", () => {
  const f = panelFixture(); f.panel.openSelected(); delta(f.latest(), "100", "fresh"); f.panel.render();
  f.selectRow("8"); f.nodes["pane-output-history"].emit("click");
  assert.equal(f.latest().url.searchParams.get("pane_id"), "7");
  assert.equal(f.latest().url.searchParams.get("since_id"), "0");
  assert.equal(f.nodes["pane-output-text"].value, "");
  assert.match(f.nodes["pane-output-status"].textContent, /retained history/);
});

test("recent output loads the selected pane's tail, then resumes from the delivered cursor", () => {
  const f = panelFixture();
  f.panel.openSelected();
  f.selectRow("8");
  f.nodes["pane-output-recent"].emit("click");
  const source = f.latest();
  assert.equal(source.url.searchParams.get("pane_id"), "7");
  assert.equal(source.url.searchParams.get("recent"), "32");
  assert.equal(source.url.searchParams.has("since_id"), false);
  const ready = JSON.parse(readyPayload("7", "40", OUTPUT_EPOCH, OUTPUT_EPOCH));
  ready.data.recent_segments = 32;
  source.emit("ready", JSON.stringify(ready));
  delta(source, "44", "already captured", "7", { sequence: "401" });
  f.panel.render();
  assert.equal(f.nodes["pane-output-text"].value, "already captured");
  assert.match(f.nodes["pane-output-status"].textContent, /latest 32/);
  assert.equal(f.output.snapshot().retainedPrefixMissing, false);
  f.output.pause();
  f.output.resume();
  assertResume(f.latest(), "44", "7", OUTPUT_EPOCH);
  assert.equal(f.latest().url.searchParams.has("recent"), false);
  delta(f.latest(), "47", " and new output", "7", { sequence: "402" });
  assert.equal(f.output.snapshot().text, "already captured and new output");
});

test("recent output reports servers that only acknowledge a fresh tail", () => {
  const f = fixture();
  f.output.select("7", { recentHistory: true });
  f.latest().emit("ready", readyPayload("7", "90"));
  assert.equal(f.output.snapshot().terminal, true);
  assert.match(f.output.snapshot().error, /did not confirm/);
  assert.equal(f.output.snapshot().resumeCursor, null);
});

test("a terminal output history leaves text readable and offers only explicit recovery", () => {
  const f = panelFixture(); f.panel.openSelected();
  delta(f.latest(), "9", "accepted diagnostic");
  control(f.latest(), "cursor_discontinuity", {
    code: "delta_cursor_discontinuity", terminal: true,
    reason: "cursor_epoch_mismatch", resume_cursor: deltaCursor("9", "7", OUTPUT_EPOCH, OUTPUT_EPOCH),
  });
  f.panel.render();
  assert.equal(f.nodes["pane-output-text"].value, "accepted diagnostic");
  assert.match(f.nodes["pane-output-status"].textContent, /discontinuous/);
  assert.match(f.nodes["pane-output-warnings"].textContent, /history changed/);
  assert.equal(f.nodes["pane-output-pause"].disabled, true);
  assert.equal(f.nodes["pane-output-history"].disabled, false);
  f.panel.suspend(); f.panel.restore(); f.panel.render();
  assert.equal(f.sources.length, 1);
  assert.equal(f.timers.size, 0);
  f.nodes["pane-output-history"].emit("click");
  assert.equal(f.sources.length, 2);
  assert.equal(f.latest().url.searchParams.get("since_id"), "0");
  assert.equal(f.latest().url.searchParams.has("cursor"), false);
  assert.equal(f.output.snapshot().terminal, false);
  assert.equal(f.nodes["pane-output-text"].value, "");
});

test("the panel keeps continuity warnings until explicit recovery and reports a pruned history prefix", () => {
  const f = panelFixture();
  f.nodes["pane-output-id"].value = "7";
  f.nodes["pane-output-form"].emit("submit");
  delta(f.latest(), "100", "before", "7", { sequence: "10" }); f.panel.render();
  assert.equal(f.nodes["pane-output-warnings"].hidden, true);
  f.nodes["pane-output-pause"].emit("click");
  f.nodes["pane-output-pause"].emit("click");
  delta(f.latest(), "200", "after", "7", { sequence: "13" }); f.panel.render();
  assert.equal(f.nodes["pane-output-text"].value, "beforeafter");
  assert.equal(f.nodes["pane-output-warnings"].hidden, false);
  assert.match(f.nodes["pane-output-warnings"].textContent, /sequence discontinuities/);
  assert.match(f.nodes["pane-output-warnings"].textContent, /Load retained history/);

  delta(f.latest(), "300", "reset", "7", { sequence: "0" }); f.panel.render();
  const warnings = f.nodes["pane-output-warnings"].textContent;
  assert.match(warnings, /restarted or moved backwards/);
  f.latest().fail(); f.retry(); control(f.latest(), "ready"); f.panel.render();
  assert.ok(f.nodes["pane-output-warnings"].textContent.includes(warnings));
  delta(f.latest(), "400", "next", "7", { sequence: "1" }); f.panel.render();
  assert.equal(f.nodes["pane-output-warnings"].textContent, warnings);
  f.panel.suspend(); f.panel.restore();
  assert.equal(f.nodes["pane-output-warnings"].textContent, warnings);

  f.nodes["pane-output-history"].emit("click");
  assert.equal(f.nodes["pane-output-warnings"].hidden, true);
  assert.equal(f.nodes["pane-output-text"].value, "");
  assert.equal(f.output.snapshot().sequence, null);
  delta(f.latest(), "500", "remaining history", "7", { sequence: "7" }); f.panel.render();
  assert.match(f.nodes["pane-output-warnings"].textContent, /earlier output is unavailable/);
  assert.doesNotMatch(f.nodes["pane-output-warnings"].textContent, /sequence discontinuities|restarted/);

  f.panel.openSelected();
  delta(f.latest(), "600", "fresh tail", "7", { sequence: "8" }); f.panel.render();
  assert.match(f.nodes["pane-output-warnings"].textContent, /Capture-loss history is unavailable/);
  assert.doesNotMatch(f.nodes["pane-output-warnings"].textContent, /sequence discontinuities|restarted|earlier output is unavailable/);
  f.nodes["pane-output-close"].emit("click");
  assert.equal(f.output.snapshot().sequence, null);
  assert.equal(f.output.snapshot().sequenceDiscontinuities, 0);
  assert.equal(f.output.snapshot().sequenceRestarted, false);
  assert.equal(f.output.snapshot().retainedPrefixMissing, false);
});

test("capture-scoped views keep the server's loss-history limitation visible across replay and reconnect", () => {
  const f = panelFixture(); f.panel.openSelected();
  delta(f.latest(), "9", "selected output"); f.panel.render();
  assert.equal(f.output.snapshot().gapScope, "unavailable");
  const limitation = /Capture-loss history is unavailable for this capture; gaps between stored segments are still checked/;
  assert.match(f.nodes["pane-output-warnings"].textContent, limitation);
  f.panel.suspend(); f.panel.restore(); f.panel.render();
  assert.match(f.nodes["pane-output-warnings"].textContent, limitation);
  // An older scoped server can omit the capability; that cannot imply
  // complete capture-loss history or erase the persistent limitation.
  const ready = JSON.parse(readyPayload("7", "9", OUTPUT_EPOCH, OUTPUT_EPOCH));
  delete ready.data.gap_scope;
  f.latest().emit("ready", JSON.stringify(ready)); f.panel.render();
  assert.match(f.nodes["pane-output-warnings"].textContent, limitation);
  control(f.latest(), "lag", { missed_count: 1 }); f.panel.render();
  assert.match(f.nodes["pane-output-warnings"].textContent, /bus-lag/);
  assert.match(f.nodes["pane-output-warnings"].textContent, limitation);
  f.nodes["pane-output-history"].emit("click");
  delta(f.latest(), "8", "retained selected output", "7", { sequence: "40" }); f.panel.render();
  assert.match(f.nodes["pane-output-warnings"].textContent, limitation);
  assert.equal(f.output.snapshot().retainedPrefixMissing, false);
  f.nodes["pane-output-id"].value = "8";
  f.nodes["pane-output-id"].emit("input");
  f.nodes["pane-output-form"].emit("submit");
  delta(f.latest(), "10", "numeric-pane output", "8"); f.panel.render();
  assert.equal(f.output.snapshot().gapScope, "pane");
  assert.doesNotMatch(f.nodes["pane-output-warnings"].textContent, limitation);
});

test("panel search freezes output, selects literal matches, wraps and resumes from its cursor", () => {
  const f = panelFixture(); f.panel.openSelected();
  delta(f.latest(), "9", "foo bar foo"); f.panel.render();
  const original = f.latest();
  f.nodes["pane-output-search"].value = "foo";
  f.nodes["pane-output-find-form"].emit("submit");
  assert.equal(original.closed, true); assert.equal(f.output.snapshot().paused, true);
  const area = f.nodes["pane-output-text"];
  assert.equal(area.selectionStart, 0); assert.equal(area.selectionEnd, 3);
  f.nodes["pane-output-find-form"].emit("submit"); assert.equal(area.selectionStart, 8);
  f.nodes["pane-output-find-form"].emit("submit"); assert.equal(area.selectionStart, 0);
  f.nodes["pane-output-previous"].emit("click"); assert.equal(area.selectionStart, 8);
  f.nodes["pane-output-pause"].emit("click");
  assertResume(f.latest(), "9", "7", OUTPUT_EPOCH);
  assert.equal(f.output.snapshot().paused, false);
});

test("search treats regex syntax as text and reports missing text without modifying output", () => {
  const f = panelFixture(); f.panel.openSelected(); delta(f.latest(), "1", "prefix [a-z]+ suffix"); f.panel.render();
  f.nodes["pane-output-search"].value = "[a-z]+"; f.nodes["pane-output-find-form"].emit("submit");
  assert.equal(f.nodes["pane-output-text"].selectionStart, 7);
  f.nodes["pane-output-search"].value = "absent"; f.nodes["pane-output-find-form"].emit("submit");
  assert.match(f.nodes["pane-output-find-status"].textContent, /Not found/);
  assert.equal(f.nodes["pane-output-text"].value, "prefix [a-z]+ suffix");
});

test("manual scrolling disables follow and updates preserve the viewport", () => {
  const f = panelFixture(); f.panel.openSelected(); delta(f.latest(), "1", "initial"); f.panel.render();
  const area = f.nodes["pane-output-text"];
  area.scrollTop = 25; area.emit("scroll");
  assert.equal(f.nodes["pane-output-follow"].checked, false);
  area.setSelectionRange(1, 3);
  delta(f.latest(), "2", "more"); f.panel.render();
  assert.equal(area.scrollTop, 25); assert.equal(area.selectionStart, 1); assert.equal(area.selectionEnd, 3);
  f.nodes["pane-output-follow"].checked = true; f.nodes["pane-output-follow"].emit("change");
  assert.equal(area.scrollTop, area.scrollHeight);
});

test("native selection pauses before later output can replace copied diagnostics", () => {
  const f = panelFixture(); f.panel.openSelected();
  delta(f.latest(), "1", "first diagnostic"); f.panel.render();
  const source = f.latest();
  const area = f.nodes["pane-output-text"];
  area.setSelectionRange(0, 5);
  area.emit("select");
  assert.equal(f.output.snapshot().paused, true);
  assert.equal(source.closed, true);
  assert.equal(f.nodes["pane-output-follow"].checked, false);
  assert.equal(f.nodes["pane-output-pause"].textContent, "Resume");
  delta(source, "2", "late private output");
  f.panel.render();
  assert.equal(area.value, "first diagnostic");
  assert.equal(area.value.slice(area.selectionStart, area.selectionEnd), "first");
  assert.equal(f.output.snapshot().cursor, "1");
  assert.equal(f.timers.size, 0);
});

test("native copying preserves the displayed selection when an admitted frame evicts its prefix", () => {
  const f = panelFixture({ maxChars: 11 }); f.panel.openSelected();
  delta(f.latest(), "1", "error-alpha"); f.panel.render();
  const source = f.latest();
  const area = f.nodes["pane-output-text"];
  area.scrollTop = 25;
  area.setSelectionRange(0, 5);
  // A frame can arrive before the browser dispatches its select event.
  delta(source, "2", "more-output"); f.panel.render();
  assert.equal(f.output.snapshot().text, "more-output");
  assert.equal(f.output.snapshot().cursor, "2");
  assert.equal(f.output.snapshot().discardedChars, 11);
  assert.equal(area.value, "error-alpha");
  assert.equal(area.value.slice(area.selectionStart, area.selectionEnd), "error");
  assert.equal(area.scrollTop, 25);
  assert.equal(source.closed, true);
  assert.equal(f.output.snapshot().paused, true);
  assert.match(f.nodes["pane-output-warnings"].textContent, /selected text stable/);
});

test("clearing copied selection reveals buffered text and explicit resume uses the last received cursor", () => {
  const f = panelFixture({ maxChars: 11 }); f.panel.openSelected();
  delta(f.latest(), "1", "error-alpha"); f.panel.render();
  const area = f.nodes["pane-output-text"];
  area.setSelectionRange(0, 5);
  delta(f.latest(), "2", "more-output"); f.panel.render();
  area.setSelectionRange(5, 5); area.emit("select");
  assert.equal(area.value, "more-output");
  assert.equal(f.output.snapshot().paused, true);
  assert.equal(f.sources.length, 1);
  assert.doesNotMatch(f.nodes["pane-output-warnings"].textContent, /selected text stable/);
  area.setSelectionRange(0, 4); area.emit("select");
  f.nodes["pane-output-pause"].emit("click");
  assert.equal(area.selectionStart, area.selectionEnd);
  assert.equal(f.output.snapshot().paused, false);
  assertResume(f.latest(), "2", "7", OUTPUT_EPOCH);
  delta(f.latest(), "3", "-next"); f.panel.render();
  assert.equal(area.value, "output-next");
});

test("a click or key that clears a copied selection reveals buffered text without a select event", () => {
  // Chromium 147, driven by real mouse input: a click that collapses a
  // textarea selection fires pointerup and selectionchange, never select.
  for (const clearedBy of ["pointerup", "selectionchange", "keyup"]) {
    const f = panelFixture({ maxChars: 11 }); f.panel.openSelected();
    delta(f.latest(), "1", "error-alpha"); f.panel.render();
    const area = f.nodes["pane-output-text"];
    // The frame is admitted before the selection pauses the stream, so it
    // waits in the buffer while the selected text stays on screen.
    area.setSelectionRange(0, 5);
    delta(f.latest(), "2", "more-output"); f.panel.render();
    assert.equal(area.value, "error-alpha", clearedBy);
    assert.match(f.nodes["pane-output-warnings"].textContent, /selected text stable/, clearedBy);
    area.setSelectionRange(9, 9); area.emit(clearedBy);
    assert.equal(area.value, "more-output", clearedBy);
    assert.doesNotMatch(f.nodes["pane-output-warnings"].textContent, /selected text stable/, clearedBy);
    assert.equal(f.output.snapshot().paused, true, clearedBy);
    // A later caret move with nothing held renders nothing new.
    area.setSelectionRange(3, 3); area.emit(clearedBy);
    assert.equal(area.value, "more-output", clearedBy);
  }
});

test("a selection made without a select event still pauses on the next selection event", () => {
  const f = panelFixture(); f.panel.openSelected();
  delta(f.latest(), "1", "first diagnostic"); f.panel.render();
  const source = f.latest();
  const area = f.nodes["pane-output-text"];
  area.setSelectionRange(0, 5); area.emit("pointerup");
  assert.equal(f.output.snapshot().paused, true);
  assert.equal(source.closed, true);
  delta(source, "2", "late private output"); f.panel.render();
  assert.equal(area.value, "first diagnostic");
});

test("switching or closing a selected transcript cannot carry old selected text into another pane", () => {
  const f = panelFixture(); f.panel.openSelected();
  delta(f.latest(), "1", "private seven"); f.panel.render();
  const area = f.nodes["pane-output-text"];
  area.setSelectionRange(0, 7); area.emit("select");
  const first = f.latest();
  f.selectRow("8"); f.panel.openSelected();
  assert.equal(first.closed, true);
  assert.equal(area.value, "");
  assert.equal(area.selectionStart, area.selectionEnd);
  assert.equal(f.output.snapshot().paused, false);
  delta(f.latest(), "2", "private eight", "8"); f.panel.render();
  assert.equal(area.value, "private eight");
  area.setSelectionRange(0, 7); area.emit("select");
  f.panel.close();
  assert.equal(area.value, "");
  assert.equal(f.nodes["pane-output"].hidden, true);
  assert.equal(f.output.snapshot().paneId, null);
  assert.equal(f.latest().closed, true);
});

test("native copy pause remains explicit across page suspension", () => {
  const f = panelFixture(); f.panel.openSelected();
  delta(f.latest(), "1", "held diagnostic"); f.panel.render();
  const area = f.nodes["pane-output-text"];
  area.setSelectionRange(0, 4); area.emit("select");
  f.panel.suspend(); f.panel.restore();
  assert.equal(area.value, "held diagnostic");
  assert.equal(area.value.slice(area.selectionStart, area.selectionEnd), "held");
  assert.equal(f.sources.length, 1);
  assert.equal(f.output.snapshot().paused, true);
  f.nodes["pane-output-pause"].emit("click");
  assert.equal(f.output.snapshot().paused, false);
  assertResume(f.latest(), "1", "7", OUTPUT_EPOCH);
});

test("close and Escape clear sensitive retained output and restore canvas focus", () => {
  const f = panelFixture(); f.panel.openSelected(); delta(f.latest(), "1", "private"); f.panel.render();
  assert.equal(f.nodes["pane-output"].emit("keydown", { key: "Escape" }).prevented, true);
  assert.equal(f.nodes["pane-output-text"].value, "");
  assert.equal(f.nodes["pane-output"].hidden, true);
  assert.equal(f.nodes.workspace.dataset.outputOpen, "false");
  assert.equal(f.focused(), "terminal"); assert.equal(f.latest().closed, true);
});

test("suspension preserves transcript and explicit pause through panel controls", () => {
  const f = panelFixture(); f.panel.openSelected(); delta(f.latest(), "1", "kept"); f.panel.render();
  f.nodes["pane-output-pause"].emit("click");
  f.panel.suspend(); f.panel.restore();
  assert.equal(f.sources.length, 1); assert.equal(f.nodes["pane-output-pause"].textContent, "Resume");
  assert.equal(f.nodes["pane-output-text"].value, "kept");
});

test("output floods do not repeatedly rewrite unchanged live-region status", () => {
  const f = panelFixture({ maxChars: 5 }); f.panel.openSelected();
  delta(f.latest(), "1", "hello"); f.panel.render();
  const statusWrites = f.nodes["pane-output-status"].writes;
  for (let id = 2; id <= 10; id++) { delta(f.latest(), String(id), "x"); f.panel.render(); }
  assert.equal(f.nodes["pane-output-status"].writes, statusWrites);
  assert.match(f.nodes["pane-output-warnings"].textContent, /Older text/);
  control(f.latest(), "gap"); f.panel.render();
  assert.match(f.nodes["pane-output-warnings"].textContent, /continuity is not guaranteed/);
});

function keyboardFixture() {
  const canvas = {};
  const calls = [];
  const dependencies = {
    canvas,
    term: {
      input: (event) => calls.push(["input", event.key]),
      drainEncodedInputs: () => ["encoded"],
      drainEncodedInputBytes: () => calls.push(["drain-bytes"]),
      drainImeCompositionJsonl: () => calls.push(["drain-ime"]),
    },
    viewer: { pushEncodedInput: (json) => calls.push(["viewer", json]) },
    inspector: { openSelected: () => calls.push(["inspect"]) },
  };
  const key = (values) => {
    const event = { target: canvas, key: "j", prevented: false, preventDefault() { this.prevented = true; }, ...values };
    handleFleetKey(event, dependencies); return event;
  };
  return { calls, key };
}

test("native controls, Tab, and browser shortcuts never reach fleet input", () => {
  const f = keyboardFixture();
  for (const values of [{ target: {} }, { key: "Tab" }, { metaKey: true }, { ctrlKey: true }, { altKey: true }]) {
    assert.equal(f.key(values).prevented, false);
  }
  assert.deepEqual(f.calls, []);
});

test("Enter inspects once without sending input bytes; navigation stays in the viewer", () => {
  const f = keyboardFixture();
  assert.equal(f.key({ key: "Enter" }).prevented, true);
  f.key({ key: "Enter", repeat: true });
  assert.deepEqual(f.calls, [["inspect"]]);
  assert.equal(f.key({ key: "ArrowDown" }).prevented, true);
  assert.deepEqual(f.calls.slice(1), [["input", "ArrowDown"], ["viewer", "encoded"], ["drain-bytes"], ["drain-ime"]]);
});

test("packaged page contains the required accessible controls and module", () => {
  const html = readFileSync(new URL("../../crates/frankenterm-browser-ui/web/index.html", import.meta.url), "utf8");
  const ids = [...html.matchAll(/\bid="([^"]+)"/g)].map((match) => match[1]);
  assert.equal(ids.length, new Set(ids).size, "DOM IDs must be unique");
  for (const id of CONTROL_IDS) assert.ok(ids.includes(id), `missing ${id}`);
  assert.match(html, /<textarea[^>]*id="pane-output-text"[^>]*readonly/);
  const builder = readFileSync(new URL("../../scripts/build-browser-ui.sh", import.meta.url), "utf8");
  assert.ok(builder.includes('"$crate_dir/web/pane-output.mjs"'), "package must ship the imported module");
  const wasm = readFileSync(new URL("../../crates/frankenterm-browser-ui/src/wasm.rs", import.meta.url), "utf8");
  assert.ok(wasm.includes("js_name = selectedPaneId"));
  assert.ok(wasm.includes("pub fn selected_pane_id(&self) -> Option<String>"));
});


function captureHit(overrides = {}) {
  const hit = { paneId: "7", segmentId: "12", capturedAt: "1000", contentLength: "90", ...overrides };
  const before = typeof hit.segmentId === "string" && /^(0|[1-9][0-9]*)$/.test(hit.segmentId)
    ? (BigInt(hit.segmentId) - 1n).toString() : "invalid";
  return { captureCursor: deltaCursor(before, hit.paneId), ...hit };
}

test("a detection capture refuses missing or changed capture provenance before showing text", () => {
  for (const paneUuid of [undefined, null, "b".repeat(32)]) {
    const f = fixture(), hit = captureHit({ paneUuid: "a".repeat(32) });
    f.output.selectCapture(hit);
    capturedDelta(f.latest(), hit, "wrong capture", { paneUuid });
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(f.output.snapshot().text, "");
  }
});

test("an admitted search hit produces a link that reopens exactly one captured segment", () => {
  const hit = captureHit({ paneId: "18446744073709551615", segmentId: "9223372036854775807",
    capturedAt: "9223372036854775807", contentLength: "18446744073709551615" });
  const uuid = OTHER_OUTPUT_EPOCH;
  const f = panelFixture();
  assert.equal(f.panel.openCapture(hit), true);
  assert.equal(paneLinkFragment(f.output.snapshot()), null);
  capturedDelta(f.latest(), hit, "first read", { paneUuid: uuid });
  f.panel.render();
  const link = f.nodes["pane-output-attach-link"];
  const fragment = `#capture/${OUTPUT_EPOCH}/${hit.paneId}/${uuid}/${hit.segmentId}/${hit.capturedAt}/${hit.contentLength}`;
  assert.equal(link.attributes.href, fragment);
  assert.equal(link.textContent, "Open selected segment in new tab");
  assert.deepEqual(paneLinkTarget(fragment), { ...hit, paneUuid: uuid });

  const recipient = panelFixture();
  assert.equal(recipient.panel.openLinkedCapture(fragment), true);
  const request = recipient.latest();
  assert.equal(request.url.searchParams.get("pane_uuid"), uuid);
  assert.equal(request.url.searchParams.get("cursor"), hit.captureCursor);
  assert.equal(request.url.searchParams.has("recent"), false);
  capturedDelta(request, hit, "currently redacted text", { paneUuid: uuid });
  assert.equal(request.closed, true);
  assert.equal(recipient.output.snapshot().text, "currently redacted text");
  assert.equal(recipient.output.snapshot().status, "historical");
});

test("a malformed segment link cannot replace an open pane, and a stale link never follows its replacement", () => {
  const uuid = OTHER_OUTPUT_EPOCH;
  const hit = captureHit({ paneUuid: uuid });
  const link = `#capture/${OUTPUT_EPOCH}/7/${uuid}/12/1000/90`;
  const f = panelFixture();
  f.panel.openSelected();
  const original = f.latest();
  for (const bad of [link + "\n", link + "/extra", link.replace("/12/", "/0/"),
    link.replace("/12/", "/012/"), link.replace("/1000/", "/9223372036854775808/"),
    link.replace("/90", "/18446744073709551616"), link.replace("/7/", "/%37/")]) {
    assert.equal(f.panel.openLinkedCapture(bad), false);
    assert.equal(f.latest(), original);
    assert.equal(original.closed, false);
  }
  for (const replacement of [{ ...hit, segmentId: "13" }, { ...hit, capturedAt: "1001" },
    { ...hit, contentLength: "89" }, { ...hit, paneUuid: OUTPUT_EPOCH }]) {
    assert.equal(f.panel.openLinkedCapture(link), true);
    capturedDelta(f.latest(), replacement, "different capture", { paneUuid: replacement.paneUuid });
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(paneLinkFragment(f.output.snapshot()), null);
    assert.equal(f.latest().closed, true);
  }
  assert.equal(f.panel.openLinkedCapture(link), true);
  f.latest().emit("ready", readyPayload("7", "11", OTHER_OUTPUT_EPOCH, uuid));
  assert.equal(f.output.snapshot().status, "unavailable");
  assert.equal(f.latest().closed, true);
});

function capturedDelta(source, hit, content, overrides = {}) {
  beginDelivery(source);
  const payload = '{"schema":"ft.stream.v1","stream":"deltas","kind":"delta","data":' +
    '{"pane_id":' + hit.paneId + ',"segment_id":' + hit.segmentId + ',"seq":' + (overrides.sequence ?? '0') +
    paneUuidField(overrides) +
    ',"captured_at":' + hit.capturedAt + ',"content_len":' + hit.contentLength +
    ',"content":' + JSON.stringify(content) + '}}';
  source.emit("delta", overrides.payload ?? payload,
    overrides.cursor ?? deltaCursor(hit.segmentId, hit.paneId, overrides.epoch ?? OUTPUT_EPOCH,
      source.url.searchParams.get("pane_uuid")));
}

const flushContext = async () => { for (let n = 0; n < 12; n++) await Promise.resolve(); };
function contextReply({ hit = captureHit(), rows = [{ id: "10", seq: "13", content: "before " },
  { id: "11", seq: "14", content: "the failure" }], before = hit.segmentId, next = "10", sequence = "15",
  after = null, direction = after === null ? "earlier" : "later", boundarySequence = sequence,
  horizon = hit.segmentId, horizonSequence = sequence,
  paneUuid = OUTPUT_EPOCH, hasGaps = false, prefixMissing = false } = {}) {
  return JSON.stringify({ ok: true, data: {
    anchor: { segment_id: hit.segmentId, pane_id: hit.paneId, pane_uuid: paneUuid,
      captured_at: hit.capturedAt, content_len: hit.contentLength, capture_cursor: hit.captureCursor, seq: sequence },
    direction, before_id: direction === "earlier" ? before : null, after_id: direction === "later" ? after : null,
    boundary_seq: boundarySequence, horizon_id: horizon, horizon_seq: horizonSequence,
    next_before_id: direction === "earlier" ? next : null, next_after_id: direction === "later" ? next : null,
    has_gaps: hasGaps, retained_prefix_missing: prefixMissing,
    segments: rows.map((row) => ({ segment_id: row.id, pane_id: hit.paneId, pane_uuid: paneUuid,
      seq: row.seq, captured_at: row.id === hit.segmentId ? hit.capturedAt : "900",
      content_len: row.id === hit.segmentId ? hit.contentLength : String(new TextEncoder().encode(row.content).byteLength),
      content: row.content, truncated: row.truncated ?? false })),
  } });
}
function contextFixture({ panel = false, hit = captureHit(), sequence = "15", ...options } = {}) {
  const reads = [];
  const readBody = (path, signal) => {
    let resolve, reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    reads.push({ path, signal, resolve, reject });
    return promise;
  };
  const f = panel ? panelFixture({ ...options, readBody }) : fixture({ ...options, readBody });
  if (panel) f.panel.openCapture(hit);
  else f.output.selectCapture(hit);
  capturedDelta(f.latest(), hit, "selected diagnostic", { paneUuid: OUTPUT_EPOCH, sequence });
  if (panel) f.panel.render();
  return { ...f, reads, hit };
}

test("earlier context pages bind the original capture and retain its forward replay cursor", async () => {
  const f = contextFixture();
  const anchor = f.output.snapshot().capture;
  const pending = f.output.loadEarlier();
  assert.equal(await f.output.loadEarlier(), false, "only one context request can run");
  assert.equal(await f.output.loadLater(), false, "the other direction shares the same request owner");
  await flushContext();
  assert.equal(f.reads.length, 1);
  const url = new URL(f.reads[0].path, "https://example.test/prefix/");
  assert.equal(url.pathname, "/prefix/captures/context");
  assert.equal(url.searchParams.get("cursor"), f.hit.captureCursor);
  for (const [key, value] of Object.entries({ pane_id: "7", pane_uuid: OUTPUT_EPOCH, anchor_id: "12",
    captured_at: "1000", content_len: "90", before_id: "12", limit: "32" })) assert.equal(url.searchParams.get(key), value);
  assert.equal(f.output.snapshot().text, "selected diagnostic", "keep the current view while loading");
  assert.equal(f.output.followCapture(), false, "no forward stream may start during context loading");
  f.reads[0].resolve(contextReply());
  assert.equal(await pending, true);
  const first = f.output.snapshot();
  assert.equal(first.text, "before the failure");
  assert.equal(first.capture, anchor);
  assert.equal(first.resumeCursor, deltaCursor("12"));
  assert.equal(first.sequence, "15");
  assert.equal(first.context.firstId, "10");
  assert.equal(first.context.horizonId, "12");
  assert.equal(first.context.horizonSequence, "15");
  assert.equal(first.context.hasGaps, false);
  assert.equal(f.output.followCapture(), false, "return to the selected segment before following");
  const older = f.output.loadEarlier(); await flushContext();
  assert.equal(new URL(f.reads[1].path, url).searchParams.get("before_id"), "10");
  assert.equal(new URL(f.reads[1].path, url).searchParams.get("horizon_id"), "12");
  f.reads[1].resolve(contextReply({ before: "10", boundarySequence: "13", rows: [{ id: "7", seq: "11", content: "earliest" },
    { id: "8", seq: "12", content: " retained" }], next: null, prefixMissing: true }));
  assert.equal(await older, true);
  assert.equal(f.output.snapshot().text, "earliest retained", "pages replace instead of accumulating");
  assert.equal(f.output.snapshot().context.hasEarlier, false);
  assert.equal(await f.output.loadEarlier(), false);
  assert.equal(f.sources.length, 1, "context reads do not open a live subscription");
  assert.equal(f.output.returnToCapture(), true);
  assert.equal(f.output.snapshot().context, null);
  assert.equal(f.latest().url.searchParams.get("cursor"), f.hit.captureCursor);
  capturedDelta(f.latest(), f.hit, "selected diagnostic again", { paneUuid: OUTPUT_EPOCH, sequence: "15" });
  assert.equal(f.output.followCapture(), true);
  assertResume(f.latest(), "12", "7", OUTPUT_EPOCH);
  assert.equal(f.output.snapshot().text, "selected diagnostic again");
  f.output.close();
});

test("context navigation reverses across the selected hit without moving its capture or retained horizon", async () => {
  const f = contextFixture();
  const anchor = f.output.snapshot().capture;
  const readPage = async (direction, body) => {
    const pending = direction === "earlier" ? f.output.loadEarlier() : f.output.loadLater();
    await flushContext();
    const request = f.reads.at(-1);
    request.resolve(contextReply({ horizon: "20", horizonSequence: "20", ...body }));
    assert.equal(await pending, true);
    return new URL(request.path, "https://example.test/prefix/").searchParams;
  };
  const first = await readPage("earlier", {});
  assert.equal(first.get("before_id"), "12");
  assert.equal(first.has("after_id"), false);
  assert.equal(first.has("horizon_id"), false, "the first verified read establishes the horizon");
  const oldest = await readPage("earlier", { before: "10", boundarySequence: "13", next: null,
    rows: [{ id: "7", seq: "11", content: "start " }, { id: "8", seq: "12", content: "here" }] });
  assert.equal(oldest.get("before_id"), "10");
  assert.equal(oldest.get("horizon_id"), "20");
  assert.equal(f.output.snapshot().context.hasEarlier, false);
  assert.equal(f.output.snapshot().context.hasLater, true, "the boundary just left remains reachable");

  const back = await readPage("later", { after: "8", boundarySequence: "12", next: "12",
    rows: [{ id: "10", seq: "13", content: "before " }, { id: "11", seq: "14", content: "the failure " },
      { id: "12", seq: "15", content: "selected diagnostic" }] });
  assert.equal(back.get("after_id"), "8");
  assert.equal(back.has("before_id"), false);
  assert.equal(f.output.snapshot().text, "before the failure selected diagnostic");
  assert.equal(f.output.snapshot().context.hasEarlier, true);
  assert.equal(f.output.snapshot().context.hasGaps, false, "global ID gaps are not capture sequence gaps");

  const following = await readPage("later", { after: "12", boundarySequence: "15", next: "14",
    rows: [{ id: "13", seq: "16", content: "after " }, { id: "14", seq: "17", content: "the failure" }] });
  assert.equal(following.get("after_id"), "12");
  assert.equal(f.output.snapshot().text, "after the failure", "each bounded page replaces the old one");
  await readPage("later", { after: "14", boundarySequence: "17", next: null,
    rows: [{ id: "18", seq: "18", content: "recovery " }, { id: "19", seq: "19", content: "complete " },
      { id: "20", seq: "20", content: "at this boundary" }] });
  assert.equal(f.output.snapshot().context.hasLater, false);
  assert.equal(await f.output.loadLater(), false, "new writes cannot extend this finite view");
  assert.equal(f.output.followCapture(), false);

  const reverse = await readPage("earlier", { before: "18", boundarySequence: "18", next: "12",
    rows: [{ id: "12", seq: "15", content: "selected diagnostic" }, { id: "13", seq: "16", content: "after " },
      { id: "14", seq: "17", content: "the failure" }] });
  assert.equal(reverse.get("before_id"), "18", "earlier navigation can begin after the original hit");
  for (const request of f.reads.slice(1)) {
    const params = new URL(request.path, "https://example.test/prefix/").searchParams;
    assert.equal(params.get("horizon_id"), "20");
    assert.equal(params.get("anchor_id"), "12");
    assert.equal(params.get("cursor"), f.hit.captureCursor);
  }
  assert.equal(f.output.snapshot().capture, anchor);
  assert.equal(f.output.snapshot().resumeCursor, deltaCursor("12"));
  assert.equal(f.output.snapshot().sequence, "15");
  assert.equal(f.sources.length, 1, "navigation opens no live stream");
  f.output.close();
});

test("later context starts at the exact hit and reaches a finite horizon before a fresh explicit read", async () => {
  const f = contextFixture();
  const pending = f.output.loadLater(); await flushContext();
  const initial = new URL(f.reads[0].path, "https://example.test/prefix/").searchParams;
  assert.equal(initial.get("after_id"), "12");
  assert.equal(initial.has("before_id"), false);
  assert.equal(initial.has("horizon_id"), false);
  assert.equal(f.output.snapshot().text, "selected diagnostic");
  f.reads[0].resolve(contextReply({ after: "12", horizon: "14", horizonSequence: "17", next: null,
    rows: [{ id: "13", seq: "16", content: "operation " }, { id: "14", seq: "17", content: "finished" }] }));
  assert.equal(await pending, true);
  assert.equal(f.output.snapshot().text, "operation finished");
  assert.equal(f.output.snapshot().context.hasLater, false);
  assert.equal(f.output.snapshot().context.hasEarlier, true);
  assert.equal(f.output.followCapture(), false);
  assert.equal(await f.output.loadLater(), false);
  assert.equal(f.reads.length, 1);

  assert.equal(f.output.returnToCapture(), true);
  assert.equal(f.output.snapshot().context, null);
  capturedDelta(f.latest(), f.hit, "selected diagnostic", { paneUuid: OUTPUT_EPOCH, sequence: "15" });
  const fresh = f.output.loadLater(); await flushContext();
  assert.equal(new URL(f.reads[1].path, "https://example.test/prefix/").searchParams.has("horizon_id"), false);
  f.reads[1].resolve(contextReply({ after: "12", horizon: "15", horizonSequence: "18", next: null,
    rows: [{ id: "13", seq: "16", content: "operation " }, { id: "14", seq: "17", content: "finished " },
      { id: "15", seq: "18", content: "and new output arrived" }] }));
  assert.equal(await fresh, true);
  assert.equal(f.output.snapshot().text, "operation finished and new output arrived");
  assert.equal(f.output.snapshot().context.horizonId, "15");
  f.output.close();
});

test("empty later context preserves the hit and permits earlier navigation within the same horizon", async () => {
  const f = contextFixture();
  const pending = f.output.loadLater(); await flushContext();
  f.reads[0].resolve(contextReply({ after: "12", rows: [], next: null }));
  assert.equal(await pending, true);
  assert.equal(f.output.snapshot().text, "selected diagnostic");
  assert.equal(f.output.snapshot().context.pageLoaded, false);
  assert.equal(f.output.snapshot().context.hasLater, false);
  assert.equal(f.output.snapshot().context.hasEarlier, true);
  assert.equal(f.output.followCapture(), false, "leaving the finite view requires returning to its anchor");
  const earlier = f.output.loadEarlier(); await flushContext();
  const params = new URL(f.reads[1].path, "https://example.test/prefix/").searchParams;
  assert.equal(params.get("horizon_id"), "12");
  assert.equal(params.get("before_id"), "12");
  f.reads[1].resolve(contextReply());
  assert.equal(await earlier, true);
  assert.equal(f.output.snapshot().text, "before the failure");
  f.output.close();
});

test("scoped historical streams keep their original search anchor for earlier context and return", async () => {
  const hit = captureHit({ paneUuid: OUTPUT_EPOCH });
  const f = contextFixture({ hit });
  const admitted = deltaCursor("12", "7", OUTPUT_EPOCH, OUTPUT_EPOCH);
  assert.equal(f.output.snapshot().resumeCursor, admitted);
  const pending = f.output.loadEarlier(); await flushContext();
  const params = new URL(f.reads[0].path, "https://example.test/prefix/").searchParams;
  assert.equal(params.get("cursor"), hit.captureCursor, "HTTP context keeps its original v2 anchor");
  assert.equal(params.get("pane_uuid"), OUTPUT_EPOCH);
  f.reads[0].resolve(contextReply({ hit }));
  assert.equal(await pending, true);
  assert.equal(f.output.snapshot().resumeCursor, admitted, "older pages cannot replace the bound continuation cursor");
  assert.equal(f.output.snapshot().gapScope, "unavailable");
  assert.equal(f.output.returnToCapture(), true);
  assert.equal(f.latest().url.searchParams.get("cursor"), hit.captureCursor);
  assert.equal(f.latest().url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
  capturedDelta(f.latest(), hit, "selected again", { paneUuid: OUTPUT_EPOCH, sequence: "15" });
  assert.equal(f.output.followCapture(), true);
  assertResume(f.latest(), "12", "7", OUTPUT_EPOCH);
  f.output.close();
});

test("context identities stay exact beyond JavaScript's integer range", async () => {
  const hit = captureHit({ paneId: "18446744073709551615", segmentId: "9223372036854775807",
    capturedAt: "9007199254740993", contentLength: "9007199254740995" });
  const f = contextFixture({ hit, sequence: "9007199254740995" });
  const pending = f.output.loadEarlier(); await flushContext();
  const params = new URL(f.reads[0].path, "http://example.test").searchParams;
  assert.equal(params.get("pane_id"), hit.paneId);
  assert.equal(params.get("anchor_id"), hit.segmentId);
  assert.equal(params.get("captured_at"), hit.capturedAt);
  const older = "9223372036854775806";
  f.reads[0].resolve(contextReply({ hit, sequence: "9007199254740995",
    rows: [{ id: older, seq: "9007199254740994", content: "exact older capture" }], next: older }));
  assert.equal(await pending, true);
  assert.equal(f.output.snapshot().context.firstId, older);
  assert.equal(f.output.snapshot().context.hasGaps, false);
  f.output.close();
});

test("invalid or retargeted context pages never replace the admitted capture", async () => {
  const mutations = [
    (d) => { d.anchor.segment_id = "11"; }, (d) => { d.anchor.pane_id = "8"; },
    (d) => { d.anchor.pane_uuid = "b".repeat(32); }, (d) => { d.anchor.seq = "16"; },
    (d) => { d.anchor.captured_at = "1001"; }, (d) => { d.anchor.content_len = "91"; },
    (d) => { d.anchor.capture_cursor = deltaCursor("11", "7", OTHER_OUTPUT_EPOCH); },
    (d) => { d.before_id = "11"; }, (d) => { d.before_id = 12; },
    (d) => { d.after_id = "12"; }, (d) => { d.direction = "later"; },
    (d) => { d.direction = undefined; }, (d) => { d.boundary_seq = "14"; },
    (d) => { d.boundary_seq = 15; }, (d) => { d.horizon_id = "11"; },
    (d) => { d.horizon_id = "13"; },
    (d) => { d.horizon_id = 12; }, (d) => { d.horizon_seq = "14"; },
    (d) => { d.horizon_seq = "16"; }, (d) => { d.next_after_id = "11"; },
    (d) => { d.segments[1].segment_id = "12"; }, (d) => { d.segments[1].segment_id = "10"; },
    (d) => { d.segments.reverse(); }, (d) => { d.segments[1].seq = "12"; },
    (d) => { d.segments[1].seq = "15"; },
    (d) => { d.segments[1].pane_uuid = null; }, (d) => { d.segments[1].pane_id = "8"; },
    (d) => { d.segments[1].captured_at = "-1"; }, (d) => { d.segments[1].content_len = "01"; },
    (d) => { d.segments[1].content = 123; }, (d) => { d.segments[1].truncated = undefined; },
    (d) => { d.next_before_id = "11"; }, (d) => { d.next_before_id = 10; },
    (d) => { d.next_before_id = "10\n"; }, (d) => { d.has_gaps = null; },
    (d) => { d.retained_prefix_missing = undefined; },
    (d) => { d.segments[1].content = "界".repeat(21846); },
    (d) => { d.segments = Array(33).fill(d.segments[0]); },
  ];
  const invalid = mutations.map((mutate) => {
    const value = JSON.parse(contextReply()); mutate(value.data); return JSON.stringify(value);
  });
  invalid.push("private proxy diagnostic", "null", JSON.stringify({ ok: false, error: "private" }),
    contextReply({ rows: [], next: "10" }), " ".repeat(8 * 1024 * 1024 + 1));
  for (const body of invalid) {
    const f = contextFixture();
    const pending = f.output.loadEarlier(); await flushContext();
    f.reads[0].resolve(body);
    assert.equal(await pending, false);
    assert.equal(f.output.snapshot().text, "selected diagnostic");
    assert.equal(f.output.snapshot().context.status, "error");
    assert.doesNotMatch(f.output.snapshot().context.error, /private/);
    assert.equal(f.timers.size, 0);
    assert.equal(f.sources.length, 1);
    f.output.close();
  }
});

test("later pages reject changed horizons, boundary sequences, foreign rows and false end markers", async () => {
  const mutations = [
    (d) => { d.direction = "earlier"; }, (d) => { d.direction = undefined; },
    (d) => { d.after_id = "10"; }, (d) => { d.after_id = 11; },
    (d) => { d.before_id = "11"; }, (d) => { d.boundary_seq = "15"; },
    (d) => { d.boundary_seq = 14; }, (d) => { d.horizon_id = "21"; },
    (d) => { d.horizon_seq = "21"; }, (d) => { d.horizon_id = "19"; d.horizon_seq = "19"; },
    (d) => { d.horizon_seq = 20; }, (d) => { d.segments[0].segment_id = "11"; },
    (d) => { d.segments[0].seq = "14"; }, (d) => { d.segments[0].pane_uuid = "f".repeat(32); },
    (d) => { d.segments[0].captured_at = "1001"; }, (d) => { d.segments[0].content_len = "91"; },
    (d) => { d.segments[0].seq = "16"; }, (d) => { d.segments[1].segment_id = "21"; },
    (d) => { d.segments[1].seq = "21"; }, (d) => { d.segments[1].seq = "20"; },
    (d) => { d.segments.reverse(); },
    (d) => { d.next_before_id = "12"; }, (d) => { d.next_after_id = "12"; },
    (d) => { d.next_after_id = null; }, (d) => { d.next_after_id = "13\n"; },
    (d) => { d.segments = []; d.next_after_id = null; },
  ];
  for (const mutate of mutations) {
    const f = contextFixture();
    const initial = f.output.loadEarlier(); await flushContext();
    f.reads[0].resolve(contextReply({ horizon: "20", horizonSequence: "20" }));
    assert.equal(await initial, true);
    const pending = f.output.loadLater(); await flushContext();
    const value = JSON.parse(contextReply({ after: "11", boundarySequence: "14", horizon: "20", horizonSequence: "20", next: "13",
      rows: [{ id: "12", seq: "15", content: "selected diagnostic" }, { id: "13", seq: "16", content: "later" }] }));
    mutate(value.data);
    f.reads[1].resolve(JSON.stringify(value));
    assert.equal(await pending, false);
    const state = f.output.snapshot();
    assert.equal(state.text, "before the failure", "an invalid forward page must not destroy the visible earlier page");
    assert.equal(state.context.status, "error");
    assert.equal(state.context.firstId, "10");
    assert.equal(state.context.lastId, "11");
    assert.equal(state.context.horizonId, "20");
    assert.equal(state.context.horizonSequence, "20");
    assert.equal(state.resumeCursor, deltaCursor("12"));
    assert.equal(f.timers.size, 0);
    f.output.close();
  }
});

test("later navigation preserves exact i64 segment IDs and u64 sequences beyond Number precision", async () => {
  const hit = captureHit({ paneId: "18446744073709551615", segmentId: "9223372036854775805",
    capturedAt: "9007199254740993", contentLength: "9007199254740995" });
  const f = contextFixture({ hit, sequence: "9007199254740993" });
  const pending = f.output.loadLater(); await flushContext();
  assert.equal(new URL(f.reads[0].path, "https://example.test").searchParams.get("after_id"), hit.segmentId);
  f.reads[0].resolve(contextReply({ hit, sequence: "9007199254740993", after: hit.segmentId,
    horizon: "9223372036854775807", horizonSequence: "9007199254740995", next: "9223372036854775806",
    rows: [{ id: "9223372036854775806", seq: "9007199254740994", content: "exact later capture" }] }));
  assert.equal(await pending, true);
  assert.equal(f.output.snapshot().context.lastId, "9223372036854775806");
  assert.equal(f.output.snapshot().context.horizonId, "9223372036854775807");
  assert.equal(f.output.snapshot().context.horizonSequence, "9007199254740995");
  assert.equal(f.output.snapshot().context.hasGaps, false);
  const last = f.output.loadLater(); await flushContext();
  const params = new URL(f.reads[1].path, "https://example.test").searchParams;
  assert.equal(params.get("after_id"), "9223372036854775806");
  assert.equal(params.get("horizon_id"), "9223372036854775807");
  f.reads[1].resolve(contextReply({ hit, sequence: "9007199254740993", after: "9223372036854775806",
    boundarySequence: "9007199254740994", horizon: "9223372036854775807", horizonSequence: "9007199254740995", next: null,
    rows: [{ id: "9223372036854775807", seq: "9007199254740995", content: "the exact boundary" }] }));
  assert.equal(await last, true);
  assert.equal(f.output.snapshot().text, "the exact boundary");
  assert.equal(f.output.snapshot().context.hasLater, false);
  f.output.close();
});

test("context cancellation, timeout, suspension and replacement retire reads without stale text", async () => {
  for (const direction of ["earlier", "later"]) {
    for (const action of ["cancel", "timeout", "suspend", "close", "replace", "anchor"]) {
      const f = contextFixture();
      const pending = direction === "earlier" ? f.output.loadEarlier() : f.output.loadLater();
      await flushContext();
      const deadline = [...f.timers.values()][0].fn;
      if (action === "cancel") f.output.cancelContext();
      if (action === "timeout") deadline();
      if (action === "suspend") f.output.suspend();
      if (action === "close") f.output.close();
      if (action === "replace") f.output.select("8");
      if (action === "anchor") f.output.returnToCapture();
      assert.equal(f.reads[0].signal.aborted, true);
      f.reads[0].resolve(direction === "earlier" ? contextReply() : contextReply({ after: "12",
        horizon: "13", horizonSequence: "16", next: null,
        rows: [{ id: "13", seq: "16", content: "later output" }] }));
      assert.equal(await pending, false);
      assert.notEqual(f.output.snapshot().text, direction === "earlier" ? "before the failure" : "later output");
      if (["cancel", "timeout", "suspend"].includes(action)) assert.equal(f.output.snapshot().text, "selected diagnostic");
      if (action === "timeout") assert.match(f.output.snapshot().context.error, /timed out/);
      if (action === "suspend") {
        f.output.restore();
        assert.equal(f.reads.length, 1, "restoring a page never resubmits a context read");
      }
      f.output.close();
      assert.equal(f.timers.size, 0);
    }
  }
});

test("cancelling a later page cannot overwrite a new earlier read of the same capture", async () => {
  const f = contextFixture();
  const first = f.output.loadEarlier(); await flushContext();
  f.reads[0].resolve(contextReply({ horizon: "20", horizonSequence: "20" }));
  assert.equal(await first, true);
  const stale = f.output.loadLater(); await flushContext();
  f.output.cancelContext();
  const earlier = f.output.loadEarlier(); await flushContext();
  assert.equal(f.reads.length, 3);
  assert.equal(f.reads[1].signal.aborted, true);
  f.reads[1].resolve(contextReply({ after: "11", boundarySequence: "14", horizon: "20", horizonSequence: "20", next: "13",
    rows: [{ id: "12", seq: "15", content: "selected diagnostic" }, { id: "13", seq: "16", content: "stale later page" }] }));
  assert.equal(await stale, false);
  assert.equal(f.output.snapshot().text, "before the failure");
  const params = new URL(f.reads[2].path, "https://example.test").searchParams;
  assert.equal(params.get("before_id"), "10");
  assert.equal(params.get("horizon_id"), "20");
  f.reads[2].resolve(contextReply({ before: "10", boundarySequence: "13", horizon: "20", horizonSequence: "20", next: null,
    rows: [{ id: "9", seq: "12", content: "the earlier page" }] }));
  assert.equal(await earlier, true);
  assert.equal(f.output.snapshot().text, "the earlier page");
  assert.equal(f.output.snapshot().context.horizonId, "20");
  assert.equal(f.timers.size, 0);
  f.output.close();
});

test("context gaps, truncation and empty pages stay explicit and preserve bounded text", async () => {
  const f = contextFixture({ maxChars: 3 });
  const pending = f.output.loadEarlier(); await flushContext();
  f.reads[0].resolve(contextReply({ rows: [{ id: "11", seq: "9", content: "prefix😀ab", truncated: true }],
    next: "11", prefixMissing: true }));
  assert.equal(await pending, true);
  const state = f.output.snapshot();
  assert.equal(state.text, "ab", "never retain a lone UTF-16 surrogate");
  assert.equal(state.context.hasGaps, true, "detect a missing boundary sequence even if server did not flag it");
  assert.equal(state.context.truncated, true);
  assert.equal(state.context.retainedPrefixMissing, true);
  assert.equal(state.context.continuationBlocked, true);
  assert.equal(await f.output.loadEarlier(), false, "do not skip rows whose text the client discarded");
  assert.equal(await f.output.loadLater(), false, "direction changes cannot skip discarded text either");
  f.output.close();
  const empty = contextFixture();
  const noRows = empty.output.loadEarlier(); await flushContext();
  empty.reads[0].resolve(contextReply({ rows: [], next: null, prefixMissing: true }));
  assert.equal(await noRows, true);
  assert.equal(empty.output.snapshot().text, "selected diagnostic");
  assert.equal(empty.output.snapshot().context.hasEarlier, false);
  empty.output.close();
});

test("a later page reports capture gaps and blocks both directions when the view drops text", async () => {
  const f = contextFixture({ maxChars: 3 });
  const pending = f.output.loadLater(); await flushContext();
  f.reads[0].resolve(contextReply({ after: "12", horizon: "15", horizonSequence: "20", next: "14",
    rows: [{ id: "14", seq: "19", content: "prefix😀ab", truncated: true }] }));
  assert.equal(await pending, true);
  const state = f.output.snapshot();
  assert.equal(state.text, "ab", "a clipped forward page also preserves Unicode boundaries");
  assert.equal(state.context.hasGaps, true, "the exclusive after boundary exposes missing capture sequences");
  assert.equal(state.context.truncated, true);
  assert.equal(state.context.continuationBlocked, true);
  assert.equal(await f.output.loadEarlier(), false);
  assert.equal(await f.output.loadLater(), false);
  assert.equal(f.reads.length, 1);
  f.output.close();
});

test("context requires a completed, identified historical capture and a bounded reader", async () => {
  const f = fixture({ readBody() { throw new Error("must not read"); } });
  assert.equal(await f.output.loadEarlier(), false);
  assert.equal(await f.output.loadLater(), false);
  f.output.select("7");
  assert.equal(await f.output.loadEarlier(), false);
  assert.equal(await f.output.loadLater(), false);
  f.output.selectCapture(captureHit());
  assert.equal(await f.output.loadEarlier(), false);
  assert.equal(await f.output.loadLater(), false);
  capturedDelta(f.latest(), captureHit(), "unidentified");
  assert.equal(await f.output.loadEarlier(), false);
  assert.equal(await f.output.loadLater(), false);
  f.output.close();
  assert.throws(() => fixture({ readBody: {} }), /invalid context reader/);
});

test("inspector context controls load literal earlier text and return to the exact selected segment", async () => {
  const f = contextFixture({ panel: true });
  const earlier = f.nodes["pane-output-earlier"];
  assert.equal(earlier.hidden, false);
  assert.equal(earlier.disabled, false);
  earlier.emit("click"); await flushContext();
  assert.equal(f.nodes["pane-output-context-cancel"].hidden, false);
  assert.equal(f.nodes["pane-output-history"].disabled, true);
  f.reads[0].resolve(contextReply({ rows: [{ id: "11", seq: "14", content: "<b>earlier context</b>", truncated: true }],
    next: null, hasGaps: true, prefixMissing: true }));
  await flushContext();
  assert.equal(f.nodes["pane-output-text"].value, "<b>earlier context</b>");
  assert.match(f.nodes["pane-output-title"].textContent, /captured context/);
  assert.match(f.nodes["pane-output-warnings"].textContent, /capture gaps/);
  assert.match(f.nodes["pane-output-warnings"].textContent, /incomplete/);
  assert.match(f.nodes["pane-output-warnings"].textContent, /original beginning of this capture is not verified/);
  assert.equal(earlier.disabled, true);
  assert.equal(f.nodes["pane-output-pin"].disabled, true);
  f.nodes["pane-output-anchor"].emit("click");
  assert.equal(f.latest().url.searchParams.get("cursor"), f.hit.captureCursor);
  assert.equal(f.nodes["pane-output-text"].value, "");
  capturedDelta(f.latest(), f.hit, "original hit", { paneUuid: OUTPUT_EPOCH, sequence: "15" });
  f.panel.render();
  assert.equal(f.nodes["pane-output-history"].disabled, false);
  assert.equal(f.nodes["pane-output-text"].value, "original hit");
  f.panel.close();
});

test("inspector later controls show bounded following text without opening a stream or changing the selected hit", async () => {
  const f = contextFixture({ panel: true });
  const later = f.nodes["pane-output-later"];
  assert.equal(later.hidden, false);
  assert.equal(later.disabled, false);
  later.emit("click"); await flushContext();
  assert.equal(later.disabled, true);
  assert.equal(f.nodes["pane-output-earlier"].disabled, true);
  assert.equal(f.nodes["pane-output-context-cancel"].hidden, false);
  assert.match(f.nodes["pane-output-warnings"].textContent, /Loading later output/);
  f.reads[0].resolve(contextReply({ after: "12", horizon: "14", horizonSequence: "17", next: null,
    rows: [{ id: "13", seq: "16", content: "<b>following output</b>" }, { id: "14", seq: "17", content: " end" }] }));
  await flushContext();
  assert.equal(f.nodes["pane-output-text"].value, "<b>following output</b> end");
  assert.match(f.nodes["pane-output-status"].textContent, /Captured segments 13–14 · selected segment 12 · retained boundary 14/);
  assert.match(f.nodes["pane-output-warnings"].textContent, /retained boundary/);
  assert.equal(later.disabled, true);
  assert.equal(f.nodes["pane-output-earlier"].disabled, false);
  assert.equal(f.nodes["pane-output-history"].disabled, true);
  assert.equal(f.nodes["pane-output-pin"].disabled, true);
  assert.equal(f.nodes["pane-output-anchor"].hidden, false);
  assert.equal(f.sources.length, 1);
  f.nodes["pane-output-anchor"].emit("click");
  assert.equal(f.latest().url.searchParams.get("cursor"), f.hit.captureCursor);
  capturedDelta(f.latest(), f.hit, "the selected diagnostic", { paneUuid: OUTPUT_EPOCH, sequence: "15" });
  f.panel.render();
  assert.equal(later.disabled, false);
  assert.equal(f.nodes["pane-output-history"].disabled, false);
  f.panel.close();
});

test("inspector export reads both sides without moving its selected text or replay cursor", async () => {
  const downloads = [], revoked = [];
  const f = contextFixture({ panel: true,
    createObjectURL: blob => { downloads.push(blob); return "blob:inspector-history"; },
    revokeObjectURL: url => revoked.push(url),
  });
  const selected = f.output.snapshot();
  const prepare = f.nodes["pane-output-export"];
  assert.equal(prepare.disabled, false);
  prepare.emit("click"); await flushContext();
  assert.equal(f.reads.length, 1);
  assert.equal(f.output.takeUpdate(), null, "the separate export must not dirty inspector output");
  f.reads[0].resolve(contextReply({ next: null, horizon: "14", horizonSequence: "17" }));
  await flushContext();
  assert.equal(f.reads.length, 2);
  f.panel.render();
  assert.match(f.nodes["pane-output-export-status"].textContent, /3 segments.*2 pages/,
    "the host frame must render export progress even without an output update");
  assert.equal(f.nodes["pane-output-text"].value, "selected diagnostic");
  assert.equal(f.output.snapshot().context, null);
  assert.equal(f.output.snapshot().capture, selected.capture);
  assert.equal(f.output.snapshot().resumeCursor, selected.resumeCursor);
  assert.equal(f.output.snapshot().sequence, selected.sequence);
  const later = new URL(f.reads[1].path, "https://example.test/prefix/").searchParams;
  assert.equal(later.get("after_id"), "12");
  assert.equal(later.get("horizon_id"), "14");
  f.reads[1].resolve(contextReply({ after: "12", next: null, horizon: "14", horizonSequence: "17",
    rows: [{ id: "13", seq: "16", content: "after " }, { id: "14", seq: "17", content: "the failure" }] }));
  await flushContext();
  assert.equal(downloads.length, 1);
  const artifact = JSON.parse(await downloads[0].text());
  assert.deepEqual(artifact.segments.map(row => row.segment_id), ["10", "11", "12", "13", "14"]);
  assert.equal(artifact.segments[2].content, "selected diagnostic");
  assert.equal(artifact.capture.anchor.capture_cursor, f.hit.captureCursor);
  assert.equal(f.nodes["pane-output-export-download"].attributes.href, "blob:inspector-history");
  assert.equal(f.nodes["pane-output-text"].value, "selected diagnostic");
  assert.equal(f.sources.length, 1, "an export must not create a live stream");
  f.panel.close();
  assert.deepEqual(revoked, ["blob:inspector-history"]);
  assert.equal(f.nodes["pane-output-export-download"].attributes.href, undefined);
  assert.equal(f.timers.size, 0);
  f.panel.dispose();
});

test("inspector navigation and retirement cancel export ownership before a late read can publish", async () => {
  for (const action of ["context", "pinned", "replace", "close", "suspend", "dispose"]) {
    const downloads = [];
    const f = contextFixture({ panel: true,
      createObjectURL: blob => { downloads.push(blob); return `blob:retired-${action}`; },
      revokeObjectURL: () => {},
    });
    f.nodes["pane-output-export"].emit("click"); await flushContext();
    const request = f.reads[0];
    assert.ok(request, action);
    if (action === "context") f.nodes["pane-output-earlier"].emit("click");
    if (action === "pinned") {
      // A pin can carry the same frozen capture object, text and sequence.
      // Replacing the controller is still an ownership boundary.
      assert.equal(f.panel.openPinned(f.output), true);
    }
    if (action === "replace") f.panel.openCapture(captureHit({ segmentId: "13" }));
    if (action === "close") f.panel.close();
    if (action === "suspend") f.panel.suspend();
    if (action === "dispose") f.panel.dispose();
    assert.equal(request.signal.aborted, true, action);
    request.resolve(contextReply({ next: null })); await flushContext();
    if (action === "context") {
      assert.equal(f.reads.length, 2, "context navigation keeps its own independent request");
      f.reads[1].resolve(contextReply({ next: null })); await flushContext();
    }
    if (action === "suspend") f.panel.restore();
    f.panel.render();
    assert.equal(downloads.length, 0, action);
    assert.equal(f.nodes["pane-output-export-download"].attributes.href, undefined, action);
    f.panel.dispose();
    assert.equal(f.timers.size, 0, action);
  }
});

test("an attributed search seed upgrades to a bound cursor before its finite read can follow", () => {
  const f = fixture();
  const hit = captureHit({ paneUuid: OUTPUT_EPOCH, segmentId: "9007199254740993" });
  f.output.selectCapture(hit);
  const source = f.latest();
  assert.equal(source.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
  assert.equal(source.url.searchParams.get("cursor"), hit.captureCursor, "the search API's v2 anchor remains valid bootstrap input");
  capturedDelta(source, hit, "exact historical match", { paneUuid: OUTPUT_EPOCH, sequence: "400" });
  assert.equal(source.closed, true);
  assert.equal(f.output.snapshot().status, "historical");
  assert.equal(f.output.snapshot().resumeCursor, deltaCursor(hit.segmentId, hit.paneId, OUTPUT_EPOCH, OUTPUT_EPOCH));
  assert.equal(f.output.followCapture(), true);
  assertResume(f.latest(), hit.segmentId, hit.paneId, OUTPUT_EPOCH);
  assert.equal(f.latest().url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
  delta(f.latest(), "9007199254740995", " and continuation", hit.paneId,
    { paneUuid: OUTPUT_EPOCH, sequence: "401" });
  assert.equal(f.output.snapshot().text, "exact historical match and continuation");
});

test("a legacy hit can acquire verified capture scope only at its exact admitted position", () => {
  for (const acknowledged of ["11", "12", "13"]) {
    const f = fixture(); const hit = captureHit();
    f.output.selectCapture(hit);
    capturedDelta(f.latest(), hit, "legacy search match", { paneUuid: OUTPUT_EPOCH, sequence: "40" });
    assert.equal(f.output.followCapture(), true);
    const source = f.latest();
    assert.equal(source.url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
    assertResume(source, "12");
    source.emit("ready", readyPayload("7", acknowledged, OUTPUT_EPOCH, OUTPUT_EPOCH));
    assert.equal(f.output.snapshot().text, "legacy search match");
    assert.equal(f.output.snapshot().cursor, "12");
    if (acknowledged === "12") {
      assert.equal(f.output.snapshot().resumeCursor, deltaCursor("12", "7", OUTPUT_EPOCH, OUTPUT_EPOCH));
      f.output.pause(); f.output.resume();
      assertResume(f.latest(), "12", "7", OUTPUT_EPOCH);
    } else {
      assert.equal(source.closed, true);
      assert.equal(f.output.snapshot().resumeCursor, deltaCursor("12"));
    }
  }
});

test("capture selection keeps the v2 search and context anchor contract before replacing an open view", () => {
  const f = fixture(); f.output.select("7"); delta(f.latest(), "9", "keep current view");
  const original = f.latest();
  const bound = deltaCursor("11", "7", OUTPUT_EPOCH, OUTPUT_EPOCH);
  for (const hit of [
    captureHit({ captureCursor: bound }),
    captureHit({ captureCursor: bound, paneUuid: OUTPUT_EPOCH }),
    captureHit({ captureCursor: bound, paneUuid: OTHER_OUTPUT_EPOCH }),
    captureHit({ paneUuid: `${OUTPUT_EPOCH}\n` }),
    captureHit({ captureCursor: bound.replace("delta-v3:", "delta-v2:"), paneUuid: OUTPUT_EPOCH }),
    captureHit({ captureCursor: deltaCursor("11").replace("delta-v2:", "delta-v3:"), paneUuid: OUTPUT_EPOCH }),
    captureHit({ captureCursor: `${bound}\n`, paneUuid: OUTPUT_EPOCH }),
  ]) {
    assert.throws(() => f.output.selectCapture(hit), /invalid capture identity/);
    assert.equal(f.latest(), original);
    assert.equal(original.closed, false);
    assert.equal(f.output.snapshot().text, "keep current view");
  }
  f.output.selectCapture(captureHit({ paneUuid: OUTPUT_EPOCH }));
  assert.equal(original.closed, true);
  assert.equal(f.latest().url.searchParams.get("cursor"), deltaCursor("11"));
  assert.equal(f.latest().url.searchParams.get("pane_uuid"), OUTPUT_EPOCH);
});

test("historical selection requires an exact search-bound cursor before retiring the current view", () => {
  const f = fixture(); f.output.select("7"); delta(f.latest(), "9", "keep live view");
  const original = f.latest();
  for (const captureCursor of [
    undefined, null, "", 11, "11", "delta-v1:pane:7:11",
    deltaCursor("11", "8"), deltaCursor("10"), deltaCursor("12"),
    deltaCursor("011"), deltaCursor("11", "07"),
    deltaCursor("11", "7", OUTPUT_EPOCH.toUpperCase()),
    `${deltaCursor("11")}\n`, `${deltaCursor("11")}\r\n`,
    `${deltaCursor("11")}\u2028`, `${deltaCursor("11")}\u2029`,
    deltaCursor("9223372036854775808"), "x".repeat(129),
  ]) {
    assert.throws(() => f.output.selectCapture(captureHit({ captureCursor })), /invalid capture identity/);
    assert.equal(f.latest(), original);
    assert.equal(original.closed, false);
    assert.equal(f.output.snapshot().text, "keep live view");
    assert.equal(f.output.snapshot().resumeCursor, deltaCursor("9"));
    assert.equal(f.output.snapshot().capture, null);
  }
});

test("the first historical ready cannot replace the epoch that produced the search hit", () => {
  const f = fixture();
  const hit = captureHit();
  f.output.selectCapture(hit);
  const source = f.latest();
  assert.equal(source.url.searchParams.get("cursor"), hit.captureCursor);
  assert.equal(source.url.searchParams.has("since_id"), false);
  // IDs, capture time and length all match; only the database differs.
  source.emit("ready", readyPayload("7", "11", OTHER_OUTPUT_EPOCH));
  capturedDelta(source, hit, "replacement database content", { epoch: OTHER_OUTPUT_EPOCH });
  assert.equal(f.output.snapshot().status, "unavailable");
  assert.equal(f.output.snapshot().terminal, true);
  assert.equal(f.output.snapshot().cursor, null);
  assert.equal(f.output.snapshot().resumeCursor, null);
  assert.equal(f.output.snapshot().text, "");
  assert.equal(f.output.snapshot().capture.captureCursor, hit.captureCursor);
  assert.match(f.output.snapshot().error, /Search again/);
  assert.equal(source.closed, true);
  f.output.suspend(); f.output.restore(); f.output.resume();
  assert.equal(f.sources.length, 1);
  assert.equal(f.timers.size, 0);
});

test("a historical cursor from another valid search epoch opens only that exact retained capture", () => {
  const f = fixture();
  const hit = captureHit({ paneId: "18446744073709551615", segmentId: "9223372036854775807",
    captureCursor: deltaCursor("9223372036854775806", "18446744073709551615", OTHER_OUTPUT_EPOCH) });
  f.output.selectCapture(hit);
  const source = f.latest();
  assert.equal(source.url.searchParams.get("cursor"), hit.captureCursor);
  source.emit("ready", readyPayload(hit.paneId, "9223372036854775806", OTHER_OUTPUT_EPOCH));
  capturedDelta(source, hit, "exact searched capture", { epoch: OTHER_OUTPUT_EPOCH });
  assert.equal(f.output.snapshot().status, "historical");
  assert.equal(f.output.snapshot().text, "exact searched capture");
  assert.equal(f.output.snapshot().resumeCursor, deltaCursor(hit.segmentId, hit.paneId, OTHER_OUTPUT_EPOCH));
  assert.equal(source.closed, true);
  assert.equal(f.timers.size, 0);
});

test("a pre-ready historical discontinuity is checked against its selected search cursor", () => {
  for (const valid of [true, false]) {
    const f = fixture(); const hit = captureHit(); f.output.selectCapture(hit);
    control(f.latest(), "cursor_discontinuity", {
      code: "delta_cursor_discontinuity", terminal: true, reason: "cursor_epoch_mismatch",
      resume_cursor: valid ? hit.captureCursor : deltaCursor("11", "7", OTHER_OUTPUT_EPOCH),
    });
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.output.snapshot().resumeCursor, null);
    assert.match(f.output.snapshot().error, valid ? /history changed/ : /invalid capture history discontinuity/);
    assert.equal(f.timers.size, 0);
  }
});

test("a single historical capture refuses both older and later replay starts", () => {
  for (const resume of ["10", "12", "null"]) {
    const f = fixture(); f.output.selectCapture(captureHit());
    const source = f.latest();
    assert.equal(source.url.searchParams.get("cursor"), captureHit().captureCursor);
    assert.equal(source.url.searchParams.has("since_id"), false);
    source.emit("ready", readyPayload("7", resume));
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(source.closed, true);
    capturedDelta(source, captureHit(), "late");
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.timers.size, 0);
  }
});

test("a finite historical read cannot change epochs after accepting its ready boundary", () => {
  const f = fixture();
  const hit = captureHit();
  f.output.selectCapture(hit);
  control(f.latest(), "ready");
  capturedDelta(f.latest(), hit, "another database", { epoch: OTHER_OUTPUT_EPOCH });
  assert.equal(f.output.snapshot().status, "unavailable");
  assert.equal(f.output.snapshot().terminal, true);
  assert.equal(f.output.snapshot().cursor, null);
  assert.equal(f.output.snapshot().text, "");
  assert.equal(f.latest().closed, true);
  assert.equal(f.timers.size, 0);
  f.output.suspend(); f.output.restore(); f.output.resume();
  assert.equal(f.sources.length, 1);
});

test("historical inspection admits exactly one captured identity and never follows its pane", () => {
  const f = fixture();
  const hit = captureHit({ paneId: "18446744073709551615", segmentId: "9223372036854775807" });
  f.output.selectCapture(hit);
  const source = f.latest();
  assert.equal(source.url.searchParams.get("pane_id"), hit.paneId);
  assert.equal(source.url.searchParams.get("cursor"), hit.captureCursor);
  assert.equal(source.url.searchParams.has("since_id"), false);
  assert.equal(f.output.snapshot().status, "loading");
  assert.equal(f.timers.size, 1);
  control(source, "ready", { pane_id: 0 }, ""); // Wrong pane cannot establish a historical read.
  assert.equal(f.output.snapshot().status, "unavailable");
  assert.equal(f.output.snapshot().text, "");

  f.output.selectCapture(hit);
  const exact = f.latest();
  capturedDelta(exact, hit, "token=[REDACTED]\n");
  assert.equal(f.output.snapshot().status, "historical");
  assert.equal(f.output.snapshot().text, "token=[REDACTED]\n");
  assert.equal(f.output.snapshot().cursor, hit.segmentId);
  assert.deepEqual(f.output.snapshot().capture, hit);
  assert.equal(exact.closed, true);
  assert.equal(f.timers.size, 0);
  capturedDelta(exact, hit, "duplicate");
  delta(exact, "9223372036854775807", "new session", hit.paneId);
  exact.fail(false);
  f.output.pause(); f.output.resume(); f.output.suspend(); f.output.restore();
  assert.equal(f.output.snapshot().text, "token=[REDACTED]\n");
  assert.equal(f.output.snapshot().status, "historical");
  assert.equal(f.sources.length, 2);
  assert.equal(f.timers.size, 0);
});

test("historical ready and gap frames preserve pending status until exact redacted content arrives", () => {
  const f = fixture();
  const hit = captureHit();
  f.output.selectCapture(hit);
  control(f.latest(), "ready");
  assert.equal(f.output.snapshot().status, "loading");
  control(f.latest(), "gap", { pane_id: 7 });
  control(f.latest(), "lag", { missed_count: 2 });
  capturedDelta(f.latest(), hit, "[REDACTED]"); // Stored length deliberately differs from wire length.
  assert.equal(f.output.snapshot().text, "[REDACTED]");
  assert.equal(f.output.snapshot().gapNotifications, 2);
  assert.equal(f.output.snapshot().status, "historical");
  assert.equal(f.latest().closed, true);
});

test("a single historical capture validates sequence metadata without claiming a missing prefix", () => {
  const f = fixture();
  const hit = captureHit();
  f.output.selectCapture(hit);
  capturedDelta(f.latest(), hit, "one capture", { sequence: "9007199254740993" });
  const state = f.output.snapshot();
  assert.equal(state.status, "historical");
  assert.equal(state.sequence, "9007199254740993");
  assert.equal(state.retainedPrefixMissing, false);
  assert.equal(state.sequenceDiscontinuities, 0);

  f.output.selectCapture(hit);
  capturedDelta(f.latest(), hit, "invalid", { sequence: '"9007199254740993"' });
  assert.equal(f.output.snapshot().status, "unavailable");
  assert.equal(f.output.snapshot().text, "");
  assert.equal(f.output.snapshot().cursor, null);
  assert.equal(f.output.snapshot().sequence, null);
  assert.equal(f.latest().closed, true);
  assert.equal(f.timers.size, 0);
});

test("deleted or out-of-order historical captures cannot fall forward or back to other output", () => {
  for (const segmentId of ["11", "13"]) {
    const f = fixture();
    const hit = captureHit();
    f.output.selectCapture(hit);
    capturedDelta(f.latest(), { ...hit, segmentId }, "another session's content");
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.output.snapshot().cursor, null);
    assert.match(f.output.snapshot().error, /no longer available/);
    assert.equal(f.latest().closed, true);
    assert.equal(f.timers.size, 0);
    capturedDelta(f.latest(), hit, "late requested content");
    assert.equal(f.output.snapshot().text, "");
  }
});

test("historical metadata is exact, typed and checked before content admission", () => {
  const hit = captureHit({ capturedAt: "9007199254740993", contentLength: "9007199254740993" });
  const cases = [
    { capturedAt: "9007199254740992" }, { contentLength: "9007199254740992" },
    { capturedAt: '"9007199254740993"' }, { contentLength: '"9007199254740993"' },
    { capturedAt: "9.007199254740993e15" }, { capturedAt: "-1" },
    { contentLength: "18446744073709551616" }, { paneId: "8" },
  ];
  for (const invalid of cases) {
    const f = fixture();
    f.output.selectCapture(hit);
    capturedDelta(f.latest(), { ...hit, ...invalid }, "must not appear");
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.output.snapshot().cursor, null);
    assert.equal(f.latest().closed, true);
    assert.equal(f.timers.size, 0);
  }
  const f = fixture();
  f.output.selectCapture(hit);
  capturedDelta(f.latest(), hit, "valid redacted content");
  assert.equal(f.output.snapshot().status, "historical");
});

test("invalid historical selections preserve the existing live view", () => {
  const f = fixture(); f.output.select("7");
  delta(f.latest(), "1", "keep");
  const original = f.latest();
  for (const invalid of [
    null, {}, captureHit({ paneId: 7 }), captureHit({ segmentId: "0" }),
    captureHit({ segmentId: "9223372036854775808" }), captureHit({ capturedAt: "-1" }),
    captureHit({ contentLength: "1.5" }), captureHit({ paneId: "18446744073709551616" }),
  ]) assert.throws(() => f.output.selectCapture(invalid), /invalid capture identity/);
  assert.equal(f.latest(), original);
  assert.equal(original.closed, false);
  assert.equal(f.output.snapshot().text, "keep");
  assert.equal(f.output.snapshot().capture, null);
});

test("historical requests have a finite deadline even when only ready frames arrive", () => {
  const f = fixture({ captureTimeoutMs: 1234 });
  const hit = captureHit({ segmentId: "1" });
  f.output.selectCapture(hit);
  assert.equal(f.latest().url.searchParams.get("cursor"), hit.captureCursor);
  assert.equal(f.latest().url.searchParams.has("since_id"), false);
  control(f.latest(), "ready");
  assert.equal(f.retry(), 1234); // Execute the owned deadline; it must not schedule a retry.
  assert.equal(f.sources.length, 1);
  assert.equal(f.timers.size, 0);
  assert.equal(f.latest().closed, true);
  assert.equal(f.output.snapshot().status, "unavailable");
  assert.match(f.output.snapshot().error, /deadline/);
  capturedDelta(f.latest(), hit, "late");
  assert.equal(f.output.snapshot().text, "");
  f.output.restore(); f.output.resume();
  assert.equal(f.sources.length, 1);
  f.output.selectCapture(hit); // A fresh explicit action may try the exact identity again.
  assert.equal(f.sources.length, 2);
  f.output.close();
  for (const timeout of [0, -1, 1.5, Infinity, 60001]) {
    assert.throws(() => fixture({ captureTimeoutMs: timeout }), /invalid transcript limit/);
  }
});

test("historical transport failures close native reconnects and never create a retry owner", () => {
  for (const permanent of [false, true]) {
    const f = fixture();
    f.output.selectCapture(captureHit());
    const source = f.latest();
    source.fail(permanent);
    assert.equal(source.closed, true);
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(f.timers.size, 0);
    assert.equal(f.sources.length, 1);
  }
  const f = fixture({ EventSourceImpl: class { constructor() { throw new Error("private"); } } });
  f.output.selectCapture(captureHit());
  assert.equal(f.output.snapshot().status, "unavailable");
  assert.equal(f.timers.size, 0);
  assert.doesNotMatch(f.output.snapshot().error, /private/);
});

test("historical malformed, oversized, and server-error frames settle without payload diagnostics", () => {
  for (const fault of ["json", "size", "error"]) {
    const f = fixture({ maxFrameChars: 400 });
    f.output.selectCapture(captureHit());
    if (fault === "json") f.latest().emit("delta", "PRIVATE malformed content", deltaCursor("12"));
    if (fault === "size") capturedDelta(f.latest(), captureHit(), "x".repeat(401));
    if (fault === "error") control(f.latest(), "error", { code: "<PRIVATE>", message: "PRIVATE" });
    assert.equal(f.output.snapshot().status, "unavailable");
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.latest().closed, true);
    assert.equal(f.timers.size, 0);
    assert.doesNotMatch(f.output.snapshot().error, /PRIVATE/);
  }
});

test("closing, switching, and page suspension retire historical callbacks and deadlines", () => {
  for (const action of ["close", "switch", "suspend"]) {
    const f = fixture();
    const hit = captureHit();
    f.output.selectCapture(hit);
    const old = f.latest();
    const deadline = f.timers.values().next().value.fn;
    if (action === "close") f.output.close();
    if (action === "switch") f.output.select("8");
    if (action === "suspend") f.output.suspend();
    deadline();
    capturedDelta(old, hit, "late private capture");
    old.fail();
    assert.equal(old.closed, true);
    assert.equal(f.timers.size, action === "switch" ? 1 : 0);
    assert.equal(f.output.snapshot().text, "");
    assert.equal(f.output.snapshot().status, action === "close" ? "closed" : action === "switch" ? "connecting" : "loading");
    assert.equal(f.sources.length, action === "switch" ? 2 : 1);
    if (action === "suspend") {
      // The read is still owed: restore requests the same capture with a new deadline.
      f.output.restore();
      assert.equal(f.sources.length, 2);
      assert.equal(f.latest().url.searchParams.get("cursor"), hit.captureCursor);
      assert.equal(f.timers.size, 1);
      capturedDelta(f.latest(), hit, "restored capture");
      assert.equal(f.output.snapshot().status, "historical");
      assert.equal(f.output.snapshot().text, "restored capture");
    }
  }
});

test("a capture selected while the page is hidden is read on restore", () => {
  const f = fixture();
  f.output.suspend();
  const hit = captureHit();
  f.output.selectCapture(hit);
  assert.equal(f.sources.length, 0);
  assert.equal(f.output.snapshot().status, "loading");
  f.output.restore();
  assert.equal(f.latest().url.searchParams.get("cursor"), hit.captureCursor);
  capturedDelta(f.latest(), hit, "found");
  assert.equal(f.output.snapshot().status, "historical");
});

test("historical capture uses the existing bounded Unicode-safe transcript", () => {
  const f = fixture({ maxChars: 3 });
  f.output.selectCapture(captureHit());
  capturedDelta(f.latest(), captureHit(), "prefix😀ab");
  assert.equal(f.output.snapshot().status, "historical");
  assert.equal(f.output.snapshot().text, "ab");
  assert.equal(f.output.snapshot().discardedChars, 8);
  assert.equal(f.latest().closed, true);
});

test("historical panel is isolated from live controls and searches its captured text", () => {
  const f = panelFixture();
  f.panel.openCapture(captureHit());
  assert.equal(f.nodes["pane-output-title"].textContent, "Pane 7 — captured segment 12");
  assert.match(f.nodes["pane-output-status"].textContent, /Loading historical capture/);
  assert.equal(f.nodes["pane-output-pause"].disabled, true);
  assert.equal(f.nodes["pane-output-history"].disabled, true);
  assert.equal(f.nodes["pane-output-follow"].disabled, true);
  const source = f.latest();
  f.nodes["pane-output-history"].emit("click");
  f.nodes["pane-output-pause"].emit("click");
  assert.equal(f.sources.length, 1);
  capturedDelta(source, captureHit(), "<b>needle</b> and needle");
  f.panel.render();
  assert.equal(f.nodes["pane-output-text"].value, "<b>needle</b> and needle");
  assert.match(f.nodes["pane-output-status"].textContent, /Historical capture loaded/);
  f.nodes["pane-output-search"].value = "needle";
  f.nodes["pane-output-find-form"].emit("submit");
  assert.equal(f.nodes["pane-output-text"].selectionStart, 3);
  assert.match(f.nodes["pane-output-find-status"].textContent, /historical capture/);
  assert.doesNotMatch(f.nodes["pane-output-find-status"].textContent, /Resume/);
  f.panel.openSelected();
  assert.equal(f.sources.length, 2);
  assert.equal(f.output.snapshot().capture, null);
  assert.equal(f.nodes["pane-output-text"].value, "");
  assert.equal(f.nodes["pane-output-pause"].disabled, false);
  assert.equal(f.nodes["pane-output-history"].disabled, false);
  assert.equal(f.latest().url.searchParams.has("since_id"), false);
});

test("historical panel exposes unavailable and truncated states without substituting a live pane", () => {
  const f = panelFixture({ maxChars: 3 });
  f.panel.openCapture(captureHit());
  capturedDelta(f.latest(), captureHit({ segmentId: "13" }), "wrong");
  f.panel.render();
  assert.match(f.nodes["pane-output-status"].textContent, /Historical capture unavailable/);
  assert.equal(f.nodes["pane-output-text"].value, "");
  assert.match(f.nodes["pane-output-warnings"].textContent, /no longer available/);
  f.panel.openCapture(captureHit());
  capturedDelta(f.latest(), captureHit(), "abcdef");
  f.panel.render();
  assert.equal(f.nodes["pane-output-text"].value, "def");
  assert.match(f.nodes["pane-output-warnings"].textContent, /bounded suffix/);
  f.panel.openCapture({});
  assert.equal(f.output.snapshot().text, "def");
  assert.match(f.nodes["pane-output-hint"].textContent, /invalid capture identity/);
});

const FOLLOWED_CAPTURE = "0123456789abcdef0123456789abcdef";

test("following a confirmed search hit resumes its exact stream and keeps the displayed capture", () => {
  const f = panelFixture();
  const hit = captureHit({ segmentId: "9007199254740993" });
  f.panel.openCapture(hit);
  const historical = f.latest();
  assert.equal(f.output.followCapture(), false, "pending capture has no continuation authority");
  capturedDelta(historical, hit, "found\n", { sequence: "72", paneUuid: FOLLOWED_CAPTURE });
  f.panel.render();
  const button = f.nodes["pane-output-history"];
  assert.equal(button.textContent, "Follow captured output from here");
  assert.equal(button.disabled, false);
  assert.equal(f.sources.length, 1, "displaying the match alone stays finite");
  f.selectRow("99");
  button.emit("click");
  const continuation = f.latest();
  assertResume(continuation, hit.segmentId);
  assert.equal(continuation.url.searchParams.get("pane_id"), hit.paneId);
  delta(continuation, hit.segmentId, "discard duplicate", hit.paneId, { sequence: "72", paneUuid: FOLLOWED_CAPTURE });
  delta(continuation, "9007199254740997", "next\n", hit.paneId, { sequence: "73", paneUuid: FOLLOWED_CAPTURE });
  f.panel.render();
  assert.equal(f.nodes["pane-output-text"].value, "found\nnext\n");
  assert.match(f.nodes["pane-output-status"].textContent, /from captured segment 9007199254740993/);
  assert.equal(button.textContent, "Load retained history");
  f.output.pause();
  f.output.resume();
  assertResume(f.latest(), "9007199254740997", "7", FOLLOWED_CAPTURE);
  capturedDelta(historical, hit, "stale");
  assert.equal(f.output.snapshot().text, "found\nnext\n");
});

test("following a search hit stops before showing another epoch or a discontinuous pane sequence", () => {
  for (const reason of ["epoch", "reset", "missing"]) {
    const f = fixture();
    const hit = captureHit();
    f.output.selectCapture(hit);
    capturedDelta(f.latest(), hit, "verified", { sequence: "48", paneUuid: FOLLOWED_CAPTURE });
    f.output.suspend();
    assert.equal(f.output.followCapture(), false);
    f.output.restore();
    assert.equal(f.output.followCapture(), true);
    assert.equal(f.output.followCapture(), false, "one action owns one continuation");
    const next = f.latest();
    if (reason === "epoch") next.emit("ready", readyPayload(hit.paneId, hit.segmentId, OTHER_OUTPUT_EPOCH, FOLLOWED_CAPTURE));
    else delta(next, "19", "other capture", hit.paneId,
      { sequence: reason === "reset" ? "0" : "50", paneUuid: FOLLOWED_CAPTURE });
    assert.equal(next.closed, true);
    assert.equal(f.output.snapshot().text, "verified");
    assert.equal(f.output.snapshot().resumeCursor,
      deltaCursor(hit.segmentId, "7", OUTPUT_EPOCH, reason === "epoch" ? null : FOLLOWED_CAPTURE));
    assert.equal(f.output.snapshot().terminal, true);
    assert.equal(f.timers.size, 0);
  }
});

test("following a search hit stops when a reused pane ID continues the sequence for another capture", () => {
  // ft-tje6dm: a new terminal that reuses the pane ID continues its seq, so
  // only the capture UUID tells it apart. A missing UUID later is a change.
  const first = FOLLOWED_CAPTURE;
  const second = "fedcba9876543210fedcba9876543210";
  for (const [historical, later] of [[first, second], [first, null], [first, undefined]]) {
    const label = `${historical} then ${later}`;
    const f = fixture();
    const hit = captureHit();
    f.output.selectCapture(hit);
    capturedDelta(f.latest(), hit, "verified\n", { sequence: "48", paneUuid: historical });
    assert.equal(f.output.followCapture(), true, label);
    const next = f.latest();
    delta(next, "19", "same capture\n", hit.paneId, { sequence: "49", paneUuid: historical });
    assert.equal(f.output.snapshot().text, "verified\nsame capture\n", label);
    delta(next, "20", "other terminal", hit.paneId, { sequence: "50", paneUuid: later });
    assert.equal(next.closed, true, label);
    assert.equal(f.output.snapshot().text, "verified\nsame capture\n", label);
    assert.equal(f.output.snapshot().terminal, true, label);
    assert.match(f.output.snapshot().error, /another capture reused this pane ID/, label);
  }
});

test("a capture without a recorded capture UUID is shown but cannot be followed", () => {
  // Distributed remote panes and output stored before capture provenance carry
  // no UUID, so a later terminal reusing the pane ID would look identical.
  for (const unknown of [undefined, null]) {
    const f = panelFixture();
    const hit = captureHit();
    f.panel.openCapture(hit);
    capturedDelta(f.latest(), hit, "remote output\n", { sequence: "48", paneUuid: unknown });
    f.panel.render();
    const button = f.nodes["pane-output-history"];
    assert.equal(f.nodes["pane-output-text"].value, "remote output\n");
    assert.equal(f.output.snapshot().captureIdentified, false);
    assert.equal(button.disabled, true);
    assert.match(button.title, /no recorded capture identity/);
    const sources = f.sources.length;
    button.emit("click");
    assert.equal(f.output.followCapture(), false);
    assert.equal(f.sources.length, sources, "no continuation stream opens");
    assert.equal(f.output.snapshot().followFromSegment, null);
    assert.equal(f.output.snapshot().status, "historical");
  }
});

test("a delta whose capture UUID is not one is rejected, not treated as unknown", () => {
  for (const paneUuid of ["ABCDEF0123456789ABCDEF0123456789", "abc", `${FOLLOWED_CAPTURE}\n`, 7, {}]) {
    const f = fixture();
    f.output.select("7");
    delta(f.latest(), "9", "kept\n");
    const source = f.latest();
    delta(source, "10", "rejected", "7", { paneUuid });
    assert.equal(source.closed, true, JSON.stringify(paneUuid));
    assert.equal(f.output.snapshot().text, "kept\n");
    assert.equal(f.output.snapshot().cursor, "9");
  }
});

test("bound output refuses another pane lifetime before display and retains the boundary on replay", () => {
  for (const wrongUuid of [undefined, "f".repeat(32)]) {
    const f = fixture();
    f.output.select("7", { paneUuid: OUTPUT_EPOCH });
    delta(f.latest(), "1", "wrong", "7", { paneUuid: wrongUuid });
    assert.equal(f.output.snapshot().terminal, true);
    assert.equal(f.output.snapshot().text, "");

    f.output.select("7", { paneUuid: OUTPUT_EPOCH, retainedHistory: true });
    delta(f.latest(), "1", "selected", "7", { paneUuid: OUTPUT_EPOCH });
    f.output.pause();
    f.output.resume();
    assertResume(f.latest(), "1", "7", OUTPUT_EPOCH);
    delta(f.latest(), "2", "replacement", "7", { paneUuid: wrongUuid });
    assert.equal(f.output.snapshot().terminal, true);
    assert.equal(f.output.snapshot().cursor, "1");
    assert.equal(f.output.snapshot().text, "selected");
  }
});
