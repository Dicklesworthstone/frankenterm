import { createDetectionHistory } from "./detection-history.mjs";
import { createListenerScope } from "./pane-output.mjs";

function localTime(value) {
  if (value === "") return "";
  const parts = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,3}))?)?$/.exec(value);
  if (!parts) throw new Error("Choose valid local start and end times.");
  const date = new Date(value);
  const expected = parts.slice(1, 7).map(part => Number(part ?? "0"));
  const millis = Number((parts[7] ?? "").padEnd(3, "0"));
  const actual = [date.getFullYear(), date.getMonth() + 1, date.getDate(), date.getHours(), date.getMinutes(), date.getSeconds()];
  // Date normalizes invalid calendar dates and skipped daylight-saving hours.
  // Such input must never broaden or silently move the requested interval.
  if (!Number.isSafeInteger(date.getTime()) || actual.some((part, index) => part !== expected[index])
      || date.getMilliseconds() !== millis) {
    throw new Error("Choose valid local times that exist in your timezone.");
  }
  return String(date.getTime());
}

function timeLabel(value) {
  const millis = BigInt(value);
  return millis >= -8_640_000_000_000_000n && millis <= 8_640_000_000_000_000n
    ? new Date(Number(millis)).toISOString() : `epoch milliseconds ${value}`;
}

