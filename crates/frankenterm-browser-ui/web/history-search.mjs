// Search retained capture through the existing read-only /search API.
// Results identify database segments, never authority to control a live pane.
const U64_MAX = 18_446_744_073_709_551_615n;
const I64_MAX = 9_223_372_036_854_775_807n;
const MAX_BODY_CHARS = 8 * 1024 * 1024;
const MAX_SNIPPET_CHARS = 16 * 1024;
const MAX_SAVED_ITEMS = 500;
const MAX_PAGE_CURSORS = 128;

function decimal(value, maximum = I64_MAX) {
  if (typeof value !== "string" || !/^[0-9]{1,20}$/.test(value)) return null;
  const parsed = BigInt(value);
  return parsed <= maximum ? parsed.toString() : null;
}

// Capture identity is independent of a reusable numeric pane ID. Only an
// attributed lifetime can narrow a search; unknown legacy identity cannot.
export function captureSearchScope(paneId, paneUuid, epoch = null) {
  if (epoch !== null && (typeof epoch !== "string" || epoch.length !== 32 || !/^[0-9a-f]{32}$/.test(epoch))) return null;
  const pane = decimal(paneId);
  return pane !== null && typeof paneUuid === "string" && paneUuid.length === 32
    && /^[0-9a-f]{32}$/.test(paneUuid) ? Object.freeze(epoch === null ? { paneId: pane, paneUuid } : { paneId: pane, paneUuid, epoch }) : null;
}

function captureCursorFor(value, paneId, segmentId) {
  if (typeof value !== "string" || value.length > 128) return null;
  const match = /^delta-v2:([0-9a-f]{32}):pane:(0|[1-9][0-9]{0,19}):(0|[1-9][0-9]{0,18})$/.exec(value);
  if (!match || match[0] !== value || match[2] !== paneId || decimal(match[2], U64_MAX) === null
      || decimal(match[3]) === null || BigInt(match[3]) + 1n !== BigInt(segmentId)) return null;
  return value;
}

function ftsQuery(query, mode) {
  // FTS5 quoted phrases double embedded quotes. Validate this exact transmitted
  // text, since a UI-sized phrase can otherwise exceed the server's query cap.
  return mode === "phrase" ? `"${query.replaceAll('"', '""')}"` : query;
}

function criteriaFor({ query, mode = "phrase", paneId = "", paneUuid = null, epoch = null, sinceMs = "", untilMs = "", limit = 50, order = "relevance" } = {}) {
  if (typeof query !== "string" || !query.trim() || query.length > 2048 || query.includes("\0")) {
    throw new Error("Enter a query of 1–2048 characters.");
  }
  if (!["phrase", "fts"].includes(mode)) throw new Error("Choose phrase or FTS query mode.");
  const transmitted = ftsQuery(query.trim(), mode);
  if ([...transmitted].length > 2048 || new TextEncoder().encode(transmitted).byteLength > 8192) {
    throw new Error("The encoded search exceeds 2048 characters or 8192 bytes. Shorten the query; phrase mode adds quotes and doubles embedded quotes.");
  }
  if (!["relevance", "newest"].includes(order)) throw new Error("Choose relevance or newest-first ordering.");
  if (!Number.isSafeInteger(limit) || limit < 1 || limit > 200) throw new Error("Result limit must be 1–200.");
  const optional = (value, maximum, message) => {
    if (value === "") return null;
    const parsed = decimal(value, maximum);
    if (parsed === null) throw new Error(message);
    return parsed;
  };
  const pane = optional(paneId, I64_MAX, "Pane ID must be between 0 and 9223372036854775807 for captured-history search.");
  if ((paneUuid !== null || epoch !== null) && captureSearchScope(paneId, paneUuid, epoch) === null) {
    throw new Error("Capture search requires a pane ID and its exact 32-character lowercase capture identity.");
  }
  const since = optional(sinceMs, I64_MAX, "Invalid start time.");
  const until = optional(untilMs, I64_MAX, "Invalid end time.");
  if (since !== null && until !== null && BigInt(since) > BigInt(until)) {
    throw new Error("Start time must not follow end time.");
  }
  return Object.freeze({ query: query.trim(), mode, paneId: pane, paneUuid, epoch, sinceMs: since, untilMs: until, limit, order });
}

