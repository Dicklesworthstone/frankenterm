// Read-only captured output, not a terminal emulator or a pane-input transport.
// One owner binds a bounded transcript and its received cursor to one pane.
import { mountCaptureExport } from "./capture-export-panel.mjs";

const U64_MAX = 18_446_744_073_709_551_615n;
const I64_MAX = 9_223_372_036_854_775_807n;
const RETRY_MAX_MS = 30_000;
const RECENT_SEGMENTS = 32;
const CONTEXT_SEGMENTS = 32;
const CONTEXT_BODY_MAX_CHARS = 8 * 1024 * 1024;

function unsigned(value, maximum) {
  if (typeof value !== "string" || !/^[0-9]{1,20}$/.test(value)) return null;
  const integer = BigInt(value);
  return integer <= maximum ? integer.toString() : null;
}

// A delta's capture UUID, or null when the server knows none (older servers
// omit the field). Anything else is invalid provenance, not "unknown".
function captureUuidOf(data) {
  const value = data.pane_uuid;
  if (value === undefined || value === null) return null;
  if (typeof value === "string" && value.length === 32 && /^[0-9a-f]{32}$/.test(value)) return value;
  throw new Error("invalid delta capture provenance");
}

// A retired owner must release its listeners and reject callbacks that were
// already queued. Reusable row scopes advance their generation on each render.
export function createListenerScope() {
  let generation = 0;
  let disposed = false;
  let listeners = [];
  function clear() {
    generation += 1;
    for (const [target, type, listener, options] of listeners) {
      target.removeEventListener?.(type, listener, options);
    }
    listeners = [];
  }
  return {
    listen(target, type, callback, options) {
      if (disposed) return;
      const expected = generation;
      function listener(event) {
        if (!disposed && generation === expected) return callback.call(this, event);
      }
      target.addEventListener(type, listener, options);
      listeners.push([target, type, listener, options]);
    },
    clear,
    dispose() {
      if (disposed) return;
      disposed = true;
      clear();
    },
  };
}

// JSON.parse converts numeric u64/i64 identities to rounded Numbers. Validate
// the original JSON first, then quote integer tokens OUTSIDE strings. Parsing
// the original is important: quoting alone would accept invalid {1:2} JSON.
// Neither parse is attempted before the caller enforces the frame-size limit.
export function decodeFrame(payload) {
  const frame = JSON.parse(payload);
  const exact = JSON.parse(payload.replace(
    /"(?:[^"\\]|\\.)*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g,
    (token) => /^-?\d+$/.test(token) ? JSON.stringify(token) : token,
  ));
  // Keep original types for schema/content validation. The integer-preserving
  // copy is ONLY identity evidence; a numeric content/code must not become an
  // accepted string just because the identity decoder quoted it.
  return { frame, exact };
}

function cursorFor(id, pane, allowZero = false) {
  if (typeof id !== "string" || id.length > 128) return null;
  const match = /^delta-v([23]):([0-9a-f]{32}):pane:(0|[1-9][0-9]{0,19}):(?:capture:([0-9a-f]{32}):)?(0|[1-9][0-9]{0,18})$/.exec(id);
  if (!match || match[0] !== id || unsigned(match[3], U64_MAX) !== pane
      || (match[1] === "3") !== (match[4] !== undefined)) return null;
  const segment = unsigned(match[5], I64_MAX);
  return segment !== null && (allowZero || segment !== "0")
    ? { token: id, epoch: match[2], segment, paneUuid: match[4] ?? null } : null;
}

export function paneLinkTarget(fragment) {
  // Fragments are opaque. Interpret only canonical identifiers and retain
  // integer precision across browser history and copy/paste.
  if (typeof fragment !== "string" || fragment.length > 156) return null;
  const parts = fragment.split("/");
  const [kind, epoch, paneId, paneUuid, segmentId, capturedAt, contentLength] = parts;
  const uuid = (value) => typeof value === "string" && value.length === 32 && /^[0-9a-f]{32}$/.test(value);
  if (!uuid(epoch) || !uuid(paneUuid) || unsigned(paneId, U64_MAX) !== paneId) return null;
  if (kind === "#watch" && parts.length === 4) return { epoch, paneId, paneUuid };
  if (kind !== "#capture" || parts.length !== 7 || segmentId === "0"
      || unsigned(segmentId, I64_MAX) !== segmentId || unsigned(capturedAt, I64_MAX) !== capturedAt
      || unsigned(contentLength, U64_MAX) !== contentLength) return null;
  return { paneId, paneUuid, segmentId, capturedAt, contentLength,
    captureCursor: `delta-v2:${epoch}:pane:${paneId}:${BigInt(segmentId) - 1n}` };
}

export function paneLinkFragment(state) {
  if (state.terminal || !state.paneUuid) return null;
  const checkpoint = cursorFor(state.resumeCursor, state.paneId, true);
  if (!checkpoint) return null;
  if (state.capture !== null) {
    // Even an unscoped search result can learn the lifetime from its admitted
    // delta. Only mint a link after the full historical identity was matched.
    const capture = state.capture;
    if (state.status !== "historical" || checkpoint.segment !== capture.segmentId) return null;
    return `#capture/${checkpoint.epoch}/${state.paneId}/${state.paneUuid}/${capture.segmentId}/${capture.capturedAt}/${capture.contentLength}`;
  }
  if (checkpoint.paneUuid !== state.paneUuid) return null;
  return `#watch/${checkpoint.epoch}/${state.paneId}/${state.paneUuid}`;
}

function safeSuffix(text, limit) {
  let start = Math.max(0, text.length - limit);
  // Never retain the second half of a UTF-16 surrogate pair on its own.
  if (start > 0 && /[\uDC00-\uDFFF]/.test(text[start])
      && /[\uD800-\uDBFF]/.test(text[start - 1])) start += 1;
  return text.slice(start);
}

// Context is a finite read from one capture lifetime and one retained horizon.
// Validate the whole page before replacing any text. Its search hit and SSE
// cursor remain fixed while explicit navigation moves either side of the hit.
export function decodeCaptureContext(body, capture, paneUuid, anchorSequence, direction, boundaryId, boundarySequence, horizonId, horizonSequence) {
  if (typeof body !== "string" || body.length > CONTEXT_BODY_MAX_CHARS) throw new Error("invalid context size");
  const frame = JSON.parse(body);
  const data = frame?.data;
  const integer = (value, maximum = I64_MAX) =>
    typeof value === "string" && unsigned(value, maximum) === value ? value : null;
  const anchor = data?.anchor;
  const earlier = direction === "earlier";
  const horizon = integer(data?.horizon_id);
  const horizonSeq = integer(data?.horizon_seq, U64_MAX);
  if (frame?.ok !== true || !anchor || !Array.isArray(data.segments)
      || data.segments.length > CONTEXT_SEGMENTS
      || integer(anchor.segment_id) !== capture.segmentId
      || integer(anchor.pane_id, U64_MAX) !== capture.paneId
      || integer(anchor.captured_at) !== capture.capturedAt
      || integer(anchor.content_len, U64_MAX) !== capture.contentLength
      || integer(anchor.seq, U64_MAX) !== anchorSequence
      || anchor.pane_uuid !== paneUuid || anchor.capture_cursor !== capture.captureCursor
      || data.direction !== direction
      || integer(earlier ? data.before_id : data.after_id) !== boundaryId
      || (earlier ? data.after_id : data.before_id) !== null
      || integer(data.boundary_seq, U64_MAX) !== boundarySequence
      || horizon === null || horizon === "0" || horizonSeq === null
      || BigInt(horizon) < BigInt(capture.segmentId) || BigInt(horizon) < BigInt(boundaryId)
      || BigInt(horizonSeq) < BigInt(anchorSequence) || BigInt(horizonSeq) < BigInt(boundarySequence)
      || (horizon === capture.segmentId && horizonSeq !== anchorSequence)
      || (horizon !== capture.segmentId && horizonSeq === anchorSequence)
      || (horizon === boundaryId && horizonSeq !== boundarySequence)
      || (horizon !== boundaryId && horizonSeq === boundarySequence)
      || (horizonId !== null && (horizon !== horizonId || horizonSeq !== horizonSequence))
      || typeof data.has_gaps !== "boolean" || typeof data.retained_prefix_missing !== "boolean") {
    throw new Error("invalid context identity");
  }
  let lastId = null;
  let lastSequence = null;
  let hasGaps = data.has_gaps;
  let totalBytes = 0;
  const rows = data.segments.map((row) => {
    const id = integer(row?.segment_id);
    const sequence = integer(row?.seq, U64_MAX);
    if (id === null || id === "0" || sequence === null
        || integer(row?.pane_id, U64_MAX) !== capture.paneId
        || integer(row?.captured_at) === null
        || integer(row?.content_len, U64_MAX) === null
        || row.pane_uuid !== paneUuid || typeof row.content !== "string"
        || typeof row.truncated !== "boolean"
        || (earlier ? BigInt(id) >= BigInt(boundaryId) : BigInt(id) <= BigInt(boundaryId))
        || (earlier ? BigInt(sequence) >= BigInt(boundarySequence) : BigInt(sequence) <= BigInt(boundarySequence))
        || BigInt(id) > BigInt(horizon) || BigInt(sequence) > BigInt(horizonSeq)
        || (id === horizon && sequence !== horizonSeq)
        || (id !== horizon && sequence === horizonSeq)
        || (BigInt(id) < BigInt(capture.segmentId) && BigInt(sequence) >= BigInt(anchorSequence))
        || (BigInt(id) > BigInt(capture.segmentId) && BigInt(sequence) <= BigInt(anchorSequence))
        || (id === capture.segmentId && (sequence !== anchorSequence
          || row.captured_at !== capture.capturedAt || row.content_len !== capture.contentLength))
        || (lastId !== null && BigInt(id) <= BigInt(lastId))
        || (lastSequence !== null && BigInt(sequence) <= BigInt(lastSequence))) {
      throw new Error("invalid context row");
    }
    if (lastSequence !== null && BigInt(sequence) !== BigInt(lastSequence) + 1n) hasGaps = true;
    lastId = id;
    lastSequence = sequence;
    totalBytes += new TextEncoder().encode(row.content).byteLength;
    if (totalBytes > 65536) throw new Error("oversized context page");
    return { id, sequence, capturedAt: row.captured_at, contentLength: row.content_len,
      content: row.content, truncated: row.truncated };
  });
  const next = earlier ? data.next_before_id : data.next_after_id;
  if ((earlier ? data.next_after_id : data.next_before_id) !== null) throw new Error("invalid context continuation");
  if (next !== null && (typeof next !== "string" || unsigned(next, I64_MAX) !== next
      || rows.length === 0 || next !== (earlier ? rows[0].id : rows.at(-1).id))) {
    throw new Error("invalid context continuation");
  }
  if (!earlier && ((next === null && (rows.at(-1)?.id ?? boundaryId) !== horizon)
      || (next !== null && rows.at(-1)?.id === horizon))) {
    throw new Error("context ended before its retained horizon");
  }
  if (rows.length > 0 && (earlier
      ? BigInt(lastSequence) + 1n !== BigInt(boundarySequence)
      : BigInt(rows[0].sequence) !== BigInt(boundarySequence) + 1n)) hasGaps = true;
  return { rows, next, horizonId: horizon, horizonSequence: horizonSeq,
    hasGaps, truncated: rows.some((row) => row.truncated),
    retainedPrefixMissing: data.retained_prefix_missing };
}

