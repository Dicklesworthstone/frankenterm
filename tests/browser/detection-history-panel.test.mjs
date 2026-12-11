import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { mountDetectionHistory } from "../../crates/frankenterm-browser-ui/web/detection-history-panel.mjs";

const EPOCH = "a".repeat(32);
const UUID = "b".repeat(32);
const FILTERS = ["pane", "rule", "type", "triage", "label", "since", "until", "unhandled", "limit"];
const IDS = ["detection-history", "detection-history-open", "detection-history-form",
  ...FILTERS.map(field => `detection-history-${field}`), "detection-history-status",
  "detection-history-results", "detection-history-cancel", "detection-history-close"];
const flush = async () => { for (let n = 0; n < 40; n++) await Promise.resolve(); };

class Node {
  constructor(tag = "div") {
    this.tag = tag; this.listeners = new Map(); this.children = []; this.attrs = {};
    this.value = ""; this.textContent = ""; this.open = false; this.hidden = false;
    this.disabled = false; this.checked = false;
  }
  set innerHTML(_) { throw new Error("stored detections must remain inert text"); }
  addEventListener(type, fn) {
    if (!this.listeners.has(type)) this.listeners.set(type, []);
    this.listeners.get(type).push(fn);
  }
  removeEventListener(type, fn) {
    this.listeners.set(type, (this.listeners.get(type) ?? []).filter(listener => listener !== fn));
  }
  emit(type, values = {}) {
    const event = { target: this, type, prevented: false, preventDefault() { this.prevented = true; }, ...values };
    for (const listener of [...(this.listeners.get(type) ?? [])]) listener(event);
    return event;
  }
  append(...children) { this.children.push(...children); }
  replaceChildren(...children) { this.children = children; }
  setAttribute(key, value) { this.attrs[key] = String(value); }
  removeAttribute(key) { delete this.attrs[key]; }
  focus() { this.focused = true; }
  showModal() { this.open = true; }
  close() { this.open = false; if (!this.deferClose) this.emit("close"); }
  requestSubmit() { return this.emit("submit"); }
}

const descendants = node => [node, ...node.children.flatMap(descendants)];
const textOf = node => descendants(node).map(child => child.textContent).join(" ");
const inspectButton = row => descendants(row).find(node => node.tag === "button" && node.textContent === "Open triggering output");

function event(overrides = {}) {
  return { id: "9007199254740993", paneId: "9007199254740995", epoch: EPOCH, paneUuid: UUID,
    ruleId: "agent.waiting", eventType: "input.required", severity: "warning", confidence: 0.875,
    detectedAt: "1700000000000", matchedText: "<script>stored diagnostic</script>",
    annotations: { triage_state: "needs_review", note: "<b>operator note</b>", labels: ["urgent", "review & retry"] },
    ...overrides };
}

function eventWire(row) {
  const scope = row.scoped ? `pane:${row.paneId}` : "all";
  const identity = row.omitIdentity ? "" : `,"event_cursor":${JSON.stringify(`event-v1:${row.epoch}:${scope}:${row.id}`)},"pane_uuid":${JSON.stringify(row.paneUuid)}`;
  const annotations = row.annotations === undefined ? "" : `,"annotations":${JSON.stringify(row.annotations)}`;
  return `{"id":${row.id},"pane_id":${row.paneId}${identity},"rule_id":${JSON.stringify(row.ruleId)},` +
    `"event_type":${JSON.stringify(row.eventType)},"severity":${JSON.stringify(row.severity)},` +
    `"confidence":${row.confidence},"detected_at":${row.detectedAt},"matched_text":${JSON.stringify(row.matchedText)}${annotations}}`;
}

const eventsBody = (rows = [event()]) => `{"ok":true,"data":{"observed_at":1800000000100,"total":${rows.length},"events":[${rows.map(eventWire).join(",")}]}}`;
const captureBody = (row = event(), overrides = {}) => JSON.stringify({ ok: true, data: {
  event_id: row.id, event_epoch: row.epoch, pane_id: row.paneId, pane_uuid: row.paneUuid,
  segment_id: "9007199254740997", captured_at: "9007199254740993", content_len: "1024",
  capture_cursor: `delta-v2:${EPOCH}:pane:${row.paneId}:9007199254740996`, ...overrides,
} });

