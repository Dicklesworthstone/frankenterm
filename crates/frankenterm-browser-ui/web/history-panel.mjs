import { captureSearchScope, createHistoryLibrary, createHistorySearch } from "./history-search.mjs";
import { createListenerScope } from "./pane-output.mjs";

function localTime(value) {
  if (!value) return "";
  // Native datetime-local values have no offset: Date uses the operator's
  // local timezone. Do not silently turn invalid controls into an all-time query.
  if (!/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(?::\d{2}(?:\.\d{1,3})?)?$/.test(value)) throw new Error("Choose valid local start and end times.");
  const time = new Date(value).getTime();
  if (!Number.isSafeInteger(time) || time < 0) throw new Error("Choose valid local start and end times after 1970.");
  return String(time);
}

function localTimeValue(ms) {
  if (ms === null) return "";
  if (BigInt(ms) > 8_640_000_000_000_000n) return null;
  const date = new Date(Number(ms));
  const year = date.getFullYear();
  if (year < 0 || year > 9999) return null;
  const pad = (value, width = 2) => String(value).padStart(width, "0");
  return `${pad(year, 4)}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}.${pad(date.getMilliseconds(), 3)}`;
}

function captureLabel(ms) {
  const value = BigInt(ms);
  return value <= 8_640_000_000_000_000n
    ? new Date(Number(value)).toISOString() : `epoch milliseconds ${ms}`;
}

