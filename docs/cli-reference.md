# CLI Reference

This reference is a concise, accurate snapshot of the current command surface.
Use it as the command-truth companion to:

- `docs/ft-xbnl0-verification-contract.md`
- `docs/ft-xbnl0-3-6-supported-path-truth-sweep.md`
- `docs/ft-xbnl0-4-6-completion-evidence.md`
- `docs/ft-xbnl0-5-7-completion-evidence.md`

Commands marked as feature-gated sit behind a Cargo feature. The `ft` binary enables all of the ones named here by default, so they only need re-enabling in a `--no-default-features` build.

## Human CLI (implemented)

### Watcher and status

```bash
ft watch [--foreground] [--auto-handle] [--poll-interval <ms>]
ft stop [--force] [--timeout <secs>]
ft status [--health]
ft list [--json]
ft show <pane_id> [--output]
ft get-text <pane_id> [--tail <n>] [--escapes]
```

Distributed mode notes:
- With `[distributed].enabled = true` (and the default `distributed` feature), `ft watch` also acts as the aggregator listener.
- Remote agents connect with `ft distributed agent --connect <host:port> --agent-id <name>`.
- Aggregated remote panes are persisted into the same DB and surface through `ft status`, `ft search`, `ft robot state`, MCP `wa.state`, and `wa://panes`.

### Distributed mode

```bash
ft distributed agent [--connect <host:port>] [--connect-addr <host:port>] [--agent-id <name>]
```

Behavior notes:
- `--connect` overrides both `--connect-addr` and the config default for a single run.
- `--connect-addr` separates the agent's upstream target from the server-side `distributed.bind_addr`.
- Live readback for distributed panes is not available through `get-text`; use `ft search` or `ft robot search` against persisted output instead.

### Search and events

```bash
ft search "<fts query>" [--pane <id>] [--limit <n>] [--since <epoch_ms>] [--until <epoch_ms>] [--mode <lexical|semantic|hybrid>]
ft events [--unhandled] [--pane-id <id>] [--rule-id <id>] [--event-type <type>]
ft events annotate <event_id> --note "<text>" [--by <actor>]
ft events annotate <event_id> --clear [--by <actor>]
ft events triage <event_id> --state <state> [--by <actor>]
ft events triage <event_id> --clear [--by <actor>]
ft events label <event_id> --add <label> [--by <actor>]
ft events label <event_id> --remove <label>
ft events label <event_id> --list
ft triage [--severity <error|warning|info>] [--only <section>] [--details]
```

Command-truth note:
- `ft search` is the canonical top-level search surface in current root help.
- `ft query` is not advertised as a first-class root command; when accepted, it resolves to the `ft search` help surface.

Mode notes:
- Omitted `--mode` uses `[search].mode` from configuration for both human and robot search; the unconfigured default is `lexical` (`fts5` is also accepted in config). An explicit `--mode` always takes precedence.
- `lexical` uses FTS5/BM25 ranking.
- `semantic` uses embedding-backed retrieval with fused ranking score output.
- `hybrid` fuses lexical + semantic lanes with deterministic rank fusion.

### Actions, approvals, and audit

```bash
ft send <pane_id> "<text>" [--dry-run] [--wait-for "<pat>"] [--timeout-secs <n>]
ft send <pane_id> "<text>" --no-paste --no-newline
ft prepare send --pane-id <id> "<text>"
ft prepare workflow run <name> --pane-id <id>
ft commit <plan_id> [--text "<text>"] [--text-file <path>] [--approval-code <code>]
ft approve <code> [--pane <id>] [--fingerprint <hash>] [--dry-run]
ft audit [--limit <n>] [--pane <id>] [--action <kind>] [--decision <allow|deny|require_approval>]
ft history [--limit <n>] [--pane <id>] [--actor <kind>] [--workflow <id>] [--undoable]
ft history [--action <kind>] [--decision <allow|deny|require_approval>] [--result <status>] [--since <time>] [--until <time>]
ft history --export <json|csv>
ft undo --list [--limit <n>]
ft undo <action_id> [--yes]
ft undo --all-in-workflow <id> [--yes]
```

See `docs/approvals.md` for the prepare/commit mental model and troubleshooting.

### Reservations

```bash
ft reserve <pane_id> [--ttl <secs>] [--owner-kind <workflow|agent|manual>] [--owner-id <id>]
ft reservations [--json]
```

### Workflows

```bash
ft workflow list
ft workflow run <name> --pane <id> [--dry-run]
ft workflow status <execution_id> [-v|-vv]
```

### Mission control