function searchPath(criteria, cursor = null) {
  // FTS5 quoted phrases escape embedded quotes by doubling them. This is a
  // tokenized phrase search, NOT an exact byte substring search. Raw FTS is opt-in.
  const q = ftsQuery(criteria.query, criteria.mode);
  const params = new URLSearchParams({ q, limit: String(criteria.limit) });
  if (criteria.order === "newest") params.set("order", "newest");
  if (cursor !== null) params.set("cursor", cursor);
  for (const [key, value] of [["pane_id", criteria.paneId], ["pane_uuid", criteria.paneUuid], ["since", criteria.sinceMs], ["until", criteria.untilMs]]) {
    if (value !== null) params.set(key, value);
  }
  return `search?${params}`;
}

function decodedBody(body) {
  if (typeof body !== "string" || body.length > MAX_BODY_CHARS) throw new Error("invalid response");
  const value = JSON.parse(body);
  // Preserve exact integer identities but retain ORIGINAL JSON types for
  // validation. Numeric snippet/error fields must not turn into accepted text.
  const exact = JSON.parse(body.replace(
    /"(?:[^"\\]|\\.)*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g,
    (token) => /^-?\d+$/.test(token) ? JSON.stringify(token) : token,
  ));
  return { value, exact };
}

function pageCursor(value) {
  return typeof value === "string" && value.length > 0 && value.length <= 1024 && !/[^\x21-\x7e]/.test(value);
}

function decodeResults(body, criteria, requestedCursor = null) {
  const { value, exact } = decodedBody(body);
  if (value?.ok !== true || !Array.isArray(value.data?.results)
      || value.data.results.length > criteria.limit || value.data.total !== value.data.results.length) {
    throw new Error("invalid response");
  }
  let paging = null;
  if (criteria.order === "newest") {
    const page = value.data;
    if (page.order !== "newest" || !Number.isSafeInteger(page.limit) || page.limit < 1
        || page.limit > criteria.limit || page.results.length > page.limit
        || !pageCursor(page.page_cursor)
        || (requestedCursor !== null && page.page_cursor !== requestedCursor)
        || (page.next_cursor !== null && (!pageCursor(page.next_cursor)
          || page.next_cursor === page.page_cursor || page.results.length !== page.limit))) {
      throw new Error("invalid search page");
    }
    paging = { cursor: page.page_cursor, nextCursor: page.next_cursor, limit: page.limit };
  }
  const seen = new Set();
  let previous = null;
  let captureEpoch = null;
  const hits = Object.freeze(value.data.results.map((row, index) => {
    const raw = exact.data.results[index];
    const integer = (key, max = I64_MAX) => typeof row?.[key] === "number" ? decimal(raw?.[key], max) : null;
    const segmentId = integer("segment_id");
    const paneId = integer("pane_id", U64_MAX);
    const capturedAt = integer("captured_at");
    const contentLength = integer("content_len", U64_MAX);
    const paneUuid = row?.pane_uuid ?? null;
    const captureCursor = segmentId === null || paneId === null
      ? null : captureCursorFor(row.capture_cursor, paneId, segmentId);
    if (segmentId === null || segmentId === "0" || paneId === null || capturedAt === null || contentLength === null
        || captureCursor === null
        || (paneUuid !== null && (typeof paneUuid !== "string" || paneUuid.length !== 32 || !/^[0-9a-f]{32}$/.test(paneUuid)))
        || (criteria.paneUuid !== null && criteria.paneUuid !== paneUuid)
        || typeof row.score !== "number" || !Number.isFinite(row.score)
        || (row.snippet != null && (typeof row.snippet !== "string" || row.snippet.length > MAX_SNIPPET_CHARS))
        || seen.has(segmentId) || (criteria.paneId !== null && criteria.paneId !== paneId)
        || (criteria.sinceMs !== null && BigInt(capturedAt) < BigInt(criteria.sinceMs))
        || (criteria.untilMs !== null && BigInt(capturedAt) > BigInt(criteria.untilMs))) {
      throw new Error("invalid hit");
    }
    if (criteria.epoch !== null && captureCursor.split(":")[1] !== criteria.epoch) {
      throw new Error("capture database changed");
    }
    seen.add(segmentId);
    if (paging !== null) {
      const epoch = captureCursor.split(":")[1];
      if ((captureEpoch !== null && captureEpoch !== epoch)
          || (previous !== null && (BigInt(capturedAt) > BigInt(previous.capturedAt)
            || (capturedAt === previous.capturedAt && BigInt(segmentId) >= BigInt(previous.segmentId))))) {
        throw new Error("invalid search page order");
      }
      captureEpoch = epoch;
      previous = { capturedAt, segmentId };
    }
    return Object.freeze({ segmentId, paneId, paneUuid, capturedAt, contentLength, captureCursor,
      score: row.score, snippet: row.snippet ?? "" });
  }));
  return { hits, paging };
}

