// A finite export of server-redacted captures. This owner never changes the
// inspector's page, text or live replay cursor, and has no terminal transport.
const I64_MAX = 9_223_372_036_854_775_807n;
const U64_MAX = 18_446_744_073_709_551_615n;
const PAGE_SEGMENTS = 32;
const encoder = new TextEncoder();
const byteLength = value => encoder.encode(JSON.stringify(value)).byteLength;
const frozen = Object.freeze;

function decimal(value, maximum) {
  return typeof value === "string" && /^(0|[1-9][0-9]{0,19})$/.test(value)
    && BigInt(value) <= maximum;
}

function exportTarget(target) {
  const capture = target?.capture;
  const uuid = value => typeof value === "string" && /^[0-9a-f]{32}$/.test(value);
  const boolean = value => value === undefined || typeof value === "boolean";
  // The context HTTP route accepts pane IDs and anchor byte counts as signed
  // SQLite integers. Sequence metadata retains its full u64 range.
  if (!capture || !decimal(capture.paneId, I64_MAX)
      || !decimal(capture.segmentId, I64_MAX) || capture.segmentId === "0"
      || !decimal(capture.capturedAt, I64_MAX) || !decimal(capture.contentLength, I64_MAX)
      || !decimal(target.anchorSequence, U64_MAX) || !uuid(target.paneUuid)
      || (capture.paneUuid !== undefined && capture.paneUuid !== target.paneUuid)
      || typeof target.anchorContent !== "string" || target.anchorContent.length > 8 * 1024 * 1024
      || typeof target.anchorTruncated !== "boolean"
      || !boolean(target.hasGaps) || !boolean(target.retainedPrefixMissing)) {
    throw new Error("invalid export target");
  }
  const cursor = capture.captureCursor;
  const match = typeof cursor === "string" && cursor.length <= 128
    ? /^delta-v2:([0-9a-f]{32}):pane:(0|[1-9][0-9]{0,19}):(0|[1-9][0-9]{0,18})$/.exec(cursor) : null;
  if (!match || match[0] !== cursor || match[2] !== capture.paneId
      || BigInt(match[3]) + 1n !== BigInt(capture.segmentId)) {
    throw new Error("invalid export anchor");
  }
  // Copy primitive identity fields now. Mutating the caller's selection after
  // start cannot retarget a pending export or alter its already admitted text.
  return frozen({
    capture: frozen({ paneId: capture.paneId, paneUuid: target.paneUuid,
      segmentId: capture.segmentId, capturedAt: capture.capturedAt,
      contentLength: capture.contentLength, captureCursor: cursor }),
    paneUuid: target.paneUuid, epoch: match[1], anchorSequence: target.anchorSequence,
    anchorContent: target.anchorContent, anchorTruncated: target.anchorTruncated,
    hasGaps: target.hasGaps ?? false, retainedPrefixMissing: target.retainedPrefixMissing ?? false,
  });
}

/**
 * readBody is the existing bounded, authenticated HTTP reader. decodeContext
 * is the inspector's shared decodeCaptureContext, including exact metadata.
 * bytes in progress and maxBytes measure compact serialized UTF-8 JSON.
 */
