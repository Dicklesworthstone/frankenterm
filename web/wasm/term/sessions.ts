/** The recorded agent sessions staged for the hero shot, and how both the demo and the parity check turn them into
 * the bytes a pane received: the title the scene script set (OSC 2), then the session with `§` as ESC and ONLCR. */
import { decodeSession } from "../../src/figures/wasm-term.ts";

export const SESSIONS = ["claude", "codex", "gemini"] as const;
export const sessionPath = (name: string) => `.wrangler/tmp-review/mac/${name}.txt`;
export const sessionBytes = (name: string, text: string) => decodeSession(`§]2;${name}\x07${text}`);
export const COLS = 120;
export const ROWS = 36;
