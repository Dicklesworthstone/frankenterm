import { createCaptureExport } from "./capture-export.mjs";

// Download ownership follows the inspector and the authenticated page. A
// completed export is offered as a link; network completion never clicks it.
export function mountCaptureExport({
  document: doc = globalThis.document,
  getState,
  readBody = null,
  decodeContext,
  setTimer = globalThis.setTimeout,
  clearTimer = globalThis.clearTimeout,
  BlobImpl = globalThis.Blob,
  createObjectURL = globalThis.URL?.createObjectURL?.bind(globalThis.URL),
  revokeObjectURL = globalThis.URL?.revokeObjectURL?.bind(globalThis.URL),
} = {}) {
  if (typeof getState !== "function") throw new Error("missing capture export state");
  const element = (id) => {
    const node = doc.getElementById(id);
    if (!node) throw new Error(`missing capture export control: ${id}`);
    return node;
  };
  const prepare = element("pane-output-export");
  const cancelButton = element("pane-output-export-cancel");
  const download = element("pane-output-export-download");
  const status = element("pane-output-export-status");
  const exporter = typeof readBody === "function"
    ? createCaptureExport({ readBody, decodeContext, setTimer, clearTimer }) : null;
  const downloadsAvailable = typeof BlobImpl === "function"
    && typeof createObjectURL === "function" && typeof revokeObjectURL === "function";
  let disposed = false;
  let suspended = false;
  let generation = 0;
  let owner = null;
  let objectUrl = null;
  let publishedVersion = null;
  let downloadError = null;

  function setText(node, text) {
    if (node.textContent !== text) node.textContent = text;
  }

  function eligible(state) {
    return !suspended && state?.status === "historical" && state.capture !== null
      && typeof state.capture === "object" && !state.terminal && !state.suspended
      && typeof state.paneUuid === "string" && /^[0-9a-f]{32}$/.test(state.paneUuid)
      && typeof state.sequence === "string" && typeof state.text === "string"
      && state.discardedChars === 0 && !state.context?.pageLoaded
      && state.context?.status !== "loading";
  }

  function stillSelected(state) {
    return owner !== null && eligible(state) && state.capture === owner.capture
      && state.paneUuid === owner.paneUuid && state.sequence === owner.sequence
      && state.text === owner.text;
  }

  function releaseDownload() {
    download.hidden = true;
    download.removeAttribute("href");
    download.removeAttribute("download");
    const previous = objectUrl;
    objectUrl = null;
    publishedVersion = null;
    if (previous !== null) {
      try { revokeObjectURL(previous); } catch (_) { /* the link is already retired */ }
    }
  }

  function retire() {
    generation += 1;
    exporter?.clear();
    releaseDownload();
    owner = null;
    downloadError = null;
  }

  function render() {
    if (disposed) return;
    const state = getState();
    if (owner !== null && !stillSelected(state)) retire();
    let result = exporter?.snapshot();
    if (result?.status === "ready" && result.version !== publishedVersion) {
      releaseDownload();
      try {
        const artifact = result.artifact;
        const blob = new BlobImpl([JSON.stringify(artifact)], { type: "application/json;charset=utf-8" });
        objectUrl = createObjectURL(blob);
        if (typeof objectUrl !== "string" || !objectUrl.startsWith("blob:")) {
          throw new Error("invalid download URL");
        }
        download.setAttribute("href", objectUrl);
        download.setAttribute("download", `frankenterm-capture-${artifact.capture.pane_id}-${artifact.capture.pane_uuid}-${artifact.capture.anchor.segment_id}.json`);
        download.hidden = false;
        publishedVersion = result.version;
      } catch (_) {
        exporter.clear();
        releaseDownload();
        downloadError = "The history was read, but a download could not be created. Prepare it again to retry.";
        result = exporter.snapshot();
      }
    }
    const loading = result?.status === "loading";
    prepare.disabled = !exporter || !downloadsAvailable || !eligible(state) || loading;
    setText(prepare, result?.status === "ready" ? "Prepare a new history export" : "Prepare history export");
    cancelButton.hidden = !loading;
    cancelButton.disabled = !loading;
    prepare.setAttribute("aria-busy", String(loading));
    if (downloadError !== null) setText(status, downloadError);
    else if (loading) {
      setText(status, `Preparing history · ${result.progress.segments} segments · ${result.progress.requests} pages read`);
    } else if (result?.status === "ready") {
      const coverage = result.artifact.coverage;
      const limit = { bytes: "file size", segments: "segment count", requests: "page count" }[coverage.limit];
      const notes = [coverage.outcome === "bounded"
        ? `Stopped at the ${limit ?? "export"} limit; more retained output may exist.`
        : "Reached both ends of the retained window."];
      if (coverage.has_gaps) notes.push("Capture gaps are recorded in the file.");
      if (coverage.truncated) notes.push("Some captured text is truncated.");
      if (coverage.retained_prefix_missing) notes.push("Earlier capture history is missing.");
      notes.push("The original beginning and capture-loss history are not verified.");
      setText(status, `Ready · ${result.artifact.segments.length} segments · ${result.progress.bytes} bytes. ${notes.join(" ")} Choose Download history JSON to save it.`);
    } else if (result?.status === "error") {
      setText(status, result.error ?? "History could not be verified. Prepare it again to retry.");
    } else if (result?.status === "cancelled") setText(status, "History export cancelled.");
    else if (state?.paneId == null) setText(status, "");
    else if (!downloadsAvailable) setText(status, "This browser cannot create a history download. You can still select and copy the displayed text.");
    else if (state.capture === null) setText(status, "Open a historical segment from search or pinned activity to export its recorded session.");
    else if (state.context?.pageLoaded) setText(status, "Return to the selected segment to prepare its history export.");
    else if (state.discardedChars > 0) setText(status, "The selected segment exceeds this view's limit. A history export cannot start from clipped text.");
    else if (!eligible(state)) setText(status, "Load a historical segment with its recorded session identity before preparing an export.");
    else setText(status, "Export redacted retained history around this segment. The file records its identity, gaps and any limits reached.");
  }

  function start() {
    if (disposed || !exporter || !downloadsAvailable || exporter.snapshot().status === "loading") return;
    const state = getState();
    if (!eligible(state)) { render(); return; }
    retire();
    owner = { capture: state.capture, paneUuid: state.paneUuid, sequence: state.sequence, text: state.text };
    const expected = generation;
    const pending = exporter.start({
      capture: state.capture, paneUuid: state.paneUuid, anchorSequence: state.sequence,
      anchorContent: state.text, anchorTruncated: false,
      hasGaps: state.gapNotifications > 0 || state.sequenceDiscontinuities > 0,
      retainedPrefixMissing: state.retainedPrefixMissing === true,
    });
    render();
    void pending.then(() => {
      if (!disposed && expected === generation) render();
    }, () => {
      // The controller reports bounded failures in its state. A replaced
      // owner must not paint a late error into a newer authenticated page.
      if (!disposed && expected === generation) {
        retire();
        downloadError = "History export failed. Prepare it again to retry.";
        render();
      }
    });
  }

  function cancel() {
    if (disposed || !exporter || exporter.snapshot().status !== "loading") return;
    generation += 1;
    exporter.cancel();
    releaseDownload();
    render();
  }

  function checkDownload(event) {
    if (disposed) { event.preventDefault(); return; }
    // Recheck synchronously: a new selection can precede the next host frame.
    render();
    if (suspended || objectUrl === null || !stillSelected(getState())) event.preventDefault();
  }

  // A remount starts with no downloadable content, even if the shared DOM
  // still carries attributes from an older page owner.
  releaseDownload();
  prepare.addEventListener("click", start);
  cancelButton.addEventListener("click", cancel);
  download.addEventListener("click", checkDownload);
  render();
  return {
    render,
    clear() { if (!disposed) { retire(); render(); } },
    suspend() { if (!disposed) { suspended = true; retire(); render(); } },
    restore() { if (!disposed) { suspended = false; render(); } },
    dispose() {
      if (disposed) return;
      retire();
      exporter?.dispose();
      disposed = true;
      prepare.removeEventListener("click", start);
      cancelButton.removeEventListener("click", cancel);
      download.removeEventListener("click", checkDownload);
      prepare.disabled = cancelButton.disabled = true;
      cancelButton.hidden = true;
      prepare.setAttribute("aria-busy", "false");
      setText(status, "");
    },
  };
}
