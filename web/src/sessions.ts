/**
 * The live fleet's six sessions: a staged stretch of agent work in each pane's own colours, ending in a real capture
 * from FrankenTerm's detection corpus (crates/frankenterm-core/tests/corpus), read here while the site is built. The
 * page replays each through the real terminal engine and runs the real detection engine over what it draws, so every
 * detection on the page is computed in the visitor's browser, not stored.
 */
import { corpus } from "./facts";

const E = "\x1b[";
const dim = (s: string) => `${E}2m${s}${E}0m`;
const bold = (s: string) => `${E}1m${s}${E}0m`;
const fg = (n: number, s: string) => `${E}${n}m${s}${E}0m`;
const rgb = (r: number, g: number, b: number, s: string) => `${E}38;2;${r};${g};${b}m${s}${E}0m`;

/** A corpus capture's text, exactly as recorded. A missing fixture stops the build. */
function fixture(id: string) {
  const f = corpus.find((c) => `${c.agent}/${c.name}` === id);
  if (!f) throw Error(`No corpus fixture ${id}`);
  return f.text.replace(/\n+$/, "");
}

const claudeHead = (task: string) => [
  `${rgb(215, 119, 87, "✻")} ${bold("Welcome to Claude Code")}`,
  dim("  /help for help, /status for your current setup"),
  "",
  `${fg(36, ">")} ${task}`,
  "",
];
const codexHead = (task: string) => [
  `${bold(">_ OpenAI Codex")} ${dim("(research preview)")}`,
  dim("model: gpt-5-codex   directory: ~/projects/storage"),
  "",
  `${fg(36, "›")} ${task}`,
  "",
];
const geminiHead = (task: string) => [dim("Using: 2 GEMINI.md files"), "", `${fg(35, ">")} ${task}`, ""];

const tool = (name: string, arg: string, result: string) => [`${fg(32, "⏺")} ${bold(name)}(${arg})`, `  ${dim("⎿")}  ${result}`];

export interface Session {
  id: string;
  agent: "claude_code" | "codex" | "gemini";
  title: string;
  /** What ends the session, from the corpus, so the page can say what a detection was made from. */
  fixture: string;
  /** The bytes the pane receives, line by line, escape sequences included. */
  lines: string[];
}

export function fleetSessions(): Session[] {
  return [
    {
      id: "p3",
      agent: "claude_code",
      title: "claude · pane 3",
      fixture: "claude_code/approval_edit_cli_2026_10",
      lines: [
        ...claudeHead("add retries with backoff to the sync client"),
        ...tool("Read", "src/sync/client.rs", "Read 214 lines"),
        ...tool("Update", "src/sync/client.rs", `Updated with ${fg(32, "18 additions")} and ${fg(31, "3 removals")}`),
        ...tool("Bash", "cargo test -p sync", `test result: ${fg(32, "ok")}. 41 passed; 0 failed`),
        "",
        `${rgb(215, 119, 87, "╭─")} ${bold("Edit file")} ${rgb(215, 119, 87, "─".repeat(40))}`,
        fixture("claude_code/approval_edit_cli_2026_10"),
        ` ${fg(36, "❯ 1. Yes")}`,
        "   2. Yes, and don't ask again this session",
        "   3. No, and tell Claude what to do differently",
      ],
    },
    {
      id: "p7",
      agent: "codex",
      title: "codex · pane 7",
      fixture: "codex/usage_reached_upgrade_or_retry_cli_2026_10",
      lines: [
        ...codexHead("port the segment writer to the new page format"),
        `• Explored`,
        `  ${dim("└ Read")} writer.rs, page.rs, format.rs`,
        `• Ran ${bold("cargo test --test segments")}`,
        `  ${dim("└")} 11 passed; ${fg(31, "1 failed")}`,
        `• Edited ${bold("src/storage/page.rs")} ${fg(32, "+24")} ${fg(31, "-7")}`,
        `• Ran ${bold("cargo test --test segments")}`,
        `  ${dim("└")} ${fg(32, "12 passed")}; 0 failed`,
        "",
        `${fg(31, "■")} ${fixture("codex/usage_reached_upgrade_or_retry_cli_2026_10")}`,
      ],
    },
    {
      id: "p12",
      agent: "gemini",
      title: "gemini · pane 12",
      fixture: "gemini/usage_reached_flash_cli_2026_10",
      lines: [
        ...geminiHead("write integration tests for the export endpoint"),
        `${fg(35, "✦")} I'll read the handler and the existing tests first.`,
        ` ${fg(32, "✓")}  ReadFile  src/api/export.ts`,
        ` ${fg(32, "✓")}  ReadFile  tests/api/export.test.ts`,
        ` ${fg(32, "✓")}  WriteFile tests/api/export.int.test.ts`,
        ` ${fg(32, "✓")}  Shell     pnpm vitest run tests/api`,
        `    Tests  ${fg(32, "18 passed")} (18)`,
        "",
        fg(33, fixture("gemini/usage_reached_flash_cli_2026_10")),
      ],
    },
    {
      id: "p5",
      agent: "claude_code",
      title: "claude · pane 5",
      fixture: "claude_code/compaction_dogfood_2026_04_21_macos",
      lines: [
        ...claudeHead("finish the migration and update the docs"),
        ...tool("Bash", "cargo test -p storage", `test result: ${fg(32, "ok")}. 212 passed; 0 failed`),
        ...tool("Update", "docs/migrations.md", `Updated with ${fg(32, "31 additions")}`),
        ...tool("Read", "AGENTS.md", "Read 418 lines"),
        "",
        dim(fixture("claude_code/compaction_dogfood_2026_04_21_macos")),
      ],
    },
    {
      id: "p9",
      agent: "codex",
      title: "codex · pane 9",
      fixture: "codex/session_summary",
      lines: [
        ...codexHead("fix the flaky reconnect test"),
        `• Ran ${bold("cargo test reconnect -- --test-threads 1")}`,
        `  ${dim("└")} ${fg(32, "9 passed")}; 0 failed`,
        `• Edited ${bold("src/net/reconnect.rs")} ${fg(32, "+6")} ${fg(31, "-2")}`,
        "",
        ...fixture("codex/session_summary").split("\n"),
      ],
    },
    {
      id: "p1",
      agent: "claude_code",
      title: "claude · pane 1",
      fixture: "claude_code/server_error_fp_prose",
      lines: [
        ...claudeHead("why did last night's publish lane fail?"),
        ...tool("Bash", "tail -n 40 logs/publish.log", "Read 40 lines"),
        "",
        ...fixture("claude_code/server_error_fp_prose").split("\n"),
      ],
    },
  ];
}
