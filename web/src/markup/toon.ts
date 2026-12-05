import robot from "../data/robot.json";
import { escape } from "../layout";
import { figure, spell, type Ctx } from "../parts";

/**
 * The TOON lab: any JSON, encoded by the real `toon_rust` encoder with the options `ft robot --format toon` uses,
 * compiled to WebAssembly. It opens on a `ft robot state` reply for eight panes, where TOON's tables pay off most.
 */
export default function toon(ctx: Ctx) {
  const state = robot.captures.find((c) => c.id === "state");
  if (!state) throw Error("toon: the robot data has no state capture");
  const count = spell((JSON.parse(state.json) as { data: unknown[] }).data.length);
  return figure({
    name: "toon",
    todo: "Edit the JSON, or paste any reply of your own.",
    kind: "live",
    data: { engine: ctx.wasm("ft-engine.wasm") },
    body: `<p class="tt-badge-line" data-real><span class="tt-badge">toon_rust · WebAssembly</span>The encoder <code>ft</code> uses, running in your browser.</p>
<div class="tl-panes"><div class="term tl-in"><div class="term-bar" aria-hidden="true"><i></i><i></i><i></i><span>JSON</span><em>Editable</em></div><textarea class="term-body" aria-label="JSON to encode" spellcheck="false" autocapitalize="off" autocomplete="off">${escape(state.json)}</textarea></div>
<div class="term tl-out"><div class="term-bar" aria-hidden="true"><i></i><i></i><i></i><span>TOON</span></div><pre class="term-body" data-toon aria-label="The same data as TOON" tabindex="0">${escape(state.toon)}</pre></div></div>
<dl class="tl-stats"><div><dt>JSON tokens</dt><dd data-t="json">…</dd></div><div><dt>TOON tokens</dt><dd data-t="toon">…</dd></div><div class="tl-save"><dt>Saved</dt><dd data-t="save">…</dd></div><div><dt>Encoded in</dt><dd data-t="time">…</dd></div></dl>`,
    note: `Token counts use \`ft\`’s own estimate, the larger of bytes ÷ 4 and the word count, over compact JSON. The opening reply is an example \`ft robot state\` for ${count} panes.`,
    ref: ctx.ref,
  });
}
