// Bounded, read-only detection history. A row can be displayed without retained
// provenance; opening its triggering output requires the exact durable identity.
import { decodeFrame, paneLinkTarget } from "./pane-output.mjs";

const I64_MAX = 9_223_372_036_854_775_807n;
const I64_MIN = -9_223_372_036_854_775_808n;
const BODY_BYTES = 8 * 1024 * 1024;
const DETAIL_CHARS = 16 * 1024;
const DEFAULT_LIMIT = 100;
const encoder = new TextEncoder();
const frozen = Object.freeze;
const record = value => value !== null && typeof value === "object" && !Array.isArray(value);
const uuid = value => typeof value === "string" && value.length === 32 && /^[0-9a-f]{32}$/.test(value);

function integer(value, minimum = 0n, maximum = I64_MAX) {
  if (typeof value !== "string" || !/^(0|-?[1-9][0-9]{0,18})$/.test(value)) return null;
  const number = BigInt(value);
  return number >= minimum && number <= maximum && number.toString() === value ? value : null;
}

function wireInteger(value, exact, minimum = 0n) {
  return typeof value === "number" && Number.isFinite(value) ? integer(exact, minimum) : null;
}

class FilterError extends Error {}

function criteriaFor(input) {
  const allowed = ["paneId", "ruleId", "eventType", "triageState", "label", "since", "until", "unhandled", "limit"];
  if (!record(input) || Object.keys(input).some(key => !allowed.includes(key))) {
    throw new FilterError("Choose valid detection-history filters.");
  }
  const result = {};
  for (const key of ["ruleId", "eventType", "triageState", "label"]) {
    const value = input[key] === undefined ? "" : input[key];
    if (typeof value !== "string" || value.length > 256 || value.includes("\0")
        || encoder.encode(value).byteLength > 1024) {
      throw new FilterError("Text filters must contain at most 256 characters and no null characters.");
    }
    result[key] = value;
  }
  for (const key of ["paneId", "since", "until"]) {
    const value = input[key] === undefined ? "" : input[key];
    if (value !== "" && integer(value, key === "paneId" ? 0n : I64_MIN) === null) {
      throw new FilterError("Pane IDs and time bounds must be exact decimal integers within the database range.");
    }
    result[key] = value;
  }
  if (result.since !== "" && result.until !== "" && BigInt(result.since) > BigInt(result.until)) {
    throw new FilterError("The earliest detection time must not be later than the latest time.");
  }
  const limit = input.limit === undefined ? DEFAULT_LIMIT : input.limit;
  if (!Number.isSafeInteger(limit) || limit < 1 || limit > 200) {
    throw new FilterError("Choose a detection limit from 1 to 200.");
  }
  if (input.unhandled !== undefined && typeof input.unhandled !== "boolean") {
    throw new FilterError("The unhandled filter must be a boolean.");
  }
  return frozen({ ...result, limit, unhandled: input.unhandled ?? false });
}

function searchPath(criteria) {
  const params = new URLSearchParams({ limit: String(criteria.limit) });
  for (const [key, wire] of [["paneId", "pane_id"], ["ruleId", "rule_id"], ["eventType", "event_type"],
    ["triageState", "triage_state"], ["label", "label"], ["since", "since"], ["until", "until"]]) {
    if (criteria[key] !== "") params.set(wire, criteria[key]);
  }
  if (criteria.unhandled) params.set("unhandled", "true");
  return `events?${params}`;
}

function bodyWithin(body, maximum) {
  if (typeof body !== "string" || body.length > maximum || encoder.encode(body).byteLength > maximum) {
    throw new Error("detection response exceeds byte limit");
  }
}

function textField(value, maximum) {
  if (typeof value !== "string" || value.length > maximum) throw new Error("invalid detection text");
  return value;
}

function clipped(value, maximum) {
  if (value.length <= maximum) return value;
  let end = maximum;
  if (/[\uD800-\uDBFF]/.test(value[end - 1]) && /[\uDC00-\uDFFF]/.test(value[end])) end -= 1;
  return value.slice(0, end);
}

