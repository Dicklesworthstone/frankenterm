import test from "node:test";
import assert from "node:assert/strict";
import { createFleetStream, createFleetRefresh, createDetectionNotifications, notificationPaneExists } from "../../crates/frankenterm-browser-ui/web/app.mjs";

const EPOCH = "0123456789abcdef0123456789abcdef";
const OTHER_EPOCH = "fedcba9876543210fedcba9876543210";
const cursor = (id, epoch = EPOCH) => `event-v1:${epoch}:all:${id}`;

function ready(source, id = "0", epoch = EPOCH) {
  const token = cursor(id, epoch);
  source.emit("ready", {
    data: JSON.stringify({
      schema: "ft.stream.v1", stream: "events", kind: "ready", seq: 1, ts_ms: 1,
      data: { channel: "all", pane_id: null, durable_detections: true, cursor: token },
    }),
    lastEventId: token,
  });
}

// Write IDs as JSON integer tokens, including values Number cannot represent.
function durablePayload(id, label = "accepted") {
  return `{"schema":"ft.stream.v1","stream":"events","kind":"event","ts_ms":1,"data":{"delivery":"durable","event":{"type":"pattern_detected","pane_id":7,"event_id":${id},"detection":{"rule_id":"test.event","severity":"info"},"label":${JSON.stringify(label)}}}}`;
}

function livePayload(type = "pane_discovered") {
  return JSON.stringify({
    schema: "ft.stream.v1", stream: "events", kind: "event",
    data: { delivery: "live_only", event: { type, pane_id: 7, domain: "local", title: "live pane" } },
  });
}

function discontinuity(source, id, reason = "retention_pruned", fields = {}) {
  source.emit("cursor_discontinuity", {
    data: JSON.stringify({
      schema: "ft.stream.v1", stream: "events", kind: "cursor_discontinuity",
      data: { code: "event_cursor_discontinuity", terminal: true, reason,
        resume_cursor: cursor(id), current_cursor_epoch: EPOCH, ...fields },
    }),
    lastEventId: cursor(id),
  });
}

function startReady(f, id = "0") {
  f.feed.start();
  ready(f.sources.at(-1), id);
  return f.sources.at(-1);
}

function eventLabels(f) {
  return f.frames.map((payload) => JSON.parse(payload))
    .filter((frame) => frame.kind === "event").map((frame) => frame.data.event.label);
}

function fixture({ reject = () => false, throwConstruct = false, resync = () => {}, readyTimeoutMs = 10_000 } = {}) {
  const sources = [];
  const timers = new Map();
  const allCallbacks = [];
  const delays = [];
  const frames = [];
  const errors = [];
  const states = [];
  const detections = [], checkpoints = [], halts = [];
  let nextTimer = 1;
  let resyncs = 0;
  class Source {
    static CLOSED = 2;
    constructor(url) {
      if (throwConstruct) throw new Error("synthetic open failure");
      this.url = new URL(url);
      this.readyState = 0;
      this.listeners = new Map();
      this.closeCalls = 0;
      sources.push(this);
    }
    addEventListener(type, callback) {
      const callbacks = this.listeners.get(type) ?? [];
      callbacks.push(callback);
      this.listeners.set(type, callbacks);
    }
    close() { this.readyState = Source.CLOSED; this.closeCalls += 1; }
    emit(type, fields = {}) {
      for (const callback of this.listeners.get(type) ?? []) callback({ type, ...fields });
    }
  }
  const viewer = {
    ingestStreamFrame(data) {
      if (reject(data)) throw new Error("synthetic decode failure");
      frames.push(data);
    },
    reportError(message) { errors.push(message); },
    setStreamState(state) { states.push(state); },
  };
  const feed = createFleetStream(viewer, {
    apiRoot: new URL("https://example.test/ft/"),
    EventSourceImpl: Source,
    setTimer(callback, delay) {
      const id = nextTimer++;
      timers.set(id, callback);
      allCallbacks.push(callback);
      delays.push(delay);
      return id;
    },
    clearTimer(id) { timers.delete(id); },
    onResync() { resyncs += 1; return resync(); },
    onDetection: (target) => detections.push(target),
    onCheckpoint: (target) => checkpoints.push(target),
    onHalt: () => halts.push(true),
    readyTimeoutMs,
  });
  return {
    feed, sources, timers, allCallbacks, delays, frames, errors, states, detections, checkpoints, halts,
    get resyncs() { return resyncs; },
    runTimer() {
      assert.equal(timers.size, 1, "exactly one retry owner");
      const [id, callback] = timers.entries().next().value;
      timers.delete(id);
      callback();
    },
  };
}

function closed(source) {
  source.readyState = 2;
  source.emit("error");
}

function event(source, id, label = "accepted", epoch = EPOCH) {
  source.emit("event", { data: durablePayload(id, label), lastEventId: cursor(id, epoch) });
}

function checkpoint(source, id, fields = {}, lastEventId = cursor(id)) {
  source.emit("checkpoint", {
    data: JSON.stringify({
      schema: "ft.stream.v1", stream: "events", kind: "checkpoint", seq: 2, ts_ms: 1,
      data: { cursor: cursor(id), pane_id: null, reason: "examined_through_page", ...fields },
    }),
    lastEventId,
  });
}

test("start is idempotent and waits for the server's fresh durable checkpoint", () => {
  const f = fixture();
  f.feed.start();
  f.feed.start();
  assert.equal(f.sources.length, 1);
  assert.equal(f.sources[0].url.pathname, "/ft/stream/events");
  assert.equal(f.sources[0].url.searchParams.get("since_id"), null);
  assert.equal(f.sources[0].url.searchParams.get("cursor"), null);
  assert.equal(f.sources[0].url.searchParams.get("channel"), "all");
  assert.deepEqual(f.states, [1]);
});

test("a stream that opens but never supplies ready is replaced without inventing a cursor", () => {
  const f = fixture({ readyTimeoutMs: 25 });
  f.feed.start();
  const first = f.sources[0];
  first.emit("open");
  assert.deepEqual(f.delays, [25]);
  f.runTimer();
  assert.equal(first.closeCalls, 1);
  assert.equal(f.states.at(-1), 0);
  assert.match(f.errors.at(-1), /ready checkpoint timed out/);
  assert.deepEqual(f.delays, [25, 1000]);
  ready(first, "99");
  assert.equal(f.frames.length, 0, "late ready cannot become an accepted checkpoint");
  f.runTimer();
  assert.equal(f.sources.length, 2);
  assert.equal(f.sources[1].url.searchParams.has("cursor"), false);
  ready(f.sources[1], "5");
  event(f.sources[1], "6", "recovered");
  assert.deepEqual(eventLabels(f), ["recovered"]);
  assert.equal(f.timers.size, 0, "quiet admitted streams have no idle deadline");
});