function fixture(options = {}) {
  const nodes = options.nodes ?? new Map(IDS.map(id => [id, new Node(id === "detection-history" ? "dialog" : "div")]));
  const get = id => nodes.get(id);
  const doc = { getElementById: get, createElement: tag => new Node(tag) };
  const requests = [], captures = [], timers = new Map();
  let nextTimer = 0;
  const readBody = (path, signal) => {
    let resolve, reject;
    const promise = new Promise((yes, no) => { resolve = yes; reject = no; });
    requests.push({ path, signal, resolve, reject });
    return promise;
  };
  const panel = mountDetectionHistory({ document: doc, readBody,
    inspectCapture: hit => { captures.push(hit); return options.refuseCapture ? false : undefined; },
    setTimer: (fn, delay) => { const id = ++nextTimer; timers.set(id, { fn, delay }); return id; },
    clearTimer: id => timers.delete(id), now: () => 1000,
  });
  get("detection-history-limit").value = "100";
  panel.open();
  const submit = async () => { assert.equal(get("detection-history-form").requestSubmit().prevented, true); await flush(); };
  const rows = () => get("detection-history-results").children;
  return { panel, doc, nodes, get, requests, captures, timers, submit, rows };
}

function assertCleared(f) {
  assert.equal(f.rows().length, 0);
  for (const name of FILTERS.filter(name => name !== "limit" && name !== "unhandled")) {
    assert.equal(f.get(`detection-history-${name}`).value, "", name);
  }
  assert.equal(f.get("detection-history-unhandled").checked, false);
  assert.equal(f.get("detection-history-limit").value, "100");
  assert.equal(f.get("detection-history").open, false);
}

test("detection history opens without a request and submits every explicit filter exactly", async () => {
  const f = fixture();
  assert.equal(f.get("detection-history").open, true);
  assert.equal(f.requests.length, 0);
  const values = { pane: "9007199254740995", rule: "agent.waiting", type: "input.required",
    triage: "needs_review", label: "urgent & review", since: "2024-02-29T12:34:56.007",
    until: "2024-03-01T13:14", limit: "25" };
  for (const [field, value] of Object.entries(values)) f.get(`detection-history-${field}`).value = value;
  f.get("detection-history-unhandled").checked = true;
  await f.submit();
  assert.equal(f.requests.length, 1);
  const url = new URL(f.requests[0].path, "https://example.test/prefix/");
  assert.equal(url.pathname, "/prefix/events");
  assert.deepEqual(Object.fromEntries(url.searchParams), {
    pane_id: values.pane, rule_id: values.rule, event_type: values.type,
    triage_state: values.triage, label: values.label,
    since: String(new Date(values.since).getTime()), until: String(new Date(values.until).getTime()),
    unhandled: "true", limit: "25",
  });
  assert.equal(f.get("detection-history-form").attrs["aria-busy"], "true");
  f.requests[0].resolve(eventsBody([event({ scoped: true, detectedAt: String(new Date(values.since).getTime() + 1),
    annotations: { triage_state: values.triage, note: "<b>operator note</b>", labels: [values.label, "review & retry"] } })]));
  await flush();
  assert.equal(f.rows().length, 1);
  const text = textOf(f.rows()[0]);
  for (const value of [values.pane, "9007199254740993", values.rule, values.type,
    "<script>stored diagnostic</script>", "<b>operator note</b>", "review & retry"]) assert.ok(text.includes(value), value);
  assert.equal(f.get("detection-history-form").attrs["aria-busy"], "false");
  assert.equal(f.timers.size, 0);
  f.panel.dispose();
});

test("inspection binds the returned event and preserves results only for an explicit return", async () => {
  const f = fixture();
  f.get("detection-history-rule").value = "agent.waiting";
  await f.submit(); f.requests[0].resolve(eventsBody()); await flush();
  inspectButton(f.rows()[0]).emit("click"); await flush();
  const request = f.requests[1], url = new URL(request.path, "https://example.test/");
  assert.equal(url.pathname, "/events/capture");
  assert.deepEqual(Object.fromEntries(url.searchParams), {
    cursor: `event-v1:${EPOCH}:all:9007199254740993`, pane_id: "9007199254740995", pane_uuid: UUID,
  });
  request.resolve(captureBody()); await flush();
  assert.deepEqual(f.captures, [{ paneId: "9007199254740995", paneUuid: UUID,
    segmentId: "9007199254740997", capturedAt: "9007199254740993", contentLength: "1024",
    captureCursor: `delta-v2:${EPOCH}:pane:9007199254740995:9007199254740996` }]);
  assert.equal(f.get("detection-history").open, false);
  assert.match(f.get("detection-history-open").textContent, /Return to detection results/);
  f.panel.open();
  assert.equal(f.rows().length, 1);
  assert.equal(f.get("detection-history-rule").value, "agent.waiting");
  assert.equal(f.requests.length, 2, "returning to retained results must not requery or reopen output");
  f.get("detection-history-close").emit("click");
  assertCleared(f);
  f.panel.open();
  assert.equal(f.rows().length, 0);
  assert.equal(f.requests.length, 2);
  f.panel.dispose();
});