// Native controls remain separate from terminal-style key input. Result
// actions bind both query generation and exact pane identity, never row focus.
export function mountHistorySearch({
  document: doc = globalThis.document,
  readBody,
  inspectPane,
  inspectCapture,
  search = createHistorySearch({ readBody }),
  library = createHistoryLibrary({ readBody }),
} = {}) {
  const listeners = createListenerScope();
  const resultListeners = createListenerScope();
  const libraryListeners = createListenerScope();
  let disposed = false;
  const element = (id) => {
    const node = doc.getElementById(id);
    if (!node) throw new Error(`missing history control: ${id}`);
    return node;
  };
  const dialog = element("history-search");
  const opener = element("history-search-open");
  const form = element("history-search-form");
  const query = element("history-query");
  const mode = element("history-mode");
  const order = element("history-order");
  const pane = element("history-pane");
  const scopeLine = element("history-scope");
  const clearScope = element("history-scope-clear");
  const since = element("history-since");
  const until = element("history-until");
  const limit = element("history-limit");
  const status = element("history-status");
  const results = element("history-results");
  const cancel = element("history-cancel");
  const closeButton = element("history-close");
  const pageControls = element("history-pages");
  const previousPage = element("history-page-previous");
  const nextPage = element("history-page-next");
  const pageStatus = element("history-page-status");
  const libraryLoad = element("history-library-load");
  const libraryCancel = element("history-library-cancel");
  const libraryFilter = element("history-library-filter");
  const libraryStatus = element("history-library-status");
  const savedStatus = element("history-saved-status");
  const bookmarkStatus = element("history-bookmark-status");
  const savedList = element("history-saved-list");
  const bookmarkList = element("history-bookmark-list");
  const loadedSearch = element("history-loaded-search");
  const openerLabel = opener.textContent;
  let opened = false;
  let returningToResults = false;
  let viewVersion = 0;
  let libraryViewVersion = 0;
  let inputError = null;
  let savedSince = null;
  let criteriaEdited = false;
  let captureScope = null;

  function renderScope() {
    pane.readOnly = captureScope !== null;
    clearScope.hidden = captureScope === null;
    clearScope.disabled = captureScope === null;
    scopeLine.textContent = captureScope === null
      ? "Search all captured lifetimes. A numeric pane filter can include different sessions that reused that ID."
      : `Only capture ${captureScope.paneUuid} of pane ${captureScope.paneId}. This identity stays fixed if the pane ID is reused. Choose Search whole history to change scope or use a saved search.`;
  }

  function hideResults() {
    resultListeners.clear();
    libraryListeners.clear();
    opened = false;
    viewVersion += 1;
    results.replaceChildren();
    status.textContent = "";
    cancel.disabled = true;
    pageControls.hidden = true;
    previousPage.disabled = nextPage.disabled = true;
    pageStatus.textContent = "";
    form.setAttribute("aria-busy", "false");
    libraryViewVersion += 1;
    savedList.replaceChildren();
    bookmarkList.replaceChildren();
    libraryStatus.textContent = savedStatus.textContent = bookmarkStatus.textContent = "";
  }
  function reset() {
    hideResults();
    returningToResults = false;
    inputError = null;
    search.clear();
    library.clear();
    savedSince = null;
    criteriaEdited = false;
    captureScope = null;
    loadedSearch.textContent = "";
    libraryFilter.value = "";
    libraryLoad.textContent = "Load saved items";
    libraryLoad.disabled = false;
    libraryCancel.disabled = true;
    query.value = pane.value = since.value = until.value = "";
    opener.textContent = openerLabel;
    renderScope();
  }
  function close(returnFocus = true) {
    if (disposed) return;
    reset();
    if (dialog.open) dialog.close();
    if (returnFocus) opener.focus();
  }
  function leaveForResult() {
    // Retain one bounded search in memory while inspecting a hit. Reopening
    // restores the same ranking and exact capture identities without issuing
    // a new query. Explicit dismissal and page/session retirement still erase it.
    hideResults();
    returningToResults = true;
    opener.textContent = "Return to search results";
    if (dialog.open) dialog.close();
    opener.focus();
  }
  function useSavedSearch(saved) {
    const dateValue = localTimeValue(saved.sinceMs);
    if (captureScope !== null || saved.unavailable || dateValue === null) return;
    search.clear();
    inputError = null;
    query.value = saved.query;
    mode.value = "fts";
    order.value = "relevance";
    pane.value = saved.paneId ?? "";
    since.value = dateValue;
    until.value = "";
    limit.value = saved.limit;
    criteriaEdited = false;
    // datetime-local cannot distinguish the two occurrences of a time when
    // daylight saving ends. Keep the exact stored instant until this field is
    // edited, including its millisecond precision.
    savedSince = { value: since.value, millis: saved.sinceMs ?? "" };
    const boundary = saved.sinceMs === null ? "all retained times"
      : `${saved.sinceMode === "last_run" ? "last recorded run" : "fixed start"}: ${captureLabel(saved.sinceMs)}`;
    loadedSearch.textContent = `Loaded “${saved.name}” in FTS mode, ${boundary}. Review the form and choose Search. This does not update its schedule or last-run marker.`;
    render();
    query.focus();
  }
  function renderLibrary() {
    if (disposed || !opened) return;
    libraryListeners.clear();
    const renderedVersion = ++libraryViewVersion;
    const state = library.snapshot();
    const filter = libraryFilter.value.slice(0, 256).trim().toLocaleLowerCase();
    const matches = (text) => !filter || text.toLocaleLowerCase().includes(filter);
    savedList.replaceChildren();
    bookmarkList.replaceChildren();
    savedStatus.textContent = bookmarkStatus.textContent = "";
    libraryLoad.disabled = state.status === "loading";
    libraryCancel.disabled = state.status !== "loading";
    libraryLoad.textContent = state.status === "idle" ? "Load saved items" : "Refresh saved items";
    libraryStatus.textContent = state.status === "loading" ? "Loading saved searches and bookmarks…"
      : state.status === "cancelled" ? "Loading cancelled."
        : state.status === "idle" ? "Load searches and pane bookmarks configured with ft." : "";
    if (state.status !== "ready") return;
    let shownSearches = 0;
    for (const [index, saved] of state.savedSearches.items.entries()) {
      if (!matches(`${saved.name} ${saved.query} ${saved.paneId ?? ""}`)) continue;
      shownSearches += 1;
      const item = doc.createElement("li");
      const heading = doc.createElement("p");
      heading.textContent = `${saved.name} · ${saved.paneId === null ? "All panes" : `Pane ${saved.paneId}`} · limit ${saved.limit}`;
      const text = doc.createElement("pre");
      text.textContent = saved.query;
      const use = doc.createElement("button");
      use.type = "button";
      use.textContent = "Use search";
      const unavailable = (captureScope !== null ? "Choose Search whole history before applying this saved search's pane and time scope." : null)
        ?? saved.unavailable ?? (localTimeValue(saved.sinceMs) === null
        ? "The saved start time is outside this viewer's date range. Review it with ft." : null);
      use.disabled = unavailable !== null;
      libraryListeners.listen(use, "click", () => {
        const selected = opened && libraryViewVersion === renderedVersion && library.savedSearch(index, state.version);
        if (selected && !use.disabled) useSavedSearch(selected);
      });
      item.append(heading, text, use);
      if (unavailable || !saved.enabled) {
        const note = doc.createElement("p");
        note.textContent = unavailable ?? "Schedule disabled; available for manual search.";
        item.append(note);
      }
      savedList.append(item);
    }
    let shownBookmarks = 0;
    for (const [index, bookmark] of state.bookmarks.items.entries()) {
      if (!matches(`${bookmark.alias} ${bookmark.paneId} ${bookmark.tags.join(" ")} ${bookmark.description}`)) continue;
      shownBookmarks += 1;
      const item = doc.createElement("li");
      const heading = doc.createElement("p");
      heading.textContent = `${bookmark.alias} · Pane ${bookmark.paneId}`;
      const text = doc.createElement("p");
      text.textContent = [bookmark.tags.join(", "), bookmark.description].filter(Boolean).join(" · ");
      const inspect = doc.createElement("button");
      inspect.type = "button";
      inspect.textContent = "Open captured output";
      inspect.title = "Opens current captured output for this saved pane ID. The ID may belong to another session now.";
      libraryListeners.listen(inspect, "click", () => {
        const selected = opened && libraryViewVersion === renderedVersion && library.bookmark(index, state.version);
        if (!selected) return;
        const exactPaneId = selected.paneId;
        leaveForResult();
        inspectPane(exactPaneId);
      });
      item.append(heading, text, inspect);
      bookmarkList.append(item);
    }
    savedStatus.textContent = state.savedSearches.error ?? `${shownSearches} of ${state.savedSearches.items.length} saved searches shown.`;
    bookmarkStatus.textContent = state.bookmarks.error ?? `${shownBookmarks} of ${state.bookmarks.items.length} bookmarks shown.`;
  }
  function renderPageControls(state) {
    pageControls.hidden = state.criteria?.order !== "newest";
    previousPage.disabled = state.status !== "ready" || criteriaEdited || !state.paging?.canPrevious;
    nextPage.disabled = state.status !== "ready" || criteriaEdited || !state.paging?.nextCursor;
    pageStatus.textContent = criteriaEdited && state.criteria?.order === "newest"
      ? "Search again to apply the changed form before paging."
      : state.paging ? `Page ${state.paging.pageNumber} · newest captures first${state.paging.previousOmitted
        ? " · earlier navigation was released; Search starts a new history" : ""}` : "";
  }
  function render() {
    if (disposed || !opened) return;
    resultListeners.clear();
    renderScope();
    const renderedVersion = ++viewVersion;
    const state = search.snapshot();
    results.replaceChildren();
    form.setAttribute("aria-busy", String(state.status === "loading"));
    cancel.disabled = state.status !== "loading";
    renderPageControls(state);
    results.setAttribute("aria-label", state.criteria?.order === "newest"
      ? "Captured-history matches, newest first" : "Ranked captured-history matches");
    if (state.status !== "ready") {
      status.textContent = inputError ?? state.error ?? (state.status === "loading" ? "Searching retained capture…"
        : state.status === "cancelled" ? "Search cancelled." : "Search all retained panes, or narrow by pane and capture time.");
      return;
    }
    if (state.paging !== null) {
      status.textContent = (state.error ? `${state.error} ` : "")
        + `${state.hits.length} matches on this page (up to ${state.paging.limit}). `
        + (state.paging.nextCursor === null ? "No further retained matches in this search. " : "Next page shows older matches. ")
        + "New captures are excluded until you search again; retention may remove older matches.";
    } else {
      const cap = state.hits.length >= state.criteria.limit ? " Requested result limit reached; narrow the query or raise the limit." : "";
      status.textContent = `${state.hits.length} ranked matches returned.${cap} This is not a total-match count; the server may apply a lower limit.`;
    }
    for (const [index, hit] of state.hits.entries()) {
      const item = doc.createElement("li");
      const heading = doc.createElement("p");
      heading.textContent = `Pane ${hit.paneId} · segment ${hit.segmentId} · ${captureLabel(hit.capturedAt)}`;
      const snippet = doc.createElement("pre");
      snippet.textContent = hit.snippet || "No snippet supplied for this captured segment.";
      const historical = doc.createElement("button");
      historical.type = "button";
      historical.textContent = "Open captured segment";
      resultListeners.listen(historical, "click", () => {
        const selected = opened && viewVersion === renderedVersion && search.hit(index, state.version);
        if (!selected) return;
        const capture = { segmentId: selected.segmentId, paneId: selected.paneId,
          capturedAt: selected.capturedAt, contentLength: selected.contentLength,
          captureCursor: selected.captureCursor };
        if (selected.paneUuid !== null) capture.paneUuid = selected.paneUuid;
        leaveForResult();
        inspectCapture(capture);
      });
      const inspect = doc.createElement("button");
      inspect.type = "button";
      inspect.textContent = `Open current output for pane ${hit.paneId}`;
      inspect.title = "This pane ID may belong to another session now. Opens new captured output only.";
      resultListeners.listen(inspect, "click", () => {
        const selected = opened && viewVersion === renderedVersion && search.hit(index, state.version);
        if (!selected) return;
        // End the modal before moving focus into the output inspector.
        const exactPaneId = selected.paneId;
        leaveForResult();
        inspectPane(exactPaneId);
      });
      item.append(heading, snippet, historical, inspect);
      const searchCapture = doc.createElement("button");
      searchCapture.type = "button";
      searchCapture.textContent = "Search this capture";
      searchCapture.disabled = captureSearchScope(hit.paneId, hit.paneUuid) === null;
      searchCapture.title = searchCapture.disabled
        ? "This result has no capture identity supported by history search."
        : "Keep this query and search only the selected captured lifetime, even if its pane ID has been reused.";
      resultListeners.listen(searchCapture, "click", () => {
        const selected = opened && viewVersion === renderedVersion && search.hit(index, state.version);
        if (selected && !searchCapture.disabled) openCapture(selected);
      });
      item.append(searchCapture);
      results.append(item);
    }
  }
  function open() {
    if (disposed) return;
    if (opened) { query.focus(); return; }
    dialog.showModal();
    opened = true;
    returningToResults = false;
    renderLibrary();
    render();
    query.focus();
  }
  function openCapture(target, phrase = null) {
    if (disposed) return false;
    const epoch = target?.epoch ?? target?.captureCursor?.split(":")[1] ?? null;
    const selected = captureSearchScope(target?.paneId, target?.paneUuid, epoch);
    if (selected === null) return false;
    search.clear();
    captureScope = selected;
    if (phrase !== null) {
      // The inspector searches the whole lifetime, independent of an older
      // query’s saved time range. Let the operator review the phrase first.
      query.value = phrase;
      mode.value = "phrase";
      since.value = until.value = "";
      savedSince = null;
    }
    pane.value = selected.paneId;
    inputError = null;
    criteriaEdited = false;
    loadedSearch.textContent = "";
    returningToResults = false;
    opener.textContent = openerLabel;
    open();
    renderLibrary();
    render();
    return true;
  }
  listeners.listen(clearScope, "click", () => {
    if (!opened || captureScope === null) return;
    search.clear();
    captureScope = null;
    pane.value = "";
    inputError = null;
    criteriaEdited = false;
    loadedSearch.textContent = "";
    renderLibrary();
    render();
    query.focus();
  });
  listeners.listen(form, "submit", (event) => {
    event.preventDefault();
    if (!opened) return;
    let input;
    try {
      if (captureScope !== null && pane.value.trim() !== captureScope.paneId) {
        throw new Error("This search is fixed to the selected capture. Choose Search whole history before changing the pane ID.");
      }
      input = { query: query.value, mode: mode.value, paneId: pane.value.trim(), paneUuid: captureScope?.paneUuid ?? null,
        epoch: captureScope?.epoch ?? null,
        sinceMs: savedSince?.value === since.value ? savedSince.millis : localTime(since.value),
        untilMs: localTime(until.value), limit: Number(limit.value), order: order.value };
    } catch (error) {
      search.clear();
      inputError = error.message;
      render();
      return;
    }
    inputError = null;
    criteriaEdited = false;
    const pending = search.search(input);
    render();
    void pending.then(render);
  });
  listeners.listen(cancel, "click", () => { search.cancel(); render(); });
  function changePage(direction) {
    if (!opened || criteriaEdited || (direction === "previous" ? previousPage.disabled : nextPage.disabled)) return;
    const state = search.snapshot();
    const pending = direction === "previous" ? search.previousPage(state.version) : search.nextPage(state.version);
    render();
    void pending.then(render);
  }
  listeners.listen(previousPage, "click", () => changePage("previous"));
  listeners.listen(nextPage, "click", () => changePage("next"));
  for (const field of [query, mode, pane, since, until, limit, order]) {
    const changed = () => { criteriaEdited = true; if (opened) renderPageControls(search.snapshot()); };
    listeners.listen(field, "input", changed);
    listeners.listen(field, "change", changed);
  }
  listeners.listen(libraryLoad, "click", () => {
    if (!opened) return;
    const pending = library.load();
    renderLibrary();
    void pending.then(renderLibrary);
  });
  listeners.listen(libraryCancel, "click", () => { library.cancel(); renderLibrary(); });
  listeners.listen(libraryFilter, "input", renderLibrary);
  listeners.listen(since, "input", () => { savedSince = null; });
  listeners.listen(since, "change", () => { savedSince = null; });
  listeners.listen(closeButton, "click", close);
  listeners.listen(dialog, "cancel", (event) => { event.preventDefault(); close(); });
  // A result action hides the modal intentionally; external close() clears it.
  // Ignore queued close events once a newer dialog view has already opened.
  listeners.listen(dialog, "close", () => { if (!dialog.open && !returningToResults) reset(); });
  listeners.listen(opener, "click", open);
  opener.disabled = false;
  cancel.disabled = true;
  renderScope();
  return { open, openCapture, close, suspend: close,
    dispose() {
      if (disposed) return;
      listeners.dispose();
      resultListeners.dispose();
      libraryListeners.dispose();
      close(false);
      disposed = true;
    },
  };
}