test("repeated native errors cannot postpone recovery past the original ready deadline", () => {
  const f = fixture({ readyTimeoutMs: 25 });
  const first = startReady(f, "9007199254740993");
  event(first, "9007199254740994", "before");
  first.emit("error");
  const deadline = f.timers.values().next().value;
  for (let i = 0; i < 20; i += 1) { first.emit("open"); first.emit("error"); }
  assert.equal(f.timers.size, 1);
  assert.equal(f.timers.values().next().value, deadline);
  assert.deepEqual(f.delays, [25, 25], "transport errors never renew the handshake budget");
  f.runTimer();
  assert.equal(first.closeCalls, 1);
  f.runTimer();
  const second = f.sources[1];
  assert.equal(second.url.searchParams.get("cursor"), cursor("9007199254740994"));
  ready(first, "9007199254740994");
  event(first, "9007199254740995", "late");
  ready(second, "9007199254740994");
  event(second, "9007199254740995", "after");
  assert.deepEqual(eventLabels(f), ["before", "after"]);
});

test("accepted ready and stop fence already queued watchdog callbacks on the same source", () => {
  const f = fixture({ readyTimeoutMs: 25 });
  f.feed.start();
  const first = f.sources[0];
  const initialDeadline = f.timers.values().next().value;
  ready(first, "3");
  initialDeadline();
  assert.equal(first.closeCalls, 0);
  assert.equal(f.timers.size, 0);
  first.emit("error");
  const retryDeadline = f.timers.values().next().value;
  initialDeadline();
  assert.equal(f.timers.values().next().value, retryDeadline);
  ready(first, "3");
  retryDeadline();
  assert.equal(first.closeCalls, 0);
  assert.equal(f.timers.size, 0);
  first.emit("error");
  const stoppedDeadline = f.timers.values().next().value;
  f.feed.stop();
  stoppedDeadline();
  assert.equal(f.timers.size, 0);
  assert.equal(first.closeCalls, 1);
  f.feed.start();
  stoppedDeadline();
  assert.equal(f.sources.length, 2);
  assert.equal(f.sources[1].closeCalls, 0);
  assert.equal(f.timers.size, 1, "only the new generation's handshake remains");
  f.feed.stop();
});

test("readiness deadlines reject invalid bounds before opening a stream", () => {
  for (const readyTimeoutMs of [0, -1, 0.5, 60_001, Infinity, NaN]) {
    assert.throws(() => fixture({ readyTimeoutMs }), /invalid stream readiness deadline/);
  }
});

test("closed-source replacement resumes with the complete accepted epoch and i64 token", () => {
  const f = fixture();
  startReady(f);
  event(f.sources[0], "9223372036854775807");
  closed(f.sources[0]);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("9223372036854775807"));
  assert.equal(f.sources[1].url.searchParams.has("since_id"), false);
  assert.ok(f.frames.at(-1).includes('"event_id":9223372036854775807'), "original exact JSON reaches WASM");
  assert.equal(f.sources[0].closeCalls, 1);
});

test("an explicit admitted page checkpoint advances reconnect without inventing a detection", () => {
  const f = fixture();
  const source = startReady(f, "10");
  checkpoint(source, "9223372036854775807");
  closed(source);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("9223372036854775807"));
  assert.deepEqual(eventLabels(f), []);
  assert.equal(f.resyncs, 1, "a checked page does not require another snapshot");
  assert.equal(JSON.parse(f.frames.at(-1)).kind, "checkpoint");
});

test("rejected page checkpoints cannot advance the application resume cursor", () => {
  const f = fixture({ reject: (data) => JSON.parse(data).kind === "checkpoint" });
  const source = startReady(f, "10");
  checkpoint(source, "90");
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("10"));
  assert.equal(source.closeCalls, 1, "retire the source whose private Last-Event-ID changed");
});

test("page checkpoints require the exact id, scope and checked-prefix contract", () => {
  for (const [fields, id] of [
    [{}, cursor("89")],
    [{ pane_id: 7 }, cursor("90")],
    [{ cursor: `event-v1:${EPOCH}:pane:7:90` }, `event-v1:${EPOCH}:pane:7:90`],
    [{ reason: "keepalive" }, cursor("90")],
    [{ event: { type: "pattern_detected", event_id: 90 } }, cursor("90")],
    [{ cursor: cursor("9223372036854775808") }, cursor("9223372036854775808")],
  ]) {
    const f = fixture();
    const source = startReady(f, "10");
    checkpoint(source, "90", fields, id);
    f.runTimer();
    assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("10"));
    assert.equal(f.frames.length, 1, "only the initial ready frame was admitted");
  }
});

test("page checkpoints cannot establish a baseline or cross a storage epoch", () => {
  const beforeReady = fixture();
  beforeReady.feed.start();
  checkpoint(beforeReady.sources[0], "90");
  assert.equal(beforeReady.timers.size, 0);
  assert.equal(beforeReady.sources[0].closeCalls, 1);
  assert.deepEqual(beforeReady.frames, []);

  const changed = fixture();
  const source = startReady(changed, "10");
  checkpoint(source, "90", { cursor: cursor("90", OTHER_EPOCH) }, cursor("90", OTHER_EPOCH));
  assert.equal(changed.timers.size, 0);
  assert.equal(source.closeCalls, 1);
  assert.match(changed.errors.at(-1), /event history changed/);
});

test("duplicate and older page checkpoints do not rewind the accepted prefix", () => {
  const f = fixture();
  const source = startReady(f, "10");
  event(source, "95");
  checkpoint(source, "100");
  checkpoint(source, "100");
  checkpoint(source, "90");
  closed(source);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("100"));
  assert.deepEqual(eventLabels(f), ["accepted"]);
  assert.equal(f.frames.filter((frame) => JSON.parse(frame).kind === "checkpoint").length, 1);
});

test("native transient reconnect retains one source within a bounded ready grace period", () => {
  const f = fixture();
  startReady(f);
  event(f.sources[0], "71");
  f.sources[0].emit("error");
  assert.equal(f.sources.length, 1);
  assert.equal(f.timers.size, 1, "the native retry has a readiness deadline, not a replacement owner");
  assert.equal(f.sources[0].closeCalls, 0);
  assert.equal(f.states.at(-1), 1);
  ready(f.sources[0], "71");
  assert.equal(f.timers.size, 0);
  event(f.sources[0], "72");
  assert.equal(eventLabels(f).length, 2);
});

test("late callbacks and repeated CLOSED errors cannot create duplicate streams", () => {
  const f = fixture();
  startReady(f);
  const first = f.sources[0];
  event(first, "12");
  closed(first);
  closed(first);
  event(first, "99", "late");
  assert.equal(f.timers.size, 1);
  f.runTimer();
  assert.equal(f.sources.length, 2);
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("12"));
  assert.deepEqual(eventLabels(f), ["accepted"]);
});

test("a rejected payload cannot advance the application resume cursor", () => {
  const f = fixture({ reject: (data) => JSON.parse(data).data?.event?.label === "broken" });
  startReady(f);
  event(f.sources[0], "9");
  event(f.sources[0], "10", "broken");
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("9"));
  assert.match(f.errors.at(-1), /frame rejected/);
});

test("rejecting the first persisted frame resumes the accepted ready checkpoint", () => {
  const f = fixture({ reject: (data) => JSON.parse(data).kind === "event" });
  startReady(f, "6");
  event(f.sources[0], "10", "broken");
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("6"));
  assert.equal(f.sources[1].url.searchParams.has("since_id"), false);
});