function savedCollection(body, key) {
  const { value, exact } = decodedBody(body);
  if (value?.ok !== true || !Array.isArray(value.data?.[key])
      || value.data[key].length > MAX_SAVED_ITEMS || value.data.total !== value.data[key].length) {
    throw new Error("invalid saved collection");
  }
  return { rows: value.data[key], rawRows: exact.data[key] };
}

function savedText(value, maximum, allowEmpty = false) {
  if (typeof value !== "string" || value.length > maximum || value.includes("\0")
      || (!allowEmpty && !value.trim())) throw new Error("invalid saved text");
  return value;
}

function savedInteger(row, raw, key, maximum = I64_MAX, optional = false) {
  if (optional && row?.[key] == null) return null;
  const value = typeof row?.[key] === "number" ? decimal(raw?.[key], maximum) : null;
  if (value === null) throw new Error("invalid saved integer");
  return value;
}

function decodeSavedSearches(body) {
  const { rows, rawRows } = savedCollection(body, "saved_searches");
  const seen = new Set();
  return Object.freeze(rows.map((row, index) => {
    const id = savedText(row?.id, 256);
    const name = savedText(row.name, 1024);
    const query = savedText(row.query, 2048);
    const paneId = savedInteger(row, rawRows[index], "pane_id", U64_MAX, true);
    const limit = savedInteger(row, rawRows[index], "limit");
    const sinceMode = savedText(row.since_mode, 64);
    const fixed = savedInteger(row, rawRows[index], "since_ms", I64_MAX, true);
    const lastRun = savedInteger(row, rawRows[index], "last_run_at", I64_MAX, true);
    if (limit === "0" || typeof row.enabled !== "boolean" || seen.has(id)) throw new Error("invalid saved search");
    seen.add(id);
    // Stored queries use the CLI's FTS semantics. A last_run search uses its
    // recorded run boundary, not since_ms or the browser's current clock.
    const sinceMs = sinceMode === "fixed" ? fixed : lastRun;
    const unavailable = !["fixed", "last_run"].includes(sinceMode)
      ? "This saved search uses a time mode the viewer does not support. Review it with ft."
      : paneId !== null && BigInt(paneId) > I64_MAX
        ? "This saved pane ID exceeds the captured-history limit of 9223372036854775807. Review the saved search with ft."
      : BigInt(limit) > 200n
        ? `The saved result limit is ${limit}; this viewer supports at most 200. Review the saved search with ft.` : null;
    return Object.freeze({ id, name, query, paneId, limit, sinceMode, sinceMs, enabled: row.enabled, unavailable });
  }));
}

function decodeBookmarks(body) {
  const { rows, rawRows } = savedCollection(body, "bookmarks");
  const seen = new Set();
  return Object.freeze(rows.map((row, index) => {
    const paneId = savedInteger(row, rawRows[index], "pane_id", U64_MAX);
    const alias = savedText(row.alias, 1024);
    if (seen.has(alias) || !Array.isArray(row.tags) || row.tags.length > 64) throw new Error("invalid bookmark");
    seen.add(alias);
    const tags = Object.freeze(row.tags.map((tag) => savedText(tag, 256)));
    const description = row.description == null ? "" : savedText(row.description, 4096, true);
    return Object.freeze({ paneId, alias, tags, description });
  }));
}