```bash
ft mission schedule --request <snapshot.json> --mission-file <draft.json> --title <title> [--max-assignments <1-100>] [--dry-run] [-f <plain|json>]
ft mission create --mission-file <path> --title <title> --pane-id <id> --text <text> [--preconditions-file <conditions.json>] [--dry-run] [-f <plain|json>]
ft mission add-assignment --expected-token <token-json> --pane-id <id> --text <text> [--mission-file <path>] [--depends-on <assignment-id>]... [--preconditions-file <conditions.json>] [--dry-run] [-f <plain|json>]
ft mission add-wait --expected-token <token-json> --pane-id <id> <--rule-id <rule>|--idle-for-ms <ms>|--stable-for-ms <ms>> [--timeout-ms <ms>] [--mission-file <path>] [--depends-on <assignment-id>]... [--preconditions-file <conditions.json>] [--dry-run] [-f <plain|json>]
ft mission dispatch <assignment-id> --expected-token <token-json> [--mission-file <path>] [--dry-run] [-f <plain|json>]
ft mission drive --expected-token <token-json> [--mission-file <path>] [--max-assignments <1-100>] [--admission-budget-ms <ms>] [--dry-run] [-f <plain|json>]
ft mission plan [--mission-file <path>] [--include-dispatch-contracts] [-f <plain|json>]
ft mission run [--mission-file <path>] [-f <plain|json>]
ft mission status [--mission-file <path>] [-f <plain|json>]
ft mission explain [--mission-file <path>] [--assignment-id <id>] [-f <plain|json>]
ft mission pause [--mission-file <path>] [--reason <text>] [-f <plain|json>]
ft mission resume [--mission-file <path>] [-f <plain|json>]
ft mission abort [--mission-file <path>] [--reason <text>] [-f <plain|json>]
ft steer plan --objective <text> --scenario <clean-ready|dirty-overlap|rch-blocked|approval-required|capacity-red> [--workspace-id <id>] [--ttl-ms <n>] [--contract-file <path>] [-f <plain|json>]
ft steer run --receipt <steer:id> [--contract-file <path>] [--mission-file <path>] [--plan-hash <hash>] [--fail-step <step-id>] [--paused] [--kill-switch <level>] [--dry-run] [-f <plain|json>]
```

Assignment authoring supports repeatable `--depends-on <assignment-id>` and `--preconditions-file <conditions.json>` under both `ft mission` and `ft robot mission`. Append requirements to an unreviewed draft using `add-assignment` or `add-wait`; `create` also accepts a preconditions file. Each predecessor must already exist in the mission. Duplicate, missing, self-referential and cyclic edges are refused. There may be at most 100 dependencies and 100 typed conditions per assignment; the conditions file is limited to 64 KiB.

New missions use schema 3. Empty-requirement legacy missions preserve their identity and hashes; checked append upgrades an eligible legacy draft when adding requirements. Requirement-bearing schema-1 or schema-2 input is refused. Assignment state and explanation responses preserve the requirements.