function eventEpoch(cursor, id, paneId, scope) {
  if (cursor === undefined || cursor === null) return null;
  const match = typeof cursor === "string" && cursor.length <= 128
    ? /^event-v1:([0-9a-f]{32}):(?:(all)|pane:(0|[1-9][0-9]{0,18})):(0|[1-9][0-9]{0,18})$/.exec(cursor) : null;
  if (!match || match[0] !== cursor || integer(match[4], 1n) !== id
      || (scope === "" ? match[2] !== "all" : match[3] !== scope)
      || (match[3] !== undefined && match[3] !== paneId)) {
    throw new Error("invalid detection cursor identity");
  }
  return match[1];
}

function decodeHistory(body, criteria) {
  bodyWithin(body, BODY_BYTES);
  const { frame, exact } = decodeFrame(body);
  const data = frame?.data, ids = exact?.data;
  if (frame?.ok !== true || !record(data) || !record(ids) || !Array.isArray(data.events)
      || !Array.isArray(ids.events) || data.events.length > criteria.limit
      || !Number.isSafeInteger(data.total) || data.total !== data.events.length
      || wireInteger(data.observed_at, ids.observed_at) === null) {
    throw new Error("invalid detection response");
  }
  const rows = [], seen = new Set();
  let epoch = null, previous = null;
  for (let index = 0; index < data.events.length; index += 1) {
    const item = data.events[index], precise = ids.events[index];
    if (!record(item) || !record(precise)) throw new Error("invalid detection row");
    const id = wireInteger(item.id, precise.id, I64_MIN);
    const paneId = wireInteger(item.pane_id, precise.pane_id);
    const detectedAt = wireInteger(item.detected_at, precise.detected_at, I64_MIN);
    if (id === null || paneId === null || detectedAt === null || seen.has(id)
        || typeof item.confidence !== "number" || !Number.isFinite(item.confidence)
        || (criteria.paneId !== "" && paneId !== criteria.paneId)
        || (criteria.since !== "" && BigInt(detectedAt) < BigInt(criteria.since))
        || (criteria.until !== "" && BigInt(detectedAt) > BigInt(criteria.until))) {
      throw new Error("invalid detection identity or filter result");
    }
    if (previous && (BigInt(detectedAt) > BigInt(previous.detectedAt)
        || (detectedAt === previous.detectedAt && BigInt(id) >= BigInt(previous.id)))) {
      throw new Error("invalid detection ordering");
    }
    const rowEpoch = eventEpoch(item.event_cursor, id, paneId, criteria.paneId);
    if (rowEpoch !== null && epoch !== null && rowEpoch !== epoch) throw new Error("mixed detection epochs");
    if (rowEpoch !== null) epoch = rowEpoch;
    const paneUuid = item.pane_uuid ?? null;
    if (paneUuid !== null && !uuid(paneUuid)) throw new Error("invalid detection capture provenance");
    const ruleId = textField(item.rule_id, 1024), eventType = textField(item.event_type, 1024);
    if ((criteria.ruleId !== "" && criteria.ruleId !== ruleId)
        || (criteria.eventType !== "" && criteria.eventType !== eventType)) {
      throw new Error("detection filter did not match");
    }
    let detailsTruncated = false;
    function detail(value, maximum) {
      if (value === undefined || value === null) return null;
      if (typeof value !== "string") throw new Error("invalid detection detail");
      const result = clipped(value, maximum);
      detailsTruncated ||= result.length !== value.length;
      return result;
    }
    const matchedText = detail(item.matched_text, DETAIL_CHARS);
    let annotations = null;
    if (item.annotations !== undefined && item.annotations !== null) {
      const source = item.annotations;
      if (!record(source) || !Array.isArray(source.labels)
          || source.labels.some(label => typeof label !== "string")) throw new Error("invalid detection annotations");
      const triageState = detail(source.triage_state, 256), note = detail(source.note, DETAIL_CHARS);
      const labels = source.labels.slice(0, 64).map(label => detail(label, 128));
      detailsTruncated ||= source.labels.length > labels.length;
      annotations = frozen({ triageState, note, labels: frozen(labels) });
    }
    // Annotation values are server-redacted and their batch load can fail
    // independently. Their absence is not evidence that metadata filters failed.
    const row = frozen({ id, paneId, paneUuid, eventCursor: item.event_cursor ?? null, epoch: rowEpoch,
      ruleId, eventType, severity: textField(item.severity, 256), confidence: item.confidence,
      detectedAt, matchedText, annotations, detailsTruncated });
    rows.push(row); seen.add(id); previous = row;
  }
  return { rows: frozen(rows), observedAt: ids.observed_at,
    // The endpoint reports only the returned count and may apply a lower
    // runtime cap. Even an uncapped response cannot certify complete history.
    capped: rows.length >= criteria.limit };
}