test("named application errors are visible and do not acknowledge their inherited id", () => {
  const f = fixture();
  startReady(f);
  event(f.sources[0], "15");
  f.sources[0].emit("error", {
    data: JSON.stringify({
      schema: "ft.stream.v1", stream: "events", kind: "error",
      data: { code: "event_replay_storage_error", message: "private backend detail" },
    }),
    lastEventId: cursor("99"),
  });
  assert.equal(f.errors.at(-1), "stream: event_replay_storage_error");
  assert.ok(f.errors.every((message) => !message.includes("private backend detail")));
  assert.equal(f.states.at(-1), 0);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("15"));
});

test("legacy, malformed, wrong-scope and overflowing cursors fail closed without ingestion", () => {
  for (const token of ["9", cursor("-1"), cursor("1e2"), cursor("01"), cursor("0"),
    cursor("9223372036854775808"), cursor("1\n2"), cursor("9", EPOCH.toUpperCase()),
    `event-v1:${EPOCH}:pane:7:9`, "delta-v1:pane:7:9", "x".repeat(129)]) {
    const f = fixture();
    startReady(f);
    event(f.sources[0], "7");
    f.sources[0].emit("event", { data: durablePayload("9", "bad cursor"), lastEventId: token });
    f.runTimer();
    assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("7"), token);
    assert.deepEqual(eventLabels(f), ["accepted"], token);
  }
});

test("resumed ready and lag request snapshots without moving the accepted boundary backward", () => {
  const f = fixture();
  startReady(f);
  event(f.sources[0], "22");
  ready(f.sources[0], "20");
  f.sources[0].emit("lag", {
    data: JSON.stringify({ schema: "ft.stream.v1", stream: "events", kind: "lag", data: { missed_count: 2, live_only: true } }),
    lastEventId: cursor("20"),
  });
  assert.equal(f.resyncs, 3);
  closed(f.sources[0]);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("22"));
});

test("failed reconnects back off to a cap instead of resetting on TCP open or ready", () => {
  const f = fixture();
  f.feed.start();
  for (let i = 0; i < 7; i += 1) {
    const current = f.sources.at(-1);
    current.emit("open");
    ready(current);
    closed(current);
    f.runTimer();
  }
  assert.deepEqual(f.delays, [10000, 1000, 10000, 2000, 10000, 4000, 10000, 8000,
    10000, 16000, 10000, 30000, 10000, 30000, 10000]);
  ready(f.sources.at(-1));
  event(f.sources.at(-1), "50");
  closed(f.sources.at(-1));
  assert.equal(f.delays.at(-1), 1000);
});

test("stop cancels retries and stale queued timer callbacks cannot revive an old generation", () => {
  const f = fixture();
  startReady(f);
  event(f.sources[0], "81");
  closed(f.sources[0]);
  const lateTimer = f.allCallbacks.at(-1);
  f.feed.stop();
  assert.equal(f.timers.size, 0);
  lateTimer();
  assert.equal(f.sources.length, 1);
  f.feed.start();
  lateTimer();
  assert.equal(f.sources.length, 2);
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("81"));
  f.feed.stop();
  event(f.sources[1], "999", "late after stop");
  assert.deepEqual(eventLabels(f), ["accepted"]);
  assert.equal(f.sources[1].closeCalls, 1);
});

test("EventSource constructor failures remain retryable and cancellable", () => {
  const f = fixture({ throwConstruct: true });
  f.feed.start();
  assert.equal(f.timers.size, 1);
  assert.match(f.errors.at(-1), /could not be opened/);
  f.runTimer();
  assert.deepEqual(f.delays, [1000, 2000]);
  f.feed.stop();
  assert.equal(f.timers.size, 0);
});

test("server error diagnostics are finite for malformed, hostile and oversized payloads", () => {
  for (const data of ["not JSON", "x".repeat(4097), '{"schema":"ft.stream.v1","stream":"events","kind":"error","data":{"code":"secret\\nraw"}}']) {
    const f = fixture();
    f.feed.start();
    f.sources[0].emit("error", { data });
    assert.equal(f.errors.at(-1), "stream: invalid server error frame");
    assert.equal(f.timers.size, 1);
  }
});

test("the ready checkpoint alone survives a disconnect before the first event", () => {
  const f = fixture();
  startReady(f, "9007199254740993");
  closed(f.sources[0]);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("9007199254740993"));
  assert.deepEqual(eventLabels(f), []);
});

test("an unanchored rejected frame cannot fabricate an epoch or silently start over", () => {
  const f = fixture();
  f.feed.start();
  event(f.sources[0], "10");
  assert.equal(f.timers.size, 0);
  assert.equal(f.sources[0].closeCalls, 1);
  assert.match(f.errors.at(-1), /no accepted checkpoint.*Reload/);
  f.feed.stop();
  f.feed.start();
  assert.equal(f.sources.length, 1, "a visibility restart is not consent to lose history");
  assert.equal(f.frames.length, 0);
});

test("a ready checkpoint cannot skip the previously accepted resume boundary", () => {
  const f = fixture();
  startReady(f, "7");
  ready(f.sources[0], "99");
  assert.match(f.errors.at(-1), /ready checkpoint skipped/);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("7"));
});

test("ready requires matching frame and transport tokens for this durable all-pane feed", () => {
  for (const change of [
    (frame) => { frame.data.cursor = cursor("6"); },
    (frame) => { frame.data.cursor = `event-v1:${EPOCH}:pane:7:5`; },
    (frame) => { frame.data.durable_detections = false; },
    (frame) => { frame.data.pane_id = 7; },
    (frame) => { frame.data.channel = "signals"; },
  ]) {
    const f = fixture();
    f.feed.start();
    const frame = { schema: "ft.stream.v1", stream: "events", kind: "ready",
      data: { cursor: cursor("5"), channel: "all", pane_id: null, durable_detections: true } };
    change(frame);
    f.sources[0].emit("ready", { data: JSON.stringify(frame), lastEventId: cursor("5") });
    assert.equal(f.frames.length, 0);
    assert.equal(f.timers.size, 0);
    assert.match(f.errors.at(-1), /invalid ready checkpoint/);
  }
});

test("persisted identity is checked exactly beyond Number precision and keeps JSON numeric types", () => {
  const wrongEpoch = JSON.parse(durablePayload("9"));
  wrongEpoch.data.event_cursor = cursor("9", OTHER_EPOCH);
  for (const [payload, token] of [
    [JSON.stringify(wrongEpoch), cursor("9")],
    [durablePayload("9007199254740992"), cursor("9007199254740993")],
    [durablePayload('"9"'), cursor("9")],
    [durablePayload("9e0"), cursor("9")],
    [durablePayload("9.0"), cursor("9")],
  ]) {
    const f = fixture();
    startReady(f, "7");
    f.sources[0].emit("event", { data: payload, lastEventId: token });
    assert.deepEqual(eventLabels(f), []);
    f.runTimer();
    assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("7"));
  }
});