`mission drive` follows dependencies, choosing stored array order among ready assignments. Before a dependent effect, the shared executor requires exact predecessor contracts and live durable Success for the full ancestor closure. Mission outcome metadata alone cannot satisfy that requirement. Direct `tx run`, approval issuance and recovery enforce the same prerequisite proof. Required typed conditions that the live evaluator cannot establish block admission. See [the assignment requirements example](../README.md#declare-assignment-dependencies-and-preconditions) for JSON shape and join authoring.

A version-1 mission schedule snapshot can declare work that cannot run together.
For example, two independently ready beads may both need exclusive use of the
same test cluster. Include this optional member alongside the snapshot's
`issues`, `agents`, and `actions` fields.

```json
"conflicts": [{"bead_a": "ft-migrate", "bead_b": "ft-rebuild"}]
```

Each pair must name two distinct beads present in the snapshot. Order does not
matter. The scheduler considers the higher-ranked eligible bead first and can
use remaining panes for independent work. If either bead is in progress or has
an assignee and is still open, blocked, or deferred, its peer is excluded for
this pass. Closing the occupied bead releases that constraint on the next
snapshot. `--dry-run` previews the selection. Recheck current ownership before
approving the draft.

`ft steer plan` binds the receipt to a transaction contract: `--contract-file`,
or `.ft/mission/tx-active.json` when it exists. A receipt planned without a
contract is planning-only, and `ft steer run` refuses it with a hint to re-plan.
`ft steer run` checks the receipt before the run starts and again before every
step it dispatches. The receipt must belong to this workspace, be unexpired,
and match the contract being run (and the `--mission-file` mission, if the
receipt bound one). A receipt that expires mid-run, or a mission edited mid-run,
stops the remaining steps. Each run appends an attachment to the contract with
an `attempt` number, so repeated runs of one receipt can be told apart.

Transaction-contract control is available to humans and robots alike:

```bash
ft tx plan [--contract-file <path>] [-f <plain|json>]
ft tx approve --step <step> --phase <commit|compensate> [--actor <human|robot|mcp>] [--expected-hash <hash>] [--dry-run] [--contract-file <path>] [-f <plain|json>]
ft tx run [--contract-file <path>] [--fail-step <step>] [--paused] [--kill-switch <level>] [--dry-run] [-f <plain|json>]
ft tx rollback [--contract-file <path>] [--fail-compensation-for-step <step>] [-f <plain|json>]
ft tx show [--contract-file <path>] [--include-contract] [-f <plain|json>]
ft tx reconcile --step <step> --outcome <success|failed|compensated> --evidence <text> [--execution <id>] [--approval-code <code>] [--contract-file <path>] [-f <plain|json>]
```

The contract defaults to `.ft/mission/tx-active.json` in the workspace. Robot
callers use the same subcommands as `ft robot tx plan|run|rollback|show`.

`ft tx approve` is an explicit operator grant for one transaction step. Select
`commit` or `compensate` with the required `--phase` argument. Start with
`--dry-run` to inspect the current contract hash and live prepare gates;
the preview issues no approval. To grant an approval, repeat the command with
the exact returned `--expected-hash` and without `--dry-run`. The command
revalidates the contract and the nonapproval gates while holding its mutation
guard. A denied policy, missing target, conflicting reservation, or unproven
required precondition cannot be overridden by this grant.

The `--actor` selects the execution surface being authorized: `human` for
`ft tx run`, `robot` for `ft robot tx run` or mission dispatch, and `mcp` for
the transaction's MCP prepare gates. It defaults to `human`. This grant does
not replace the separate MCP tool admission check; a tool-level
`RequireApproval` decision remains unsupported by that admission surface.
Issuing a grant is an operator action; there is no `ft robot tx approve`
command. Merely inspecting a failed run or using `ft approve <code>` does not
create a transaction approval.

Approvals bind the full immutable contract, selected step, actual action,
execution surface, and phase. Changing an edge, precondition, action, or undo
action requires a new grant. A commit approval cannot authorize compensation;
use `--phase compensate` to approve the declared undo when its live policy
requires approval. Undo may be approved before execution so automatic rollback
can use it, but that grant does not establish that any forward effect occurred.
Execution still checks durable outcomes before performing compensation.
Approvals are consumed once by prepare; after an interrupted attempt,
unresolved steps can require fresh grants even when their predecessors are
already durably complete.

`ft tx reconcile` settles an effect a crash left unknown, after a person has
looked at what really happened. `ft tx run` and `ft tx rollback` refuse such a
step, and their hint points here. The first run prints an allow-once code bound
to that exact claim; running it again with `--approval-code` settles the record
and writes a receipt under the ledger's hash chain. It has no robot form. Like
any failed commit, one settled as `failed` can run again an hour after its
dispatch, and `ft tx run` refuses it until then.

### Proof queue and deferred replay

```bash
ft proof queue [--queue-file <path>] [--bead <id>] [--package <crate>] [--kind <test|check|clippy|fmt|schema|fuzz|replay|attestation>] [--source-hash <hash>] [--expected-artifact <path>] [--attestation-slot <slot>] [--redaction-policy <standard|strict>] [--admission-state <state>] [-f <plain|json|toon>] -- <remote-required-rch-command>
ft proof status [--queue-file <path>] [--source-hash <hash>] [--admission-state <state>] [-f <plain|json|toon>]
ft proof replay [--queue-file <path>] [--source-hash <hash>] [--admission-state <state>] [--artifact-dir <dir>] [--dry-run] [-f <plain|json|toon>]
ft proof attach <intent_id> [--queue-file <path>] --receipt <path> [-f <plain|json|toon>]
```

`ft proof` is a fail-closed proof-debt surface. `queue` stores the exact
remote-required RCH command and source hash, `status` classifies stale/deferred
or replayable intents, `replay --dry-run` explains the selected candidate, and
live replay only executes when admission is explicitly `admitted` and the source
hash still matches. It never substitutes local Cargo for a remote proof.

### Rules

```bash
ft rules list [--agent-type <codex|claude_code|gemini|wezterm>]
ft rules test "<text>"
ft rules show <rule_id>
```

For explain-match traces and how to interpret robot `--trace` output, see
`docs/explain-match.md`.

### Diagnostics and bundles

```bash
ft doctor
ft doctor --json
ft diag bundle [--output <dir>] [--events <n>] [--audit <n>] [--workflows <n>]
ft reproduce export [--kind <crash|manual>] [--out <dir>] [--format <text|json>]
ft reproduce replay <bundle_dir> [--mode <policy|rules>]   # default policy
```

`ft doctor` includes a `submit idempotency store` row for the store kept
beside the database: record and logical-byte occupancy, per-state counts
(completed, retryable, active, effect pending, in doubt), how many settled rows
are already evictable, and the age of the oldest unresolved send. It never
creates the store or changes a record, and prints no keys, panes, or receipts. A store at its ceiling is normal while eviction can reclaim
it; the row warns when three quarters is pinned by unresolved or recent rows and
errors when a new idempotency key would be refused with `capacity_exceeded`.
In-doubt keys never resolve on their own: the row names MCP `wa.send` with
`reconcile` (`settle` or `abandon`, see the MCP API spec) whenever any exist.

### Session persistence and forensic export

```bash
ft session dump [--output <path>] [--allow-partial] [-f <auto|plain|json|toon>]
ft session verify-dump <path> [-f <auto|plain|json|toon>]
ft session list-durable [--max-entries <n>] [-f <auto|plain|json|toon>]
ft session export-durable <32-hex-pane-id> [--output <path>] [--max-rows <n>] [--max-total-bytes <n>] [--max-physical-bytes <n>] [-f <auto|plain|json|toon>]
ft session list-orphans [<legacy-recovery-limits>] [-f <auto|plain|json|toon>]
ft session recover <64-hex-pane-uuid> [--output <path>] [--allow-partial] [<legacy-recovery-limits>] [-f <auto|plain|json|toon>]
ft session discard <64-hex-pane-uuid> --force [<legacy-recovery-limits>] [-f <auto|plain|json|toon>]
```

`<legacy-recovery-limits>` is the shared finite envelope:
`--max-directory-entries`, `--max-file-bytes`, `--max-records`,
`--max-replay-chunks`, `--max-payload-bytes`, and
`--max-transcript-bytes`. Conservative defaults remain 128 candidate leaves,
64 MiB per file, 262,144 records/chunks, and 50 MiB payload/transcript. An
operator recovering a valid non-default-capacity writer can opt in up to the
hard ceilings: 1,024 candidate leaves (plus an independently bounded paired
lock-companion census), 1 GiB per file/payload/transcript, and 1,048,576
records/chunks. Invalid or internally inconsistent combinations return a
structured error and exit status 2.

`recover` is export-only and never writes archived output into a live PTY. It
rejects an incomplete source or skipped record before creating an artifact
unless `--allow-partial` is explicit; an opted-in salvage reports `complete:
false` with the bounded stop reason. `discard` removes only the still-leased,
identity-revalidated data leaf, synchronizes its pinned parent directory, and
retains the lock inode to preserve one flock authority.

### Web server and streaming API

Behind the `web` feature, which is on by default.

```bash
ft web [--port <n>] [--ui-dir <package>] [--auth-token-env <ENV>]
ft watch --web [--web-port <n>] [--web-ui-dir <package>] [--web-auth-token-env <ENV>]
```

Default bind is `127.0.0.1:9999` (set `[tuning.web] default_port` to change it; releases before 2026-11 used 8000). The web server exposes:

```bash
GET /health
GET /auth/status
POST /auth/session
DELETE /auth/session
GET /panes
GET /events
GET /search
GET /bookmarks
GET /ruleset-profile
GET /saved-searches
GET /stream/events
GET /stream/deltas
```

Streaming endpoints return `text/event-stream` with schema `ft.stream.v1`.

`/stream/events` query parameters:
- `channel=<all|deltas|detections|signals>` to select the live bus lane
- `pane_id=<id>` to filter to one pane
- `max_hz=<n>` to cap event delivery rate
- `cursor=<opaque token>` to resume retained detections on `all` or `detections`

The `all` and `detections` channels replay stored detections in event ID order.
A fresh subscription starts at the current durable high-water mark, delivered
as the `ready` frame's SSE `id` and `data.cursor`. Reconnect using the last
received durable ID in `Last-Event-ID`; a valid header takes precedence over
the URL's bootstrap `cursor`. Tokens bind the database epoch and pane scope,
so changing `pane_id` requires a fresh subscription. Retention loss or an
epoch change emits a terminal `cursor_discontinuity` instead of silently
skipping history. Live-only events and keepalive comments carry no new ID.

When a checked storage page ends after the last matching detection, the
server emits a `checkpoint` frame after all matching events from that page.
This advances a quiet pane's resume position across deliberately excluded
rows, avoiding repeated scans and unnecessary expiry as other panes produce
events. It does not represent a new detection or require refreshing panes.
The checkpoint contains only the scoped cursor, selected pane (or `null` for
all panes), and a fixed reason; it includes no captured output or event text:

```text
event: checkpoint
id: event-v1:0123456789abcdef0123456789abcdef:pane:7:90
data: {"schema":"ft.stream.v1","stream":"events","kind":"checkpoint","seq":3,"ts_ms":123,"data":{"cursor":"event-v1:0123456789abcdef0123456789abcdef:pane:7:90","pane_id":7,"reason":"examined_through_page"}}
```

Browser `EventSource` retains a parsed checkpoint's `id` for automatic
reconnect, even without a `checkpoint` listener. Clients that manage their
own reconnect cursor should validate the frame and preserve its token
exactly; JavaScript numbers cannot represent every supported event ID.
Queueing a frame on the server does not acknowledge it for the client. If
the connection drops before a checkpoint is received, reconnect from the
last received ID so buffered detections are replayed. The frame's `seq` is
connection-local and must never be used as a durable cursor.

`/stream/deltas` query parameters:
- `pane_id=<id>` to stream one pane's captured output
- `max_hz=<n>` to cap frame rate

Examples:

```bash
ft web
curl -N http://127.0.0.1:9999/stream/events
curl -N "http://127.0.0.1:9999/stream/events?channel=detections&pane_id=7&max_hz=25"
curl -N "http://127.0.0.1:9999/stream/deltas?pane_id=7&max_hz=50"
```

The server binds loopback only. Without authentication, a request's `Host`
must be a loopback IP literal or exactly `localhost` (any port, so SSH `-L`
tunnels work); any other hostname, as a DNS-rebinding page would send, gets
403 `web_origin_refused`. A presented `Origin` must name the same host, and
browser requests marked cross-site are refused except top-level navigations.
To require browser sign-in, put a randomly
generated 32–256 character visible ASCII access token in an environment
variable and pass its name with `--auth-token-env` (or
`--web-auth-token-env` on `watch`). Missing or invalid values fail startup;
the secret is never accepted as a command-line token or URL parameter.

The `/ui/` sign-in form posts JSON to `/auth/session`, which requires an
exact configured Origin and `Content-Type: application/json`. Successful sign-in
sets a `HttpOnly`, `SameSite=Strict` session cookie. The default lifetime is
one hour, with a maximum of 16 active sessions. `/auth/status` reports
whether authentication is required and whether the current cookie is valid;
an authenticated response includes `expires_in_ms`, `expires_at_ms` and a
nonsecret `session_epoch`. `expires_in_ms` is the remaining server monotonic
lifetime in whole milliseconds. The viewer subtracts the time spent fetching
and reading status using its own monotonic clock, so clock skew cannot reject
a valid session or extend its local lifetime. `expires_at_ms` is only a display
hint; it must not decide admission or expiry. An authenticated viewer refuses
to mount against an older server without `expires_in_ms`, because expiry could
not be verified; deploy the viewer and server together. Authenticated SSE
requests must include
`session_epoch=<epoch>` in the query, and read clients can send
`x-ft-session-epoch: <epoch>` to reject a changed cookie. The browser viewer
does both automatically. `DELETE /auth/session` revokes the cookie's
session and its stream producers. Server restart revokes every session.
Health, session status and UI assets remain public; all data routes and
OpenAPI are protected. The viewer clears its previous data when a session
ends and reloads after sign-in instead of reusing old stream cursors.

By default, authenticated mode requires the exact loopback Host/Origin and
listener port, including on reconnect. For a trusted HTTPS reverse proxy,
set `FT_WEB_HTTPS_ORIGIN` to the exact browser origin and retain the token flag:

```bash
export FT_WEB_HTTPS_ORIGIN='https://this-machine.your-tailnet.ts.net'
ft web --ui-dir /tmp/ft-ui/site --auth-token-env FT_BROWSER_TOKEN
# In another terminal:
tailscale serve --bg http://127.0.0.1:9999
tailscale serve status
tailscale serve --https=443 off    # stop sharing
```

Replace the example hostname with the actual HTTPS origin and set
`FT_BROWSER_TOKEN` as described above. The origin must be canonical ASCII
HTTPS with no credentials, trailing slash, path, query or fragment. Omit
default `:443`; non-default ports are supported. Invalid values, including
an empty value, or configuring an origin without authentication fail startup.
The same environment setting applies to `ft watch --web`.

The listener stays on loopback. The HTTPS proxy must preserve `Host` and
`Origin`; `Forwarded`, `X-Forwarded-*` and Tailscale identity headers do not
authorize requests. Only the configured HTTPS origin is accepted in this
mode. Issued and cleared session cookies use the host-only
`__Host-ft_viewer_session` name and carry `Secure`, so other hosts under the
same site cannot plant one. `ft web`'s startup announcement identifies the
browser URL separately from the HTTP proxy upstream; `ft watch --web` logs
both as `https_origin` and `address`. Direct local HTTP browser access is refused in HTTPS mode.

This authenticates one operator's existing read-only data access; it is not
per-user or per-pane sharing. Tailnet access rules restrict who can reach the
login page, and the operator token is still needed for data reads. Omitting
both the token flag and `FT_WEB_HTTPS_ORIGIN` preserves unauthenticated local
access. Live TLS/Tailscale qualification and interactive terminal control
remain separate browser-campaign work.

Behavior notes:
- Streams emit keepalive comments while idle.
- Secret material is redacted before SSE frames are emitted.
- Bounded channels and `max_hz` provide fan-out backpressure control.

### Setup and config

```bash
ft setup [--list-hosts] [--dry-run] [--apply]
ft setup local
ft setup remote <host> [--yes] [--install-ft \
  (--ft-version <release-tag> | \
   --ft-path <target-ft> --mux-server-path <target-mux-server> \
   --guardian-path <target-pty-guardian>) \
  --transaction-id <32-lowercase-hex>]
ft setup config
ft setup patch [--remove]
ft setup shell [--remove] [--shell <bash|zsh|fish>]
ft setup font [--force] [--dir <path>]

ft config init [--force]
ft config validate [--strict]
ft config show [--effective] [--json]
ft config set <key> <value> [--dry-run]
ft config export [-o <path>] [--json]
ft config import <path> [--dry-run] [--replace] [--yes]
```

```bash
ft mobile init [<ssh-alias>...] [--inventory <path>]
ft mobile show [--inventory <path>]
ft mobile export [--group <id>] [--inventory <path>] [-o <file.ftworkspace>] [--check]
ft mobile source [--inventory <path>]
ft mobile themes [-o <path>]
ft mobile attach --stdio --no-auto-start [--socket <absolute-path>]
```

`machines.toml` (in the FrankenTerm config directory) lists each machine once:
its name, icon, routes (`ssh` alias, direct `host`/`user`/`identity_file`, or a
`frankenterm_mux` route `via` those) and its theme (a built-in `scheme`, color
overrides, an `accent`, a desktop background gradient). `frankenterm.lua` reads
it with `frankenterm.machines()`; a machine without a theme gets one of twelve
distinct hue themes no other machine uses. `init` writes a first inventory from
`~/.ssh/config`, each host pinned to its own theme, and refuses to overwrite.
`export` writes the iPhone workspace (direct SSH routes, public-key references
and `known_hosts` pins; never private keys) and reports on stderr what stayed
behind, such as mux routes and ProxyJump hosts. `source` prints what the Mac
companion loads at launch: that workspace for every group plus the private-key
file behind each credential (the identities the desktop's ssh uses, OpenSSH's
defaults when a route names none), as paths only. The companion bundles the
same output as the `frankenterm-machines` helper. `themes` writes the catalog
the iPhone app bundles.

`attach` connects piped stdin/stdout to an **already running** same-account mux.
It uses the explicit `--socket`, then `FRANKENTERM_UNIX_SOCKET`, then the same
platform runtime socket as the mux server. It never starts a server, creates a
terminal, loads executable configuration or selects another endpoint after a
failure. Unix socket ownership, permissions, peer credentials and the socket's
identity across connection are checked before forwarding. The authenticated
SSH account retains its existing mux access; this is not a device-scoped Via Mac
gateway. Do not allocate an SSH PTY for the binary protocol.

The relay uses 32 KiB per direction with backpressure, a five-second connection
budget, a thirty-second stalled-write budget and a five-second final drain after
EOF. An idle live session stays connected. EOF on stdin closes only mux input
while final replies drain; mux EOF ends the relay even when stdin remains open.
All diagnostics go to stderr. The phone's default attachment command now uses
this endpoint; explicitly configured route commands retain their chosen behavior.

An applied remote `--install-ft` requires a caller-chosen stable transaction ID;
reuse that exact ID after timeout or lost acknowledgement. The current command
publishes a verified immutable pending process-family generation but does not
activate it, rewrite/start the mux service, or stop a live mux.

### Data management

```bash
ft db migrate [--status] [--dry-run]
ft db check [-f <auto|plain|json>]
ft db repair [--dry-run] [--yes] [--no-backup]

ft backup export [-o <dir>] [--sql-dump]
ft backup import <path> [--dry-run] [--verify]

ft export <segments|events|audit|workflows|sessions> [--pane-id <id>] [--since <epoch_ms>]
```

### Learning and auth

```bash
ft learn [<track>] [--status] [--achievements] [--reset] [--complete] [--skip]
ft auth test <service> [--account <name>] [--timeout-secs <1..=1800>]
ft auth status <service> [--account <name>]
ft auth status --all
ft auth bootstrap <service> [--account <name>] [--timeout-secs <1..=1800>]
```

Notes:
- `ft auth` uses the `browser` feature (on by default) for Playwright-based flows.
- `ft auth test` validates bounded local runtime/profile/storage-state evidence;
  it does not launch a browser or prove that a remote service still accepts the
  persisted credentials.
- `ft auth status --all` uses bounded, no-symlink profile discovery and reports
  whether the scan was incomplete or truncated.
- `ft auth bootstrap` is the explicitly interactive command and opens a visible
  browser window.

## Feature-gated commands

```bash
ft tui          # feature tui or ftui (ftui is on by default)
ft mcp serve    # feature mcp (on by default)
ft web          # feature web (on by default); serves HTTP + SSE `/stream/*`
ft sync status  # feature sync (on by default)
```

## Robot mode (stable JSON/TOON)

Robot mode uses stable machine contracts. MCP shares the common envelope and
documented data schemas where the two surfaces expose the same capability;
surface-specific differences are explicit rather than implied parity.

```bash
ft robot help
ft robot quick-start
ft robot state [--include-text] [--tail <n>] [--escapes]
ft robot get-text <pane_id>|--panes <id,id,...>|--all [--tail <n>] [--escapes]
ft robot dom zones|last-command|output-of|exit-code <pane_id> [--command-index <n>]
ft robot send <pane_id> "<text>" [--dry-run] [--verify-submit] [--submit-level <write|composer|submitted|working>] [--wait-for "<pat>"] [--timeout-secs <n>]
ft robot wait-for <pane_id> "<pat>" [--timeout-secs <n>] [--regex]
ft robot search "<fts query>" [--pane <id>] [--since <epoch_ms>] [--until <epoch_ms>] [--limit <n>] [--snippets[=<true|false>]] [--mode <lexical|semantic|hybrid>]
ft robot search-explain "<fts query>" [--pane <id>]
ft robot search-index stats
ft robot search-index reindex [--pane <id>] [--batch-size <n>] [--since <epoch_ms>] [--until <epoch_ms>]
ft robot cass status
ft robot cass search "<query>" [--agent <kind>] [--workspace <substr>] [--days <n>] [--limit <n>]
ft robot cass view <source_path> <line_number> [--context-lines <n>]
ft robot events [--unhandled] [--pane <id>] [--rule-id <id>] [--event-type <type>] [--triage-state <state>] [--label <label>] [--since <nonnegative-epoch-ms>] [--limit <1..4096>] [--cursor <id> --cursor-epoch <32-lowercase-hex> --cursor-scope <64-lowercase-hex>] [--replay-limit <1..4096>] [--start-at-tail]
ft robot events annotate <event_id> --note "<text>" [--by <actor>]
ft robot events annotate <event_id> --clear [--by <actor>]
ft robot events triage <event_id> --state <state> [--by <actor>]
ft robot events triage <event_id> --clear [--by <actor>]
ft robot events label <event_id> --add <label> [--by <actor>]
ft robot events label <event_id> --remove <label>
ft robot events label <event_id> --list
ft robot watch-events [--follow] [--severity <critical|error|warning|info>] [--rule-id <glob>] [--pane <id>] [--unhandled] [--claim] [--cursor <id> --cursor-epoch <32-lowercase-hex> --cursor-scope <64-lowercase-hex>] [--limit <n>] [--heartbeat-interval-ms <ms>] [--poll-interval-ms <ms>] [--max-hz <n>]
ft robot await [--any 'rule:<glob>'|'quiescence:<pane>[:<idle_ms>]'|'state:<pane>:<active|thinking|stuck|idle|human>'] [--all <same condition forms>] [--timeout-secs <n>] [--poll-interval-ms <ms>] [--checkpoint-only] [--cursor <id> --cursor-epoch <32-lowercase-hex> --cursor-scope <64-lowercase-hex>]

ft robot workflow list
ft robot workflow run <name> <pane_id> [--force] [--dry-run]
ft robot workflow status [<execution_id>] [--pane <id>] [--active] [--verbose]
ft robot workflow abort <execution_id> [--reason "..."] [--force]

ft robot rules list [--pack <name>] [--agent-type <type>]
ft robot rules test "<text>" [--trace] [--pack <name>]
ft robot rules show <rule_id>
ft robot rules lint [--pack <name>] [--fixtures] [--strict]

ft robot agents list|running|detect|configure
ft robot accounts list [--pick]
ft robot accounts refresh
ft robot reservations list|reserve|release
ft robot mission state|decisions|pause|resume|abort
ft robot tx plan|run|rollback|show
ft robot health
ft robot proof status [--queue-file <path>] [--source-hash <hash>] [--admission-state <state>]
ft robot approve <code> [--pane <id>] [--fingerprint <hash>] [--dry-run]
ft robot why <code>
ft robot agent-mail-outbox [--manifest <path>] [--entry <path> ...]

ft robot checkpoint save|list|show|delete|rollback
ft robot context status|rotate|history
ft robot work claim|release|complete|list|ready|assign
ft robot fleet status|scale|rebalance|agents
ft robot profile list|show|apply|validate
```

`ft robot events` has three deliberately distinct modes. With no cursor options
it preserves the legacy newest-first snapshot and is not resumable. With
`--start-at-tail` it returns no historical events and establishes an atomic
durable-tail checkpoint in `next_cursor`, `next_cursor_epoch`, and
`next_cursor_scope`. Supplying that complete triple enters resumable
ascending-ID mode; `--replay-limit` is valid only in this mode. The scope is a
SHA-256 fingerprint of every membership filter, including `--since`, so a
token cannot be reused after changing filters. `--since` is a nonnegative Unix
epoch timestamp in milliseconds.

`ft robot watch-events` and `ft robot await` are fixed compact-NDJSON streams
whose closed record union is `docs/json-schema/wa-robot-event-stream-record.json`;
their success, control, and error records do not switch encoding when the
global `--format` setting is JSON-pretty or TOON. In particular,
`--format toon` does not apply to these two streaming commands. Omitting the
cursor triple does not replay existing rows. The command first acquires the
current durable tail atomically and emits a committed `cursor_checkpoint`; only
events created after that successful acquisition are eligible. Except in
`--checkpoint-only` mode, a fresh await therefore emits at least two records:
the baseline checkpoint and one terminal `await_result`. Resume by copying the
complete cursor/epoch/scope triple. Await
conditions may combine rule globs with storage-derived pane quiescence; an
omitted quiescence idle threshold is canonicalized to the configured default
and is part of the scope fingerprint. A missing pane produces a terminal
`robot.pane_not_found` record rather than being mistaken for a pane with no
captured output. `await --checkpoint-only` emits that exact condition-scoped
tail checkpoint and exits, which lets a caller bootstrap a token without a
timeout, a matching event, or terminating a long-lived child process. Each of
`--any` and `--all` accepts at most 16 conditions, and each condition is bounded
to 256 UTF-8 bytes.

Terminal error records preserve a resume token only as one complete canonical
cursor/epoch/scope triple. If no complete canonical token is available, all
three fields are `null`; partial or malformed caller input is never reflected
as apparent cursor authority.

Rule matches inside a composite await are request-local latches. The published
resume cursor advances across irrelevant rows, then holds immediately before
the first rule occurrence needed by a still-incomplete composite. A timeout or
recoverable error returns that held token so a later request replays the hidden
partial match. A successful await commits only through the exact event that
completed the composite, leaving later occurrences in the same storage page
available to the next wait.

`ft robot watch-events --claim` is flush-before-handle and at-least-once. It
atomically leases each persisted event, emits and flushes a pending record whose
public `cursor` is still the last committed checkpoint, whose
`candidate_cursor` identifies the leased event, and whose `pending_finalize`
field is true. It then token-CAS marks the row handled and emits a committed
`cursor_checkpoint`. A known write or flush failure attempts an immediate
token-CAS lease release. If release cannot reach storage, lease expiry remains
the recovery path; a crash also leaves the event eligible for redelivery after
expiry. The durable cursor advances only after successful finalization or
exact evidence that another path already handled the row. In one-shot mode,
ambiguous finalization emits `claim_deferred` with the unchanged committed
triple; follow mode retains that cursor and retries. A missing row advances no
cursor without authoritative retention evidence. Finalization races can
therefore duplicate but cannot silently skip an event. Live-only
`pane_discovered` and `pane_disappeared` notifications have no durable row and
are not claimable.

Every durable event cursor is a three-part token: a nonnegative event ID, a
128-bit lowercase-hex retention epoch, and a 256-bit lowercase-hex scope
fingerprint. Resume commands require all three values. Cursor pages advance
through the exact examined high-water mark even when filters omit rows, while
any pruned, legacy-ambiguous, stale-epoch, wrong-scope, or ahead-of-authority
cursor fails closed with a typed terminal discontinuity. FrankenTerm never
silently re-baselines a durable consumer; intentionally starting fresh uses
`events --start-at-tail` or omits the complete triple for Watch/Await.

In follow mode, a persisted detection received from the live IPC EventBus is a
low-latency wakeup, not an ordering or payload authority. FrankenTerm re-enters
the SQLite cursor drain and emits the exact stored rows in increasing event-ID
order; this prevents out-of-order EventBus publication or dedupe conflicts from
advancing the resumable cursor past an unseen row. Live-only pane-lifecycle
notifications remain direct, best-effort records with `id: null`; the public
relay attaches the follower's current committed cursor triple. The private IPC
subscription requests a heartbeat no slower than the configured durable DB
poll cadence, and each private heartbeat returns the follower to the SQLite
drain. `--heartbeat-interval-ms 0` disables user-visible heartbeat records,
not this private durability wakeup.

`--limit` is the per-poll batch size and must be in `1..=1000`; values outside
that hard bound fail before FrankenTerm opens watch-event storage.

`ft robot send` keeps the default fast path unless the caller asks for delivery
proof. `--verify-submit` returns a submitted-level `submit` receipt; `--submit-level`
selects `write`, `composer`, `submitted`, or `working`. The receipt records the
submission state, requested guarantee level, `guarantee_met`, verification
polls, elapsed time, evidence rule IDs, and idempotency key persisted as the
audit `correlation_id`; replay it with
`ft audit --correlation-id <idempotency_key>`. In the long-running processes
(MCP `wa.send`, workflow `send_verified` in the watcher) every freshly built
receipt is also logged as a
`frankenterm::verified_submit` tracing event with `pane_id`, `agent_type`,
`profile_id`, `profile_version`, `state`, `guarantee_level`, `guarantee_met`,
`elapsed_ms`, `polls`, and `attempts`, never the sent text or the idempotency
key; `ft watch --metrics` counts the watcher's receipts as
`verified_submit_receipts_total{agent_type,state}`. It also exports the
idempotency store's backlog from a census the watcher takes every 5 minutes:
`verified_submit_idempotency_keys{state}`,
`verified_submit_idempotency_census_age_seconds` (how old that census is)
and, while any key is unresolved,
`verified_submit_idempotency_oldest_unresolved_age_seconds`.

`ft robot health` includes an `active_agents` snapshot for operator
convergence polling. The snapshot is bounded and evidence-linked; unavailable
joins such as Beads assignments, recent commits, or proof lanes are reported
explicitly under `active_agent_sources` instead of being inferred.

`ft robot agent-mail-outbox` reads retained Agent Mail outage-spool fixtures and
queued-entry files. It is a read-only contract/replay surface: queued or
`replay_dry_run_ok` rows are not Agent Mail delivery proof, and the command does
not repair, restart, or mutate the shared Agent Mail service.

`ft robot proof status` is the read-only robot projection of the deferred proof
queue. It returns the same status payload as `ft proof status --format json`,
including source freshness, replay eligibility, RCH admission blockers, attempt
counts, and attached-receipt counts.

Examples:
- `ft robot search "compilation failed" --mode lexical`
- `ft robot search "compilation failed" --mode semantic`
- `ft robot search "compilation failed" --mode hybrid`

Notes:
- `ft robot help` emits the machine-readable command inventory by default; use `ft robot --format toon help` for the compact TOON form.
- Distributed panes appear in `state`, `search`, and related persisted-data surfaces, but live `get-text` is intentionally unavailable for them.
- `ft robot dom` is the **semantic pane API** — despite the verb name it returns a **flat list** of live OSC 133 semantic zones, **not** a DOM tree (no nesting, parent/child, or root; the envelope has no `children`). Panes without OSC 133 prompt/input markers return `semantic_data_unavailable=true` instead of guessed command boundaries. Full contract: [`docs/robot-contracts/semantic-pane-api.md`](robot-contracts/semantic-pane-api.md).
- Some NTM-aligned robot families are specialized machine surfaces; they are listed here because they ship, even when most humans stay on the higher-level human CLI.

Policy/redaction:
- `ft get-text`, `ft search`, `ft robot get-text`, `ft robot dom`, and `ft robot search` are policy-gated read/search surfaces.
- Returned text/snippets are passed through the standard secret redactor before output.
- Redaction applies to echoed query/content fields as well (`query`, `snippet`, `content`) for search responses.
- Policy denials return `robot.policy_denied`; approval-required paths return `robot.require_approval` with approval guidance.

## MCP reference

MCP tools mirror robot mode. See `docs/mcp-api-spec.md` and `docs/json-schema/` for details.

Tools (tool IDs currently still use the `wa.*` prefix), as registered in
`mcp_bridge.rs`. Always available, including in degraded mode without a
workspace database:
- wa.state, wa.get_text, wa.wait_for
- wa.rules_list, wa.rules_test
- wa.cass_search, wa.cass_view, wa.cass_status
- wa.tx_plan, wa.tx_show
- wa.attention, wa.rehearsal_score, wa.operating_envelope
- wa.mission_objective_plan, wa.mission_state, wa.mission_explain, wa.steer_plan

Registered only with a workspace database (audited handlers):
- wa.dom, wa.search, wa.events, wa.await_event
- wa.events_annotate, wa.events_triage, wa.events_label
- wa.reservations, wa.reserve, wa.release
- wa.send, wa.workflow_run, wa.workflow_status
- wa.accounts, wa.accounts_refresh
- wa.tx_run, wa.tx_rollback
- wa.mission_pause, wa.mission_resume, wa.mission_abort

There are no MCP tools for rule details or linting, approvals, `why`, or
workflow listing and abort; use the robot CLI for those.

Resources (resource URIs currently still use the `wa://` scheme):
- wa://panes
- wa://events
- wa://accounts
- wa://workflows
- wa://rules
- wa://reservations