// The existing GET endpoints expose one local operator's configured items.
// Loading them grants no input or live-attachment authority, and a browser
// search does not advance the saved search's scheduler/last-run metadata.
export function createHistoryLibrary({ readBody, setTimer = globalThis.setTimeout, clearTimer = globalThis.clearTimeout, timeoutMs = 10_000 } = {}) {
  if (typeof readBody !== "function" || !Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 60_000) {
    throw new Error("invalid saved-history dependencies or deadline");
  }
  const empty = () => Object.freeze({ status: "idle", items: Object.freeze([]), error: null });
  let version = 0;
  let flight = null;
  let state = Object.freeze({ version, status: "idle", savedSearches: empty(), bookmarks: empty() });
  function retire(status) {
    version += 1;
    const old = flight;
    flight = null;
    if (old) { clearTimer(old.timer); old.controller.abort(); }
    state = Object.freeze({ version, status, savedSearches: empty(), bookmarks: empty() });
  }
  function item(key, index, expectedVersion) {
    return state.status === "ready" && state.version === expectedVersion && Number.isSafeInteger(index)
      ? state[key].items[index] ?? null : null;
  }
  return {
    async load() {
      retire("loading");
      const batch = { controller: new AbortController(), timer: null };
      flight = batch;
      let onAbort;
      const cancelled = new Promise((_, reject) => {
        onAbort = () => reject(new Error("saved-history deadline"));
        batch.controller.signal.addEventListener("abort", onAbort, { once: true });
      });
      batch.timer = setTimer(() => batch.controller.abort(), timeoutMs);
      try {
        const responses = await Promise.allSettled([
          ["saved-searches", decodeSavedSearches], ["bookmarks", decodeBookmarks],
        ].map(([path, decode]) => Promise.race([
          Promise.resolve().then(() => {
            if (batch.controller.signal.aborted) throw new Error("saved-history cancelled");
            return readBody(path, batch.controller.signal);
          }).then(decode), cancelled,
        ])));
        if (flight !== batch) return false;
        const collection = (result, label) => result.status === "fulfilled"
          ? Object.freeze({ status: "ready", items: result.value, error: null })
          : Object.freeze({ status: "error", items: Object.freeze([]), error: batch.controller.signal.aborted
            ? `${label} timed out. Refresh saved items to try again.`
            : `${label} could not be loaded or exceeded the viewer's bounds. Refresh saved items or review them with ft.` });
        state = Object.freeze({ version, status: "ready",
          savedSearches: collection(responses[0], "Saved searches"), bookmarks: collection(responses[1], "Bookmarks") });
        return responses.every((result) => result.status === "fulfilled");
      } finally {
        clearTimer(batch.timer);
        batch.controller.signal.removeEventListener("abort", onAbort);
        if (flight === batch) flight = null;
      }
    },
    cancel() { retire("cancelled"); },
    clear() { retire("idle"); },
    snapshot() { return state; },
    savedSearch(index, expectedVersion) { return item("savedSearches", index, expectedVersion); },
    bookmark(index, expectedVersion) { return item("bookmarks", index, expectedVersion); },
  };
}