export function createCaptureExport({
  readBody, decodeContext,
  setTimer = globalThis.setTimeout, clearTimer = globalThis.clearTimeout,
  now = () => globalThis.performance.now(),
  timeoutMs = 30_000, maxBytes = 4 * 1024 * 1024,
  maxSegments = 4096, maxRequests = 256,
} = {}) {
  if ([readBody, decodeContext, setTimer, clearTimer, now].some(value => typeof value !== "function")
      || [[timeoutMs, 60_000], [maxBytes, 8 * 1024 * 1024], [maxSegments, 4096], [maxRequests, 256]]
        .some(([value, maximum]) => !Number.isSafeInteger(value) || value < 1 || value > maximum)) {
    throw new Error("invalid capture export dependencies or limits");
  }
  const limits = frozen({ max_bytes: maxBytes, max_segments: maxSegments,
    max_requests: maxRequests, timeout_ms: timeoutMs });
  let version = 0, disposed = false, flight = null;
  const empty = status => frozen({ status, version, artifact: null, error: null,
    progress: frozen({ requests: 0, segments: 0, bytes: 0 }) });
  let state = empty("idle");

  function release(batch) {
    clearTimer(batch.timer);
    batch.controller.abort();
    batch.rows.length = 0;
    batch.target = null;
    batch.seen.clear();
  }

  function retire(status) {
    version += 1;
    const previous = flight;
    flight = null;
    if (previous) release(previous);
    state = empty(status);
  }

  function artifactFor(batch, rows, overrides = {}) {
    const target = batch.target, capture = target.capture;
    return frozen({
      schema: "ft.capture-export.v1",
      content_provenance: "server_redacted",
      capture: frozen({ pane_id: capture.paneId, pane_uuid: target.paneUuid, epoch: target.epoch,
        anchor: frozen({ segment_id: capture.segmentId, seq: target.anchorSequence,
          captured_at: capture.capturedAt, content_len: capture.contentLength,
          capture_cursor: capture.captureCursor }),
        horizon_id: batch.horizonId, horizon_seq: batch.horizonSequence }),
      coverage: frozen({ outcome: batch.limit === null ? "retained_window" : "bounded",
        limit: batch.limit, earlier_exhausted: batch.earlierExhausted,
        later_exhausted: batch.laterExhausted, original_prefix: "unknown",
        gap_history: "unavailable", has_gaps: batch.hasGaps,
        truncated: batch.truncated, retained_prefix_missing: batch.retainedPrefixMissing,
        ...overrides }),
      limits,
      segments: rows,
    });
  }

  function sizeOf(batch) {
    return byteLength(artifactFor(batch, [])) + batch.rowBytes + Math.max(0, batch.rows.length - 1);
  }

  function publishLoading(batch) {
    state = frozen({ status: "loading", version, artifact: null, error: null,
      progress: frozen({ requests: batch.requests, segments: batch.rows.length, bytes: sizeOf(batch) }) });
  }

  const segmentFor = (target, row) => frozen({
    segment_id: row.id, pane_id: target.capture.paneId, pane_uuid: target.paneUuid,
    seq: row.sequence, captured_at: row.capturedAt, content_len: row.contentLength,
    content: row.content, truncated: row.truncated,
  });

  async function start(input) {
    if (disposed) return false;
    retire("idle");
    let target, startedAt;
    try {
      target = exportTarget(input);
      startedAt = now();
      if (!Number.isFinite(startedAt) || startedAt < 0) throw new Error("invalid export clock");
    }
    catch (_) {
      state = frozen({ ...state, status: "error",
        error: "Choose an admitted historical segment with a known capture identity before exporting." });
      return false;
    }
    const anchor = segmentFor(target, { id: target.capture.segmentId, sequence: target.anchorSequence,
      capturedAt: target.capture.capturedAt, contentLength: target.capture.contentLength,
      content: target.anchorContent, truncated: target.anchorTruncated });
    const batch = { controller: new AbortController(), timer: null, target,
      rows: [anchor], rowBytes: byteLength(anchor), requests: 0, seen: new Set(),
      horizonId: null, horizonSequence: null, earlierExhausted: false, laterExhausted: false,
      hasGaps: target.hasGaps, truncated: target.anchorTruncated,
      retainedPrefixMissing: target.retainedPrefixMissing, limit: null, timedOut: false,
      startedAt, checkedAt: startedAt };
    flight = batch;
    const current = () => !disposed && flight === batch;
    const checkpoint = () => {
      const time = now();
      if (!Number.isFinite(time) || time < batch.checkedAt) throw new Error("invalid export clock");
      batch.checkedAt = time;
      if (time - batch.startedAt >= timeoutMs) {
        batch.timedOut = true;
        batch.controller.abort();
      }
      if (batch.controller.signal.aborted) throw new Error("capture export deadline");
    };
    let onAbort;
    const cancelled = new Promise((_, reject) => {
      onAbort = () => reject(new Error("capture export cancelled"));
      batch.controller.signal.addEventListener("abort", onAbort, { once: true });
    });
    // Attach a handler even if target-size rejection happens before the first
    // read; retiring the owner must never cause an unhandled rejection.
    void cancelled.catch(() => {});
    batch.timer = setTimer(() => {
      if (!current()) return;
      batch.timedOut = true;
      batch.controller.abort();
    }, timeoutMs);
    publishLoading(batch);
    try {
      if (batch.rowBytes > maxBytes) throw new Error("anchor exceeds export limit");
      let direction = "earlier", boundaryId = target.capture.segmentId, boundarySequence = target.anchorSequence;
      let reservedEnvelopeBytes = null;
      while (true) {
        if (!current()) return false;
        checkpoint();
        if (batch.requests === maxRequests) { batch.limit = "requests"; break; }
        // The first read still validates the anchor and fixes the horizon when
        // the anchor alone consumes the row budget. Empty neighbors can then
        // establish that this single retained segment exhausts the window.
        if (batch.requests > 0 && batch.rows.length === maxSegments) { batch.limit = "segments"; break; }
        const requestKey = `${direction}:${boundaryId}`;
        if (batch.seen.has(requestKey)) throw new Error("capture continuation repeated");
        batch.seen.add(requestKey);
        const limit = Math.max(1, Math.min(PAGE_SEGMENTS, maxSegments - batch.rows.length));
        const params = new URLSearchParams({ cursor: target.capture.captureCursor,
          anchor_id: target.capture.segmentId, pane_id: target.capture.paneId,
          pane_uuid: target.paneUuid, captured_at: target.capture.capturedAt,
          content_len: target.capture.contentLength,
          [direction === "earlier" ? "before_id" : "after_id"]: boundaryId, limit: String(limit) });
        if (batch.horizonId !== null) params.set("horizon_id", batch.horizonId);
        batch.requests += 1;
        publishLoading(batch);
        const signal = batch.controller.signal;
        const body = await Promise.race([
          Promise.resolve().then(() => {
            if (signal.aborted) throw new Error("capture export cancelled");
            return readBody(`captures/context?${params}`, signal);
          }), cancelled,
        ]);
        if (!current()) return false;
        checkpoint();
        const page = decodeContext(body, target.capture, target.paneUuid, target.anchorSequence,
          direction, boundaryId, boundarySequence, batch.horizonId, batch.horizonSequence);
        if (page.rows.length > limit) throw new Error("capture page exceeded requested limit");
        batch.horizonId = page.horizonId;
        batch.horizonSequence = page.horizonSequence;
        batch.hasGaps ||= page.hasGaps;
        batch.retainedPrefixMissing ||= page.retainedPrefixMissing;
        if (reservedEnvelopeBytes === null) {
          // Reserve the longest possible final coverage representation once.
          // Future flags/limits cannot push accepted whole rows over maxBytes.
          // The small reserve can leave unused space; segments are never cut.
          reservedEnvelopeBytes = byteLength(artifactFor(batch, [], {
            outcome: "retained_window", limit: "segments", earlier_exhausted: false,
            later_exhausted: false, has_gaps: false, truncated: false, retained_prefix_missing: false,
          }));
          if (reservedEnvelopeBytes + batch.rowBytes > maxBytes) throw new Error("anchor exceeds export limit");
        }
        // Earlier pages arrive oldest first. Admit their nearest rows first so
        // a budget boundary preserves one continuous window around the anchor.
        const ordered = direction === "earlier" ? [...page.rows].reverse() : page.rows;
        for (const row of ordered) {
          checkpoint();
          if (batch.rows.length === maxSegments) { batch.limit = "segments"; break; }
          const segment = segmentFor(target, row), bytes = byteLength(segment);
          if (reservedEnvelopeBytes + batch.rowBytes + bytes + batch.rows.length > maxBytes) {
            batch.limit = "bytes";
            break;
          }
          batch.rows.push(segment);
          batch.rowBytes += bytes;
          batch.truncated ||= row.truncated;
        }
        if (batch.limit !== null) break;
        if (page.next !== null) {
          const edge = direction === "earlier" ? page.rows[0] : page.rows.at(-1);
          boundaryId = edge.id;
          boundarySequence = edge.sequence;
        } else if (direction === "earlier") {
          batch.earlierExhausted = true;
          if (batch.horizonId === target.capture.segmentId) { batch.laterExhausted = true; break; }
          direction = "later";
          boundaryId = target.capture.segmentId;
          boundarySequence = target.anchorSequence;
        } else {
          batch.laterExhausted = true;
          break;
        }
        publishLoading(batch);
      }
      if (!current()) return false;
      checkpoint();
      const rows = frozen([...batch.rows].sort((left, right) =>
        BigInt(left.segment_id) < BigInt(right.segment_id) ? -1 : 1));
      const artifact = artifactFor(batch, rows);
      const bytes = sizeOf(batch);
      if (bytes > maxBytes || batch.horizonId === null) throw new Error("capture export limit");
      checkpoint();
      state = frozen({ status: "ready", version, artifact, error: null,
        progress: frozen({ requests: batch.requests, segments: rows.length, bytes }) });
      return true;
    } catch (error) {
      if (!current()) return false;
      const message = batch.timedOut
        ? "Capture export timed out. Nothing was prepared; retry when the server is available."
        : error?.message === "anchor exceeds export limit"
          ? "The selected segment does not fit within the export byte limit. Nothing was prepared."
          : "Capture export could not be verified. Nothing was prepared; reopen the retained segment and try again.";
      state = frozen({ ...empty("error"), error: message });
      return false;
    } finally {
      batch.controller.signal.removeEventListener("abort", onAbort);
      if (flight === batch) flight = null;
      release(batch);
    }
  }

  return {
    start,
    cancel() { if (!disposed) retire("cancelled"); },
    clear() { if (!disposed) retire("idle"); },
    snapshot() { return state; },
    dispose() { if (!disposed) { retire("idle"); disposed = true; } },
  };
}