export function createPaneOutput(options = {}) {
  return makePaneOutput(options);
}

function makePaneOutput(options, initial = null) {
  const {
    apiRoot,
    EventSourceImpl = globalThis.EventSource,
    setTimer = globalThis.setTimeout,
    clearTimer = globalThis.clearTimeout,
    maxChars = 256 * 1024,
    maxChunks = 2048,
    maxFrameChars = 1024 * 1024,
    captureTimeoutMs = 10_000,
    readyTimeoutMs = 10_000,
    readBody = null,
  } = options;
  for (const [limit, cap] of [[maxChars, 8 * 1024 * 1024], [maxChunks, 32768], [maxFrameChars, 8 * 1024 * 1024], [captureTimeoutMs, 60_000], [readyTimeoutMs, 60_000]]) {
    if (!Number.isSafeInteger(limit) || limit < 1 || limit > cap) {
      throw new Error("invalid transcript limit");
    }
  }
  const root = new URL(apiRoot);
  if (readBody !== null && typeof readBody !== "function") throw new Error("invalid context reader");
  let pane = null;
  let source = null;
  let timer = null;
  let readyTimer = null;
  let readyGeneration = 0;
  let captureTimer = null;
  let capture = null;
  let followFromSegment = null;
  // A fleet selection and a followed historical segment both name a capture
  // lifetime. Manual numeric-ID selection intentionally spans lifetimes.
  let captureProvenance = null;
  let expectedEpoch = null;
  let capturePending = false;
  let contextFlight = null;
  let context = null;
  let generation = 0;
  let retryMs = 1000;
  let paused = false;
  let suspended = false;
  let history = false;
  let recent = false;
  let received = null;
  let receivedCursor = null;
  let receivedSequence = null;
  let segments = Object.freeze([]);
  let sequenceDiscontinuities = 0;
  let sequenceRestarted = false;
  let retainedPrefixMissing = false;
  let status = "closed";
  let error = null;
  let terminal = false;
  let gaps = 0;
  let gapScope = null;
  let unanchored = false;
  let discardedChars = 0;
  let chunks = [];
  let chars = 0;
  let dirty = true;
  let textDirty = false;
  let text = "";
  const eligible = () => pane !== null && !terminal && !paused && !suspended && (capture === null || capturePending);

  function clearReadyDeadline() {
    readyGeneration += 1;
    if (readyTimer !== null) clearTimer(readyTimer);
    readyTimer = null;
  }

  function awaitReady(current) {
    // Historical capture already has a total delivery deadline. Live streams
    // need a bounded initial/native-reconnect handshake, not an idle timeout:
    // EventSource does not expose the server's comment-only keepalives.
    if (capture !== null || readyTimer !== null) return;
    const expected = ++readyGeneration;
    readyTimer = setTimer(() => {
      if (!current() || readyGeneration !== expected) return;
      readyTimer = null;
      reconnect("output connection timed out before becoming ready; reconnecting");
    }, readyTimeoutMs);
  }

  function retire() {
    generation += 1;
    clearReadyDeadline();
    if (timer !== null) clearTimer(timer);
    timer = null;
    if (captureTimer !== null) clearTimer(captureTimer);
    captureTimer = null;
    if (contextFlight !== null) {
      const previous = contextFlight;
      contextFlight = null;
      clearTimer(previous.timer);
      previous.controller.abort();
      context = Object.freeze({ ...context, status: "cancelled", error: "Context request cancelled. The displayed capture was kept." });
    }
    const previous = source;
    source = null;
    if (previous) previous.close();
  }

  function append(content) {
    if (content.length === 0) return;
    let dropped = 0;
    const tail = safeSuffix(content, maxChars);
    dropped += content.length - tail.length;
    if (tail.length) {
      chunks.push(tail);
      chars += tail.length;
    }
    while (chunks.length > maxChunks) {
      const first = chunks.shift();
      chars -= first.length;
      dropped += first.length;
    }
    while (chars > maxChars) {
      const first = chunks[0];
      const keep = safeSuffix(first, Math.max(0, first.length - (chars - maxChars)));
      const removed = first.length - keep.length;
      if (keep.length) chunks[0] = keep;
      else chunks.shift();
      chars -= removed;
      dropped += removed;
    }
    discardedChars = Math.min(Number.MAX_SAFE_INTEGER, discardedChars + dropped);
    textDirty = true;
  }

  function settleCapture(reason, available = false) {
    retire();
    capturePending = false;
    status = available ? "historical" : "unavailable";
    error = reason;
    dirty = true;
  }

  function reconnect(reason) {
    // A historical read is a finite request, not a live subscription. Never
    // fall forward to another segment or let EventSource retry it implicitly.
    if (capture !== null) {
      settleCapture(reason);
      return;
    }
    retire();
    error = reason;
    status = "retrying";
    dirty = true;
    if (!eligible()) return;
    if (received === null && !history) unanchored = true;
    const expected = generation;
    timer = setTimer(() => {
      if (generation !== expected || !eligible()) return;
      timer = null;
      open();
    }, retryMs);
    retryMs = Math.min(RETRY_MAX_MS, retryMs * 2);
  }

  function halt(reason) {
    retire();
    terminal = true;
    capturePending = false;
    status = capture === null ? "discontinuous" : "unavailable";
    error = expectedEpoch !== null
      ? `${reason}. Choose a pane from the current inventory to start a new inspection.`
      : capture === null ? `${reason}. Open a pane or load retained history to choose the current capture history.`
      : `${reason}. Search again to choose a capture from the current history.`;
    dirty = true;
  }

  function open() {
    if (!eligible() || source !== null || timer !== null) return;
    status = capture === null ? "connecting" : "loading";
    dirty = true;
    const url = new URL("stream/deltas", root);
    const selectedCapture = capture?.paneUuid ?? captureProvenance;
    url.searchParams.set("pane_id", pane);
    if (selectedCapture !== null) url.searchParams.set("pane_uuid", selectedCapture);
    url.searchParams.set("max_hz", "50");
    if (capture !== null) url.searchParams.set("cursor", capture.captureCursor);
    else if (receivedCursor !== null) url.searchParams.set("cursor", receivedCursor.token);
    else if (history) url.searchParams.set("since_id", "0");
    else if (recent) url.searchParams.set("recent", String(RECENT_SEGMENTS));
    let candidate;
    try {
      candidate = new EventSourceImpl(url);
    } catch (_) {
      reconnect("output connection could not be opened");
      return;
    }
    source = candidate;
    let ready = false;
    const expected = generation;
    const selectedPane = pane;
    const expectedCaptureCursor = capture === null ? null : cursorFor(capture.captureCursor, selectedPane, true);
    const current = () => eligible() && source === candidate && generation === expected;
    awaitReady(current);
    if (capture !== null) {
      captureTimer = setTimer(() => {
        if (current()) settleCapture("Historical capture was not received before the deadline. Search again to check retained history.");
      }, captureTimeoutMs);
    }
    const frame = (message) => {
      if (!current()) return;
      try {
        if (typeof message.data !== "string" || message.data.length > maxFrameChars) {
          throw new Error("invalid frame size");
        }
        const { frame: value, exact } = decodeFrame(message.data);
        if (value?.schema !== "ft.stream.v1" || value.stream !== "deltas"
            || value.kind !== message.type || !value.data || typeof value.data !== "object"
            || Array.isArray(value.data)) throw new Error("invalid frame envelope");
        const data = value.data;
        if (message.type === "cursor_discontinuity") {
          const boundary = cursorFor(data.resume_cursor, selectedPane, true);
          const accepted = receivedCursor ?? expectedCaptureCursor;
          const valid = data.code === "delta_cursor_discontinuity" && data.terminal === true
            && ["cursor_epoch_mismatch", "cursor_ahead_of_high_water", "high_water_regressed"].includes(data.reason)
            && boundary !== null && boundary.paneUuid === selectedCapture && (accepted === null
              || (boundary.epoch === accepted.epoch && (capture !== null
                ? boundary.segment === accepted.segment : BigInt(boundary.segment) <= BigInt(accepted.segment))));
          halt(valid ? `output history changed (${data.reason})` : "output: invalid capture history discontinuity");
          return;
        }
        if (!ready && message.type !== "ready" && message.type !== "error") {
          reconnect("output arrived before its replay boundary was confirmed");
          return;
        }
        if (["gap", "lag", "error"].includes(message.type) && message.lastEventId) {
          const inherited = cursorFor(message.lastEventId, selectedPane, true);
          if (inherited === null || receivedCursor === null) throw new Error("invalid inherited cursor");
          if (inherited.paneUuid !== selectedCapture) {
            halt("output capture scope changed");
            return;
          }
          if (inherited.epoch !== receivedCursor.epoch) {
            halt("output capture database changed");
            return;
          }
          if (BigInt(inherited.segment) > BigInt(receivedCursor.segment)) throw new Error("unadmitted control cursor");
        }
        if (message.type === "delta") {
          const incoming = cursorFor(message.lastEventId, selectedPane);
          if (incoming !== null && incoming.paneUuid !== selectedCapture) {
            halt("output capture scope changed");
            return;
          }
          const segment = incoming?.segment ?? null;
          const sequence = unsigned(exact.data.seq, U64_MAX);
          if (segment === null || typeof data.segment_id !== "number" || typeof data.pane_id !== "number"
              || unsigned(exact.data.segment_id, I64_MAX) !== segment
              || unsigned(exact.data.pane_id, U64_MAX) !== selectedPane
              || typeof data.seq !== "number" || sequence === null || typeof data.content !== "string") {
            throw new Error("invalid delta identity or content");
          }
          const paneUuid = captureUuidOf(data);
          if (receivedCursor === null || incoming.epoch !== receivedCursor.epoch) {
            halt("output capture database changed");
            return;
          }
          if (selectedCapture !== null && paneUuid !== selectedCapture) {
            if (capture !== null) settleCapture("Capture identity changed or was invalid. Search again; no current pane was opened.");
            else halt("another capture reused this pane ID or the output has no matching capture identity");
            return;
          }
          if (capture !== null) {
            if (segment !== capture.segmentId) {
              settleCapture("The requested capture is no longer available. Later pane output was not opened.");
              return;
            }
            if (typeof data.captured_at !== "number" || typeof data.content_len !== "number"
                || (capture.paneUuid !== undefined && paneUuid !== capture.paneUuid)
                || unsigned(exact.data.captured_at, I64_MAX) !== capture.capturedAt
                || unsigned(exact.data.content_len, U64_MAX) !== capture.contentLength) {
              settleCapture("Capture identity changed or was invalid. Search again; no current pane was opened.");
              return;
            }
            // content_len is the stored length, not the redacted wire length.
            // Admit only the server's currently redacted text, then stop before
            // any following segment can arrive, even for a reused pane ID.
            append(data.content);
            received = segment;
            receivedCursor = incoming;
            receivedSequence = sequence;
            captureProvenance = paneUuid;
            settleCapture(null, true);
            return;
          }
          // Reconnect may overlap with already admitted rows. Do not regress
          // the received cursor, append duplicates, or interpret ids as floats.
          if (received !== null && BigInt(segment) <= BigInt(received)) {
            status = "connected";
            dirty = true;
            return;
          }
          // Global segment ids interleave panes; only this pane's stored seq
          // can reveal an omitted range. Keep the last admitted sequence over
          // disconnect, pause and suspension: ephemeral bus gap notifications
          // cannot reveal rows removed by retention while we were away.
          if (receivedSequence !== null) {
            const previous = BigInt(receivedSequence);
            const current = BigInt(sequence);
            if (current !== previous + 1n) {
              if (followFromSegment !== null) {
                halt("capture sequence changed after the selected segment");
                return;
              }
              sequenceDiscontinuities = Math.min(Number.MAX_SAFE_INTEGER, sequenceDiscontinuities + 1);
              if (current <= previous) sequenceRestarted = true;
            }
          } else if (history && selectedCapture === null && sequence !== "0") {
            // Explicit retained-history reads start at the beginning of what
            // remains. A scoped capture may start at a nonzero per-pane seq
            // because earlier registrations used this numeric pane ID.
            retainedPrefixMissing = true;
          }
          append(data.content);
          received = segment;
          receivedCursor = incoming;
          receivedSequence = sequence;
          // Only a UUID-bound, admitted delta with complete storage metadata
          // can be reopened as an exact historical segment. Keep previews
          // independently of transcript clipping and never retain the full frame.
          const capturedAt = unsigned(exact.data.captured_at, I64_MAX);
          const contentLength = unsigned(exact.data.content_len, U64_MAX);
          if (selectedCapture !== null && typeof data.captured_at === "number" && capturedAt !== null
              && typeof data.content_len === "number" && contentLength !== null) {
            const clipped = data.content.length > 512;
            // Force a short, owned string: engines can otherwise keep the
            // original megabyte JSON string alive through a substring.
            const prefix = clipped ? data.content.slice(0, 512).replace(/[\uD800-\uDBFF]$/, "") : data.content;
            const preview = Array.from(prefix).join("");
            const row = Object.freeze({ paneId: selectedPane, paneUuid, segmentId: segment, capturedAt, contentLength,
              captureCursor: `delta-v2:${incoming.epoch}:pane:${selectedPane}:${BigInt(segment) - 1n}`, preview, clipped });
            segments = Object.freeze([...segments.slice(1 - RECENT_SEGMENTS), row]);
          }
          status = "connected";
          error = null;
          retryMs = 1000;
        } else if (message.type === "ready") {
          if (typeof data.pane_id !== "number" || unsigned(exact.data.pane_id, U64_MAX) !== selectedPane) {
            throw new Error("wrong ready pane");
          }
          if ((data.pane_uuid ?? null) !== selectedCapture) {
            halt("the server did not confirm the requested capture identity");
            return;
          }
          const expectedGapScope = selectedCapture === null ? "pane" : "unavailable";
          if (data.gap_scope !== undefined && data.gap_scope !== expectedGapScope) {
            throw new Error("invalid capture-loss history scope");
          }
          // Ready establishes the fresh tail even before the first delta.
          // Validate the scoped wire cursor as well as the exact JSON ID:
          // native reconnect may use Last-Event-ID from this checkpoint.
          const expectedCursor = receivedCursor ?? expectedCaptureCursor;
          if (expectedCursor === null && recent && data.recent_segments !== RECENT_SEGMENTS) {
            halt("the server did not confirm the requested recent output window");
            return;
          }
          const expectedResume = expectedCursor?.segment ?? url.searchParams.get("since_id");
          const resume = unsigned(exact.data.resume_after_id, I64_MAX);
          const checkpoint = cursorFor(message.lastEventId, selectedPane, true);
          if (checkpoint !== null && checkpoint.paneUuid !== selectedCapture) {
            halt("the server did not bind its replay cursor to the requested capture identity");
            return;
          }
          const validCheckpoint = typeof data.resume_after_id === "number" && resume !== null
            && checkpoint?.segment === resume && data.cursor === message.lastEventId;
          if (validCheckpoint && ((expectedCursor !== null && checkpoint.epoch !== expectedCursor.epoch)
              || (expectedEpoch !== null && checkpoint.epoch !== expectedEpoch))) {
            halt("output capture database changed");
            return;
          }
          // A v2 search anchor or a just-inspected legacy hit can bootstrap a
          // capture-bound stream. Upgrade only at that exact admitted position;
          // every subsequent checkpoint and delta must retain the v3 scope.
          const upgradingScope = expectedCursor !== null && expectedCursor.paneUuid !== selectedCapture;
          const safeResume = validCheckpoint
            && (expectedResume === null
              || (capture !== null || upgradingScope ? resume === expectedResume : BigInt(resume) <= BigInt(expectedResume)));
          if (!safeResume) {
            reconnect("output replay boundary changed; received cursor unchanged");
            return;
          }
          // Preserve a validated baseline across pause, suspension and owned
          // replacement without pretending that any transcript was delivered.
          // A finite historical capture acknowledges only its requested row.
          if (capture === null && received === null) received = resume;
          if (receivedCursor === null || upgradingScope) receivedCursor = checkpoint;
          // Older ready frames omit this capability. A capture-scoped view
          // must never imply that numeric-pane loss notices belong to it.
          gapScope = data.gap_scope ?? expectedGapScope;
          ready = true;
          clearReadyDeadline();
          status = capture === null ? "connected" : "loading";
          // A ready frame does not establish delivery or complete replay.
        } else if (message.type === "gap") {
          if (typeof data.pane_id !== "number" || unsigned(exact.data.pane_id, U64_MAX) !== selectedPane) {
            throw new Error("wrong gap pane");
          }
          gaps = Math.min(Number.MAX_SAFE_INTEGER, gaps + 1);
        } else if (message.type === "lag") {
          gaps = Math.min(Number.MAX_SAFE_INTEGER, gaps + 1);
        } else if (message.type === "error") {
          const code = data.code;
          reconnect(typeof code === "string" && /^[a-zA-Z0-9_.-]{1,80}$/.test(code)
            ? `output: ${code}` : "output: invalid server error frame");
          return;
        }
        dirty = true;
      } catch (_) {
        if (message.type === "cursor_discontinuity") {
          halt("output: invalid capture history discontinuity");
          return;
        }
        // Native EventSource advances its private cursor before invoking us.
        // Retire it on rejection so replacement uses only our accepted cursor.
        reconnect("output frame rejected; received cursor unchanged");
      }
    };
    for (const type of ["ready", "delta", "gap", "lag", "cursor_discontinuity"]) candidate.addEventListener(type, frame);
    candidate.addEventListener("error", (message) => {
      if (!current()) return;
      if (typeof message.data === "string") frame(message);
      else if (candidate.connectionFailure) reconnect(candidate.connectionFailure);
      else if (capture !== null) reconnect("Historical capture connection ended before delivery. Search again to retry.");
      else if (candidate.readyState === EventSourceImpl.CLOSED) reconnect("output disconnected; reconnecting");
      else {
        ready = false;
        status = "connecting";
        if (received === null && !history) unanchored = true;
        dirty = true;
        awaitReady(current);
      }
    });
  }

  function snapshot() {
    if (textDirty) {
      text = chunks.join("");
      textDirty = false;
    }
    return {
      paneId: pane, status, paused, suspended, history, recent, cursor: received,
      resumeCursor: receivedCursor?.token ?? null, terminal, segments,
      text, discardedChars, gapNotifications: gaps, gapScope, unanchored, error, capture, followFromSegment,
      captureIdentified: captureProvenance !== null, paneUuid: captureProvenance, expectedEpoch,
      sequence: receivedSequence, sequenceDiscontinuities, sequenceRestarted, retainedPrefixMissing,
      context, contextAvailable: readBody !== null,
    };
  }

  function startSelection(selected, retainedHistory, target = null, recentHistory = false, paneUuid = null, epoch = null) {
    retire();
    pane = selected;
    capture = target;
    followFromSegment = null;
    captureProvenance = paneUuid;
    expectedEpoch = epoch;
    capturePending = target !== null;
    context = null;
    history = Boolean(retainedHistory);
    recent = recentHistory;
    paused = false;
    received = null;
    receivedCursor = null;
    receivedSequence = null;
    segments = Object.freeze([]);
    sequenceDiscontinuities = 0;
    sequenceRestarted = retainedPrefixMissing = false;
    chunks = [];
    chars = 0;
    text = "";
    textDirty = false;
    error = null;
    terminal = false;
    gaps = discardedChars = 0;
    gapScope = null;
    unanchored = false;
    retryMs = 1000;
    // A historical read selected while the page is hidden waits for restore.
    status = !suspended ? "connecting" : capture === null ? "suspended" : "loading";
    dirty = true;
    open();
  }

  // Replace the transcript with one bounded page, retaining only its two
  // navigation boundaries. The first admitted page fixes a finite horizon;
  // later output cannot keep moving the end while the user reads history.
  async function loadContext(direction) {
    const earlier = direction === "earlier";
    if (readBody === null || status !== "historical" || capture === null || suspended
        || captureProvenance === null || receivedSequence === null || contextFlight !== null
        || context?.continuationBlocked || (earlier ? context?.hasEarlier : context?.hasLater) === false) return false;
    const selected = capture;
    const paneUuid = captureProvenance;
    const previous = context ?? { pageLoaded: false, firstId: selected.segmentId, lastId: selected.segmentId,
      firstSequence: receivedSequence, lastSequence: receivedSequence, hasEarlier: true, hasLater: true,
      horizonId: null, horizonSequence: null, hasGaps: false, retainedPrefixMissing: false };
    const boundaryId = earlier ? previous.firstId : previous.lastId;
    const boundarySequence = earlier ? previous.firstSequence : previous.lastSequence;
    const expected = generation;
    const batch = { controller: new AbortController(), timer: null };
    contextFlight = batch;
    context = Object.freeze({ ...previous, status: "loading", direction, error: null });
    dirty = true;
    const current = () => contextFlight === batch && generation === expected && capture === selected && !suspended;
    let onAbort;
    const cancelled = new Promise((_, reject) => {
      onAbort = () => reject(new Error("context cancelled"));
      batch.controller.signal.addEventListener("abort", onAbort, { once: true });
    });
    batch.timer = setTimer(() => batch.controller.abort(), captureTimeoutMs);
    try {
      const params = new URLSearchParams({ cursor: selected.captureCursor, anchor_id: selected.segmentId,
        pane_id: selected.paneId, pane_uuid: paneUuid, captured_at: selected.capturedAt,
        content_len: selected.contentLength, [earlier ? "before_id" : "after_id"]: boundaryId,
        limit: String(CONTEXT_SEGMENTS) });
      if (previous.horizonId !== null) params.set("horizon_id", previous.horizonId);
      const body = await Promise.race([
        Promise.resolve().then(() => {
          if (batch.controller.signal.aborted) throw new Error("context cancelled");
          return readBody(`captures/context?${params}`, batch.controller.signal);
        }), cancelled,
      ]);
      if (!current()) return false;
      if (batch.controller.signal.aborted) throw new Error("context deadline");
      const page = decodeCaptureContext(body, selected, paneUuid, receivedSequence, direction,
        boundaryId, boundarySequence, previous.horizonId, previous.horizonSequence);
      if (page.rows.length > 0) {
        chunks = [];
        chars = discardedChars = 0;
        text = "";
        textDirty = false;
        for (const row of page.rows) append(row.content);
        context = Object.freeze({ status: "ready", direction, pageLoaded: true,
          firstId: page.rows[0].id, lastId: page.rows.at(-1).id, count: page.rows.length,
          firstSequence: page.rows[0].sequence, lastSequence: page.rows.at(-1).sequence,
          horizonId: page.horizonId, horizonSequence: page.horizonSequence,
          hasEarlier: (earlier ? page.next !== null : true) && discardedChars === 0,
          hasLater: (earlier ? true : page.next !== null) && discardedChars === 0,
          hasGaps: page.hasGaps, truncated: page.truncated, continuationBlocked: discardedChars > 0,
          retainedPrefixMissing: page.retainedPrefixMissing, error: null });
      } else {
        context = Object.freeze({ ...previous, status: "ready", direction,
          horizonId: page.horizonId, horizonSequence: page.horizonSequence,
          hasLater: previous.hasLater && BigInt(previous.lastId) < BigInt(page.horizonId),
          [earlier ? "hasEarlier" : "hasLater"]: false,
          hasGaps: previous.hasGaps || page.hasGaps,
          retainedPrefixMissing: page.retainedPrefixMissing, error: null });
      }
      dirty = true;
      return true;
    } catch (_) {
      if (!current()) return false;
      context = Object.freeze({ ...previous, status: "error", direction, error: batch.controller.signal.aborted
        ? "Context request timed out. The displayed capture was kept; retry when the server is available."
        : "Context could not be verified. The displayed capture was kept; retry or return to the selected segment if retained history changed." });
      dirty = true;
      return false;
    } finally {
      clearTimer(batch.timer);
      batch.controller.signal.removeEventListener("abort", onAbort);
      if (contextFlight === batch) contextFlight = null;
    }
  }

  if (initial !== null) {
    pane = initial.paneId;
    capture = initial.capture;
    history = initial.history;
    recent = initial.recent;
    captureProvenance = initial.paneUuid;
    expectedEpoch = initial.expectedEpoch;
    received = initial.cursor;
    receivedCursor = cursorFor(initial.resumeCursor, pane, true);
    receivedSequence = initial.sequence;
    segments = initial.segments;
    followFromSegment = initial.followFromSegment;
    gaps = initial.gapNotifications;
    gapScope = initial.gapScope;
    sequenceDiscontinuities = initial.sequenceDiscontinuities;
    sequenceRestarted = initial.sequenceRestarted;
    retainedPrefixMissing = initial.retainedPrefixMissing;
    discardedChars = initial.discardedChars;
    unanchored = initial.unanchored || (receivedCursor === null && !history && !recent);
    paused = initial.paused;
    terminal = initial.terminal;
    if (terminal) {
      status = initial.status;
      error = initial.error;
    } else if (capture !== null) status = "historical";
    else if (paused) status = "paused";
    for (const chunk of initial.chunks) append(chunk);
    initial = null;
    open();
  }
  return {
    // Copy one synchronous admission boundary. The pin owns its own stream,
    // timers and buffer, and immediately applies its smaller retention limits.
    forkLive(limits = {}) {
      if (pane === null || capture !== null || suspended) throw new Error("no active pane output to pin");
      return makePaneOutput({ ...options, maxChars: limits.maxChars, maxChunks: limits.maxChunks },
        { ...snapshot(), chunks });
    },
    // This exact segment was already admitted and redacted in this session.
    // Copy its frozen identity and bounded text; the second view owns no
    // connection until an explicit context, re-read or follow action.
    forkCapture(limits = {}) {
      if (capture === null || status !== "historical" || suspended || context?.pageLoaded) {
        throw new Error("no admitted historical segment to copy");
      }
      return makePaneOutput({ ...options, maxChars: limits.maxChars, maxChunks: limits.maxChunks },
        { ...snapshot(), chunks });
    },
    // A new explicit selection is a new identity boundary, even for the same
    // numeric pane. Navigation elsewhere must not silently call this method.
    select(paneId, { retainedHistory = false, recentHistory = false, paneUuid = null, epoch = null } = {}) {
      const selected = unsigned(paneId, U64_MAX);
      if (selected === null) throw new Error("invalid pane id");
      if (retainedHistory && recentHistory) throw new Error("choose one history window");
      if (paneUuid !== null && (typeof paneUuid !== "string" || paneUuid.length !== 32 || !/^[0-9a-f]{32}$/.test(paneUuid))) {
        throw new Error("invalid pane capture identity");
      }
      if (epoch !== null && (paneUuid === null || typeof epoch !== "string" || epoch.length !== 32 || !/^[0-9a-f]{32}$/.test(epoch))) {
        throw new Error("invalid capture database epoch");
      }
      startSelection(selected, retainedHistory, null, recentHistory, paneUuid, epoch);
    },
    // Search results identify a capture, not a current pane attachment. Keep
    // every identity as an exact decimal string; validate before retiring the
    // current view so malformed or obsolete UI actions cannot retarget it.
    selectCapture(hit) {
      const target = {
        paneId: unsigned(hit?.paneId, U64_MAX),
        segmentId: unsigned(hit?.segmentId, I64_MAX),
        capturedAt: unsigned(hit?.capturedAt, I64_MAX),
        contentLength: unsigned(hit?.contentLength, U64_MAX),
      };
      const boundary = cursorFor(hit?.captureCursor, target.paneId, true);
      if (Object.values(target).some((value) => value === null) || target.segmentId === "0"
          || boundary === null || boundary.paneUuid !== null
          || BigInt(boundary.segment) !== BigInt(target.segmentId) - 1n) {
        throw new Error("invalid capture identity");
      }
      // Search/context anchors remain v2. The confirmed SSE read upgrades its
      // separate received cursor to v3 without rewriting that HTTP identity.
      target.captureCursor = boundary.token;
      if (hit.paneUuid !== undefined) {
        if (typeof hit.paneUuid !== "string" || hit.paneUuid.length !== 32 || !/^[0-9a-f]{32}$/.test(hit.paneUuid)) throw new Error("invalid capture identity");
        target.paneUuid = hit.paneUuid;
      }
      startSelection(target.paneId, true, Object.freeze(target));
    },
    // An explicit new action turns a completed one-segment read into a
    // read-only stream. Keep its admitted epoch, segment and per-pane sequence
    // together: opening by numeric pane alone would skip intervening output.
    // A capture without a recorded UUID (output stored before capture
    // provenance, or a distributed remote pane) cannot be told apart from a
    // terminal that later reuses its pane ID, so it is not followed.
    followCapture() {
      if (status !== "historical" || capture === null || suspended || captureProvenance === null
          || contextFlight !== null || context !== null
          || receivedCursor?.segment !== capture.segmentId || receivedSequence === null) return false;
      followFromSegment = capture.segmentId;
      capture = null;
      context = null;
      open();
      return true;
    },
    // Neither direction advances the saved SSE cursor or starts a stream.
    loadEarlier() { return loadContext("earlier"); },
    loadLater() { return loadContext("later"); },
    cancelContext() {
      if (contextFlight === null) return;
      retire();
      dirty = true;
    },
    returnToCapture() {
      if (capture === null || suspended || context === null) return false;
      const target = Object.freeze({ ...capture, paneUuid: captureProvenance });
      startSelection(target.paneId, true, target);
      return true;
    },
    pause() {
      if (pane === null || terminal || paused || capture !== null) return;
      retire();
      paused = true;
      status = "paused";
      dirty = true;
    },
    resume() {
      if (pane === null || terminal || !paused || capture !== null) return;
      paused = false;
      if (received === null && !history) unanchored = true;
      status = suspended ? "suspended" : "connecting";
      dirty = true;
      open();
    },
    suspend() {
      if (suspended) return;
      // A hidden page holds no connection. An unfinished historical read
      // stays pending ("loading"), and restore requests the same capture
      // again with a new deadline; nothing else can retry a pinned one.
      retire();
      suspended = true;
      if (pane !== null && capture === null && !terminal) status = paused ? "paused" : "suspended";
      dirty = true;
    },
    restore() {
      if (!suspended) return;
      suspended = false;
      if (pane !== null && capture === null && !terminal && !paused && received === null && !history && !recent) unanchored = true;
      if (pane !== null && capture === null && !terminal) status = paused ? "paused" : "connecting";
      dirty = true;
      open();
    },
    close() {
      retire();
      pane = null;
      capture = null;
      followFromSegment = null;
      captureProvenance = null;
      expectedEpoch = null;
      capturePending = false;
      context = null;
      received = null;
      receivedCursor = null;
      receivedSequence = null;
      segments = Object.freeze([]);
      sequenceDiscontinuities = 0;
      sequenceRestarted = retainedPrefixMissing = false;
      chunks = [];
      chars = 0;
      text = "";
      textDirty = false;
      error = null;
      terminal = false;
      paused = history = recent = unanchored = false;
      gaps = discardedChars = 0;
      gapScope = null;
      status = "closed";
      dirty = true;
    },
    snapshot,
    // The UI consumes at most one snapshot per animation frame, rather than
    // rebuilding the whole DOM for every chunk in an output flood.
    takeUpdate() {
      if (!dirty) return null;
      dirty = false;
      return snapshot();
    },
  };
}