// readBody is the host's existing bounded, abort-aware HTTP reader. Search
// shares its byte limit/UTF-8/credential policy rather than adding a fetch stack.
export function createHistorySearch({ readBody, setTimer = globalThis.setTimeout, clearTimer = globalThis.clearTimeout, timeoutMs = 10_000 } = {}) {
  if (typeof readBody !== "function" || !Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 60_000) {
    throw new Error("invalid search dependencies or deadline");
  }
  let flight = null;
  let version = 0;
  let dirty = true;
  let pageTrail = [];
  let pageIndex = 0;
  let pageOffset = 0;
  let state = Object.freeze({ status: "idle", version, criteria: null, hits: Object.freeze([]), paging: null, error: null });
  const publish = (next) => { state = Object.freeze({ ...next, version }); dirty = true; };
  function clearPages() {
    pageTrail = [];
    pageIndex = pageOffset = 0;
  }
  function retire() {
    version += 1;
    const old = flight;
    flight = null;
    if (old) { clearTimer(old.timer); old.controller.abort(); }
  }
  async function requestPage(criteria, cursor = null, previous = null, direction = null) {
    const batch = { controller: new AbortController(), timer: null, previous };
    flight = batch;
    publish({ status: "loading", criteria, hits: Object.freeze([]), paging: previous?.paging ?? null, error: null });
    let onAbort;
    const cancelled = new Promise((_, reject) => {
      onAbort = () => reject(new Error("search deadline"));
      batch.controller.signal.addEventListener("abort", onAbort, { once: true });
    });
    batch.timer = setTimer(() => batch.controller.abort(), timeoutMs);
    try {
      const body = await Promise.race([
        Promise.resolve().then(() => {
          if (batch.controller.signal.aborted) throw new Error("search cancelled");
          return readBody(searchPath(criteria, cursor), batch.controller.signal);
        }), cancelled,
      ]);
      if (flight !== batch) return false;
      if (batch.controller.signal.aborted) throw new Error("search deadline");
      const decoded = decodeResults(body, criteria, cursor);
      let paging = null;
      if (decoded.paging !== null) {
        const page = decoded.paging;
        let trail = previous === null ? [page.cursor] : pageTrail.slice();
        let index = previous === null ? 0 : pageIndex;
        let offset = previous === null ? 0 : pageOffset;
        if (previous !== null) {
          if (page.limit !== previous.paging.limit) throw new Error("page limit changed");
          const first = decoded.hits[0];
          const last = previous.hits.at(-1);
          if (first && last && (first.captureCursor.split(":")[1] !== last.captureCursor.split(":")[1]
              || (direction === "next" && (BigInt(first.capturedAt) > BigInt(last.capturedAt)
                || (first.capturedAt === last.capturedAt && BigInt(first.segmentId) >= BigInt(last.segmentId)))))) {
            throw new Error("page history changed");
          }
          if (direction === "next") {
            trail = trail.slice(0, index + 1);
            trail.push(page.cursor);
            index += 1;
            if (trail.length > MAX_PAGE_CURSORS) { trail.shift(); index -= 1; offset += 1; }
          } else index -= 1;
        }
        if (page.nextCursor !== null && trail.slice(0, index + 1).includes(page.nextCursor)) {
          throw new Error("search cursor cycle");
        }
        // Store only bounded page-start cursors, never an accumulating set of
        // captured text. A previous page is re-read against its original
        // frozen high-water mark; retention may still remove its old rows.
        pageTrail = trail;
        pageIndex = index;
        pageOffset = offset;
        paging = Object.freeze({ ...page, pageNumber: offset + index + 1,
          canPrevious: index > 0, previousOmitted: offset > 0 });
      }
      publish({ status: "ready", criteria, hits: decoded.hits, paging, error: null });
      return true;
    } catch (error) {
      if (flight !== batch) return false;
      const changed = error?.message === "capture database changed"
        ? "The capture database changed. Reopen the pane or segment before searching its history again." : null;
      if (previous !== null) {
        publish({ ...previous, error: changed ?? (batch.controller.signal.aborted
          ? "Page request timed out. The current page is kept; retry or narrow the search."
          : "The requested page could not be verified. The current page is kept; retry or choose Search again if history or server settings changed.") });
      } else {
        publish({ status: "error", criteria, hits: Object.freeze([]), paging: null, error: changed ?? (batch.controller.signal.aborted
          ? "Search timed out. Narrow the query or time range and try again."
          : "Search failed or returned an invalid response. Check the query and server availability.") });
      }
      return false;
    } finally {
      clearTimer(batch.timer);
      batch.controller.signal.removeEventListener("abort", onAbort);
      if (flight === batch) flight = null;
    }
  }
  function navigate(direction, expectedVersion) {
    if (state.status !== "ready" || state.version !== expectedVersion || state.paging === null
        || (direction === "next" ? state.paging.nextCursor === null : !state.paging.canPrevious)) {
      return Promise.resolve(false);
    }
    const previous = state;
    const cursor = direction === "next" ? state.paging.nextCursor : pageTrail[pageIndex - 1];
    retire();
    return requestPage(previous.criteria, cursor, previous, direction);
  }
  return {
    async search(input) {
      retire();
      clearPages();
      let criteria;
      try { criteria = criteriaFor(input); }
      catch (error) {
        publish({ status: "error", criteria: null, hits: Object.freeze([]), paging: null, error: error.message });
        return false;
      }
      return requestPage(criteria);
    },
    nextPage(expectedVersion = state.version) { return navigate("next", expectedVersion); },
    previousPage(expectedVersion = state.version) { return navigate("previous", expectedVersion); },
    cancel() {
      const previous = flight?.previous;
      retire();
      if (previous) publish({ ...previous, error: "Page request cancelled. The current page is kept." });
      else {
        clearPages();
        publish({ status: "cancelled", criteria: null, hits: Object.freeze([]), paging: null, error: null });
      }
    },
    clear() {
      retire();
      clearPages();
      publish({ status: "idle", criteria: null, hits: Object.freeze([]), paging: null, error: null });
    },
    snapshot() { return state; },
    takeUpdate() { if (!dirty) return null; dirty = false; return state; },
    // A button from an obsolete query must not open a different result that
    // subsequently occupies the same row index.
    hit(index, expectedVersion) {
      return state.status === "ready" && state.version === expectedVersion && Number.isSafeInteger(index)
        ? state.hits[index] ?? null : null;
    },
  };
}