function decodeCapture(body, row) {
  bodyWithin(body, 8192);
  const frame = JSON.parse(body), data = frame?.data;
  if (frame?.ok !== true || !record(data) || data.event_epoch !== row.epoch || data.event_id !== row.id
      || data.pane_id !== row.paneId || data.pane_uuid !== row.paneUuid
      || integer(data.segment_id, 1n) === null || integer(data.captured_at) === null
      || integer(data.content_len) === null) throw new Error("invalid detection capture identity");
  const cursor = data.capture_cursor;
  const match = typeof cursor === "string" && cursor.length <= 128
    ? /^delta-v2:([0-9a-f]{32}):pane:(0|[1-9][0-9]{0,18}):(0|[1-9][0-9]{0,18})$/.exec(cursor) : null;
  if (!match || match[0] !== cursor) throw new Error("invalid detection capture cursor");
  // The segment table has its own epoch. It need not equal the event epoch.
  const hit = paneLinkTarget(`#capture/${match[1]}/${row.paneId}/${row.paneUuid}/${data.segment_id}/${data.captured_at}/${data.content_len}`);
  if (hit === null || hit.captureCursor !== cursor) throw new Error("invalid detection capture target");
  return frozen(hit);
}

/** The host supplies its existing authenticated and bounded HTTP text reader. */
export function createDetectionHistory({
  readBody, setTimer = globalThis.setTimeout, clearTimer = globalThis.clearTimeout,
  now = () => globalThis.performance.now(), timeoutMs = 10_000,
} = {}) {
  if ([readBody, setTimer, clearTimer, now].some(value => typeof value !== "function")
      || !Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 60_000) {
    throw new Error("invalid detection-history dependencies or deadline");
  }
  let disposed = false, version = 0, searchFlight = null, inspectionFlight = null;
  const idleInspection = () => frozen({ status: "idle", error: null, index: null });
  const empty = status => frozen({ status, version, rows: frozen([]), error: null,
    observedAt: null, capped: false, limit: DEFAULT_LIMIT, inspection: idleInspection() });
  let state = empty("idle");

  function release(batch) {
    if (!batch) return;
    if (batch.timer !== null) clearTimer(batch.timer);
    batch.timer = null;
    batch.controller.abort();
  }

  function retireInspection() {
    const previous = inspectionFlight;
    inspectionFlight = null;
    release(previous);
  }

  function retire(status) {
    version += 1;
    const previous = searchFlight;
    searchFlight = null;
    retireInspection();
    release(previous);
    state = empty(status);
  }

  const current = batch => !disposed && batch.version === version
    && (batch.lane === "search" ? searchFlight : inspectionFlight) === batch;

  async function readOwned(batch, path, decode) {
    let onAbort;
    try {
      const startedAt = now();
      if (!Number.isFinite(startedAt) || startedAt < 0) throw new Error("invalid detection clock");
      let checkedAt = startedAt;
      function checkpoint() {
        if (!current(batch)) throw new Error("retired detection request");
        const time = now();
        if (!Number.isFinite(time) || time < checkedAt) throw new Error("invalid detection clock");
        checkedAt = time;
        if (time - startedAt >= timeoutMs) {
          batch.timedOut = true;
          batch.controller.abort();
        }
        if (batch.controller.signal.aborted) throw new Error("detection request deadline");
      }
      batch.checkpoint = checkpoint;
      const cancelled = new Promise((_, reject) => {
        onAbort = () => reject(new Error("detection request retired"));
        batch.controller.signal.addEventListener("abort", onAbort, { once: true });
      });
      void cancelled.catch(() => {});
      batch.timer = setTimer(() => {
        if (!current(batch)) return;
        batch.timedOut = true;
        batch.controller.abort();
      }, timeoutMs);
      checkpoint();
      const body = await Promise.race([
        Promise.resolve().then(() => {
          checkpoint();
          return readBody(path, batch.controller.signal);
        }), cancelled,
      ]);
      checkpoint();
      const result = decode(body);
      checkpoint();
      return result;
    } finally {
      if (onAbort) batch.controller.signal.removeEventListener("abort", onAbort);
    }
  }

  function newFlight(lane) {
    return { lane, version, controller: new AbortController(), timer: null, timedOut: false };
  }

  async function search(filters = {}) {
    if (disposed) return false;
    retire("idle");
    let criteria;
    try { criteria = criteriaFor(filters); }
    catch (error) {
      state = frozen({ ...state, status: "error", error: error instanceof FilterError
        ? error.message : "Choose valid detection-history filters." });
      return false;
    }
    const batch = newFlight("search");
    searchFlight = batch;
    state = frozen({ ...state, status: "loading", limit: criteria.limit });
    try {
      const result = await readOwned(batch, searchPath(criteria), body => decodeHistory(body, criteria));
      if (!current(batch)) return false;
      batch.checkpoint();
      state = frozen({ ...state, status: "ready", ...result });
      return true;
    } catch (_) {
      if (!current(batch)) return false;
      state = frozen({ ...state, status: "error", error: batch.timedOut
        ? "Detection history request timed out. Retry when the server is available."
        : "Detection history could not be loaded or validated. Retry when the server is available." });
      return false;
    } finally {
      if (searchFlight === batch) searchFlight = null;
      release(batch);
    }
  }

  async function inspect(index) {
    if (disposed || state.status !== "ready") return null;
    retireInspection();
    const row = Number.isSafeInteger(index) && index >= 0 ? state.rows[index] : undefined;
    if (!row || row.eventCursor === null || row.paneUuid === null) {
      state = frozen({ ...state, inspection: frozen({ status: "error", index: row ? index : null,
        error: "This detection has no retained capture identity to inspect." }) });
      return null;
    }
    const batch = newFlight("inspection");
    inspectionFlight = batch;
    state = frozen({ ...state, inspection: frozen({ status: "loading", error: null, index }) });
    const params = new URLSearchParams({ cursor: row.eventCursor, pane_id: row.paneId, pane_uuid: row.paneUuid });
    try {
      const hit = await readOwned(batch, `events/capture?${params}`, body => decodeCapture(body, row));
      if (!current(batch)) return null;
      batch.checkpoint();
      state = frozen({ ...state, inspection: idleInspection() });
      return hit;
    } catch (_) {
      if (!current(batch)) return null;
      state = frozen({ ...state, inspection: frozen({ status: "error", index, error: batch.timedOut
        ? "Triggering-output lookup timed out. Retry when the server is available."
        : "Triggering output is unavailable or its stored identity could not be verified." }) });
      return null;
    } finally {
      if (inspectionFlight === batch) inspectionFlight = null;
      release(batch);
    }
  }

  return frozen({ search, inspect,
    cancel() { if (!disposed) retire("cancelled"); },
    clear() { if (!disposed) retire("idle"); },
    snapshot() { return state; },
    dispose() { if (!disposed) { retire("idle"); disposed = true; } },
  });
}