test("duplicates are suppressed within one epoch before an older ready can rewind state", () => {
  const f = fixture();
  startReady(f, "5");
  event(f.sources[0], "8", "first");
  ready(f.sources[0], "5");
  event(f.sources[0], "8", "duplicate");
  event(f.sources[0], "7", "older");
  event(f.sources[0], "9", "next");
  assert.deepEqual(eventLabels(f), ["first", "next"]);
  closed(f.sources[0]);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("9"));
});

test("a lower ID from another epoch is rejected before duplicate suppression", () => {
  for (const type of ["ready", "event"]) {
    const f = fixture();
    startReady(f, "90");
    if (type === "ready") ready(f.sources[0], "1", OTHER_EPOCH);
    else event(f.sources[0], "1", "different history", OTHER_EPOCH);
    assert.equal(f.timers.size, 0);
    assert.equal(f.sources[0].closeCalls, 1);
    assert.match(f.errors.at(-1), /event history changed.*Reload/);
    assert.deepEqual(eventLabels(f), []);
  }
});

test("live-only events keep their inherited ready ID without acknowledging a new event", () => {
  const f = fixture();
  startReady(f, "40");
  const source = f.sources[0];
  source.emit("event", { data: livePayload(), lastEventId: cursor("40") });
  source.emit("event", { data: livePayload("pane_disappeared"), lastEventId: cursor("40") });
  closed(source);
  f.runTimer();
  assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("40"));
  assert.equal(f.frames.filter((payload) => JSON.parse(payload).kind === "event").length, 2);
});

test("a live-only payload cannot install a forged higher transport ID or persisted identity", () => {
  for (const [payload, token] of [
    [livePayload(), cursor("100")],
    [livePayload(), cursor("1", OTHER_EPOCH)],
    [livePayload(), ""],
    [durablePayload("9").replace('"delivery":"durable"', '"delivery":"live_only"'), cursor("7")],
  ]) {
    const f = fixture();
    startReady(f, "7");
    f.sources[0].emit("event", { data: payload, lastEventId: token });
    assert.deepEqual(eventLabels(f), []);
    f.runTimer();
    assert.equal(f.sources[1].url.searchParams.get("cursor"), cursor("7"));
  }
});

test("explicit retention and epoch discontinuities stop automatic and visibility reconnects", () => {
  for (const reason of ["retention_pruned", "legacy_history_unavailable", "cursor_epoch_mismatch", "cursor_ahead_of_high_water"]) {
    const f = fixture();
    startReady(f, "7");
    discontinuity(f.sources[0], "7", reason, { message: "private storage detail" });
    assert.equal(f.timers.size, 0);
    assert.equal(f.states.at(-1), 0);
    assert.ok(f.errors.at(-1).includes(reason));
    assert.match(f.errors.at(-1), /Reload to start a new live view/);
    assert.ok(!f.errors.at(-1).includes("private storage detail"));
    f.feed.stop();
    f.feed.start();
    assert.equal(f.sources.length, 1);
    event(f.sources[0], "8", "late");
    assert.deepEqual(eventLabels(f), []);
  }
});

test("malformed and unanchored discontinuities stop without adopting the supplied epoch", () => {
  for (const data of ["not JSON", "x".repeat(4097), JSON.stringify({
    schema: "ft.stream.v1", stream: "events", kind: "cursor_discontinuity",
    data: { code: "event_cursor_discontinuity", terminal: true, reason: "private detail",
      resume_cursor: cursor("10", OTHER_EPOCH) },
  })]) {
    const f = fixture();
    f.feed.start();
    f.sources[0].emit("cursor_discontinuity", { data, lastEventId: cursor("100", OTHER_EPOCH) });
    assert.equal(f.timers.size, 0);
    assert.match(f.errors.at(-1), /invalid cursor discontinuity.*Reload/);
    assert.ok(!f.errors.at(-1).includes("private detail"));
  }
});

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
  return { promise, resolve, reject };
}

function streamPayload(type, fields = {}) {
  return JSON.stringify({ schema: "ft.stream.v1", kind: "event", data: { event: { type, ...fields } } });
}

function refreshFixture(limits = {}) {
  const requests = [];
  const timers = new Map();
  const errors = [];
  const applied = [];
  let nextTimer = 1;
  // This projection implements the inspected FleetViewer admission interface.
  // Tests execute the real host owner, not a reimplementation of its scheduler.
  // Rust decoding, rendering and real browser networking require separate proof.
  const viewer = {
    panes: [], events: [], lag: 0, gaps: new Set(), lastError: null, state: 0,
    ingestPanes(body) {
      const envelope = JSON.parse(body);
      if (!envelope.ok || !Array.isArray(envelope.data?.panes)) throw new Error("bad panes");
      this.panes = envelope.data.panes;
      this.lastError = null;
      applied.push("panes");
    },
    ingestEvents(body) {
      const envelope = JSON.parse(body);
      if (!envelope.ok || !Array.isArray(envelope.data?.events)) throw new Error("bad events");
      this.events = envelope.data.events;
      this.lastError = null;
      applied.push("events");
    },
    ingestStreamFrame(payload) {
      const frame = JSON.parse(payload);
      if (frame.schema !== "ft.stream.v1") throw new Error("bad stream");
      if (frame.kind === "ready") this.state = 2;
      if (frame.kind === "lag") this.lag += 1;
      if (frame.kind !== "event") return;
      const event = frame.data.event;
      if (event.type === "pattern_detected") {
        const id = event.event_id ?? null;
        if (id === null || !this.events.some((row) => row.id === id)) {
          this.events.unshift({ id, label: event.label });
        }
      } else if (event.type === "pane_discovered") {
        this.panes = this.panes.filter((pane) => pane.pane_id !== event.pane_id);
        this.panes.push({ pane_id: event.pane_id, title: event.title });
      } else if (event.type === "pane_disappeared") {
        this.panes = this.panes.filter((pane) => pane.pane_id !== event.pane_id);
      } else if (event.type === "gap_detected") {
        this.gaps.add(event.pane_id);
      }
    },
    reportError(message) { this.lastError = message; errors.push(message); },
    setStreamState(state) { this.state = state; },
  };
  const snapshots = createFleetRefresh(viewer, {
    apiRoot: new URL("https://example.test/ft/"),
    fetchImpl(url, options) {
      const request = { ...deferred(), url, options };
      requests.push(request);
      return request.promise;
    },
    setTimer(callback, delay) {
      const id = nextTimer++;
      timers.set(id, { callback, delay });
      return id;
    },
    clearTimer(id) { timers.delete(id); },
    ...limits,
  });
  snapshots.start();
  return { snapshots, viewer, requests, timers, errors, applied };
}

function jsonResponse(value) {
  return new Response(JSON.stringify(value), { headers: { "content-type": "application/json" } });
}

function replyPair(f, offset = 0, panes = [], events = []) {
  f.requests[offset].resolve(jsonResponse({ ok: true, data: { panes } }));
  f.requests[offset + 1].resolve(jsonResponse({ ok: true, data: { events } }));
}