function captureTarget(state) {
  return state.capture && state.paneUuid
    ? { ...state.capture, paneUuid: state.paneUuid }
    : state.capture;
}

function outputNotices(state, holdingSelection) {
  const notices = [];
  if (holdingSelection) notices.push("Output is paused to keep selected text stable. Clear the selection to show any newer received text; Resume continues the stream.");
  if (state.discardedChars) notices.push(state.capture !== null
    ? state.context?.pageLoaded ? "This context page exceeds the view limit; only its bounded suffix is shown."
      : "This captured segment exceeds the view limit; only its bounded suffix is shown."
    : "Older text was discarded from this bounded view.");
  if (state.gapNotifications) notices.push(`${state.gapNotifications} capture-gap or bus-lag notifications; continuity is not guaranteed.`);
  if (state.gapScope === "unavailable") notices.push("Capture-loss history is unavailable for this capture; gaps between stored segments are still checked.");
  if (state.sequenceDiscontinuities) notices.push(`${state.sequenceDiscontinuities} stored capture sequence discontinuities detected; output between retained segments may be missing. Load retained history to recover what remains.`);
  if (state.sequenceRestarted) notices.push("Capture sequence restarted or moved backwards; this view may span different capture histories.");
  if (state.retainedPrefixMissing) notices.push("Retained history starts after the beginning of capture; earlier output is unavailable in this view.");
  if (state.unanchored) notices.push("Reconnected before a received cursor existed; earlier output may be missing. Load retained history to recover what remains.");
  if (state.context?.status === "loading") notices.push(`Loading ${state.context.direction} output. The displayed capture is kept until the next page is verified.`);
  if (state.context?.continuationBlocked) notices.push("Context navigation stopped because this view discarded part of the page. Return to the selected segment to avoid skipping unshown output.");
  else {
    if (state.context?.hasEarlier === false) notices.push("No earlier retained output; the original beginning of this capture is not verified.");
    if (state.context?.hasLater === false) notices.push("Reached this history view's retained boundary. Return to the selected segment to start a fresh read or follow new captures.");
  }
  if (state.context?.truncated) notices.push("A captured segment exceeded the context byte limit; only part of its redacted text is shown. This context is incomplete.");
  if (state.context?.hasGaps) notices.push("The context contains capture gaps; adjacent displayed text may not be continuous.");
  if (state.context?.retainedPrefixMissing) notices.push("The beginning of this capture history is unavailable in retained storage.");
  if (state.context?.error) notices.push(state.context.error);
  if (state.error) notices.push(state.error);
  return notices;
}