// An explicit, finite historical query. These rows do not join the live fleet
// model or mark watcher events handled. All evidence remains inert DOM text.
export function mountDetectionHistory({
  document: doc = globalThis.document,
  readBody,
  inspectCapture,
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
  now = () => globalThis.performance.now(),
  history = createDetectionHistory({ readBody, setTimer, clearTimer, now }),
} = {}) {
  const listeners = createListenerScope();
  const rowListeners = createListenerScope();
  const element = id => {
    const node = doc.getElementById(id);
    if (!node) throw new Error(`missing detection history control: ${id}`);
    return node;
  };
  const dialog = element("detection-history");
  const opener = element("detection-history-open");
  const form = element("detection-history-form");
  const status = element("detection-history-status");
  const results = element("detection-history-results");
  const cancel = element("detection-history-cancel");
  const closeButton = element("detection-history-close");
  const fields = Object.fromEntries(["pane", "rule", "type", "triage", "label", "since", "until", "unhandled", "limit"]
    .map(name => [name, element(`detection-history-${name}`)]));
  let disposed = false, suspended = false, opened = false;
  let operation = 0, viewVersion = 0;
  let inputError = null;
  let returning = false;

  function eraseResults() {
    viewVersion += 1;
    rowListeners.clear();
    results.replaceChildren();
    status.textContent = "";
    cancel.disabled = true;
    form.setAttribute("aria-busy", "false");
  }

  function reset() {
    operation += 1;
    history.clear();
    eraseResults();
    inputError = null;
    returning = false;
    for (const [name, node] of Object.entries(fields)) {
      if (name === "unhandled") node.checked = false;
      else node.value = name === "limit" ? "100" : "";
    }
    opener.textContent = "Search detections";
  }

  function close(returnFocus = true) {
    if (disposed) return;
    opened = false;
    reset();
    if (dialog.open) dialog.close();
    if (returnFocus && !suspended) opener.focus();
  }

  function leaveForCapture() {
    opened = false;
    returning = true;
    eraseResults();
    opener.textContent = "Return to detection results";
    if (dialog.open) dialog.close();
  }

  function open() {
    if (disposed || suspended) return;
    opened = true;
    if (!dialog.open) dialog.showModal();
    render();
    if (!returning) fields.pane.focus();
  }

  async function inspect(index, queryVersion, renderedVersion) {
    if (disposed || suspended || !opened || viewVersion !== renderedVersion
        || history.snapshot().version !== queryVersion) return;
    const expected = ++operation;
    inputError = null;
    const pending = history.inspect(index);
    render();
    try {
      const hit = await pending;
      if (disposed || suspended || !opened || operation !== expected
          || history.snapshot().version !== queryVersion) return;
      if (hit === null) { render(); return; }
      // Close the modal before moving focus to the inspector underneath it.
      // Keep the bounded query so another result needs no fresh network read.
      leaveForCapture();
      try {
        if (inspectCapture(hit) === false) throw new Error("capture refused");
      } catch (_) {
        inputError = "The triggering capture could not be opened. Search again or choose another result.";
        open();
      }
    } catch (_) {
      if (!disposed && !suspended && opened && operation === expected) {
        inputError = "The triggering capture could not be verified. Try again after checking the connection.";
        render();
      }
    }
  }

  function render() {
    if (disposed || !opened) return;
    rowListeners.clear();
    const renderedVersion = ++viewVersion;
    results.replaceChildren();
    const state = history.snapshot();
    const searching = state.status === "loading";
    const inspecting = state.inspection.status === "loading";
    cancel.disabled = !searching && !inspecting;
    form.setAttribute("aria-busy", String(searching || inspecting));
    if (inputError !== null) status.textContent = inputError;
    else if (searching) status.textContent = "Searching retained detections…";
    else if (inspecting) status.textContent = "Locating the selected detection's original captured output…";
    else if (state.inspection.error) status.textContent = state.inspection.error;
    else if (state.status === "error") status.textContent = state.error;
    else if (state.status === "cancelled") status.textContent = "Detection history request cancelled.";
    else if (state.status === "ready") {
      status.textContent = state.rows.length === 0 ? "No retained detections returned for these filters."
        : `Showing ${state.rows.length} retained detections, newest first. ${state.capped
          ? "The requested result limit was reached. Narrow the time range or other filters to review older matches."
          : "This is a bounded result window; the server may apply an additional limit."}`;
    } else status.textContent = "Set filters and choose Search detections to read stored events.";
    if (state.status !== "ready") return;
    for (const [index, row] of state.rows.entries()) {
      const item = doc.createElement("li");
      const heading = doc.createElement("p");
      heading.textContent = `Detection ${row.id} · pane ${row.paneId} · ${timeLabel(row.detectedAt)}`;
      const classification = doc.createElement("p");
      classification.textContent = `Rule ${row.ruleId} · ${row.eventType} · ${row.severity} · confidence ${row.confidence}`;
      item.append(heading, classification);
      if (row.matchedText !== null) {
        const evidence = doc.createElement("pre");
        evidence.textContent = row.matchedText;
        item.append(evidence);
      }
      const annotations = doc.createElement("p");
      annotations.textContent = row.annotations === null ? "Stored annotations are unavailable for this result."
        : `Triage: ${row.annotations.triageState ?? "not recorded"}. Labels: ${row.annotations.labels.length
          ? row.annotations.labels.join(", ") : "none recorded"}.`;
      item.append(annotations);
      if (row.annotations?.note !== null && row.annotations?.note !== undefined) {
        const note = doc.createElement("pre");
        note.textContent = row.annotations.note;
        item.append(note);
      }
      if (row.detailsTruncated) {
        const note = doc.createElement("p");
        note.textContent = "Some stored evidence or annotations exceed the display limit and are clipped here.";
        item.append(note);
      }
      const action = doc.createElement("button");
      action.type = "button";
      action.textContent = "Open triggering output";
      action.disabled = inspecting || typeof inspectCapture !== "function" || !row.eventCursor || !row.paneUuid || !row.epoch;
      rowListeners.listen(action, "click", () => {
        if (!action.disabled) void inspect(index, state.version, renderedVersion);
      });
      item.append(action);
      if (!row.eventCursor || !row.paneUuid || !row.epoch) {
        const note = doc.createElement("p");
        note.textContent = "The stored detection has no complete source identity. Its original output cannot be opened from this result.";
        item.append(note);
      }
      results.append(item);
    }
  }

  async function submit(event) {
    event.preventDefault();
    if (disposed || suspended || !opened) return;
    const expected = ++operation;
    returning = false;
    opener.textContent = "Search detections";
    inputError = null;
    let filters;
    try {
      if (!/^[1-9][0-9]{0,2}$/.test(fields.limit.value)) throw new Error("Choose a result limit from 1 to 200.");
      filters = { paneId: fields.pane.value.trim(), ruleId: fields.rule.value.trim(),
        eventType: fields.type.value.trim(), triageState: fields.triage.value.trim(), label: fields.label.value.trim(),
        since: localTime(fields.since.value), until: localTime(fields.until.value),
        unhandled: fields.unhandled.checked === true, limit: Number(fields.limit.value) };
    } catch (error) {
      history.clear();
      inputError = error.message;
      render();
      return;
    }
    const pending = history.search(filters);
    render();
    try { await pending; } catch (_) {
      if (!disposed && operation === expected) inputError = "Detection history could not be read. Try again after checking the connection.";
    }
    if (!disposed && !suspended && opened && operation === expected) render();
  }

  function edited() {
    if (disposed || suspended || !opened) return;
    operation += 1;
    history.clear();
    inputError = null;
    returning = false;
    opener.textContent = "Search detections";
    render();
  }

  listeners.listen(opener, "click", open);
  listeners.listen(form, "submit", submit);
  for (const node of Object.values(fields)) {
    listeners.listen(node, "input", edited);
    listeners.listen(node, "change", edited);
  }
  listeners.listen(cancel, "click", () => {
    if (disposed || !opened || suspended || cancel.disabled) return;
    operation += 1;
    inputError = null;
    history.cancel();
    render();
  });
  listeners.listen(closeButton, "click", () => close());
  listeners.listen(dialog, "cancel", event => { event.preventDefault(); close(); });
  // A native close event is queued. An older event must not dismiss a dialog
  // already reopened for another result or an inspection error.
  listeners.listen(dialog, "close", () => { if (opened && !dialog.open) close(false); });
  reset();
  opener.disabled = false;
  return {
    open, close,
    suspend() {
      if (disposed) return;
      suspended = true;
      close(false);
      opener.disabled = true;
    },
    restore() { if (!disposed) { suspended = false; opener.disabled = false; } },
    dispose() {
      if (disposed) return;
      close(false);
      listeners.dispose();
      rowListeners.dispose();
      history.dispose();
      disposed = true;
      opener.disabled = true;
    },
  };
}