test("history refresh cannot erase a detection admitted while the fetch was pending", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.snapshots.ingestStreamFrame(streamPayload("pattern_detected", { event_id: 2, label: "new" }));
  assert.deepEqual(f.viewer.events, [{ id: 2, label: "new" }], "live delivery is not delayed");
  replyPair(f, 0, [], [{ id: 1, label: "old" }]);
  assert.equal(await pending, true);
  assert.deepEqual(f.viewer.events.map((row) => row.id), [2, 1]);
  assert.equal(f.timers.size, 0);
});

test("pane disappearance and discovery win over an older inventory snapshot", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.snapshots.ingestStreamFrame(streamPayload("pane_disappeared", { pane_id: 7 }));
  f.snapshots.ingestStreamFrame(streamPayload("pane_discovered", { pane_id: 8, title: "new pane" }));
  replyPair(f, 0, [{ pane_id: 7, title: "closed pane" }]);
  await pending;
  assert.deepEqual(f.viewer.panes, [{ pane_id: 8, title: "new pane" }]);
});

test("partial snapshot failure preserves live idless events without replaying them twice", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.snapshots.ingestStreamFrame(streamPayload("pattern_detected", { label: "ephemeral" }));
  f.snapshots.ingestStreamFrame(streamPayload("pane_discovered", { pane_id: 8, title: "live" }));
  f.requests[0].resolve(jsonResponse({ ok: true, data: { panes: [] } }));
  f.requests[1].resolve(jsonResponse({ ok: false, error: "synthetic failure" }));
  assert.equal(await pending, false);
  assert.deepEqual(f.viewer.events, [{ id: null, label: "ephemeral" }]);
  assert.equal(f.viewer.panes[0].pane_id, 8);
  assert.match(f.viewer.lastError, /events: snapshot rejected/);
});

test("a successful sibling endpoint cannot hide a failed pane refresh", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.requests[0].reject(new Error("private backend detail"));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [{ id: 1 }] } }));
  assert.equal(await pending, false);
  assert.deepEqual(f.viewer.events, [{ id: 1 }]);
  assert.equal(f.viewer.lastError, "panes: network request failed");
  assert.ok(f.errors.every((error) => !error.includes("private backend detail")));
});

test("lag and gap diagnostics are not counted again during snapshot reconciliation", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.snapshots.ingestStreamFrame(JSON.stringify({ schema: "ft.stream.v1", kind: "lag" }));
  f.snapshots.ingestStreamFrame(streamPayload("gap_detected", { pane_id: 3 }));
  replyPair(f);
  await pending;
  assert.equal(f.viewer.lag, 1);
  assert.deepEqual([...f.viewer.gaps], [3]);
});

test("concurrent refresh requests coalesce into one in-flight pair and one followup", async () => {
  const f = refreshFixture();
  const first = f.snapshots.refresh();
  for (let i = 0; i < 30; i += 1) assert.equal(f.snapshots.refresh(), first);
  assert.equal(f.requests.length, 2);
  replyPair(f);
  await first;
  assert.equal(f.requests.length, 4);
  replyPair(f, 2);
  // Let the second pair settle without requesting a third refresh.
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(f.requests.length, 4);
  assert.equal(f.timers.size, 0);
});

test("stop aborts the old generation; late responses cannot overwrite a restarted viewer", async () => {
  const f = refreshFixture();
  const old = f.snapshots.refresh();
  f.snapshots.stop();
  assert.ok(f.requests.slice(0, 2).every((request) => request.options.signal.aborted));
  f.snapshots.start();
  const current = f.snapshots.refresh();
  replyPair(f, 2, [{ pane_id: 2 }], [{ id: 2 }]);
  await current;
  replyPair(f, 0, [{ pane_id: 1 }], [{ id: 1 }]);
  assert.equal(await old, false);
  await new Promise((resolve) => setImmediate(resolve));
  assert.deepEqual(f.viewer.panes, [{ pane_id: 2 }]);
  assert.deepEqual(f.viewer.events, [{ id: 2 }]);
  assert.deepEqual(f.applied, ["panes", "events"]);
  assert.equal(f.errors.length, 0);
});

test("deadline releases a hung refresh even if the transport ignores cancellation", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  assert.equal(f.timers.size, 1);
  const deadline = f.timers.values().next().value;
  assert.equal(deadline.delay, 10_000);
  deadline.callback();
  assert.equal(await pending, false);
  assert.ok(f.requests.every((request) => request.options.signal.aborted));
  assert.match(f.viewer.lastError, /timed out/);
  const retry = f.snapshots.refresh();
  replyPair(f, 2, [{ pane_id: 4 }]);
  assert.equal(await retry, true);
  assert.deepEqual(f.viewer.panes, [{ pane_id: 4 }]);
});

test("frame-cap overflow discards only the stale snapshot, not accepted live detections", async () => {
  const f = refreshFixture({ journalLimitFrames: 2 });
  f.viewer.events = [{ id: 1 }];
  const pending = f.snapshots.refresh();
  for (const id of [2, 3, 4]) {
    f.snapshots.ingestStreamFrame(streamPayload("pattern_detected", { event_id: id }));
  }
  replyPair(f, 0, [{ pane_id: 5 }], [{ id: 1 }]);
  assert.equal(await pending, false);
  assert.deepEqual(f.viewer.events.map((row) => row.id), [4, 3, 2, 1]);
  assert.deepEqual(f.viewer.panes, [{ pane_id: 5 }]);
  assert.match(f.viewer.lastError, /events: snapshot superseded/);
  assert.deepEqual(f.applied, ["panes"]);
});

test("byte-cap overflow protects the inventory while the independent history still refreshes", async () => {
  const f = refreshFixture({ journalLimitBytes: 64 });
  const pending = f.snapshots.refresh();
  f.snapshots.ingestStreamFrame(streamPayload("pane_discovered", { pane_id: 9, title: "a live pane" }));
  replyPair(f, 0, [], [{ id: 8 }]);
  assert.equal(await pending, false);
  assert.equal(f.viewer.panes[0].pane_id, 9);
  assert.deepEqual(f.viewer.events, [{ id: 8 }]);
  assert.match(f.viewer.lastError, /panes: snapshot superseded/);
});

test("stream diagnostics survive successful background refresh until a valid stream frame arrives", async () => {
  const f = refreshFixture();
  let pending = f.snapshots.refresh();
  f.snapshots.reportError("stream: event_replay_storage_error");
  replyPair(f);
  await pending;
  assert.equal(f.viewer.lastError, "stream: event_replay_storage_error");
  f.snapshots.ingestStreamFrame(JSON.stringify({ schema: "ft.stream.v1", kind: "ready" }));
  pending = f.snapshots.refresh();
  replyPair(f, 2);
  assert.equal(await pending, true);
  assert.equal(f.viewer.lastError, null);
});

test("HTTP failure is not accepted as successful data even when its JSON claims ok", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.requests[0].resolve(new Response('{"ok":true,"data":{"panes":[]}}', { status: 503 }));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [] } }));
  assert.equal(await pending, false);
  assert.match(f.viewer.lastError, /panes: HTTP 503/);
  assert.deepEqual(f.applied, ["events"]);
});

