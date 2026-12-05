import { escape } from "../layout";
import { icon, seg, type Ctx } from "../parts";
import { fleetSessions } from "../sessions";

/**
 * The live fleet: six panes that replay agent sessions through FrankenTerm's real terminal engine, while its real
 * detection engine reads each line the pane draws. Both run as WebAssembly in the visitor's browser; the server draws
 * the frames and the empty log, and src/figures/live.ts brings them to life.
 */
export default function live(ctx: Ctx) {
  const panes = fleetSessions()
    .map(
      (s) =>
        `<li class="lv-pane" data-pane="${s.id}" data-agent="${s.agent}"><p class="lv-bar"><i class="lv-dot ${s.agent}"></i><b>${escape(s.title)}</b><span class="lv-hit" data-hit hidden></span></p><div class="lv-screen-box"><canvas class="lv-screen" data-screen width="700" height="400" aria-hidden="true"></canvas></div></li>`,
    )
    .join("");
  return `<figure class="fig live reveal" id="fig-live" data-fig="live" data-sessions="${escape(ctx.data.sessions!)}" data-engine="${escape(ctx.wasm("ft-engine.wasm"))}" data-term="${escape(ctx.wasm("ft-term.wasm"))}">
<header class="lv-head"><p class="lv-live"><i></i><span data-status>Loading the engines…</span></p><div class="lv-ctl">${seg("lv-speed", "Replay speed", [["1", "1×"], ["4", "4×"], ["0", "Instant"]], "1")}<button type="button" class="btn sm" data-replay>${icon("redo")}<span>Replay</span></button><button type="button" class="btn sm go" data-flood>${icon("bolt")}<span>Flood test</span></button></div></header>
<div class="lv-body"><ol class="lv-grid" aria-label="Six agent panes" tabindex="0">${panes}</ol>
<aside class="lv-side"><dl class="lv-meters"><div><dt>Bytes parsed</dt><dd data-m="bytes">0</dd></div><div><dt>Lines read</dt><dd data-m="lines">0</dd></div><div><dt>Detections</dt><dd data-m="hits">0</dd></div><div><dt>Detection time</dt><dd data-m="time">0 µs</dd></div></dl>
<p class="lv-log-head">Events, as ft records them</p><ol class="lv-log" data-log aria-live="polite" aria-label="Event log" tabindex="0"></ol>
<div class="lv-flood" data-flood-out hidden><p class="lv-log-head">Flood test, in your browser</p><dl><div><dt>Terminal engine, 4 MB stress stream</dt><dd data-f="term">…</dd></div><div><dt>Detection engine, 2 MB of agent output</dt><dd data-f="detect">…</dd></div><div><dt>Events it found</dt><dd data-f="found">…</dd></div></dl></div></aside></div>
<noscript><p class="noscript">This figure runs FrankenTerm’s engines in your browser and needs JavaScript.</p></noscript>
<figcaption class="fig-foot">Sessions are staged around real captures from FrankenTerm’s detection corpus. Every detection is computed as you watch, by <code>patterns.rs</code> and the <code>frankenterm-term</code> emulator compiled to WebAssembly.</figcaption></figure>`;
}