test("legacy rows stay readable but cannot inspect an unproven capture identity", async () => {
  const f = fixture(); await f.submit();
  f.requests[0].resolve(eventsBody([event({ omitIdentity: true, annotations: undefined })])); await flush();
  assert.equal(f.rows().length, 1);
  assert.ok(textOf(f.rows()[0]).includes("<script>stored diagnostic</script>"));
  const button = inspectButton(f.rows()[0]);
  assert.equal(button.disabled, true);
  button.emit("click"); await flush();
  assert.equal(f.requests.length, 1);
  assert.deepEqual(f.captures, []);
  assert.match(textOf(f.rows()[0]), /annotation|triage/i);
  f.panel.dispose();
});

test("a queued native close event cannot clear a reopened inspection error or retained results", async () => {
  const f = fixture({ refuseCapture: true });
  f.get("detection-history-rule").value = "agent.waiting";
  await f.submit(); f.requests[0].resolve(eventsBody()); await flush();
  const dialog = f.get("detection-history");
  dialog.deferClose = true;
  inspectButton(f.rows()[0]).emit("click"); await flush();
  f.requests[1].resolve(captureBody()); await flush();
  assert.equal(dialog.open, true, "a refused capture restores its query dialog");
  assert.equal(f.rows().length, 1);
  const status = f.get("detection-history-status").textContent;
  assert.match(status, /could not be opened/);
  dialog.emit("close");
  assert.equal(dialog.open, true);
  assert.equal(f.rows().length, 1, "the queued event belonged to the previous modal close");
  assert.equal(f.get("detection-history-status").textContent, status);
  assert.equal(f.get("detection-history-rule").value, "agent.waiting");
  assert.equal(f.requests.length, 2);
  f.panel.dispose();
});

test("invalid calendar dates, local clock gaps and reversed ranges never issue a query", async () => {
  const originalTZ = process.env.TZ;
  process.env.TZ = "America/New_York";
  try {
    for (const values of [
      { since: "2025-02-29T12:00" }, { since: "2024-02-30T12:00" },
      { since: "2024-03-10T02:30" }, { since: "2024-01-01T25:00" },
      { since: "2024-01-01T12:00Z" }, { since: "2024-01-02T12:00", until: "2024-01-01T12:00" },
    ]) {
      const f = fixture();
      for (const [field, value] of Object.entries(values)) f.get(`detection-history-${field}`).value = value;
      await f.submit();
      assert.equal(f.requests.length, 0, JSON.stringify(values));
      assert.ok(f.get("detection-history-status").textContent.length > 0);
      assert.equal(f.rows().length, 0);
      f.panel.dispose();
    }
  } finally {
    if (originalTZ === undefined) delete process.env.TZ;
    else process.env.TZ = originalTZ;
  }
});

test("editing any filter retires pending work and stale row actions without automatically querying", async () => {
  for (const field of FILTERS) {
    const f = fixture(); await f.submit();
    f.requests[0].resolve(eventsBody()); await flush();
    const button = inspectButton(f.rows()[0]);
    const callback = button.listeners.get("click")[0];
    button.emit("click"); await flush();
    const lookup = f.requests[1];
    const input = f.get(`detection-history-${field}`);
    if (field === "unhandled") input.checked = true;
    else input.value = field === "limit" ? "25" : "changed";
    input.emit(field === "unhandled" || field === "limit" ? "change" : "input");
    assert.equal(lookup.signal.aborted, true, field);
    assert.equal(f.rows().length, 0, field);
    assert.equal(button.listeners.get("click").length, 0, "retired rows release their listeners");
    callback({ preventDefault() {} });
    lookup.resolve(captureBody()); await flush();
    assert.equal(f.requests.length, 2, field);
    assert.deepEqual(f.captures, [], field);
    f.panel.dispose();
  }
});

test("replacement submission and changed inputs fence a late query response", async () => {
  for (const action of ["submit", "input"]) {
    const f = fixture(); await f.submit();
    const old = f.requests[0];
    f.get("detection-history-rule").value = "current-rule";
    if (action === "submit") await f.submit();
    else f.get("detection-history-rule").emit("input");
    assert.equal(old.signal.aborted, true);
    old.resolve(eventsBody()); await flush();
    assert.equal(f.rows().length, 0);
    if (action === "submit") {
      f.requests[1].resolve(eventsBody([event({ id: "9007199254740999", ruleId: "current-rule" })])); await flush();
      assert.equal(f.rows().length, 1);
      assert.ok(textOf(f.rows()[0]).includes("9007199254740999"));
    }
    f.panel.dispose();
  }
});