test("declared oversized response is cancelled before its body is materialized", async () => {
  const f = refreshFixture({ bodyLimitBytes: 128 });
  let cancelled = false;
  const body = new ReadableStream({ cancel() { cancelled = true; } });
  const pending = f.snapshots.refresh();
  f.requests[0].resolve(new Response(body, { headers: { "content-length": "129" } }));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [] } }));
  assert.equal(await pending, false);
  assert.equal(cancelled, true);
  assert.match(f.viewer.lastError, /byte limit/);
});

test("streaming byte limit catches an oversized body without a content-length header", async () => {
  const f = refreshFixture({ bodyLimitBytes: 128 });
  let cancelled = false;
  let chunks = 0;
  const body = new ReadableStream({
    pull(controller) { chunks += 1; controller.enqueue(new Uint8Array(80).fill(65)); },
    cancel() { cancelled = true; },
  });
  const pending = f.snapshots.refresh();
  f.requests[0].resolve(new Response(body));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [] } }));
  assert.equal(await pending, false);
  assert.equal(cancelled, true);
  assert.ok(chunks <= 4, `bounded reads, got ${chunks}`);
  assert.match(f.viewer.lastError, /byte limit/);
});

test("incremental UTF-8 decoding preserves multibyte characters split across chunks", async () => {
  const f = refreshFixture();
  const bytes = new TextEncoder().encode(JSON.stringify({ ok: true, data: { panes: [{ pane_id: 1, title: "雪🚀" }] } }));
  let index = 0;
  const body = new ReadableStream({
    pull(controller) {
      if (index === bytes.length) controller.close();
      else controller.enqueue(bytes.slice(index, ++index));
    },
  });
  const pending = f.snapshots.refresh();
  f.requests[0].resolve(new Response(body));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [] } }));
  assert.equal(await pending, true);
  assert.equal(f.viewer.panes[0].title, "雪🚀");
});

test("invalid UTF-8 is a visible read failure, not silently replaced input", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.requests[0].resolve(new Response(new Uint8Array([0xff])));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [] } }));
  assert.equal(await pending, false);
  assert.equal(f.viewer.lastError, "panes: response could not be read");
});

test("stale resync promise rejection cannot contaminate a new stream generation", async () => {
  const recovery = deferred();
  const f = fixture({ resync: () => recovery.promise });
  startReady(f);
  f.feed.stop();
  f.feed.start();
  recovery.reject(new Error("old generation"));
  await Promise.resolve();
  assert.deepEqual(f.errors, []);
});

test("snapshot limits reject zero, negative, non-finite and fractional values", () => {
  for (const timeoutMs of [0, -1, NaN, Infinity, 0.5]) {
    assert.throws(() => refreshFixture({ timeoutMs }), /invalid snapshot limit/);
  }
});

test("a detection present in both the snapshot and live journal remains unique", async () => {
  const f = refreshFixture();
  const pending = f.snapshots.refresh();
  f.snapshots.ingestStreamFrame(streamPayload("pattern_detected", { event_id: 2, label: "new" }));
  replyPair(f, 0, [], [{ id: 2, label: "new" }, { id: 1, label: "old" }]);
  await pending;
  assert.deepEqual(f.viewer.events.map((row) => row.id), [2, 1]);
});

test("deadline cancels a body stalled after headers while preserving the successful sibling", async () => {
  const f = refreshFixture();
  let cancelled = false;
  let started;
  const reading = new Promise((resolve) => { started = resolve; });
  const body = new ReadableStream({
    pull() { started(); },
    cancel() { cancelled = true; },
  });
  const pending = f.snapshots.refresh();
  f.requests[0].resolve(new Response(body));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [{ id: 9 }] } }));
  await reading;
  await new Promise((resolve) => setImmediate(resolve));
  f.timers.values().next().value.callback();
  assert.equal(await pending, false);
  assert.equal(cancelled, true);
  assert.deepEqual(f.viewer.events, [{ id: 9 }]);
  assert.match(f.viewer.lastError, /panes: request cancelled or timed out/);
});

test("body size exactly at the cap remains readable", async () => {
  const value = { ok: true, data: { panes: [{ pane_id: 1 }] } };
  const size = new TextEncoder().encode(JSON.stringify(value)).length;
  const f = refreshFixture({ bodyLimitBytes: size });
  const pending = f.snapshots.refresh();
  f.requests[0].resolve(jsonResponse(value));
  f.requests[1].resolve(jsonResponse({ ok: true, data: { events: [] } }));
  assert.equal(await pending, true);
  assert.deepEqual(f.viewer.panes, [{ pane_id: 1 }]);
});

test("integrated stream and refresh owners retain live data and its acknowledged reconnect cursor", async () => {
  const f = refreshFixture();
  const sources = [];
  const callbacks = new Map();
  let nextTimer = 0;
  class Source {
    static CLOSED = 2;
    constructor(url) { this.url = new URL(url); this.listeners = new Map(); sources.push(this); }
    addEventListener(type, callback) { this.listeners.set(type, callback); }
    close() { this.readyState = 2; }
    emit(type, fields = {}) { this.listeners.get(type)?.({ type, ...fields }); }
  }
  const stream = createFleetStream(f.snapshots, {
    apiRoot: new URL("https://example.test/ft/"), EventSourceImpl: Source,
    setTimer(callback) { const id = ++nextTimer; callbacks.set(id, callback); return id; },
    clearTimer(id) { callbacks.delete(id); }, onResync: f.snapshots.refresh,
  });
  stream.start();
  const pending = f.snapshots.refresh();
  ready(sources[0], "1");
  sources[0].emit("event", {
    data: durablePayload("2", "new"), lastEventId: cursor("2"),
  });
  sources[0].emit("error", {
    data: JSON.stringify({ schema: "ft.stream.v1", stream: "events", kind: "error", data: { code: "event_replay_storage_error" } }),
    lastEventId: cursor("99"),
  });
  replyPair(f, 0, [], [{ id: 1, label: "old" }]);
  await pending;
  assert.deepEqual(f.viewer.events.map((row) => row.id), [2, 1]);
  assert.match(f.viewer.lastError, /event_replay_storage_error/);
  assert.equal(f.viewer.state, 0);
  assert.equal(callbacks.size, 1);
  const [timer, retry] = callbacks.entries().next().value;
  callbacks.delete(timer);
  retry();
  assert.equal(sources[1].url.searchParams.get("cursor"), cursor("2"));
  stream.stop();
  f.snapshots.stop();
});