// Bind native, accessible controls to the same controller exercised by tests.
// The selected fleet row is sampled only on an explicit Open action. No pane
// title or capture content is interpreted as markup, a link, or a VT command.
export function mountPaneOutput({
  document: doc = globalThis.document,
  apiRoot,
  getSelectedPane,
  restoreFocus,
  onPin = () => {},
  onSearchCapture = null,
  onOpen = () => {},
  readBody = null,
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
  BlobImpl = globalThis.Blob,
  createObjectURL = globalThis.URL?.createObjectURL?.bind(globalThis.URL),
  revokeObjectURL = globalThis.URL?.revokeObjectURL?.bind(globalThis.URL),
  output = createPaneOutput({ apiRoot }),
} = {}) {
  const listeners = createListenerScope();
  let disposed = false;
  const element = (id) => {
    const node = doc.getElementById(id);
    if (!node) throw new Error(`missing output control: ${id}`);
    return node;
  };
  const workspace = element("workspace");
  const panel = element("pane-output");
  const title = element("pane-output-title");
  const statusLine = element("pane-output-status");
  const warnings = element("pane-output-warnings");
  const transcript = element("pane-output-text");
  const follow = element("pane-output-follow");
  const pause = element("pane-output-pause");
  const historyButton = element("pane-output-history");
  const recentButton = element("pane-output-recent");
  const earlierButton = element("pane-output-earlier");
  const laterButton = element("pane-output-later");
  const contextCancel = element("pane-output-context-cancel");
  const anchorButton = element("pane-output-anchor");
  const closeButton = element("pane-output-close");
  const pinButton = element("pane-output-pin");
  const openButton = element("pane-output-open");
  const attachLink = element("pane-output-attach-link");
  let displayedLink = null;
  const paneInput = element("pane-output-id");
  const paneForm = element("pane-output-form");
  const paneSubmit = element("pane-output-submit");
  const hint = element("pane-output-hint");
  const search = element("pane-output-search");
  const findForm = element("pane-output-find-form");
  const searchCapture = element("pane-output-search-capture");
  const previous = element("pane-output-previous");
  const findStatus = element("pane-output-find-status");
  const canvas = element("terminal");
  let formPaneUuid = null;
  let formEpoch = null;
  let matchAt = -1;
  let matchQuery = "";
  let matchText = "";
  // Whether the last render kept the displayed text for a selection.
  let heldSelection = false;
  const setText = (node, value) => {
    // Avoid repeating live-region announcements on every output frame.
    if (node.textContent !== value) node.textContent = value;
  };
  const captureExport = mountCaptureExport({
    document: doc, getState: () => output.snapshot(), readBody,
    decodeContext: decodeCaptureContext, setTimer, clearTimer,
    BlobImpl, createObjectURL, revokeObjectURL,
  });

  function render(force = false) {
    if (disposed) return;
    // Export progresses independently of the selected text and replay cursor.
    captureExport.render();
    let state = output.takeUpdate() ?? (force ? output.snapshot() : null);
    if (!state) return;
    const opened = state.paneId !== null;
    const historical = state.capture !== null;
    const fragment = paneLinkFragment(state);
    searchCapture.disabled = !onSearchCapture || state.suspended || fragment === null || BigInt(state.paneId) > I64_MAX;
    if (fragment !== displayedLink) {
      displayedLink = fragment;
      attachLink.hidden = fragment === null;
      if (fragment === null) attachLink.removeAttribute("href");
      else {
        attachLink.setAttribute("href", fragment);
        setText(attachLink, historical ? "Open selected segment in new tab" : "Open live capture in new tab");
        attachLink.title = historical ? "Open this exact historical segment if it is still retained."
          : "Open the latest 32 retained segments of this capture and follow new output.";
      }
    }
    const holdingSelection = opened && !historical
      && transcript.selectionStart !== transcript.selectionEnd;
    heldSelection = holdingSelection;
    if (holdingSelection) {
      // The displayed buffer can lag an admitted frame. Preserve the exact
      // selected text even if that frame already evicted its prefix; offsets
      // into the newer bounded buffer would identify different diagnostics.
      output.pause();
      state = output.takeUpdate() ?? state;
      follow.checked = false;
    }
    panel.hidden = !opened;
    workspace.dataset.outputOpen = String(opened);
    setText(title, historical ? state.context?.pageLoaded ? `Pane ${state.paneId} — captured context`
      : `Pane ${state.paneId} — captured segment ${state.capture.segmentId}`
      : opened ? `Pane ${state.paneId} — captured output` : "Captured output");
    const captureStatus = state.context?.pageLoaded
      ? `Captured segments ${state.context.firstId}–${state.context.lastId} · selected segment ${state.capture.segmentId} · retained boundary ${state.context.horizonId}`
      : state.status === "historical" ? "Historical capture loaded"
      : state.status === "loading" ? "Loading historical capture" : "Historical capture unavailable";
    const streamStart = state.followFromSegment !== null ? `from captured segment ${state.followFromSegment}`
      : state.history ? "following retained history" : state.recent
        ? `latest ${RECENT_SEGMENTS} retained segments and new output` : "new output since opening";
    setText(statusLine, historical ? `${captureStatus} · read-only · not following a current pane`
      : opened ? `${state.status} · read-only · ${streamStart}` : "");
    setText(historyButton, historical ? "Follow captured output from here" : "Load retained history");
    const unidentified = historical && state.status === "historical" && !state.captureIdentified;
    const historyTitle = state.context !== null
      ? "Return to the selected segment before following its subsequent captures."
      : unidentified
      ? "This capture has no recorded capture identity, so later output could come from another terminal that reused the pane ID."
      : historical
        ? "Read subsequent captures for this pane, starting after the displayed segment."
        : "Replace this view by replaying retained history from the beginning; large histories may take time.";
    if (historyButton.title !== historyTitle) historyButton.title = historyTitle;
    historyButton.disabled = historical && (state.status !== "historical" || state.suspended || unidentified
      || state.context !== null);
    earlierButton.hidden = !historical;
    laterButton.hidden = !historical;
    const contextUnavailable = !historical || state.status !== "historical" || state.suspended
      || !state.captureIdentified || !state.contextAvailable || state.context?.status === "loading" || state.context?.continuationBlocked;
    earlierButton.disabled = Boolean(contextUnavailable || state.context?.hasEarlier === false);
    laterButton.disabled = Boolean(contextUnavailable || state.context?.hasLater === false);
    contextCancel.hidden = state.context?.status !== "loading";
    contextCancel.disabled = contextCancel.hidden || state.suspended;
    anchorButton.hidden = !historical || state.context === null;
    anchorButton.disabled = anchorButton.hidden || state.suspended;
    recentButton.hidden = historical || state.followFromSegment !== null;
    recentButton.disabled = recentButton.hidden || state.suspended || !opened;
    pinButton.disabled = !opened || state.suspended || (historical && (state.status !== "historical" || state.context?.pageLoaded));
    setText(pinButton, historical ? "Pin this capture" : "Pin pane output");
    follow.disabled = historical;
    pause.disabled = historical || state.terminal;
    setText(pause, state.paused ? "Resume" : "Pause");
    pause.setAttribute("aria-pressed", String(state.paused));
    const notices = outputNotices(state, holdingSelection);
    setText(warnings, notices.join(" "));
    warnings.hidden = notices.length === 0;
    if (!holdingSelection && transcript.value !== state.text) {
      const scrollTop = transcript.scrollTop;
      const selectionStart = transcript.selectionStart;
      const selectionEnd = transcript.selectionEnd;
      transcript.value = state.text;
      if (follow.checked) transcript.scrollTop = transcript.scrollHeight;
      else {
        transcript.setSelectionRange(Math.min(selectionStart, state.text.length), Math.min(selectionEnd, state.text.length));
        transcript.scrollTop = scrollTop;
      }
      matchAt = -1;
      findStatus.textContent = "";
    }
  }

  function presentSelection(message, followLive) {
    // A pinned fork can share the exact capture object. Replacing its owner
    // still retires downloads and in-flight reads from the previous inspector.
    captureExport.clear();
    onOpen();
    transcript.setSelectionRange(0, 0);
    const state = output.snapshot();
    fillPaneForm(state.paneId, state.paneUuid, state.expectedEpoch);
    hint.textContent = message;
    follow.checked = followLive;
    search.value = "";
    matchAt = -1;
    matchQuery = matchText = "";
    findStatus.textContent = "";
    render();
    if (!followLive) transcript.scrollTop = 0;
    transcript.focus();
  }

  function show(paneId, options) {
    if (disposed) return;
    try {
      output.select(paneId, options);
    } catch (_) {
      hint.textContent = "Choose a pane or enter a valid unsigned pane ID.";
      return;
    }
    presentSelection("Output stays on this pane until you explicitly open another.", true);
  }

  function openPinned(source) {
    if (disposed) return false;
    const state = source.snapshot();
    if (state.paneId === null || state.suspended) return false;
    if (state.capture !== null) {
      // A context page or clipped tile no longer contains the whole admitted
      // segment. The normal exact read can recover it within inspector limits.
      if (state.status !== "historical" || state.context?.pageLoaded || state.discardedChars) {
        return openCapture(captureTarget(state));
      }
      const historical = source.forkCapture();
      output.close();
      output = historical;
      presentSelection("Showing the historical segment retained by this pin.", false);
      return true;
    }
    // Retire the old inspector before opening the replacement. Three tiles,
    // the inspector and the fleet feed still use at most five subscriptions.
    output.close();
    output = source.forkLive();
    presentSelection("Inspecting the pinned pane at its saved replay position.", !state.paused && !state.terminal);
    return true;
  }

  function fillPaneForm(paneId, paneUuid = null, epoch = null) {
    if (disposed) return;
    paneInput.value = paneId;
    formPaneUuid = paneUuid;
    formEpoch = epoch;
  }

  function openCapture(hit) {
    if (disposed) return false;
    try {
      output.selectCapture(hit);
    } catch (_) {
      hint.textContent = "The search result has an invalid capture identity. Search again.";
      return false;
    }
    presentSelection("Showing one historical capture. Load earlier or later output to browse nearby captures, or follow captured output from here.", false);
    return true;
  }

  function openLinkedCapture(fragment) {
    if (disposed) return false;
    const target = paneLinkTarget(fragment);
    if (!target) {
      hint.textContent = "Invalid pane link. Choose a verified pane or enter a pane ID.";
      return false;
    }
    if (target.captureCursor) return openCapture(target);
    show(target.paneId, { paneUuid: target.paneUuid, epoch: target.epoch, recentHistory: true });
    return true;
  }

  function openSelected() {
    if (disposed) return;
    let target;
    try { target = getSelectedPane(); } catch (_) { /* finite hint below */ }
    openRegisteredPane(target);
  }

  function openRegisteredPane(target, recentHistory = false) {
    if (disposed) return;
    if (typeof target?.paneId !== "string" || typeof target.paneUuid !== "string"
        || !/^[0-9a-f]{32}$/.test(target.paneUuid)) {
      hint.textContent = "Select a pane with a verified capture identity, search captured history, or enter a numeric pane ID explicitly.";
      return;
    }
    show(target.paneId, { paneUuid: target.paneUuid, recentHistory });
  }

  function close(returnFocus = true) {
    if (disposed) return;
    transcript.setSelectionRange(0, 0);
    output.close();
    captureExport.clear();
    matchAt = -1;
    matchQuery = matchText = "";
    search.value = "";
    findStatus.textContent = "";
    hint.textContent = "Captured output is read-only; no keys are sent to a pane.";
    render();
    if (returnFocus) {
      if (restoreFocus) restoreFocus();
      else canvas.focus();
    }
  }

  function find(backward = false) {
    const query = search.value;
    if (!query || query.length > 256) {
      findStatus.textContent = "Enter 1–256 characters to find.";
      return;
    }
    // Freeze admission while selecting text so subsequent output cannot move
    // the match. Resume is explicit and uses the last received segment cursor.
    output.pause();
    follow.checked = false;
    render();
    const currentText = transcript.value;
    const same = query === matchQuery && currentText === matchText;
    let found;
    if (backward) {
      const start = same && matchAt >= 0 ? matchAt - 1 : currentText.length;
      found = start < 0 ? -1 : currentText.lastIndexOf(query, start);
      if (found < 0) found = currentText.lastIndexOf(query);
    } else {
      found = currentText.indexOf(query, same && matchAt >= 0 ? matchAt + query.length : 0);
      if (found < 0) found = currentText.indexOf(query);
    }
    matchAt = found;
    matchQuery = query;
    matchText = currentText;
    const historical = output.snapshot().capture !== null;
    findStatus.textContent = found < 0 ? `Not found in retained text.${historical ? "" : " Stream paused."}`
      : historical ? "Match selected in this historical capture."
        : "Match selected. Stream paused; Resume continues from the received cursor.";
    if (found >= 0) {
      transcript.focus();
      transcript.setSelectionRange(found, found + query.length);
    }
  }

  openButton.disabled = paneInput.disabled = paneSubmit.disabled = false;
  listeners.listen(openButton, "click", openSelected);
  listeners.listen(paneInput, "input", () => { formPaneUuid = null; formEpoch = null; });
  listeners.listen(paneForm, "submit", (event) => {
    event.preventDefault();
    show(paneInput.value.trim(), { paneUuid: formPaneUuid, epoch: formEpoch });
  });
  listeners.listen(pause, "click", () => {
    if (output.snapshot().paused) {
      transcript.setSelectionRange(transcript.selectionEnd, transcript.selectionEnd);
      output.resume();
    } else output.pause();
    render();
  });
  listeners.listen(historyButton, "click", () => {
    const state = output.snapshot();
    if (state.capture !== null) {
      if (!output.followCapture()) return;
      captureExport.clear();
      transcript.setSelectionRange(transcript.selectionEnd, transcript.selectionEnd);
      follow.checked = true;
      hint.textContent = "Following captured output after the selected segment.";
      render();
    } else if (state.paneId !== null) show(state.paneId, { retainedHistory: true, paneUuid: state.paneUuid, epoch: state.expectedEpoch });
  });
  listeners.listen(recentButton, "click", () => {
    const state = output.snapshot();
    if (state.paneId !== null && !recentButton.disabled) show(state.paneId, { recentHistory: true, paneUuid: state.paneUuid, epoch: state.expectedEpoch });
  });
  function navigateContext(direction) {
    if ((direction === "earlier" ? earlierButton : laterButton).disabled) return;
    captureExport.clear();
    const selected = output.snapshot().capture;
    transcript.setSelectionRange(0, 0);
    const pending = direction === "earlier" ? output.loadEarlier() : output.loadLater();
    render();
    void pending.then((loaded) => {
      if (disposed || output.snapshot().capture !== selected) return;
      if (loaded) transcript.setSelectionRange(0, 0);
      render();
      if (loaded) transcript.scrollTop = 0;
    });
  }
  listeners.listen(earlierButton, "click", () => navigateContext("earlier"));
  listeners.listen(laterButton, "click", () => navigateContext("later"));
  listeners.listen(contextCancel, "click", () => { output.cancelContext(); render(); });
  listeners.listen(anchorButton, "click", () => {
    if (!anchorButton.disabled && output.returnToCapture()) {
      presentSelection("Reading the selected historical segment again.", false);
    }
  });
  listeners.listen(closeButton, "click", close);
  listeners.listen(pinButton, "click", () => {
    const state = output.snapshot();
    if (state.paneId === null || state.suspended || (state.capture !== null
        && (state.status !== "historical" || state.context?.pageLoaded))) return;
    onPin({ paneId: state.paneId, paneUuid: state.paneUuid, capture: captureTarget(state),
      forkLive: state.capture === null ? output.forkLive : null,
      forkCapture: state.capture !== null ? output.forkCapture : null });
  });
  listeners.listen(follow, "change", () => {
    if (follow.checked) {
      transcript.setSelectionRange(transcript.selectionEnd, transcript.selectionEnd);
      render(true);
      transcript.scrollTop = transcript.scrollHeight;
    }
  });
  // Native selection/copy owns the displayed text until the selection is
  // cleared. Also check it in render() in case a frame precedes these events.
  // Browsers fire select only when text becomes selected: a click or key
  // that clears the selection fires selectionchange, pointerup or keyup
  // instead. Re-render on those only while a selection exists or was held,
  // so caret moves during live following cost nothing.
  const selectionMayHaveChanged = () => {
    if (heldSelection || transcript.selectionStart !== transcript.selectionEnd) render(true);
  };
  for (const type of ["select", "selectionchange", "pointerup", "keyup"]) {
    listeners.listen(transcript, type, selectionMayHaveChanged);
  }
  listeners.listen(transcript, "scroll", () => {
    if (transcript.scrollHeight - transcript.scrollTop - transcript.clientHeight > 8) follow.checked = false;
  });
  listeners.listen(searchCapture, "click", () => {
    const state = output.snapshot();
    if (disposed || !onSearchCapture || state.suspended || searchCapture.disabled) return;
    const target = paneLinkTarget(paneLinkFragment(state));
    if (target !== null) onSearchCapture(target, search.value);
  });
  listeners.listen(findForm, "submit", (event) => { event.preventDefault(); find(); });
  listeners.listen(previous, "click", () => find(true));
  listeners.listen(panel, "keydown", (event) => {
    if (event.key === "Escape") { event.preventDefault(); close(); }
  });
  render();
  return {
    render, openSelected, openRegisteredPane, openCapture, openPinned, openLinkedCapture, fillPaneForm, close,
    suspend() { if (!disposed) { output.suspend(); captureExport.suspend(); render(); } },
    restore() { if (!disposed) { output.restore(); captureExport.restore(); render(); } },
    dispose() {
      if (disposed) return;
      listeners.dispose();
      close(false);
      captureExport.dispose();
      disposed = true;
    },
  };
}