test("close, Escape, suspension and disposal clear filters, rows and uncooperative requests", async () => {
  for (const action of ["close", "escape", "suspend", "dispose"]) {
    const f = fixture();
    f.get("detection-history-rule").value = "private-filter";
    f.get("detection-history-label").value = "private-label";
    f.get("detection-history-unhandled").checked = true;
    f.get("detection-history-limit").value = "25";
    await f.submit();
    const pending = f.requests[0];
    if (action === "escape") assert.equal(f.get("detection-history").emit("cancel").prevented, true);
    else f.panel[action]();
    assert.equal(pending.signal.aborted, true, action);
    assertCleared(f);
    assert.equal(f.timers.size, 0, action);
    pending.resolve(eventsBody()); await flush();
    assert.equal(f.rows().length, 0, action);
    assert.equal(f.requests.length, 1, action);
    if (action === "suspend") {
      f.panel.open();
      assert.equal(f.get("detection-history").open, false);
      f.panel.restore();
      assert.equal(f.requests.length, 1);
      assert.equal(f.get("detection-history").open, false);
    }
    f.panel.dispose();
  }
});

test("cancel and one total deadline settle requests while preserving editable filters", async () => {
  for (const action of ["cancel", "timeout"]) {
    const f = fixture();
    f.get("detection-history-rule").value = "agent.waiting";
    await f.submit();
    if (action === "cancel") f.get("detection-history-cancel").emit("click");
    else {
      assert.equal(f.timers.size, 1);
      [...f.timers.values()][0].fn();
    }
    await flush();
    assert.equal(f.requests[0].signal.aborted, true);
    assert.equal(f.timers.size, 0);
    assert.equal(f.rows().length, 0);
    assert.equal(f.get("detection-history-rule").value, "agent.waiting");
    assert.equal(f.get("detection-history-form").attrs["aria-busy"], "false");
    f.requests[0].resolve(eventsBody()); await flush();
    assert.equal(f.rows().length, 0);
    f.panel.dispose();
  }
});

test("a changed capture response or private transport failure cannot open output or leak error bodies", async () => {
  for (const action of ["wrong-event", "query-error", "lookup-error"]) {
    const f = fixture(); await f.submit();
    if (action === "query-error") f.requests[0].reject(new Error("private token and terminal content"));
    else {
      f.requests[0].resolve(eventsBody()); await flush();
      inspectButton(f.rows()[0]).emit("click"); await flush();
      if (action === "wrong-event") f.requests[1].resolve(captureBody(event(), { event_id: "9007199254740994" }));
      else f.requests[1].reject(new Error("private token and terminal content"));
    }
    await flush();
    assert.deepEqual(f.captures, []);
    assert.equal(f.get("detection-history").open, true);
    assert.doesNotMatch(textOf(f.get("detection-history-status")), /private|token|terminal content/);
    assert.ok(f.get("detection-history-status").textContent.length > 0);
    assert.equal(f.timers.size, 0);
    f.panel.dispose();
  }
});

test("retired form, row and dialog callbacks cannot change a remounted owner", async () => {
  const old = fixture(); await old.submit(); old.requests[0].resolve(eventsBody()); await flush();
  const button = inspectButton(old.rows()[0]);
  const oldRow = button.listeners.get("click")[0];
  button.emit("click"); await flush();
  const callbacks = [...old.nodes.values()].flatMap(node => [...node.listeners.values()].flat());
  old.panel.dispose();
  assert.equal(old.requests[1].signal.aborted, true);
  assert.ok([...old.nodes.values()].every(node => [...node.listeners.values()].every(list => list.length === 0)));
  const current = fixture({ nodes: old.nodes });
  current.get("detection-history-rule").value = "current-filter";
  await current.submit();
  current.requests[0].resolve(eventsBody([event({ id: "9007199254740999", ruleId: "current-filter" })])); await flush();
  assert.equal(current.rows().length, 1);
  const rows = current.rows(), status = current.get("detection-history-status").textContent;
  for (const callback of [...callbacks, oldRow]) callback({ preventDefault() {} });
  old.requests[1].resolve(captureBody()); await flush();
  old.panel.open(); old.panel.close(); old.panel.suspend(); old.panel.restore(); old.panel.dispose();
  assert.equal(current.rows(), rows);
  assert.equal(current.get("detection-history-status").textContent, status);
  assert.equal(current.get("detection-history-rule").value, "current-filter");
  assert.equal(current.requests.length, 1);
  assert.deepEqual(old.captures, []);
  current.panel.dispose();
});

test("the shipped page and package include detection history controls and both modules", () => {
  const root = new URL("../../crates/frankenterm-browser-ui/web/", import.meta.url);
  const html = readFileSync(new URL("index.html", root), "utf8");
  for (const id of IDS) assert.ok(new RegExp(`id=["']${id}["']`).test(html), `page must include ${id}`);
  const build = readFileSync(new URL("../../scripts/build-browser-ui.sh", import.meta.url), "utf8");
  for (const name of ["detection-history.mjs", "detection-history-panel.mjs"]) {
    assert.ok(build.includes(`$crate_dir/web/${name}`), `${name} must be included in packaged assets`);
  }
});