test("notification delivery follows admitted exact durable identities only", () => {
  const f = fixture({ reject: (payload) => payload.includes("reject-me") });
  const source = startReady(f, "9007199254740993");
  assert.deepEqual(f.checkpoints, [{ epoch: EPOCH, id: "9007199254740993" }]);
  source.emit("event", { data: durablePayload("9007199254740994", "private-terminal-text")
    .replace('"pane_id":7', '"pane_id":18446744073709551615,"pane_uuid":"pane-original"'),
    lastEventId: cursor("9007199254740994") });
  assert.deepEqual(f.detections, [{ epoch: EPOCH, id: "9007199254740994",
    paneId: "18446744073709551615", paneUuid: "pane-original", severity: "info", eventType: null }]);
  assert.doesNotMatch(JSON.stringify(f.detections), /private-terminal-text|rule_id|matched_text|extracted/);
  event(source, "9007199254740994", "duplicate");
  source.emit("event", { data: livePayload(), lastEventId: cursor("9007199254740994") });
  event(source, "9007199254740995", "reject-me");
  assert.equal(f.detections.length, 1);
  f.runTimer();
  ready(f.sources.at(-1), "9007199254740994");
  event(f.sources.at(-1), "9007199254740995", "accepted retry");
  assert.equal(f.detections.length, 2);
  checkpoint(f.sources.at(-1), "9007199254740998");
  assert.equal(f.detections.length, 2, "page checkpoints do not display notifications");
  discontinuity(f.sources.at(-1), "9007199254740998");
  assert.equal(f.halts.length, 1);
});

function notificationFixture({ permission = "granted", scope = "https://example.test/ft/|session-a",
  storage = null, requestPermission, constructError = false } = {}) {
  const shown = [], inspected = [], states = [], timers = new Map();
  let time = 0, nextTimer = 0, prompts = 0;
  class Notification {
    static permission = permission;
    static async requestPermission() {
      prompts += 1;
      if (requestPermission) return requestPermission();
      Notification.permission = "granted";
      return "granted";
    }
    constructor(title, options) {
      if (constructError) throw new Error("private platform diagnostic");
      this.title = title; this.options = options; this.closed = false;
      shown.push(this);
    }
    close() { this.closed = true; this.onclose?.(); }
  }
  const owner = createDetectionNotifications({
    NotificationImpl: Notification, storage, scope, now: () => time,
    setTimer(fn) { const id = ++nextTimer; timers.set(id, fn); return id; },
    clearTimer(id) { timers.delete(id); },
    onChange: (state) => states.push(state),
    onInspect: (target) => inspected.push(target),
  });
  return {
    owner, shown, inspected, states, timers, Notification, prompts: () => prompts,
    tick(ms = 5000) {
      time += ms;
      for (const [id, fn] of [...timers]) { timers.delete(id); fn(); }
    },
  };
}

function detection(id, fields = {}) {
  return { epoch: EPOCH, id, paneId: "18446744073709551615", paneUuid: "pane-original",
    severity: "warning", eventType: "usage", ...fields };
}

test("notifications require explicit permission opt-in and keep system text private", async () => {
  const f = notificationFixture({ permission: "default" });
  f.owner.detection(detection("1"));
  assert.equal(f.prompts(), 0);
  assert.equal(f.shown.length, 0);
  await f.owner.enable();
  assert.equal(f.prompts(), 1);
  assert.equal(f.owner.isEnabled(), true);
  f.owner.detection(detection("2", { severity: "info" }));
  assert.equal(f.shown.length, 0);
  f.owner.detection(detection("3", { matched_text: "secret terminal text", title: "private pane",
    extracted: { token: "secret-token" } }));
  assert.equal(f.shown.length, 1);
  assert.equal(f.shown[0].title, "FrankenTerm needs attention");
  assert.match(f.shown[0].options.body, /new warning, error, or input request/);
  assert.doesNotMatch(JSON.stringify(f.shown[0].options), /secret|private pane|18446744073709551615/);
  f.shown[0].onclick(); await Promise.resolve(); await Promise.resolve();
  assert.deepEqual(f.inspected, [{ epoch: EPOCH, id: "3", paneId: "18446744073709551615", paneUuid: "pane-original" }]);
  assert.equal(f.shown[0].closed, true);
  f.owner.dispose();
});

test("notification bursts coalesce to one latest target and one bounded timer", async () => {
  const f = notificationFixture(); await f.owner.enable();
  f.owner.detection(detection("1"));
  for (let id = 2; id <= 10_000; id++) f.owner.detection(detection(String(id)));
  assert.equal(f.shown.length, 1);
  assert.equal(f.timers.size, 1);
  f.tick();
  assert.equal(f.shown.length, 2);
  assert.equal(f.shown[0].closed, true);
  assert.equal(f.timers.size, 1);
  f.shown[1].onclick(); await Promise.resolve(); await Promise.resolve();
  assert.equal(f.inspected[0].id, "10000");
  f.owner.dispose();
});

test("notification deduplication survives reload and is scoped to auth, workspace and event epoch", async () => {
  const values = new Map();
  const storage = { getItem: (key) => values.get(key), setItem: (key, value) => values.set(key, value) };
  const f = notificationFixture({ storage }); await f.owner.enable();
  f.owner.checkpoint({ epoch: EPOCH, id: "9007199254740993" });
  f.owner.detection(detection("9007199254740993"));
  f.owner.detection(detection("9007199254740994"));
  f.owner.detection(detection("9007199254740994"));
  assert.equal(f.shown.length, 1);
  f.owner.dispose();
  const reloaded = notificationFixture({ storage }); await reloaded.owner.enable();
  reloaded.owner.detection(detection("9007199254740994"));
  assert.equal(reloaded.shown.length, 0);
  reloaded.owner.detection(detection("9007199254740995"));
  assert.equal(reloaded.shown.length, 1);
  reloaded.owner.dispose();
  for (const scope of ["https://example.test/other/|session-a", "https://example.test/ft/|session-b"]) {
    const next = notificationFixture({ storage, scope }); await next.owner.enable();
    next.owner.detection(detection("9007199254740994"));
    assert.equal(next.shown.length, 1);
    next.owner.dispose();
  }
  const changedHistory = notificationFixture({ storage }); await changedHistory.owner.enable();
  changedHistory.owner.detection(detection("1", { epoch: OTHER_EPOCH }));
  assert.equal(changedHistory.shown.length, 1);
  changedHistory.owner.dispose();
  const saved = [...values.values()][0];
  assert.doesNotMatch(saved, /pane-original|severity|matched_text|secret/);
  assert.equal(values.size, 1);
});

test("notification cursor storage stays bounded and tolerates unavailable or malformed storage", async () => {
  const values = new Map();
  const storage = { getItem: (key) => values.get(key), setItem: (key, value) => values.set(key, value) };
  for (let index = 0; index < 12; index++) {
    const f = notificationFixture({ storage, scope: "workspace-" + index });
    await f.owner.enable(); f.owner.detection(detection("1")); f.owner.dispose();
  }
  assert.equal(JSON.parse([...values.values()][0]).length, 8);
  for (const broken of [
    { getItem() { throw new Error("storage blocked"); }, setItem() { throw new Error("storage blocked"); } },
    { getItem: () => "[" + " ".repeat(25_000), setItem() {} },
    { getItem: () => JSON.stringify([{ scope: "invalid", epoch: EPOCH, id: "-1" }]), setItem() {} },
  ]) {
    const f = notificationFixture({ storage: broken }); await f.owner.enable();
    f.owner.detection(detection("1")); f.owner.detection(detection("1"));
    assert.equal(f.shown.length, 1, "memory deduplication remains available");
    f.owner.dispose();
  }
});