// A small, session-owned watchboard for comparing captured output. Each tile
// uses the same epoch-fenced SSE owner as the inspector. Pins are deliberately
// memory-only: a numeric capture pane ID is not a durable live-pane identity.
// Three pins plus the inspector and fleet feed own at most five SSE connections
// in this tab, leaving an HTTP/1 origin connection for session checks and
// ordinary reads. The host shares five stream slots across viewer tabs when
// Web Locks are available. Older/insecure contexts retain the per-tab limit.
// Each pin retains at most 128 Ki UTF-16 units; no preferences or data persist.
export function mountPinnedOutputs({
  document: doc = globalThis.document,
  apiRoot,
  createOutput = () => createPaneOutput({ apiRoot, maxChars: 128 * 1024, maxChunks: 1024 }),
  onInspect = null,
  onInspectSegment = null,
} = {}) {
  const listeners = createListenerScope();
  const workspace = doc.getElementById("workspace");
  const board = doc.getElementById("pinned-output");
  const title = doc.getElementById("pinned-output-title");
  const status = doc.getElementById("pinned-output-status");
  const grid = doc.getElementById("pinned-output-grid");
  const clear = doc.getElementById("pinned-output-clear");
  const pinButton = doc.getElementById("pane-output-pin");
  if ([workspace, board, title, status, grid, clear, pinButton].some((node) => !node)) {
    throw new Error("missing pinned output controls");
  }
  const cards = new Map();
  const limit = 3;
  let suspended = true;
  let disposed = false;
  let focused = null;
  let nextId = 0;
  const text = (node, value) => { if (node.textContent !== value) node.textContent = value; };
  const make = (tag, className, value) => {
    const node = doc.createElement(tag);
    if (className) node.className = className;
    if (value !== undefined) node.textContent = value;
    if (tag === "button") node.type = "button";
    return node;
  };
  const activity = doc.getElementById("pinned-activity");
  const filter = doc.getElementById("pinned-activity-filter");
  const list = doc.getElementById("pinned-activity-list");
  const count = doc.getElementById("pinned-activity-count");
  const inspectSegment = doc.getElementById("pinned-activity-inspect");
  let activityDirty = true;
  let visible = new Map();
  const clock = new Intl.DateTimeFormat(undefined, { dateStyle: "short", timeStyle: "medium" });
  function renderActivity() {
    if (!activityDirty) return;
    activityDirty = false;
    const selected = list.value;
    const scrollTop = list.scrollTop;
    const matches = new Map();
    if (activity.open && !disposed && !suspended && cards.size) {
      const rows = [...cards.values()].flatMap(card => card.segments ?? []);
      rows.sort((a, b) => {
        for (const field of ["capturedAt", "segmentId"]) {
          if (a[field] !== b[field]) return BigInt(a[field]) > BigInt(b[field]) ? -1 : 1;
        }
        return 0;
      });
      for (const row of rows) {
        if (!row.preview.includes(filter.value)) continue;
        const key = row.captureCursor + "/" + row.paneUuid;
        const prior = visible.get(key);
        let option = prior?.option;
        if (prior?.row !== row) {
          const date = new Date(Number(row.capturedAt));
          const stamp = Number.isNaN(date.getTime()) ? row.capturedAt + " ms" : clock.format(date);
          option = make("option", "",
            `${stamp} · Pane ${row.paneId} · #${row.segmentId} · ${row.preview}${row.clipped ? "…" : ""}`);
          option.value = key;
        }
        matches.set(key, { row, option });
      }
      text(count, matches.size ? `${matches.size} of ${rows.length} captured segments` :
        rows.length ? "No matching previews." : "Waiting for identified output from pinned panes.");
    } else {
      text(count, "");
    }
    visible = matches;
    list.replaceChildren(...[...matches.values()].map(entry => entry.option));
    list.value = matches.has(selected) ? selected : "";
    list.scrollTop = scrollTop;
    inspectSegment.disabled = !onInspectSegment || !matches.has(list.value);
  }
  function updateActivity() { activityDirty = true; renderActivity(); }
  listeners.listen(activity, "toggle", updateActivity);
  listeners.listen(filter, "input", updateActivity);
  listeners.listen(list, "change", () => { inspectSegment.disabled = !onInspectSegment || !visible.has(list.value); });
  listeners.listen(inspectSegment, "click", () => {
    if (activity.open && !suspended && !disposed && visible.has(list.value)) onInspectSegment?.(visible.get(list.value).row);
  });
  const restoreControlFocus = () => {
    // The inspector may have been closed while its pins keep running. Never
    // return focus to a control inside that now-hidden panel.
    const target = doc.getElementById("pane-output").hidden
      ? doc.getElementById("pane-output-id") : pinButton;
    target.focus();
  };
  function layout() {
    if (!cards.size) { activity.open = false; filter.value = ""; }
    updateActivity();
    board.hidden = cards.size === 0;
    workspace.dataset.pinsOpen = String(cards.size > 0);
    workspace.dataset.pinnedFocus = String(focused !== null);
    text(title, `Pinned output (${cards.size}/${limit})`);
    clear.disabled = cards.size === 0 || suspended || disposed;
    for (const [key, card] of cards) {
      card.panel.hidden = focused !== null && focused !== key;
      text(card.focus, focused === key ? "Show all panes" : "Focus pane");
      card.focus.setAttribute("aria-pressed", String(focused === key));
    }
  }
  function remove(key) {
    const card = cards.get(key);
    if (!card) return;
    card.listeners.dispose();
    card.output.close();
    card.transcript.value = "";
    card.panel.remove();
    cards.delete(key);
    if (focused === key) focused = null;
    text(status, cards.size ? "Removed the pinned view. Other captures keep their own position." : "");
    layout();
    if (!suspended && !disposed) {
      const next = cards.values().next().value;
      if (next) next.focus.focus();
      else restoreControlFocus();
    }
  }
  function clearAll() {
    for (const card of cards.values()) {
      card.listeners.dispose();
      card.output.close();
      card.transcript.value = "";
      card.panel.remove();
    }
    cards.clear();
    focused = null;
    text(status, "");
    layout();
  }
  listeners.listen(clear, "click", () => {
    if (suspended || disposed) return;
    clearAll();
    restoreControlFocus();
  });

  function pin({ paneId, paneUuid = null, capture = null, forkLive = null, forkCapture = null } = {}) {
    if (suspended || disposed) return false;
    const pane = unsigned(paneId, U64_MAX);
    if (pane === null || (capture !== null && capture?.paneId !== pane)) {
      text(status, "Choose a valid captured pane before pinning.");
      return false;
    }
    const key = capture === null ? `pane:${pane}:${paneUuid ?? "all"}` : `capture:${capture.captureCursor}`;
    const existing = cards.get(key);
    if (existing) {
      focused = null;
      // A capture that timed out or failed has nothing to preserve, and its
      // tile has no retry control, so pinning it again reads it again.
      const retry = capture !== null && existing.output.snapshot().status === "unavailable";
      if (retry) {
        try {
          existing.output.selectCapture(capture);
        } catch (_) {
          text(status, "The capture could not be pinned. Open the pane or search for that capture again.");
          return false;
        }
        existing.render(true);
      }
      layout();
      text(status, retry ? "Reading that pinned capture again."
        : "That view is already pinned. Its capture history and position were preserved.");
      existing.transcript.focus();
      return true;
    }
    if (cards.size >= limit) {
      text(status, "Three views are already pinned. Remove one before adding another.");
      clear.focus();
      return false;
    }
    let output;
    try {
      if (capture !== null && forkCapture) {
        output = forkCapture({ maxChars: 128 * 1024, maxChunks: 1024 });
      } else if (capture === null && forkLive) {
        output = forkLive({ maxChars: 128 * 1024, maxChunks: 1024 });
      } else {
        output = createOutput();
        if (capture === null) output.select(pane, { paneUuid });
        else output.selectCapture(capture);
      }
    } catch (_) {
      output?.close();
      text(status, "The capture could not be pinned. Open the pane or search for that capture again.");
      return false;
    }
    const panel = make("section", "pinned-output-card");
    const cardListeners = createListenerScope();
    const controls = make("div", "output-toolbar");
    const heading = make("h3", "", capture === null ? `Pane ${pane}` : `Pane ${pane} · segment ${capture.segmentId}`);
    heading.id = `pinned-output-heading-${++nextId}`;
    panel.setAttribute("aria-labelledby", heading.id);
    const focus = make("button", "", "Focus pane");
    const removeButton = make("button", "", "Remove");
    removeButton.setAttribute("aria-label", `Remove pinned output for pane ${pane}`);
    controls.append(heading, focus, removeButton);
    const inspect = make("button", "", capture === null ? "Open in inspector" : "Inspect original segment");
    if (onInspect) controls.append(inspect);
    const actions = make("div", "output-toolbar");
    const pause = make("button", "", "Pause");
    const history = make("button", "", "Load retained history");
    const recentOutput = make("button", "", "Load recent output");
    recentOutput.title = `Show the latest ${RECENT_SEGMENTS} retained segments for this pane ID, then follow new output.`;
    const followLabel = make("label", "", "");
    const follow = make("input");
    follow.type = "checkbox";
    follow.checked = capture === null;
    followLabel.append(follow, make("span", "", " Follow output"));
    const earlier = make("button", "", "Load earlier output");
    const later = make("button", "", "Load later output");
    const contextCancel = make("button", "", "Cancel context request");
    const anchor = make("button", "", "Return to selected segment");
    actions.append(pause, recentOutput, history, followLabel, earlier, later, contextCancel, anchor);
    const stateLine = make("p", "pinned-output-state");
    stateLine.setAttribute("role", "status");
    const warnings = make("p", "pinned-output-warnings");
    warnings.setAttribute("role", "status");
    const transcript = make("textarea", "pinned-output-text");
    transcript.readOnly = true;
    transcript.spellcheck = false;
    transcript.wrap = "off";
    transcript.setAttribute("aria-label", capture === null
      ? `Pinned captured output for pane ${pane}, read-only`
      : `Pinned captured segment ${capture.segmentId} for pane ${pane}, read-only`);
    panel.append(controls, stateLine, actions, warnings, transcript);
    let heldSelection = false;
    const current = () => !disposed && cards.get(key)?.output === output;
    function render(force = false) {
      if (!current()) return;
      let state = output.takeUpdate() ?? (force ? output.snapshot() : null);
      if (!state) return;
      const card = cards.get(key);
      if (state.segments !== card.segments) {
        card.segments = state.segments;
        activityDirty = true;
      }
      const historical = state.capture !== null;
      const holdingSelection = !historical && transcript.selectionStart !== transcript.selectionEnd;
      heldSelection = holdingSelection;
      if (holdingSelection) {
        output.pause();
        state = output.takeUpdate() ?? state;
        follow.checked = false;
      }
      text(stateLine, historical ? state.context?.pageLoaded
        ? `Captured segments ${state.context.firstId}–${state.context.lastId} · selected segment ${state.capture.segmentId} · retained boundary ${state.context.horizonId} · read-only`
        : `${state.status} · one historical capture · read-only`
        : `${state.status} · read-only · ${state.followFromSegment !== null ? `from captured segment ${state.followFromSegment}`
          : state.history ? "following retained history" : state.recent
          ? `latest ${RECENT_SEGMENTS} retained segments and new output` : "captured output"}`);
      text(pause, state.paused ? "Resume" : "Pause");
      pause.setAttribute("aria-pressed", String(state.paused));
      pause.disabled = historical || state.terminal || suspended;
      history.disabled = historical || suspended;
      history.hidden = historical;
      recentOutput.disabled = historical || suspended;
      recentOutput.hidden = historical;
      follow.disabled = historical || suspended;
      earlier.hidden = !historical;
      later.hidden = !historical;
      const contextUnavailable = !historical || state.status !== "historical" || suspended
        || !state.captureIdentified || !state.contextAvailable || state.context?.status === "loading" || state.context?.continuationBlocked;
      earlier.disabled = Boolean(contextUnavailable || state.context?.hasEarlier === false);
      later.disabled = Boolean(contextUnavailable || state.context?.hasLater === false);
      contextCancel.hidden = state.context?.status !== "loading";
      contextCancel.disabled = contextCancel.hidden || suspended;
      anchor.hidden = !historical || state.context === null;
      anchor.disabled = anchor.hidden || suspended;
      focus.disabled = removeButton.disabled = inspect.disabled = suspended;
      const notices = outputNotices(state, holdingSelection);
      text(warnings, notices.join(" "));
      warnings.hidden = notices.length === 0;
      if (!holdingSelection && transcript.value !== state.text) {
        const scrollTop = transcript.scrollTop;
        transcript.value = state.text;
        if (follow.checked) transcript.scrollTop = transcript.scrollHeight;
        else transcript.scrollTop = scrollTop;
      }
    }
    cardListeners.listen(inspect, "click", () => {
      if (current() && !suspended) onInspect?.(output);
    });
    cards.set(key, { output, panel, transcript, focus, render, listeners: cardListeners });
    grid.append(panel);
    focused = null;
    cardListeners.listen(focus, "click", () => {
      if (!current() || suspended) return;
      focused = focused === key ? null : key;
      layout();
      focus.focus();
    });
    cardListeners.listen(removeButton, "click", () => { if (current() && !suspended) remove(key); });
    cardListeners.listen(pause, "click", () => {
      if (!current() || suspended) return;
      if (output.snapshot().paused) {
        transcript.setSelectionRange(transcript.selectionEnd, transcript.selectionEnd);
        output.resume();
      } else output.pause();
      render();
    });
    function loadHistory(options) {
      if (!current() || suspended || capture !== null) return;
      transcript.setSelectionRange(0, 0);
      output.select(pane, { ...options, paneUuid, epoch: output.snapshot().expectedEpoch });
      follow.checked = true;
      render();
    }
    cardListeners.listen(history, "click", () => loadHistory({ retainedHistory: true }));
    cardListeners.listen(recentOutput, "click", () => loadHistory({ recentHistory: true }));
    function navigateContext(direction) {
      if (!current() || (direction === "earlier" ? earlier : later).disabled || suspended) return;
      transcript.setSelectionRange(0, 0);
      const pending = direction === "earlier" ? output.loadEarlier() : output.loadLater();
      render();
      void pending.then((loaded) => {
        if (!current()) return;
        if (loaded) transcript.setSelectionRange(0, 0);
        render();
        if (loaded) transcript.scrollTop = 0;
      });
    }
    cardListeners.listen(earlier, "click", () => navigateContext("earlier"));
    cardListeners.listen(later, "click", () => navigateContext("later"));
    cardListeners.listen(contextCancel, "click", () => {
      if (!current() || suspended) return;
      output.cancelContext();
      render();
    });
    cardListeners.listen(anchor, "click", () => {
      if (!current() || anchor.disabled || suspended || !output.returnToCapture()) return;
      transcript.setSelectionRange(0, 0);
      render();
      transcript.scrollTop = 0;
    });
    cardListeners.listen(follow, "change", () => {
      if (!current() || suspended || !follow.checked) return;
      transcript.setSelectionRange(transcript.selectionEnd, transcript.selectionEnd);
      render(true);
      transcript.scrollTop = transcript.scrollHeight;
    });
    const selectionChanged = () => {
      if (current() && (heldSelection || transcript.selectionStart !== transcript.selectionEnd)) render(true);
    };
    for (const type of ["select", "selectionchange", "pointerup", "keyup"]) {
      cardListeners.listen(transcript, type, selectionChanged);
    }
    cardListeners.listen(transcript, "scroll", () => {
      if (transcript.scrollHeight - transcript.scrollTop - transcript.clientHeight > 8) follow.checked = false;
    });
    cardListeners.listen(panel, "keydown", (event) => {
      if (event.key === "Escape" && focused === key && current()) {
        event.preventDefault();
        focused = null;
        layout();
        focus.focus();
      }
    });
    layout();
    render();
    text(status, capture === null
      ? "Pinned the pane. Its transcript and replay position are independent of the inspector."
      : "Pinned the exact historical capture. This tile does not follow a current pane.");
    transcript.focus();
    return true;
  }
  layout();
  return {
    pin,
    showAll() { if (!disposed) { focused = null; layout(); } },
    render() {
      if (suspended || disposed) return;
      for (const card of cards.values()) card.render();
      renderActivity();
    },
    suspend() {
      if (suspended || disposed) return;
      suspended = true;
      for (const card of cards.values()) { card.output.suspend(); card.render(true); }
      layout();
    },
    restore() {
      if (!suspended || disposed) return;
      suspended = false;
      for (const card of cards.values()) { card.output.restore(); card.render(true); }
      layout();
    },
    dispose() {
      if (disposed) return;
      disposed = suspended = true;
      listeners.dispose();
      clearAll();
    },
  };
}