test("permission revocation, disable and disposal close alerts and fence queued clicks", async () => {
  for (const retire of ["permission", "disable", "dispose"]) {
    const f = notificationFixture(); await f.owner.enable();
    f.owner.detection(detection("1"));
    const click = f.shown[0].onclick;
    const tick = [...f.timers.values()][0];
    f.owner.detection(detection("2"));
    if (retire === "permission") { f.Notification.permission = "denied"; f.tick(); }
    else f.owner[retire]();
    click(); tick(); await Promise.resolve(); await Promise.resolve();
    assert.equal(f.owner.isEnabled(), false, retire);
    assert.equal(f.shown[0].closed, true, retire);
    assert.equal(f.shown.length, 1, retire);
    assert.equal(f.inspected.length, 0, retire);
    assert.equal(f.timers.size, 0, retire);
  }
});

test("late permission replies cannot enable a retired notification owner", async () => {
  let resolvePermission;
  const f = notificationFixture({ permission: "default",
    requestPermission: () => new Promise((resolve) => { resolvePermission = resolve; }) });
  const enabling = f.owner.enable();
  assert.equal(f.owner.isRequesting(), true);
  f.owner.disable();
  f.Notification.permission = "granted"; resolvePermission("granted"); await enabling;
  assert.equal(f.owner.isEnabled(), false);
  assert.equal(f.timers.size, 0);
  f.owner.detection(detection("1"));
  assert.equal(f.shown.length, 0);
});

test("denied and unsupported notification APIs provide usable fallback guidance", async () => {
  const denied = notificationFixture({ permission: "denied" }); await denied.owner.enable();
  assert.equal(denied.owner.isEnabled(), false);
  assert.equal(denied.prompts(), 0);
  assert.match(denied.states.at(-1).message, /browser site settings/);
  const states = [];
  const unsupported = createDetectionNotifications({ NotificationImpl: null, onChange: (state) => states.push(state) });
  await unsupported.enable();
  assert.equal(states.at(-1).supported, false);
  assert.match(states.at(-1).message, /Detections view|localhost|HTTPS/);
  const failed = notificationFixture({ constructError: true }); await failed.owner.enable();
  failed.owner.detection(detection("1"));
  assert.equal(failed.owner.isEnabled(), false);
  assert.equal(failed.timers.size, 0);
  assert.match(failed.states.at(-1).message, /installed app/);
  assert.doesNotMatch(failed.states.at(-1).message, /private platform/);
});

test("input-required detections alert without a warning severity and ordinary activity stays quiet", async () => {
  const f = notificationFixture(); await f.owner.enable();
  for (const [index, eventType] of ["command.completed", "auth.success", "auth.granted",
    "approval.granted", "permission.granted", "prompt.complete"].entries()) {
    f.owner.detection(detection(String(index + 1), { severity: "info", eventType }));
  }
  assert.equal(f.shown.length, 0);
  f.owner.detection(detection("7", { severity: "info", eventType: "auth.device_code" }));
  assert.equal(f.shown.length, 1);
  f.tick();
  f.owner.detection(detection("8", { severity: "info", eventType: "session.approval_needed" }));
  assert.equal(f.shown.length, 2);
  f.owner.dispose();
});

test("notification inspection requires exact retained pane identity, not a rounded or reused ID", () => {
  const uuid = "a".repeat(32);
  const target = detection("1", { paneUuid: uuid });
  const body = `{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"${uuid}"}]}}`;
  assert.equal(notificationPaneExists(target, body), true);
  for (const invalid of [
    body.replace("18446744073709551615", "18446744073709551614"),
    body.replace(uuid, "b".repeat(32)),
    body.replace("18446744073709551615", '"18446744073709551615"'),
    '{"ok":true,"data":{"panes":[]}}',
    `{"ok":true,"data":{"panes":[{"pane_id":18446744073709551615,"pane_uuid":"${uuid}"},{"pane_id":18446744073709551615,"pane_uuid":"${"b".repeat(32)}"}]}}`,
    '{"ok":false,"data":{"panes":[]}}', "not JSON",
  ]) assert.equal(notificationPaneExists(target, invalid), false);
  assert.equal(notificationPaneExists({ ...target, paneUuid: null }, body), false);
});

test("remote detection inspection resolves capture provenance rather than registration identity", () => {
  const uuid = "a".repeat(32), remoteUuid = "b".repeat(32), paneId = "4611686018427387911";
  const target = detection("1", { paneId, paneUuid: uuid });
  const registration = `distributed:build:7:${remoteUuid}`;
  const inventory = (fields) => `{"ok":true,"data":{"panes":[{"pane_id":${paneId},${fields}}]}}`;
  const body = inventory(`"pane_uuid":"${registration}","capture_uuid":"${uuid}"`);
  assert.equal(notificationPaneExists(target, body), true);
  assert.equal(notificationPaneExists({ ...target, paneUuid: remoteUuid }, body), false);
  assert.equal(notificationPaneExists({ ...target, paneUuid: registration }, body), false);
  for (const capture of [null, "", "invalid", uuid.toUpperCase(), uuid + "\n", uuid + "\r", uuid + "\t", 123, "c".repeat(32)]) {
    assert.equal(notificationPaneExists(target,
      inventory(`"pane_uuid":"${registration}","capture_uuid":${JSON.stringify(capture)}`)), false);
  }
  assert.equal(notificationPaneExists({ ...target, paneUuid: uuid + "\n" },
    inventory(`"pane_uuid":"${registration}","capture_uuid":${JSON.stringify(uuid + "\n")}`)), false,
    "even a matching malformed identity must not be admitted");
  assert.equal(notificationPaneExists(target,
    inventory(`"pane_uuid":"${uuid}","capture_uuid":null`)), true,
    "local pane identity remains the fallback when no separate capture binding is supplied");
  assert.equal(notificationPaneExists(target, inventory(`"pane_uuid":"${registration}"`)), false,
    "a metadata-only remote registration cannot prove a capture lifetime");
  assert.equal(notificationPaneExists(target,
    inventory(`"pane_uuid":"${uuid}","capture_uuid":"${"c".repeat(32)}"`)), false,
    "an explicit capture binding takes precedence over a matching legacy pane identity");
  assert.equal(notificationPaneExists(target,
    inventory(`"pane_uuid":"${uuid}","capture_uuid":"invalid"`)), false,
    "an invalid explicit binding cannot fall back to another identity");
});

test("partial inventories verify present notification targets only when counts are consistent", () => {
  const uuid = "a".repeat(32);
  const target = detection("1", { paneUuid: uuid });
  const body = `{"ok":true,"data":{"total":5000,"returned":1,"omitted":4999,"truncated":true,"panes":[{"pane_id":18446744073709551615,"pane_uuid":"${uuid}"}]}}`;
  assert.equal(notificationPaneExists(target, body), true);
  for (const invalid of [
    body.replace('"total":5000', '"total":0'),
    body.replace('"returned":1', '"returned":2'),
    body.replace('"omitted":4999', '"omitted":4998'),
    body.replace('"truncated":true', '"truncated":false'),
    body.replace('"total":5000', '"total":5000.0'),
  ]) assert.equal(notificationPaneExists(target, invalid), false);
});
