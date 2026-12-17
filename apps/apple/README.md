# Native Apple implementation

This directory contains the shared Swift 6 `FrankenTermKit` package and the Xcode project for the iOS terminal and Mac exporter. iPhone and iPad owners can download the exporter and the full desktop terminal from the [Mac downloads section](../../README.md#mac-downloads-for-iphone-and-ipad-owners).

## Imported OpenSSH host revocations

The native SSH and air-gapped workspace paths now carry `RevokedHostKeys` public
key lists and unsigned OpenSSH KRL v1 files from both desktop exporters to the
phone's verifier. The passive source resolver captures every path in the first
effective assignment, including a complete list of up to sixteen literal
absolute or `~/` paths. Missing, unreadable, unsafe, malformed or unsupported
sources block their canonical host scope, including when another alias is
selected and the original route is omitted from the transfer.

Public revocation resources are deduplicated in the manifest and referenced by
trust records. The verifier checks raw subject and issuer key hashes, exact
certificate key IDs, serial lists, intervals and bitmaps. Intervals stay compact
even through `UInt64.max`; key hashes and IDs use cached sets, and serial checks
use binary search. Fleet endpoints with the same source set share the compiled
immutable policy. SHA-1 here identifies revoked keys; it does not enable SHA-1
SSH signatures.

Catalog version eleven preserves each accepted source once and retains its
canonical scope references. A later export, an older recording, a renamed trust
record or a lower KRL version cannot remove a previously accepted denial.
Public-key, password and interactive authentication all retain the actual peer
identity and recheck that policy, independently for every jump and destination.
A first-use probe reports a revoked peer without exposing a candidate that the
phone could approve as a new pin.

Import details, route and jump-account review, and the Keys screen show source
digests, KRL versions, source timestamps and retained history. Source version
and time are descriptive; they do not establish freshness. Unsupported freshness
requirements and signed or unknown critical KRL sections remain blocked.
See [the SSH package's profile and validation](FrankenTermSSH/README.md#imported-host-revocation-lists-and-krls)
for exact bounds, interoperability evidence and remaining native qualification.

## Independent SSH terminal tabs

A connected direct-SSH machine can open additional terminals with **New
Terminal**, up to four terminal connections per machine. Each tab owns its own
SSH transport, PTY, screen, scrollback, authentication prompts and input history.
The pane strip and pane-navigation shortcuts select the exact tab. Closing one
terminal leaves its siblings running; ending a session and removing its tab are
separate actions.

Connecting and ended tabs remain selectable through the ordinary keyboard
handoff. They receive no input authority. Changing tabs commits composition and
held-key cleanup to the previous source before enabling the selected terminal,
and off-screen output identifies the tab that produced it. Additional tabs use
the selected direct route and sign-in choices without trying a mux attachment.
They require deliberate creation and never reconnect or recreate a shell
automatically. The primary connection retains the existing group, mux and
reconnection behavior.

Each additional tab has a stable local slot UUID. Retrying that tab preserves
its history while creating fresh transport and channel identities. Records left
by removed tabs or an earlier launch are released by themselves when the
journal loads, so their history capacity is reclaimed without a review step;
live siblings are never released. No command content or output is persisted in
that journal.

All tabs share the existing limit of sixteen retained connections and three
pending attempts. Explicit tabs cannot be evicted by background preparation of
another machine. Scene deactivation fences terminal input; workspace replacement,
connection-manager suspension and local key or host revocation settle every
affected tab. A dropped additional terminal waits for an explicit new session.

The Linux Swift 6.4.1 run passed 142 core tests, 64 native regressions, six
multi-terminal scenarios using 13 real SSH connections, and four SFTP ownership
and prompt-isolation scenarios. A subsequent native rebuild passed three focused
route-inheritance scenarios across 14 real SSH key exchanges, including implicit
hop-key fallback and a mixed password/MFA chain. The new SwiftUI scene, Metal
presentation and five hosted app regressions still require an Apple SDK run.
Earlier simulator evidence below does not qualify these new tab interactions.

## Remote files over verified SSH

The native SSH backend supports a dedicated SFTP owner using the same exact
workspace revision, selected destination and jump-host sign-ins, host-key checks,
local revocation policy and foreground authority as terminal connections. A
machine can retain up to four terminals and one file connection independently. The app
admits at most two file owners inside its existing connection and attempt limits.
File owners create no shell, PTY, exec request, terminal input source or session
creation journal, and workspace invalidation and suspension close both kinds.

The machine page's **Remote Files** action also works before opening a terminal,
including accounts that only provide SFTP. Choose the route and the sign-in
method for every account along its jump path, review the destination, then
choose **Connect to Remote Files**. This visit has its own connection lifetime
and leaves the machine's terminal route unchanged. Directory navigation and
transfers retain the exact workspace revision, connection and listing identity.
Both uploads and downloads require a path review; old picker callbacks or
replaced listings cannot redirect a confirmation.

On iPhone and iPad, the selected connected terminal's **More → Remote Files**
action opens a foreground file browser for that exact account and route.
Directory navigation, parent navigation and refresh retain canonical paths and
show when the bounded listing is incomplete. Opening the browser fences terminal
input. Its password and MFA prompts belong to that exact file owner, including
in multiple windows. Temporary system inactivity retains an admitted owner;
backgrounding, dismissal, workspace replacement or loss of the source terminal
retires it. Reconnect is an explicit action after cleanup has settled.

**Upload from Files** coordinates a provider read into a private, protected local
copy before showing its exact byte count, destination directory and editable new
filename. The confirmation uploads those staged bytes even if the provider's
original changes. Progress and cancellation stay attached to the admitted owner,
and an interrupted create warns that a remote partial file may remain. Completed
uploads appear immediately in the current directory using the metadata the server
returned for the new file. **Refresh** still requests a fresh listing. Completed
downloads offer **Save to Files** and **Share**, retaining their local file until
the system presentation finishes. Incomplete downloads are never exported.

The reusable `WorkspaceFilesController` validates receipt direction, exact path
bytes, sizes and progress before publishing a completed local file. Upload
reviews take ownership of the coordinated staging copy through an atomic move
into private, read-only storage, avoiding a second full-file copy. Closing an
unfinished upload preserves its remote path and acknowledged-byte uncertainty,
even when no OPEN acknowledgement arrived. Per-attempt password and MFA
delegates carry a separate editor-owner token: a queued terminal prompt for the
same route cannot borrow a Files sign-in sheet, and a retired Files owner cannot
borrow the restored terminal editor.

`WorkspaceSFTPClient` resolves a directory to its canonical server path and
returns at most 512 entries, with an explicit indication when more exist. Remote
names keep their exact UTF-8 byte identity. Regular-file downloads and uploads
stream through 64-KiB buffers to local files, with a 256-MiB transfer ceiling,
bounded operation deadlines, byte progress and cancellation. Downloads require
a new local destination and become exportable only after complete receipt,
metadata checks, remote close acknowledgement and local synchronization.
Uploads create a new remote file with exclusive creation and restrictive
permissions. An existing destination is never overwritten. Failure may leave an
incomplete remote file; the result retains that uncertainty and the confirmed
byte count, closes its dedicated owner, and never retries, resumes or removes
the remote path automatically. Metadata comparisons detect ordinary concurrent
changes; they do not promise a server-side immutable snapshot or disk durability.

Rebuild the native SSH artifact with `scripts/build-apple-ssh-xcframework.sh`.
It builds libssh2 1.11.2_DEV, the copy libssh2-sys 0.3.4 vendors, pinned by
its crates.io checksum. That libssh2 checks a READLINK/REALPATH response's
declared string extent before copying and releases malformed READ response
buffers on its error exits. The reviewed source patch makes SFTP startup own
its partial and queued response buffers before VERSION completes, so
interruption during startup also releases them. The source hashes and
prepared-cache checks include `src/sftp.c`.
Both a header declaration and a linked version marker are required before SFTP
is available; an older native library is refused before file-connection
networking or authentication. Preparation retains the host-certificate patch
and verifies the combined patched dependency.

The latest extension validation rebuilt both native Swift modules with Swift
6.4.1 and warnings treated as errors, reusing the unchanged, previously built
90-source Kit module. The focused run passed 45 tests: 31 existing native
authentication/trust regressions, 12 Files controller tests and two missing-
delegate policy tests, with no failures or skips. Two additional tests compiled
the exact app password/MFA editor and proxy declarations against the real broker
and verified queued same-route rejection, owner rotation and restoration.
The independent `FrankenTermSSH/Tests/Interop/test_sftp.py` runner passes twelve real OpenSSH SFTP
scenarios: exact-byte download/upload and nonoverwrite, a jump route, stalled
read cancellation, partial-startup cancellation, upload cancellation after a
server write, read expiry, separate terminal/file ownership and capacity, host
revocation, workspace replacement, and three two-login prompt-owner cases for
password, keyboard-interactive and public-key-plus-interactive authentication.
The final run passes all twelve live scenarios in one invocation, with no
skipped fixture tests. Hosted iOS tests cover separate
file ownership, the terminal input fence, temporary inactivity and background
cleanup, immutable upload staging, stale picker/review callbacks, inactive
picker completion, close-before-confirm and editor ownership. Swift
frontend parsing checks the app sources; the hosted tests still require an Apple
SDK and live SFTP fixture. These Linux results do not qualify device behavior.

## Imported machine fonts

Each machine's exported font family and face now reach the native Core Text/Metal renderer. Installed fallback families retain their exported order, followed by the bundled Nerd Font symbols, and ordinary cells preserve an explicitly selected bold or italic base face. Choosing another color scheme retains the machine's exported font unless that theme supplies its own. Appearance changes reuse the existing terminal and font-revision barrier, including when its view is recreated.

Machine details show the resolved font and explain unavailable families, faces and fallbacks once. Unsupported variation axes remain in the workspace and are disclosed as using the selected face's defaults. Font files are not transferred or downloaded; point size remains the phone's local text-size preference. Portable tests cover resolution, substitution, all sixteen manifest fallbacks and color-choice preservation. Hosted tests exercise the actual Metal font and italic-cell rendering; those tests still require an Apple SDK and native execution.

## Source omissions survive the default Mac export

The default **This Mac's FrankenTerm machines** source now carries a typed completeness report from the Rust helper through the Mac's review, group/machine selection, encrypted FTAG archive and installed workspace. Previously the helper's diagnostic notes were dropped by this path. Omitted routes and machines, desktop working-directory/icon/gradient settings, and the inventory source's limits now remain visible. Findings for removed entities attach to a surviving machine, group or workspace so narrowing the selection cannot discard them accidentally.

The existing Send action shows the relevant omissions and offers **Send Available Settings to iPhone** when the selected source is incomplete. Required route and trust policies keep their existing blocking authority. Informational omissions do not invent new authentication permissions or turn every route into a denial. An inventory snapshot explicitly identifies that it does not capture live desktop overrides or running sessions.

The helper's version-two report and legacy version-one notes share a strict duplicate-key-rejecting parser. Reports are limited to 1,024 findings and 256 KiB, with bounded text, valid surviving entity references and no partial-prefix fallback. Local private-key file hints stay outside the exported public manifest. Rust and Swift regressions include helper-to-QR-to-install preservation, selective scope, required policy, legacy notes, malformed envelopes and all-or-fail limits; execution still requires RCH and Swift/Apple toolchains.

## Conditional pane resizing and observed terminal rows

With rebuilt codec-v72 servers and native artifacts, phone size changes and desktop-size restoration carry the exact observed server incarnation, durable pane UUID and live registration. The server checks that witness before admitting work and retains the original pane guard through the resize callback. A reused numeric pane ID cannot redirect that request to its replacement. There is one in-flight resize and one replaceable unsent successor per pane, a 32-pane connection budget and a five-second original deadline. Refusal, an ambiguous result or expiry never downgrades to a numeric resize or automatically replays the effect.

The server reports **Enqueued**, because the terminal's asynchronous resize/reflow worker may still be running. The phone keeps its original desktop-size recovery record until a post-acknowledgment pane listing actually shows that geometry. If observation expires, recovery stays available for a later deliberate restore. This operation does not establish a controller lease, arbitrate with desktop resizing or compare an expected layout revision; older supported dialects retain their existing numeric resize behavior.

On codec v69 and later, the phone also requests a correlated render observation and fetches missing rows against that exact sequence and line layout. Delayed replies cannot overwrite rows changed by newer output or apply coordinates from a previous size, alternate screen or view visit. Unchanged rows can still finish loading while other rows receive output. Refused reads retain the last display and use the existing bounded retry path; successful unchanged observations clear the waiting indication without forcing a repaint. Image-reference tails are decoded completely before sequence metadata is read, although image rendering remains unsupported. Peers without an owned render-metadata snapshot retain these narrower row-coordinate guarantees.

Regression sources cover canonical codec agreement, stale pane witnesses, deferred admission/retirement, ambiguous callbacks, coalescing/deadlines, observed restoration, delayed rows, hide/reopen, busy recovery and metadata replies crossing newer size changes. Rust execution and Apple/device qualification remain outstanding in this environment.

## Coherent mux colors and supported terminal modes

For codec-v71 peers that own render metadata, the mobile client now brackets row acquisition with the same exact pane identity and publication: sequence, dimensions, cursor, alternate screen, mouse-grab state, bracketed paste, focus reporting, reverse video, palette generation and all 265 source colors must agree. A changed publication is discarded and retried through the bounded render scheduler. At most eight metadata queries are outstanding, each with its original five-second deadline. A lost reply or replaced pane cannot silently downgrade this check.

The supported 263 native palette slots travel as bounded RGBA8 data, including independent cursor foreground/background/border, selection colors and alpha. They become a transient override, leaving the machine's configured theme intact for the next pane reset. Reset prefixes, palette delivery and intermediate 16-KiB output chunks neither establish input readiness nor publish a partly applied frame. Encoding and local history capture remain closed until the complete screen reaches the canonical model. Synthetic reset bytes do not clear unanswered-input state.

This extends the existing native mirror; it does not add a second terminal parser or grant a controller lease. Unsupported image cells and server input modes absent from the metadata profile remain outside this snapshot contract. Portable Swift regression tests execute the delivery and ownership behavior; the new Rust codec/native tests and Apple artifacts still require their native build lanes.

## Attach to the existing desktop mux over SSH

An explicit route command takes precedence. A mux route without a command uses `ft mobile attach --stdio --no-auto-start`. For older exports containing only direct SSH routes, the phone looks for that relay on the SSH host, then in the Mac application bundle. On Linux hosts without a relay, it can still use `nc -N -U` for the account's existing private runtime socket. This path checks directory and socket ownership and permissions, rejects symlinks, and refuses to guess a socket when `FRANKENTERM_UNIX_SOCKET` is set. A failed relay is never retried against another socket.

Existing desktop sessions on protocols 46–47 and 61–74 use text-only vector cells. The phone reconstructs those cells with the historical width rules and preserves spacers. Protocol 75 and newer supply cell widths directly. Never reinterpret a malformed modern reply as legacy data. To verify an upgrade, open a previously saved machine with a running desktop pane, check its existing contents, switch away and back, and confirm input and output in that same pane. A list of panes or a new SSH shell alone cannot verify this path.

The `ft mobile attach` relay runs before async runtime, workspace, configuration and logging initialization. It verifies the socket and peer belong to the SSH account, then forwards the existing binary mux protocol with 32 KiB buffers in each direction, bounded stalled writes and bounded final draining. Closing input half-closes the mux stream and still delivers its final replies. Losing the server retires the relay even if SSH stdin stays open. It does not start a mux, create a terminal or fall back to another socket. Access remains that of the authenticated SSH account. Device-scoped Via Mac enrollment is a separate unfinished feature.

New tests exercise the actual CLI and canonical codec frames, both EOF orders, large bidirectional payloads, rejected input with a final reply, socket selection and failure without startup side effects. Rust execution and Apple/device qualification have not run for this command in this environment.

## Two live machines on iPad

In an iPad window at least 720 points wide, **More → Split with Another Machine** opens two stable machine slots. The existing navigation/composition barrier transfers focus to the chosen machine before the pair is shown. Only the focused slot accepts keyboard, pointer, paste, command-composer or remote-size actions; the other continues rendering its existing session and fits that remote grid locally. A shared mux pane keeps the size an interactive slot gave it for as long as it is on screen, so moving focus between the slots never resizes it; it gets its desktop size back when its slot is hidden. An interactive companion whose shared pane is too large to draw at its own size gives the pane the phone's size instead of ending. Tap its view or heading to transfer focus. Choosing a third machine replaces the focused slot without duplicating the other session.

A manual or ended route still requires its normal **Open Terminal** or **New Session** action. Splitting does not grant connection or shell-creation consent. A replacement connection in the observing slot remains a prompt until deliberately focused. Narrowing the window collapses to the focused slot while retaining the pair; widening brings it back. **Close Split** ends the extra presentation, not either remote session. Hidden sessions continue consuming output, and the existing global GPU-resource limit remains unchanged.

Focus loss drops unsent viewport proposals, stops the mux pane following the view's grid, clears stale selection controls and retires local input through the existing handoff. An admitted resize still owns its asynchronous resources until settlement. Local grid fitting rebuilds caret and selection geometry without changing the semantic font revision.

Portable layout/resize cases and hosted renderer/controller regressions cover stable slots, narrow/wide transitions, live output from both SSH channels, stale input refusal, focus-specific input, unchanged companion PTY geometry and manual session policy. These new tests have syntax/source checks but require Swift and Apple execution; the historical simulator results below do not qualify this split implementation.

## Find machines and panes by imported tags

**Fleet Overview** searches imported machine tags alongside names, hosts, pane titles, tabs and working directories. A query such as `production build` can match a machine's environment tag and one of its pane titles together. Search remains literal, case- and diacritic-insensitive, and preserves the imported machine order and captured pane order. Machine/pane scope, connection-status and new-output filters work with tag queries. Tags use the manifest's existing limits and the overview's shared text budget.

## Find the next machine that needs attention

**Next Attention** (⇧⌘J or **More → Next Attention**) visits connection problems, missing route requirements, unresolved input notices and unread output in machine and pane order. The strip offers an alert button when another machine has a problem that needs a decision. **Next New Output** and ⌘J still visit only unread output. Neither action reconnects a failed session, dismisses its notice or resends input.

The overview's **Needs attention** filter includes a connected machine whose previous input may not have arrived, separately labels input that was not sent or stopped partway, and includes keyboard decisions and unread panes. Connection status stays accurate. A machine-wide input notice is not attributed to every mux pane, and a deliberate disconnected state alone is not a failure. The overview records reasons at refresh; incoming activity never changes focus.

Both next actions capture the original session and exact mux navigation plan before waiting for the keyboard handoff. Reconnects, observed pane removal/recreation, reordered inventory and changed source visits invalidate that captured target; a later numeric pane match cannot silently revive it. Portable tests cover filtering, input-disposition evidence and these identity boundaries. The new native navigation test still requires Apple-hosted execution.

## Durable mux pane continuity

Reconnecting a saved mux pane now requires a fresh match of the server incarnation, durable pane UUID and registration ID. The mobile Rust client exposes the existing v71 passive identity query through the C ABI and Swift adapter without subscribing, typing, resizing or changing the desktop's active pane. It bounds concurrent queries to eight, expires them after five seconds and ignores retired replies. Showing a pane rechecks a previously learned identity before attaching.

The phone persists this complete witness with its selected pane and saved phone-size metadata. Moving the same pane between tabs or windows preserves continuity. The phone always opens on a pane when the machine has one, with no notice to dismiss: the remembered pane when its witness matches (or, on the same server run, when this connection cannot learn a witness), otherwise the desktop's active pane, otherwise the first. A restarted server or replaced registration therefore opens the active pane rather than a successor under the old numbers, and a shell this phone creates opens as soon as the pane list has it. Unconfirmed input is never replayed and is not reported, since nothing about it is actionable. Numeric pane IDs alone cannot restore a saved phone size.

Display subscription and permission to control remote geometry are separate: a visible observer can continue receiving output after size control is disabled. Disabling it restores a size this connection adopted, including when the first show did not finish. Enabling it cannot broaden a view-only or input-only connection. This uses the existing geometry protocol; server-enforced controller leases and atomic registration-conditional geometry mutations remain separate work.

New Rust codec, C-boundary, Swift persistence and SSH adapter regressions cover bounded queries, deadlines and late replies, removal/reuse, unchanged and moved panes, replacement, unavailable identities, legacy records and size-control transitions. The XCFramework builder now checks both terminal and mux exports against the public header. These additions have source and syntax checks; they still need RCH Rust execution and Apple-hosted integration runs.

## OpenSSH user certificates in machine exports

`ft mobile export` and `ft mobile source` now preserve explicitly configured `CertificateFile` identities for the existing phone certificate importer and SSH signer. Matching declarations remain additive and ordered across user/system configuration. Certificates precede independently configured raw-key candidates, carry their exact signed public blob and `ssh_user_certificate_v1` requirement, and retain the raw subject fingerprint for protected-key matching. Renewing a certificate changes its offer identity and the configuration revision. A certificate alone never invents a private-key filename or a raw-key fallback.

The exporter verifies OpenSSH v01 user-certificate signatures with the existing OpenSSL dependency: Ed25519, RSA with SHA-256/SHA-512, and NIST P-256/P-384/P-521. Parsing bounds and canonical key, principal, option and signature checks match the phone's supported profile. Each blob is capped at 32 KiB, public certificate sources at 256 files and 2 MiB, and the complete exported certificate set at 1 MiB. Exact duplicate certificates are deduplicated before the combined eight-candidate route limit. Missing, unreadable, malformed, over-budget or unverifiable certificate sources block the complete route policy without publishing a usable prefix. Unsupported path substitutions remain explicit blockers.

The phone still checks validity time, account principals, critical options and PTY/forwarding permissions before authentication; a verified CA signature does not establish that a remote server accepts that CA. Host certificates and host-CA trust remain outside this user-certificate implementation. New regressions cover independent OpenSSH certificate fixtures, renewal, source ordering, malformed signatures, candidate and byte limits, and preservation of private-key inclusion consent. Rust compilation and test execution still require the repository's remote RCH runner.

### Renew an existing certificate on the phone

In **Keys**, an imported certificate identity now shows its expiry and offers **Import Renewed Certificate…**. Select the public OpenSSH certificate file from Files, review its subject, issuing authority, old and new validity, and affected routes, then choose **Install Renewal and Disconnect**. This can repair an expired certificate without re-exporting the workspace or moving its private key. Selection reads at most 64 KiB from an already available local file; it does not download an unavailable cloud file, unlock a key, or contact a server.

The certificate must have a verified signature, the same raw subject key and issuing authority, exactly the same account principals and signed permissions, a later expiry, and no earlier start time. It must be valid now for every route that uses it, including the actual PTY or forwarding role of each destination and bastion. A different key, issuer, account policy or permission set requires a reviewed workspace update. A five-minute review binds the exact credential, source policy, saved revision and issuing store; publication rechecks expiry, revocation and cancellation.

The renewed public certificate is a phone-local overlay in catalog version 9. The imported manifest, envelope digest and protected-key binding remain unchanged. Unchanged and cosmetic reimports retain it; an authentication-path or source-policy change removes it and cannot later reactivate the old renewal. Saving closes this workspace's sessions, creates a new revision and keeps it offline until a fresh **Connect**. An ambiguous save reloads the durable state before another attempt. Certificate authorization on the SSH server is still checked during authentication.

## Complete SSH identity policies in machine exports

The Rust machine-inventory exporter now admits each route's entire ordered public-key candidate set before publishing credentials or private-key file hints. Eight distinct identities are supported; duplicate references to the same key still share one credential. A ninth distinct key, an unreadable or over-budget source, an unresolved explicit identity, or malformed/multiple-key sidecar blocks the route instead of leaving a usable prefix. Mux copies retain the same mandatory refusal, and jump-route readiness propagates it to dependent connections. Other complete routes remain available.

Public-source discovery retains explicit failures at its existing 256-file, 2 MiB aggregate and 64 KiB per-file limits. A missing default public sidecar is ignored only when the corresponding private filename is also absent; checking that requires filesystem metadata, never reading or unlocking private key bytes. Resolve the missing public metadata or deliberately narrow the source identity policy before preparing the affected route. These refusals cannot silently become password fallback.

Regression coverage includes candidate deduplication and boundaries, unavailable jump dependencies, malformed and missing sidecars, private-only default identities and legitimate absent-default fallback. Scoped Rust parsing/formatting and independent source review passed. The required remote test command could not start because `rch` is unavailable; these regressions still require execution through the repository's Rust proof path.

## Rendering under battery, thermal and memory pressure

The native terminal now responds to Low Power Mode and thermal-state changes through its existing display scheduler. Nominal conditions request a 120 Hz ceiling (60 Hz preferred), fair thermal conditions cap that ceiling at 60 Hz, Low Power Mode or serious heat cap it at 30 Hz, and critical heat caps it at 15 Hz. These are presentation requests, not measured frame-rate guarantees. Decorative text and cursor blinking stop in their visible phase while conserving power; cooling restores them from the retained screen without requiring new terminal output.

Memory warnings release idle worker-owned GPU caches and reconstructible accessibility output. Prepared frames and submitted GPU commands retain their exact resources and allocation leases until completion. The latest terminal screen, pending output, parser state, input order, SSH connections and remote geometry remain owned by their existing subsystems. Cache reclamation does not immediately schedule work to refill the cache.

Four portable policy/resource-lifetime regressions and two hosted Rust-to-Metal regressions accompany this implementation. They still require execution with the Swift and Apple toolchains; source review and whitespace checks alone do not establish device behavior. The native-app and device-qualification beads remain open.

## Recover an encrypted workspace from saved QR recordings

From the repository root, the portable Node command accepts saved Mac or iPhone
checkpoints, decoded scanner text, screenshots, animated PNGs and local movies.
Select inputs from the same transfer. Each decoded text line must contain one
FTQR1 ciphertext symbol. Use `--frames -` to read a scanner on standard input.
For image input, install Pillow and zxing-cpp in your Python environment. MP4,
MOV and M4V input also uses PyAV (the `av` package). The reader runs locally.

```sh
node scripts/recover-qr-checkpoints.mjs --save-progress combined.ftqrprogress \
  --recording first.apng --recording second.mp4
node scripts/recover-qr-checkpoints.mjs --output restored.ftairgap \
  combined.ftqrprogress --frames final-scan.txt
```

Use a new output filename each time. Open a partial `.ftqrprogress` in the
iPhone restore picker or the Mac exporter's saved recovery picker to continue.
Open a recovered `.ftairgap` with its original transfer code or the matching
recipient key to authenticate and review the workspace.

If you have the original encrypted file and a checkpoint from the interrupted
scan, generate a repair animation on the sender:

```sh
node scripts/recover-qr-checkpoints.mjs --repair-apng repair.apng \
  --source original.ftairgap combined.ftqrprogress
```

Play the animation while continuing the recipient's scan, or open the recording
in FrankenTerm. Every QR symbol supplies one missing independent piece. For a
large transfer, add `--page N` to repair one page at a time (numbered from 1).
Use `--repair-mp4 repair.mp4` to send the same missing pieces as an H.264 movie.
Movie export requires PyAV with libx264. The writer decodes the finished movie,
checking the QR text and timing of every frame before publishing it.
Both formats hold up to 256 symbols. The animation can hold some symbols longer
so a camera reading at a fixed interval sees a different part of the loop on
its next pass. Use `--repair-frames repair.txt` for all pages
as raw scanner text. Omitting the checkpoint replays the full selected page or
transfer.

Across an air gap, display a single repair request on the receiver and photograph
it on the sender. The QR identifies the encrypted transfer, one page and the
missing independent pieces. The checkpoint and its ciphertext stay on the receiver.

```sh
# Receiver. The default is the first incomplete page.
node scripts/recover-qr-checkpoints.mjs --request-qr request.png combined.ftqrprogress
# Sender. Use a still PNG or JPEG photo of that QR.
node scripts/recover-qr-checkpoints.mjs --repair-mp4 reply.mp4 \
  --source original.ftairgap --request-image request-photo.jpg
```

On the iPhone, open **Repair a page**, pick an incomplete page, then choose
**Show Repair QR**. With the original export open in FrankenTerm Export on the
Mac, choose **Scan iPhone Repair QR** and hold the iPhone QR in front of the Mac camera.
You can also choose **Load Repair QR Photo…** to use a local still image.
Choose **Resume Playback** to cycle through the requested pieces, or **Use All
Pages** to return to normal playback.

Scan the reply into the original receiver session. Repeat for another incomplete
page if needed. A scanner that outputs text can use `--request-text` on the receiver
and `--request-file` on the sender. The source must match the request's full
envelope digest, transfer ID and length. Unlock and workspace review still take
place on the receiver.

## Restored workspaces stay offline

**Done**, closing or cancelling Offline Restore, and relaunching the app keep restored and deliberately disconnected workspaces offline. The catalog's `connectLater` gate now controls native scene admission and remembered-terminal reopening. A fresh **Connect** action durably approves the exact saved workspace revision before its terminal opens or its group prepares connections. Imported auto-connect settings and phone-local preferences remain intact; they cannot approve themselves. Identical recordings and changed exports both re-arm the gate without duplicating identities or weakening host policy.

Entering strict offline restore joins pending connection approval before persisting the gate for every saved workspace. Existing live sessions still require the explicit **Disconnect Sessions and Restore** choice. Cancelling that restore does not undo the choice or reopen a direct shell. Publication failures do not authorize a connection; retries reaffirm the durable write. Portable storage regressions cover approval, stale revisions, cancellation/relaunch, reimport and interrupted writes. The updated native restore UI journey also checks no automatic reconnect after cancellation or publication across relaunch, then deliberate Connect; it requires a fresh Apple-hosted run and is not covered by the historical native results below.

## Host-key verification and phone-local rotation

When an imported SSH or FrankenTerm mux route has no trusted host key, **Keys → Check Host Key** performs a bounded SSH key exchange, directly or through up to three configured jump hosts. For a jump route, review the exact transit accounts and approve **Sign In and Check Host Key**. Each hop uses its existing verified host trust and permitted protected key, password or MFA method. The destination receives no account, key, password, MFA answer or terminal request. All connections opened for the check close before fingerprint review. Compare the complete displayed fingerprint with the server administrator or an existing trusted connection, then explicitly confirm the independent comparison and choose **Trust Verified Host Key**. Receiving the fingerprint from the same untrusted connection alone does not establish the server's identity.

The phone saves a public pin separately from the original imported manifest and envelope digest. Approval retires this workspace's live sessions, creates a new saved revision and keeps it offline until a fresh **Connect**. Reviews cannot cross an app lifecycle change, workspace replacement or another store instance. Existing imported or local pins cannot be replaced through this first-use path, and late revocations, failed-write process-local refusals and mandatory source policy still win.

For a server whose key was verified on this phone, **Check for a Changed Host Key…** uses the same bounded public-key exchange. Its review displays the previous and newly observed fingerprints, requires another independent comparison, and offers **Replace Phone-Verified Key**. An unchanged key reports that no trust change is needed. Replacement is bound to the exact previous phone pin and its source policy; it cannot replace imported pins, change required trust policy or override existing revocations. It updates one host trust record, including routes that share that record, while leaving other trust records for the same endpoint intact. Saving disconnects the workspace and requires a fresh **Connect**.

Local pins survive relaunch and unchanged source-policy reimports. An endpoint, alias or trust-policy change deactivates the old local pin and requires a new review; newly imported positive pins take precedence. Every jump host must already have usable verified trust and an allowed sign-in method; verify missing hop trust first or import it from the Mac. A store-owned, five-minute permission covers only that exact transit path and is rechecked before signing and forwarding. Cancellation, revocation, workspace replacement and expiry retire it; normal destination authentication never inherits it. Backgrounding, restore and closing Keys cancel and join the check. Transient Face ID inactivity can finish without reopening the network or publishing a stale review. Catalog versions 1–9 migrate to version 10 without inventing positive trust or changing authenticated import history.

### Mandatory host and CA signature policy

The Rust desktop exporter and native Mac SSH-source exporter now preserve literal
`HostKeyAlgorithms` and `CASignatureAlgorithms` allowlists. Each destination and
jump host carries its own ordered restrictions through public `.ftworkspace` and
encrypted FTAG export. The phone narrows native negotiation before key exchange,
then verifies the actual exchanged signature before offering credentials. RSA
SHA-256 and SHA-512 remain distinct even when the public key and fingerprint are
identical. A host certificate's CA signature is checked separately from its
subject's exchange signature.

Restrictions are mandatory under `ssh_host_algorithm_policy_v1`. The durable
catalog retains their intersection across same-scope aliases, renamed trust
records and reimports; stripping or widening a later export cannot relax a
policy already accepted on this phone. Route readiness, explicit sign-in
selection, first-use host-key checks, password/MFA authentication and active
session validation all use the effective policy. An empty intersection blocks
access before credentials are offered.

The supported source form is an explicit ordered list of algorithm names.
Default-dependent `+`/`-` expressions and wildcard restrictions remain required
unresolved settings because a passive export cannot infer the source OpenSSH
version's defaults. Valid `^` preference lists remain visibly inactive instead
of creating guessed defaults. OpenSSH key lists and unsigned version-one KRLs
use the separate host-revocation capability; additional freshness requirements
remain unsupported. See the native SSH package's
[algorithm contract](FrankenTermSSH/README.md#mandatory-host-signature-algorithms)
for the exact wire fields and enforcement boundaries.

### Mandatory SSH transport policy

Literal `KexAlgorithms`, `Ciphers` and `MACs` restrictions now travel from both
desktop export paths through workspace review, encrypted transfer and durable
phone policy. The phone selects a supported ordered subset before each SSH
exchange, independently for every bastion and the final destination. It checks
the actual exchanged key-agreement method and both traffic directions' cipher
and MAC before a public-key offer, signing request, password prompt or MFA
response. Read-only host-key probes use the same restrictions.

The fields `kex_algorithms`, `ciphers` and `macs` belong to each `host_trust`
record and require `ssh_transport_algorithm_policy_v1`. Omitting a field adds
no restriction; an empty list deliberately blocks that dimension. Selecting a
subset of a fleet retains other aliases' restrictions on the same canonical
host scope. Catalog version 12 retains their intersection with every earlier
accepted policy. Removing a field, widening a list, renaming an alias or
restoring an older export cannot restore an algorithm already excluded on this
phone. Existing authentication grants retain the exact negotiated evidence for
later policy revalidation.

The iPhone shows imported and effective restrictions in import, host and route
review, including historical restrictions and an explicit **None allowed**
state. The Mac export preview shows the effective lists for the selected
routes. Valid but unavailable algorithms remain visible; an empty intersection
with the native profile makes the route unavailable before authentication.
The current profile includes five Curve25519/ECDH key-exchange methods,
AES-256/128-CTR, and SHA-256/512 encrypt-then-MAC. These restrictions do not add
new cryptographic algorithms. Default-dependent expressions and unknown source
names remain required unresolved findings. See the
[native transport contract](FrankenTermSSH/README.md#mandatory-ssh-transport-algorithms)
for exact names, bounds and validation coverage.

### Mandatory public-key signing policy

Both desktop exporters preserve literal `PubkeyAcceptedAlgorithms` lists,
including the deprecated `PubkeyAcceptedKeyTypes` spelling. The first matching
assignment across both spellings wins. Each destination and jump route carries
its own ordered `pubkey_accepted_algorithms` field and requires
`ssh_public_key_algorithm_policy_v1`; different accounts on the same host do not
merge their authentication restrictions. The field survives public workspace
export, encrypted transfer, machine selection and mux-route copies.

The policy names the exact SSH authentication request algorithm. In particular,
`rsa-sha2-256`, `rsa-sha2-512` and their `-cert-v01@openssh.com` forms remain
distinct; allowing a raw RSA key does not authorize its certificate, or the
reverse. The native backend checks the selected request before sending even an
unsigned key offer, including when the server omits its signature-algorithm
extension. The protected-key broker independently checks the request before
signing, and a changed workspace revision invalidates earlier authorization.

Omitting the field adds no restriction. An empty list denies public-key
authentication; separately permitted password or keyboard-interactive methods
remain available. A literal list cannot enable algorithms absent from the
phone's qualified profile. Phone-generated key assignments must satisfy the
same route policy. Source expressions that depend on OpenSSH defaults (`+`,
`-` or patterns), malformed lists and unknown source names remain explicit
blockers; validated `^` preferences are disclosed as inactive.

The Mac export preview and iPhone import and connection reviews show the
signing restrictions for the relevant accounts. **None allowed** identifies an
empty list. These are account-signing restrictions; host-key, host-certificate
authority and transport policies continue to apply independently.

## Phone-generated SSH identities

**Keys → Create Phone SSH Key** creates an independent Ed25519 key in protected storage. Generation preserves existing sessions and does not connect or change a server. **Export Enrollment Request…** saves a public `.ftkeyrequest` for the Mac-assisted enrollment flow below. **Copy Public Key** remains available for your existing trusted administration method, locally with a two-minute clipboard lifetime. After authorizing the intended server account, use **Choose Routes**. The phone's private key stays in protected storage; Secure Enclave keys remain separate work.

A reviewed choice replaces one route's public-key candidates, including use as a jump host. Host trust, permitted password/MFA methods and required policies still apply; certificate-restricted identities cannot be replaced by a plain key. Changing a choice disconnects this workspace first and requires a fresh **Connect**. Generation alone does neither.

The imported manifest/history stay unchanged. Catalog version 9 retains separate public key metadata and route-policy witnesses alongside locally verified host pins and renewed certificates. Changed routes require review after reimport. Removed routes retain their choices in case they return; the user can explicitly forget them. Local revocation uses the existing fingerprint and session-retirement path. There are at most 16 generated keys and 256 route choices per workspace. Portable compiler checks do not establish Apple Keychain, server interoperability or device qualification.

### Authorize and remove phone-key access through the Mac

1. On the phone, open **Keys**, create or select a usable phone key, and choose **Export Enrollment Request…**. Transfer that public file to the Mac. Opening the request never connects to a server or exports the private key.
2. In FrankenTerm Export, load the intended machine inventory or workspace and choose its machines. Under **Phone Key Access**, choose **Open Request or Results…**, open the request, compare the displayed fingerprint with the phone or a trusted saved record, and choose **Review Selected Accounts**.
3. Select the exact accounts to authorize. The review uses each selected machine's preferred route and displays its complete ordered SSH path, including any host-key aliases. Each bastion is a separate, initially unselected account row. Select both the destination and any bastions that need the phone identity; forwarding through an unselected bastion never edits its key file. Identical accounts on identical paths are grouped, while the same private hostname behind different bastions has separate receipts. Check the fingerprint confirmation and choose **Authorize Phone Key…**; the native confirmation lists the reviewed paths and accounts.
4. Review the independent per-account results. **Reconcile Selected Accounts** reads current state without adding or removing access. **Save Results…** exports the original public request, account names, fingerprints, operation IDs, latest observations, and last requested changes. Reopen the same request or saved results and review current accounts to restore local receipts; nothing resumes automatically.
5. Send the saved results JSON back to the phone and open **Keys → Open Enrollment Results…**, or open the report in FrankenTerm from Files. Review the matching phone-key fingerprint and the complete paths for each route. Nothing is selected initially. Select only the routes you intend to change and confirm the assignment; the phone disconnects this workspace before saving the selected choices together. **Choose Routes** remains available for keys you authorize through another trusted administration method.
6. Make an explicit **Connect** to verify server acceptance. A verified key-file entry is not proof that the server's authentication policy accepts that file or that the phone signed in.

The phone accepts a report only for an existing generated identity with the same key ID, public blob, and fingerprint. Its current workspace supplies all endpoints, ordered bastions, aliases, credentials, and trust policy. A report supplies observations, never a connection path or host-trust approval. Reports are unsigned public files without a freshness guarantee; compare them with the Mac and review the intended accounts. Restricted, uncertain, absent, removed, or unmatched observations do not enable a route choice, and a pending or last-requested removal cannot become enrollment approval.

One local route choice also affects that route's use as a bastion. The report review therefore checks every actual path through which the workspace can authenticate that account, including distinct preceding bastions, before enabling it. A positive observation from one private network cannot cover the same hostname in another. Changes to these paths retire the assignment's policy witness and require review. The store rechecks the workspace revision, protected key, revocations, and selected routes at the single catalog publication; other route choices and the original imported manifest remain intact. Opening a report never connects or edits a server.

The enrollment profile supports direct SSH and `frankenterm_mux` accounts through up to three ordered SSH bastions. Each selected account needs Python 3.8 or later, POSIX file support, and the standard account-database home directory's `.ssh/authorized_keys`; a hop used only for forwarding needs its ordinary SSH forwarding support. Every hop uses the Mac's existing public-key authentication and host trust, with independent strict host-key checking. Explicit host-key aliases are retained as trust names, including on nonstandard ports. Unlock any required Mac identity through your normal trusted workflow first.

The executor constructs its own fixed OpenSSH forwarding chain from reviewed endpoint data. Imported proxy commands and remote commands are never executed. Interactive password/passphrase prompts, agent forwarding, unexpected forwarding, and multiplexed connection reuse remain disabled at every hop. One owned helper process group covers the complete chain and is retired on completion, cancellation, timeout, or bounded-output failure. Each SSH invocation has a bounded deadline of 20 seconds plus eight seconds per bastion, at most 44 seconds; an authorization or removal first inspects the account and may then make a second invocation for the edit. Required certificates, unsupported route policy, Via Mac routes, and source host revocations remain unavailable; no alternate route is selected silently.

For a jump route or explicit host-key alias, the saved target and operation IDs bind the complete ordered route and trust names. This keeps identical private endpoints in different networks separate across restarts, reconciliation, and exported results. Such reports use journal version 3; direct, unaliased reports keep version 2 and their existing operation IDs, and versions 1 and 2 remain readable. Changing the path or an alias creates a separate enrollment identity. Keep the original workspace path when reconciling or removing its earlier entry; a report's route digest never grants authority to reconstruct or connect through a route.

Existing key-file bytes, comments, restrictions, ownership, and permissions are preserved. A matching restricted entry is never duplicated with an unrestricted entry. New directories/files receive private defaults. Symlinked, hard-linked, nonregular, insecurely writable, or oversized key files are refused. An installation inspects first, appends one intended public entry under a bounded lock, syncs it, and reads back the exact result. Each newly added entry carries its phone identity and request-specific operation ID.

**Remove Enrolled Access…** requires the original enrollment request, which is also embedded in saved results. A freshly exported request for the same phone key has a different operation identity and cannot remove the earlier entry. After reviewing current accounts and confirming the fingerprint, the separate removal confirmation identifies the exact request and accounts. Saved reports supply the original public request only; their target lists and receipts never authorize new connections or edits.

Removal disables exactly one unchanged, unrestricted entry installed by that request. It changes the line's initial `s` to `#`, leaving a public audit comment and retaining the inode, file size, permissions, ownership, and all other bytes. It never truncates or replaces the file. Changed comments, indentation, line endings, restrictions, another request's entry, and independently installed copies remain untouched; duplicate exact owned entries require explicit administrator review. A result says **Other matching key entries remain** when the same public key is still present independently. A confirmed removal or absence applies only to the standard file; other server authorization sources may still permit authentication. Existing SSH sessions and remote processes continue.

Scoped removal additionally requires **Linux kernel file leases supported by the remote filesystem**. The helper obtains an exclusive write lease before reading the removal snapshot, checks it before the one-byte edit and readback acknowledgment, and aborts on a lease-break signal. An already-open competing descriptor or a filesystem without lease support prevents removal; there is no advisory-lock-only fallback. Namespace/inode checks remain in place because a file lease does not freeze directory names. The helper also reads the bounded Linux lease-break setting and requires at least 15 seconds, longer than its 12-second process deadline; unavailable or shorter policy refuses removal. Descriptors and the lease are released before the helper sends its result. Inspection and installation retain their broader POSIX profile.

Before either remote mutation, the companion durably records that account's requested direction and uncertain outcome. A lost acknowledgment, failed read, or interrupted write cannot become an invented success or erase earlier uncertainty. Read-only reconciliation preserves whether installation or removal was last requested. Journal version 2 records that provenance; version 1 receipts remain readable without inventing unknown history. Combined reports preserve exact saved results rather than replaying mutation transitions.

Failures on one account remain separate from other reviewed accounts. Storage failure stops the batch. Changing the source, replacing the request, locking/backgrounding the app, or closing the window retires approval and cancels work. The approved operation includes its direction, so installation approval cannot authorize removal. Scene activation and screen wake cannot override a locked session. Normal application termination waits for its owned helpers and receipt updates.

The public request is bounded to 16 KiB and contains one validated Ed25519 identity; the public journal holds at most 256 target accounts. These documents are unencrypted public metadata. Managed authorization files and certificate issuers need their approved administrator workflows. Local phone-key revocation and remote enrollment removal remain separate operations.

Portable validation covers request/journal transitions and SSH boundaries, plus real OpenSSH/libssh transport and real file effects in an isolated account-home fixture. Removal cases include independently authorized copies, restricted entries, interrupted replies, idempotent readback, writer exclusion, unsupported leases, and namespace replacement. Native Apple SDK/UI execution, actual server authorization policy, and phone authentication still need their respective qualification.


## Selective offline exports

The Mac exporter now offers individual machine checkboxes within selected groups. Every selection retains group order and the complete route, jump-host, credential, palette and host-trust dependencies, including negative trust. Excluded machines disappear from every selected group's membership, and unreferenced private material and inclusion decisions are released. The preview shows public-settings size; actual encrypted size and page count follow preparation. Oversized transfers ask the user to narrow the selection explicitly. Public files, FTAG files, QR playback and videos use the same reviewed projection.

After choosing **Include Private Key**, **Use Key on This Mac…** opens the configured identity file directly and prompts for its passphrase when needed; **Choose Matching Key…** remains available. The action is bound to the displayed source path, selected public identity, and current inclusion decision, which are checked again before reading. A matching identity under another source alias can serve a narrowed selection; unrelated excluded keys cannot. Finding a configured path never grants inclusion consent, and the existing unlocker still verifies the actual private/public identity.

## Phone-local automatic connections

For a new encrypted transfer with one ready machine, tap **Restore & Connect**. If the transfer contains several machines, tap the one you want under **Restore & Connect**. Either action saves the whole workspace and opens the selected terminal. The phone checks the saved revision and SSH settings again before connecting. **Restore Offline** saves the workspace for later. Public files, replacements and transfers with no ready machines open the offline receipt.

After an offline restore, tap a machine on the receipt to open its terminal. **Done** dismisses the receipt and leaves the machines offline. From the saved list, tap the workspace for its first ready machine or tap another machine by name. Swipe across the shortcuts to see more. Machines with the same name show their IDs. The info button opens machine settings. Tapping or swiping to another machine in the terminal opens its shell, including on a manual SSH route. Switching back returns to the existing session.

To scan another Mac from the saved list, tap the QR icon next to **+**. If **Scan My Mac** encounters live shells, **Cancel Restore** keeps them running. **Disconnect Sessions and Scan** ends the listed sessions and continues the scan. Closing restore or leaving the app cancels a pending scan. A saved recording or transfer QR can be opened again after an interruption without restarting the app.

New SSH and machine-inventory exports enable **connect on open**. Launch returns to the last machine and group when the installed workspace revision still matches and the machine can be opened. If that machine was removed, replaced or switched off on this phone, a single approved workspace opens its next eligible machine, preferring the configured initial machine. If several workspaces are installed and the bookmark cannot be used, the list lets you choose. Explicitly disconnecting the last machine shown keeps that workspace offline until you open it again.

A brief interruption while opening a machine resumes the same selection. If the last visible machine used a manual SSH route, relaunching opens a fresh shell when its terminal was open. A machine that was only signed in stays signed in. Returning from settings to an iPad split keeps both shells running. The companion displays fresh output immediately, and input goes to the selected terminal.

Each machine's page has **Connect with Group**, an independent preference for this phone, and **Use Workspace Default** to clear the override. A local choice survives relaunch, reimport, renaming, and removal followed by reintroduction of the same stable machine ID. It changes future group preparation without ending an existing session or revoking a deliberate **Connect** action. An explicit local off choice also prevents automatically reopening that machine from the last-viewed-terminal bookmark after relaunch or restore. The group itself must still allow automatic connection. These preferences are stored separately from exported configuration and credential/trust revisions; catalog versions 1–4 migrate to version 5.

## Reading terminal output with VoiceOver

With VoiceOver enabled, the Metal terminal exposes separate logical lines and a **Terminal lines** rotor. **Refresh terminal output**, **Read cursor line**, and **Read newest visible output** are local reading actions; they send no keys or remote requests. Output keeps rendering while the reading snapshot stays in place. Leaving the terminal's accessibility elements or explicitly refreshing obtains the current capture. The header distinguishes the live screen, scrollback, saved output, and newer available output.

The projection preserves verified soft wraps, spaces, wide characters and complete Unicode graphemes, and masks concealed terminal cells. Reading is limited to 128 logical lines, 32 KiB in total and 4 KiB per line, with explicit omission/truncation notices. It retains no transcript on disk. Deactivation and retirement clear the reading snapshot and block retained accessibility actions from recapturing text. The ordinary accessibility value remains available for existing UI automation while the scene is active. The portable projection has regression coverage; UIKit/Metal/VoiceOver behavior must still be qualified on an Apple host with the new native test.

## Direct SSH terminal pointer input

Live direct-SSH terminals now route taps and vertical swipes through the canonical Rust mouse encoder and the keyboard's existing bounded input owner. A click admits its press and release together. Wheel actions are bounded to 32 notches and use negotiated SGR, pixel, UTF-8 or X10 reports; a nongrabbing alternate screen uses canonical arrow-key encoding. Ordinary history inspection stays local. Dragging or holding a remote button is outside this initial pointer profile.

Gestures require the selected source, active scene, live viewport and a completed Metal draw with matching geometry and font metrics. A queued gesture whose grid has changed is discarded without retiring later typing. Composition, focus handoff and deactivation retain their existing admission rules. Hiding the software keyboard retires its responder and then restores a fresh same-source focus with the keyboard hidden, so pointer input remains available. New Rust and Apple-hosted regressions require RCH and native execution; C header checking and portable Swift checks do not establish device behavior.

## Entry points

Open `apps/apple/FrankenTerm.xcodeproj` with a stable Xcode supporting the iOS 26 SDK and Swift 6. The shared `FrankenTerm` scheme builds the iPhone/iPad application; `FrankenTermExport` builds the macOS companion (macOS 14 deployment floor). Both Apple applications link the local package, system cryptography, and pinned Apple Swift Crypto 4.5.2's CryptoExtras for RSA. Swift ASN.1 remains locked with that dependency. Existing Apple Ed25519, ECDSA, HPKE, and archive encryption use CryptoKit/CommonCrypto; RSA uses CryptoExtras' maintained BoringSSL implementation. Linux also uses Swift Crypto for the existing CryptoKit APIs. Development device signing needs the operator's selected team; no team or signing secret is embedded here.

The iOS app provides a native camera scanner, explicit transfer selection, bounded observation admission, authenticated package review, transaction-owned Keychain import, encrypted-file and ordinary public `.ftworkspace` import (including Open in FrankenTerm), and a machine/group browser preserving colors and ordering. Public documents need no transfer code and are clearly identified as unauthenticated, with no included private keys. A newer export of a saved workspace replaces it with one tap on **Replace**. One line above the button names the saved workspace, how many settings change and how many of those are connections or host keys, and says if machines are removed or an older version returns. Opened over a live terminal, the restore first ends the sessions with one tap on **Disconnect Sessions and Restore**, with one line naming the workspaces whose sessions it ends. After **Done**, or after closing the restore, those workspaces remain offline until a deliberate **Connect** action. Every changed value is under Details. Review and saved-workspace screens obtain credential availability, mandatory policies, host rejection, and dependent jump-route requirements from protected storage. **Keys** on a machine page lists the workspace's SSH keys and the host keys it trusts. **Revoke on This Phone** blocks a key's fingerprint in every workspace on the phone. **Stop Trusting on This Phone** blocks one host key from that host and port in every workspace, including later imports. Each asks once, naming the workspaces whose sessions it ends, and then ends them; neither changes the Mac or the server. If the phone cannot save a host-key block, the key stays refused until FrankenTerm quits, and Keys says the block was not saved and offers **Save Block** to try again. A ready direct-SSH route offers **Connect**. That opens the live workspace screen on that machine: the real Rust model, drawn by Metal in the machine's theme and the bundled Pragmasevka Nerd Font, with the native keyboard. The machine/pane rail, its menus and two-finger swipes switch between the group's machines. With a hardware keyboard, ⇧⌘] and ⇧⌘[ switch to the next and previous machine, and ⌘] and ⌘[ step a mux machine's panes, while a terminal has the keyboard. Switching machines keeps the software keyboard up, so neither terminal changes size. A machine, or a mux pane, that prints while it is off screen gets a dot on its chip until it is shown again. Output in its first 3 s off screen does not count: when the keyboard does leave with it (a hardware key hides the software keyboard), its terminal is resized and its shell redraws. Each connected machine keeps its own session, and Kit's navigation focus barrier gives the single keyboard to exactly the selected one. Machines that are not on screen keep reading output but stop building display frames. Dragging the terminal down scrolls back through its history (256 lines), which stays put while output continues; a button or any typing returns to live output, and each machine keeps its place across switches. Keys typed while history is shown are not sent. A server that stops answering (a dropped network, a sleeping or hung host) is reported as a lost connection within about 30 seconds: after each quiet 10 seconds the connection sends one SSH keepalive that asks for a reply, and two further silent intervals end it. When the phone's network changes (Wi-Fi to cellular, or the network back after a gap), each live connection sends a keepalive at once and is reported lost if 10 seconds pass with no answer, so one stranded on the old network reconnects sooner. Changes a moment apart wait out the 2 seconds SSH needs between keepalives, so a connection that answers is not mistaken for a lost one; a keepalive SSH holds back in that time counts as not sent and goes once it can. A server that answers is never disconnected for being idle, and a dropped connection reads as lost rather than as closed by this device. **Select Output** shows the received viewport as read-only text to select and copy (copies stay on the device and expire after two minutes).

**Paste** sends text directly to the selected terminal. The toolbar and edit menu separate nonempty text items with a newline and add no Return at the end. A draft written in **Compose** stays local until you review it and choose **Paste to This Terminal**.

A tap on a link shows its full address beside it, with **Open** (web and mail addresses only) and **Copy Link**; a tap anywhere else puts it away and opens nothing. That covers links a program prints (OSC 8), on a direct session or through a mux pane, and web addresses in plain output, found by the desktop's rules, even where they wrap onto the next row. A link a program prints covers all of its text. An address that runs off the bottom of the screen is not offered until the rest of it is shown. Leaving the screen keeps its sessions running until they are disconnected. A new launch can return to the terminal that was on screen only while its saved workspace retains a deliberate connection approval. Offline restore re-arms the gate and clears the detached terminal's bookmark. Leaving that terminal, or disconnecting its machine, makes the next launch start at the workspace list. Each machine's theme can be changed on the phone: a **Theme** button on the machine page and in the live terminal opens a searchable picker of the workspace's own themes, FrankenTerm's twelve distinct hue themes and every built-in color scheme (the catalog `ThemeCatalog.json`, written by `ft mobile themes` and kept current by a Rust test). A pick re-themes a connected terminal at once and is kept on the phone per workspace and machine. When a workspace first arrives, machines that would look alike get distinct themes automatically, using the desktop's rule (the first free hue 22 degrees clear of the others); a machine added later never recolors the rest. The app is single-scene. Once **Connect** approves the saved workspace revision, showing a group marked auto-connect signs in its opted-in machines in the background. A machine's mux route attaches to its running FrankenTerm panes (see M0 below); when no mux answers there, the machine gets a new shell on its direct SSH route, under that route's own session policy.

When launched independently, the Mac companion loads **this Mac's FrankenTerm machines**. Its bundled `frankenterm-machines` helper reads `machines.toml` and reports each credential's private-key file. The FrankenTermExport target copies in the helper built by `scripts/build-apple-machines-helper.sh` and can fall back to `ft mobile source`. The companion selects every group and loads matching unprotected keys. **Send to iPhone** approves the included keys and starts the live QR display.

With no saved FrankenTerm machines, the exporter checks `~/.ssh/config` when it opens. A single host opens directly on the Send screen. For multiple hosts, choose **Import SSH Config** and select the ones to transfer. **Other Sources → Choose SSH Config File…** opens a different config, and **Open Workspace** opens a local `.ftworkspace` document. The SSH importer accepts up to 128 concrete aliases, reads their referenced public `.pub` identities and each route's effective `UserKnownHostsFile` and `GlobalKnownHostsFile` lists, and presents the resulting routes, host policy, and omissions for review. Trust files are selected independently for each host and jump, including quoted paths, default lists and explicit `none`; unavailable or unsupported required sources block the affected route. Local `Include` files support nested `*` and `?` patterns in lexical order, preserve the containing Host conditions, and resolve relative paths against the user's `~/.ssh`. The frozen source is bounded to 64 file reads, eight nested includes, 2 MiB, 16,384 lines, and 16,384 scanned directory entries; cycles, unsafe file permissions, nonlocal files and symbolic Include paths are refused. It preserves stable entity IDs between exports without evaluating commands, `Match`, environment expansion, DNS, or an SSH agent. Unresolved source semantics remain mandatory route blockers. This passive source uses an explicit default palette; it does not claim to capture live desktop themes or system configuration. The desktop's own machine colors come from `machines.toml` instead: `ft mobile export` writes a `.ftworkspace` from it with each machine's resolved theme (see `docs/cli-reference.md`). Both exports set `auto_connect` on every machine and group: opening the workspace on the phone signs every machine in, and a machine's terminal opens when it is chosen.

When the selected machines share one configured SSH identity that still needs loading, the Send screen shows the private-key path. Choose **Send to iPhone with Private Key** to verify the file and start the QR transfer. For a protected file, enter its local passphrase and choose **Unlock & Send**. To use a key already on the phone, choose **Keep Reference Only** in Details.

Configured-alias `ProxyJump` chains expand to at most three ordered transit hops, including each hop's public identities, account, port, and host trust. Qualified accounts and ports such as `operator@bastion:2222` are preserved per hop. Unselected hops do not become machines, and transit does not activate their shell preferences. Explicit earlier prefixes override later hops' configured proxies while the first hop's own configured chain is preserved. Unresolved aliases, repeated hosts, cycles, and excessive depth remain explicit blockers; an unusable chain is never truncated into a usable prefix.

Existing workspace documents support selection of one or more machine groups with their complete route, jump-host, trust, theme, and credential dependencies. Every canonical identity requires an explicit include-private-key or keep-reference-only decision before encryption. The companion accepts matching **OpenSSH Ed25519, ECDSA P-256/P-384/P-521, and RSA 2048–8192-bit key files**, including passphrase protection using **bcrypt with AES-CTR or AES-CBC at 128, 192, or 256 bits**. The selected file's public algorithm and fingerprint must match before the passphrase prompt appears; actual private-key derivation must match again after decryption. Unlocking runs on the export actor, entirely in memory, with no decrypted temporary file or passphrase-bearing subprocess. For a configured identity, **Use Key on This Mac…** opens the matching file directly. **Choose Matching Key…** lets you browse for another file. The companion releases excluded key material and reports concrete omissions and blocked routes. Selection changes invalidate the previous approval, code, and QR presentation.

The Mac and iPhone key pickers also accept **clear ECDSA SEC1 and PKCS#8 PEM** for P-256/P-384/P-521. Selection validates bounded canonical DER, the exact curve and scalar, maintained native DER import, and the independently derived public identity before normalizing in memory to the existing OpenSSH record inside FTAG. Optional public points may be absent; passive discovery then requires a `.pub` sidecar and never derives the private identity. Encrypted traditional PEM uses the separately bounded source profile below. Eleven focused Linux XCTest cases passed, covering 24 source forms from six OpenSSL-generated identities independently checked by `ssh-keygen`, picker-to-FTAG round trips, malformed input, cancellation and passive discovery. Native CryptoKit DER behavior still requires Apple execution.

Existing encrypted traditional PEM identities can also be selected for Mac offline export or imported into a missing iPhone credential. The source reader accepts RSA PKCS#1 and ECDSA SEC1 files protected with AES-128/192/256-CBC, using OpenSSL's legacy derivation only to read the selected existing file. Headers and ciphertext are bounded before prompting. After unlocking, complete private-key structure and the independently derived algorithm/fingerprint must match the separately reviewed identity. The source file stays unchanged; transferred material remains an OpenSSH container inside authenticated FTAG. DES/3DES and other traditional PEM ciphers remain unsupported. Independent OpenSSL fixtures exercise the production derivation and full importer; native Apple cryptography and UI execution remain to be qualified.

**Save Selected Public Workspace** exports the reviewed public graph without private keys. Required source restrictions survive this format even though it has no archive metadata section. Mac and iPhone share the exact-byte, domain-separated file comparison value; checking it through a trusted separate channel does not make a self-asserted exporter authenticated. Existing filenames are not overwritten.

Choose **Send to iPhone** on the Mac. If some settings are unavailable, the button reads **Send Available Settings to iPhone**. On the iPhone, tap **Scan My Mac** and keep the camera pointed at the same spot. The Mac shows the transfer-code QR first and repeats it between encrypted data frames. The phone reads both automatically, releases the camera and opens the workspace for review. You can also open a screen recording of the live display on the iPhone. A recording that includes the unlock QR and enough data opens the same review without using the camera.

The exporter's backup commands save encrypted `.ftairgap`, lossless APNG or verified MP4 files. Keep the backup code separately. When opening a backup on the iPhone, **Open Saved QR** reads a separate PNG image or recording of its unlock QR. You can also scan the QR on your Mac or paste a saved code.

Playback supports 3, 5 and 10 data symbols per second, periodic source replay and targeted page repair. The phone lists unfinished pages matching the Mac's Repair menu. Each new transfer gets a fresh bundle identity, and playback and saves reuse its frozen envelope. The desktop's **Export to iPhone** action supplies the loaded machine inventory. It excludes later Lua mutations, window overrides and live pane state.

**Open Encrypted Transfer or Recording…** reopens an archived `.ftairgap`, or reconstructs its exact ciphertext from a local MP4, MOV, M4V, PNG, or APNG recording. The Mac reuses the bounded native recording reader: unavailable cloud files and external movie references are refused, and file size, duration, dimensions, decoded frames, QR count, and processing time remain limited. No transfer code, recipient private key, or workspace decryption is needed to recover playback material.

The recovery card reports independent pieces and verified pages. **Stop Reading** retains accepted pieces after the reader stops. **Read Another Recording…** can continue the same partial transfer; competing transfer identities are rejected before their symbols can mix. **Discard Recovery** explicitly starts over. Partial recovery exists only in the current window and is discarded on window closure or deliberate source replacement. An interrupted read that already reconstructed the whole envelope offers **Use Recovered Transfer**.

Only a complete envelope that passes page hashes, whole-envelope digest, and FTAG header/transfer-ID checks can replace the prepared export. Existing source data and prepared ciphertext remain available during an incomplete or unsuccessful recording read. Reopened bytes feed the ordinary playback and repair controls, so the Mac can generate fresh symbols for the phone's unfinished pages and save another encrypted file, APNG, or MP4 without changing the transfer. This integrity check does not establish source trust or authenticate/decrypt the archive. The phone still needs the original separately stored code or matching active recipient key and its ordinary comparison and contents review; reopening a code-mode recording cannot recover its missing code.

**Encrypt Only for This Phone** adds the plan's recipient-bound mode. The phone displays a public, single-part `FTREQ1:UR:BYTES/` request. The Mac accepts it through a dedicated camera scanner or an explicitly selected local QR image, shows the recipient comparison, and requires confirmation against the phone before export. The fixed RFC 9180 Base-mode X25519/HKDF-SHA256/ChaCha20-Poly1305 suite encrypts to that ephemeral request. The phone then collects the ordinary encrypted animation or opens its local `.ftairgap` file, decrypts with its matching in-memory key, and still requires envelope comparison and source/contents review. Code mode remains the default and works without a Mac camera. Recipient-bound recordings are not independent recovery backups: losing the phone's active request key requires a new request and a newly encrypted export.

### Export the inventory loaded by the running desktop

On macOS, choose **FrankenTerm → Export to iPhone…** or the same command in the command palette. Install `FrankenTermExport.app` beside `FrankenTerm.app`, in `~/Applications` or `/Applications`, or inside the desktop bundle's `Contents/Helpers`. The companion opens with the typed machine inventory already loaded by the desktop's successful configuration generation. It collects bounded local public SSH sources without rereading the inventory, reevaluating Lua, opening connections or reading private keys. A configuration change during collection requires a new capture. If the configuration loaded multiple distinct inventories, running-source capture is refused; launch the companion independently to select a static source.

The desktop hands one immutable source to one owned companion through a private inherited pipe, with bounded size and deadlines. The companion requires the version-3 desktop witness and acknowledges the SHA-256 digest of the exact bytes it consumed. A failed handoff or an older companion that ignores the launch flag cannot silently substitute a static inventory. Closing the export window releases the desktop's single-companion admission. The witness records process identity and configuration generation as provenance; it does not authenticate imported SSH trust.

Review groups, individual machines, routes, host policy and source scope, then explicitly choose **Include Private Key → Use Key on This Mac…** or **Choose Matching Key…** for each desired identity. The existing reviewed selection, key validation and encrypted FTAG/QR/file flow are shared with other sources. This capture preserves the loaded typed inventory and current public SSH sources; later Lua table mutations, per-window overrides, live pane state and terminal OSC colors remain outside its scope and are disclosed in the preview and transfer metadata.

### Jump hosts in this Mac's machine inventory

The default Mac source, `ft mobile source`, and `ft mobile export` now carry
`ProxyJump` chains from the machine inventory's SSH aliases. Up to three concrete
configured aliases retain their own endpoint, account, public identities, host
pins, revocations and mandatory policy. A first hop can contribute its configured
prefix; the explicit preceding chain overrides proxy settings on later hops.
Mux routes retain the same chain. Transit records cannot create terminal sessions.

Qualified forms such as `operator@bastion`, `bastion:2222` and
`operator@bastion:2222` override only that hop's account and port. A bracketed
IPv6 target such as `operator@[2001:db8::1]:2222` uses an explicitly configured,
unbracketed Host declaration. Overrides are applied before resolving `%r` and
`%p` in identity filenames, so discovery and export use the same ordered public
key candidates. Each hop keeps its own certificates, authentication policy,
trust files and `HostKeyAlias`; ordinary known-host lookup uses its final port.
Bare-alias route identifiers remain stable. The inventory path still requires
concrete Host declarations; the alternate SSH-config importer also supports its
existing static literal and wildcard-resolved hop profile.

`ProxyJump` and `ProxyCommand` use their first effective assignment. Active proxy
commands, malformed qualified targets, unknown aliases, cycles and excessive
chains cannot become direct fallback routes or partly exported graphs. Group
selection preserves known denials from other resolved routes in the same trust
scope. Discovery reads bounded public key and trust files; the companion's existing
reviewed sealing flow remains responsible for private keys. The complete export
is limited to 256 routes and 256 credentials, including jump dependencies.

SSH aliases also preserve ordered `PreferredAuthentications`, public-key/password/
keyboard-interactive enablement, and the first effective assignment of either
keyboard-interactive spelling. A password-only destination or jump exports no
unusable key requirement. Unsupported mandatory authentication behavior remains
a route blocker. The phone can use public-key and explicit password methods;
preserved keyboard-interactive policy does not imply MFA support.

Seven Rust regression tests cover complete chains, proxy precedence, atomic
refusal, per-hop policies, denial propagation, graph limits and on-disk public
source discovery. This implementation passed scoped rustfmt parsing/formatting
and diff checks; these new Rust tests have not yet run through RCH in this session.
The source is the existing inventory snapshot, not a new running-GUI snapshot API.

## Durable terminal input recovery

An earlier session that disappeared before local teardown completed leaves a conservative **Input outcome unknown** notice, including when the app stopped between sending input and recording its outcome. An explicitly unknown transport outcome also survives a completed local close. The notice remains visible through new output, replacement connections and relaunch until **Dismiss** succeeds. Ordinary completed sessions and cumulative transport-acceptance counters do not invent a crash notice. Existing precise notices still distinguish input that never left the phone, stopped partway or left without a subsequent answer.

Connecting again retires the earlier local owner without silently recording a user acknowledgement. Each route retains its existing connection and new-shell consent. **Dismiss** durably acknowledges only the exact epochs presented, and reports a storage failure in the retained banner. Even a retry after an ambiguously completed write requires a successful durable publication; reading the candidate back is insufficient. A newer epoch cannot be cleared by an older dismissal, and no recovery action replays input or assumes that a remote command completed.

The protected session catalog migrates versions 1 and 2 to version 3 while preserving its continuity anchor and content-free source identities. Normal history compaction retains unresolved recovery notices; reaching their bounded capacity asks for review instead of evicting them. Portable regressions cover the pre-callback crash gap, sealed unknown outcomes, clean-session behavior, repeated reconnect/relaunch, stale and interrupted dismissal, anchored migration and the maximum catalog size. The native killed-launch UI regression now checks retention after unrelated output and a clean return/relaunch; it requires a fresh Apple-hosted run.

## Retained output and session completion

**Search Output** searches canonical rows already retained by the selected terminal, using literal, case-sensitive text on physical screen rows. It neither reads the network nor sends a command. Reads do not move the selected viewport. Search is bounded to 4,096 rows, 4 MiB, 256 pages and 128 matches; the screen reports a reached limit or history changing during the scan. Concealed cells are excluded. Selecting a result revalidates its exact source, geometry, screen, row sequence and matched bytes in the same model transaction that navigates to it. Expired matches remain observations and cannot jump to unrelated output.

The inspection retires the live keyboard before covering the terminal and refuses a late keyboard handoff behind the sheet. **Done** restores the earlier viewing position when its anchors still exist. **Show in Terminal** keeps the selected viewport and offers **Return to Previous View**. A changed or expired bookmark reports failure; it never retargets another terminal. One retained worker owns each search or reveal, and retirement cancels and joins it before model disposal. The preview is a frozen capture of the currently selected received viewport, which can have changed since the match was found.

After a session ends, **View Retained Output** exposes a read-only copy of its last received live viewport, capped at 128 KiB. It is captured after output/input workers settle and before the model is disposed, including when the user had scrolled into older history. It has no model, connection or keyboard authority and uses the same local-only, two-minute-expiring copy policy as Select Output. It remains only in memory until the workspace closes or the controller is replaced. It is not a complete transcript and does not establish that later remote output was received; an incomplete synchronized update is refused explicitly.

Native SSH now reports usable remote exit evidence separately from output EOF and channel closure. Buffered output reaches the model first. After EOF, a readiness-driven two-second window collects a later channel close, nonzero UInt32 exit status or bounded signal name. Each native step reads at most 32 KiB even under continuous control traffic. The pinned libssh2 API cannot distinguish a reported exit status of zero from no exit status, so both remain unknown. Transport loss and local cancellation retain their own reasons. Completion evidence does not resolve the journal's input uncertainty or authorize replay.

The Rust `ft mobile export` / `ft mobile source` path also keeps positive host pins route-specific and unions same-scope revocations across the full inventory, including routes outside a selected group. It reads effective user/global known-hosts files and distinguishes missing sources from unavailable ones. Its bounded passive alias resolver expands unconditional `Include` directives, including `*` and `?` in directory components, in deterministic order within one shared file, byte, depth and traversal budget. Conditional Include/Match, unsupported path substitutions and mandatory source constraints remain route blockers; incomplete includes cannot publish a usable prefix. The repair has independent review, rustfmt parsing/format verification and fixture checks; its Rust regression tests still require the repository's RCH runner.

## Protected SSH authentication

`SSHAuthenticationBroker` implements use of imported Ed25519, ECDSA P-256/P-384/P-521, and RSA-SHA2 identities. A foreground request binds the selected installed-workspace revision, route, account, credential, actual presented host key, transport identity, and original SSH session identifier. The store checks the qualified transport profile, ordered credential policy, complete route dependencies, imported restrictions, protected-key availability, positive host pins, and durable local revocations before allowing a prompt. The same checks run immediately before signing and after the worker returns. Reimport, revocation, cancellation, backgrounding, and protected-storage failure discard delayed results. Request IDs are single-use; one broker owns at most one preparing or signing operation, including a cancelled operation that has not settled.

`SSHUserAuthenticationSigner` constructs the RFC 4252 public-key authentication preimage internally. It offers no arbitrary-message signing API, validates the complete OpenSSH container with the importer's canonical private/public binding checks, and returns the SSH algorithm-tagged signature blob. CryptoKit on Apple and maintained Swift Crypto on Linux perform the existing cryptography; CryptoExtras supplies RSA on both platforms. ECDSA signatures use the required curve-specific SHA-2 hash and canonical positive SSH `mpint` encoding. RSA requires an explicit negotiated `rsa-sha2-256` or `rsa-sha2-512` algorithm while preserving the original `ssh-rsa` key identity and fingerprint. The initial session-identifier profile accepts the 32-, 48-, and 64-byte SHA-2 sizes.

The iOS signer reads the exact Keychain account selected for the route. A new or migrated private key can sign while the device is unlocked. A legacy key protected by user presence asks for Face ID or passcode on first use. After a successful signature the app verifies the new Keychain item before retiring the legacy copy. Cancelling leaves the legacy key available for retry. Imported public metadata lets the app offer a key before accessing its private material. Public metadata must match the independently stored algorithm and fingerprint; it never authorizes signing. The broker admits up to 32 waiting requests in FIFO order across concurrent connections while retaining one protected worker. Its 60-second deadline includes waiting and confirmation. Cancellation, expiry and backgrounding invalidate queued requests; a cancelled native worker keeps its slot until it settles. The broker rechecks current route and credential authority after waiting. No key file, private-key return API or reusable unlocked-key cache is introduced.

The optional `FrankenTermSSHIntegration.WorkspaceNativeSSHAuthentication` adapter joins this broker to the real libssh2 driver. It checks the actual exchange's host key and negotiated methods, exact endpoint, route revision, credential, transport identity and RFC 4252 challenge before offering or using an imported identity. A suspension/resume cycle retires its foreground witness; durable revocation and reimport invalidate retained authority. Direct SSH and FrankenTerm mux routes support the signing families above, explicit SSH password authentication and bounded keyboard-interactive challenges, including up to three ordered jumps with independent methods at each hop. RSA host keys and credentials must sign with SHA-2. User-certificate offers retain their exact validated certificate binding; host certificates and password changes remain unavailable.

### Existing RSA identities

The Mac and phone accept bounded 2048–8192-bit RSA keys from clear or supported
bcrypt-protected OpenSSH containers, and clear two-prime PKCS#1/rsaEncryption
PKCS#8 PEM. Native key validation checks the actual private components and the
source coefficient; legacy CRT exponents must also match independently computed
values. A public fingerprint or copied public header cannot replace that proof.
RSA-PSS-restricted keys, multiprime keys, encrypted legacy PEM, host certificates,
noncanonical integers and out-of-profile key sizes remain unavailable.

The native transport retains at most 1,053 public-key bytes, 1,536 challenge bytes
and 1,044 encoded signature bytes. It signs only the exact negotiated SHA-2
preimage. An unsigned RSA refusal is terminal because libssh2 cannot expose
whether the server understood a SHA-2 offer at that point; it cannot trigger
automatic key iteration or a SHA-1 signature. Independent OpenSSH/OpenSSL fixtures
cover all three common sizes through 8192 bits and both SHA-2 signatures. All 37
native C transport tests passed against pinned libssh2 1.11.1, including the seven
new RSA cases. The 13 changed Swift source/test files passed syntax parsing, but
disk exhaustion blocked compilation before the new Swift RSA tests could run.
Earlier Swift suite results below do not validate this integration. New
CryptoExtras linking, Keychain signing and the RSA picker path require Apple
SDK/device qualification.

The native connection follows the declared jump graph, including nested dependencies, with independent pins and credentials at every hop. Every ancestor retains current foreground, revision and revocation checks. An unsigned credential refusal advances that hop's ordered alternatives only after closing and rebuilding the chain. Transit opens only the next approved `direct-tcpip` channel.

Charged 64 KiB ciphertext queues remove the nested callback deadlock. Written input requires handoff through all ancestors to the root socket, without claiming remote delivery. All 30 native tests passed with libssh2 1.11.1, including large transfers through one to three hops, pin rejection, complete teardown, password failures and mixed password/key forwarding. The 13 live Swift password scenarios and 14 existing Swift actor interoperability tests also passed. These are portable protocol and ownership results; the new password UI still requires Apple SDK and device qualification.

### Choose a route and sign-in method for one machine

Open a machine and choose **Choose Route and Sign-In** to use a different
configured route or an allowed sign-in method. The **Route and Sign-In** sheet
shows the destination and every ordered jump host, including the account,
endpoint, trusted host fingerprints and available key fingerprints. Choose a
method for each account, then use **Review Connection** and confirm the complete
path with **Use Route and Connect** or **Change Route and Connect**. Public-key
sign-in can still require a separately permitted keyboard-interactive second
factor; the review identifies that possibility.

An explicit choice contains exactly one route and one method/key for each peer.
A refused key or password does not try another identity, method or route.
Configured automatic choices retain their existing order; **Use Configured
Choices** restores them after another connection review. These choices live in
the current workspace scene and do not rewrite imported settings or group
defaults. Passwords and MFA answers are never part of the saved choice.

Changing a connection retires and joins only that machine's existing controller,
then starts the reviewed target. Other machine sessions continue. The new target
does not inherit the previous route's retry or mux-pane identity, while any
uncertain input outcome remains visible. Workspace replacement, changed local
policy, backgrounding or a changed controller invalidates the pending review.
The backend checks the exact workspace revision and ordered hop occurrences
again before networking and before each hop sign-in. A key whose local revocation
could not be saved remains refused by the running manager, including at a jump
host.

The independent SSH runner
FrankenTermSSH/Tests/Interop/test_explicit_selection.py exercises password and
keyboard-interactive choices with an imported key still first in every route,
a mixed three-hop path, a refused destination after a prompted hop, and
pre-network rejection of stale, mismatched or unpromptable choices. Its servers
check exact authentication methods, terminal bytes, forwarding destinations and
complete transport teardown.

### Review a changed host key

When a destination or jump host presents a different permitted-algorithm key,
the phone stops that connection and offers **Host Key Changed → Review Host
Identity**. The review uses the original failed handshake. It shows the exact
machine and destination route, the affected jump-host occurrence or destination,
its host, port, SSH account and host-key alias, and the full expected and
presented algorithms and fingerprints. Expected keys are the selected trust
record's currently usable pins; revoked and unsupported pins are excluded.

**Copy Fingerprint** is an explicit, device-local clipboard action that expires
after two minutes. Verify the complete fingerprint through a trusted console or
the machine's administrator using an independent channel. For imported trust,
update the Mac's trusted key, export the workspace again, and review the resulting
workspace update on the phone. For a key previously verified on this phone,
**Keys → Check for a Changed Host Key…** offers the separately reviewed rotation
flow described above. The existing **Choose Route and Sign-In** flow can select
another configured path. A retry checks the existing permitted keys again.
Inspection and copying do not alter trust or approve the new key; local blocks
and mandatory policies remain in force.

The failed transport and its complete jump chain close before the diagnostic is
published. It remains available after failed-start cleanup, but belongs only to
that exact controller and workspace revision. Backgrounding, leaving the scene,
replacing the controller or replacing the workspace retires it. An in-flight
failure cannot repopulate a retired review, and stale copy controls write
nothing. A temporary Face ID interruption hides the review and disables copying
without discarding evidence from an otherwise admitted connection. Generic error
descriptions omit the peer's identity details.

The independent SSH runner
FrankenTermSSH/Tests/Interop/test_host_mismatch.py exercises changed keys during
public-key, password and keyboard-interactive sign-in, a destination after two
verified hops, a middle-hop mismatch, a locally revoked presented key, and a
separately reviewed workspace update followed by a new successful connection.
It checks that mismatched peers receive no authentication or channel requests,
downstream peers are never reached, and complete transport cleanup finishes.
All nine new mismatch tests and eight existing host-trust regressions pass in a
freshly compiled 45-source Store/authentication component with Swift 6 warnings
treated as errors. All seven live scenarios also pass against the real native
Swift and C backend, rebuilt with its 54-source Kit dependency component. These
focused builds do not qualify the full Apple app or device behavior. Hosted iOS
regressions cover review ownership, lifecycle retirement and stale clipboard
actions; executing those new UI cases still requires an Apple SDK.

### Password-only machines and jump hosts

Password routes can connect without an imported private key. A typed choice follows
the saved method order and never silently changes from a refused key to a password.
The phone requests a password only after checking the actual host key against the
saved workspace and confirming that the server advertises SSH password authentication.
The single SecureField sheet identifies the verified account, endpoint and host
fingerprint; it accepts at most 1024 UTF-8 bytes and never saves the password.

The prompt shares the protected broker's bounded worker and deadline. Inactivity,
navigation, cancellation, reimport and revocation retire pending results. Completed
sessions retain normal durable-policy checks during the existing background grace
period. Password machines do not prepare hidden connections or reconnect themselves.
If a destination key is refused after a password hop, explicit **Retry** advances
to the next configured key without retaining the password. Falling back from an
explicit password mux route to direct SSH likewise waits for **Retry**.

The complete SSH package reports 62 passing XCTest cases and two ordinary-run
live-fixture skips, including five new workspace password-authority tests.
The password fixture separately passes all 13 live scenarios without skips. An
updated pre-network test proves that a supported password-hop graph still refuses
before dialing when its caller has no prompt owner. All 1,159 Kit tests passed with
zero failures and zero skips, including eight new broker/selection tests and two
attempt-plan tests. Both packages compiled with warnings treated as errors. Six
iOS prompt/retry tests await an Apple host; changed iOS sources and tests passed
Swift syntax parsing.

`WorkspaceNativeSSHConnection` owns the explicitly selected route from admission before DNS through authentication and the existing terminal pump. It requires a current ready route, a deliberate Connect request and foreground authority. A shared process network scope excludes strict Offline Restore while connections or uncancelled resolver work remain active; restoration refuses instead of silently closing a remote shell. PTY creation is separate and has a production `TerminalSessionJournal` boundary that durably records creation before any remote request. The owner rechecks current authority before terminal operations and joins teardown before releasing its network scope. The live iOS controller binds this owner to the Rust terminal, native input and Metal presentation.

`WorkspaceSSHConnectionManager` shares that existing native backend across scenes, with foreground networking disabled by default, explicit connection confirmation, three pending-attempt slots and at most sixteen retained connection/settlement owners. Its managed facade retains the exact journal and coordinator, so opening a shell cannot substitute a durability callback. An unresolved creation blocks the same installed workspace and machine before DNS across route/revision changes and relaunch; explicit fresh review is required before another attempt. The dedicated journal preserves opaque identifiers and uncertainty without recording terminal contents or credentials. Suspension seals all sources before joining blocked work, shares teardown jobs, and preserves newer resume requests. Closing joins an in-progress creation write and retains failed journal settlement for retry. A pending resize reports busy without closing the terminal.

The journal also preserves a bounded union of **content-free input outcomes**: transport acceptance, accepted input or cleanup bytes, unknown in-flight outcomes and confirmed-unsent input. The live presenter persists these observations before acknowledging an outcome batch. A source-bound coordinator seal requires closed admission and native I/O, retired streams and fully drained input/outcomes. The connection caches that witness before source retirement, so a failed final disk write can be retried without recreating a shell or retaining native resources. None of these observations proves remote execution or authorizes replay. Connecting to a machine acknowledges that machine's earlier settled records by itself and logs them; a record whose session is still open makes the connection wait. What a dropped connection did to the person's input is shown in the session's delivery notice instead (described with reconnects below).

File-backed session history uses a separate continuity anchor: a device-only, unlocked Keychain item on Apple, or a synchronized sibling file for portable validation. Missing or replaced history cannot silently become an empty catalog. Version-one records migrate without losing uncertainty. Initial publication first synchronizes an empty migration-compatible baseline, then creates the anchor and writes the creation marker; storage failure before an epoch is issued remains recoverable without authorizing a shell. Terminal input/output, paste contents, payload hashes and private credentials are never journaled.

Reviewed reimport can enrich a legacy credential's missing public metadata on the same protected account, preserving its private value and access controls. All incoming private/public pairs are checked with production cryptography before any reusable metadata changes. Missing legacy metadata remains compatible; malformed metadata is rejected before private-key fallback. Import also accepts valid complete OpenSSH padding blocks while rejecting malformed or excess padding.

Twenty-nine focused signing/broker tests passed on Linux: an independent OpenSSL verifier checked all four real production signers, exact user-authentication fields, canonical ECDSA encodings and hash selection; actor tests exercised actual signatures completing after revocation, reimport, cancellation and suspension, public identity lookup, foreground replacement, FIFO queue admission, queued cancellation and capacity, and retained cancelled worker ownership. Native Keychain and LocalAuthentication behavior still require an Apple SDK build and passcode-enabled device qualification.

The optional native SSH package separately passed 40 XCTest cases with warnings-as-errors; one additional live-server test is an explicit ordinary-run skip. The combined independent-server harness passed 28 exchanges across 12 test methods, including all four imported signing families, exact PTY bytes, complete owned terminal pumps, nonfatal overlapping resize, delayed revocation/reimport/cancellation, network exclusion, and close before the pump starts. Managed flows verify the real durable marker before channel/PTY/shell requests and join a parked creation write during suspend while preserving a newer resume. New flows prove evidence persists before outcome acknowledgement, active responders block final settlement, a failed final write retries after source retirement without replay or retained native resources, and concurrent close retires an unpublished source exactly once after journal binding. The server supplies synthetic echo data; this is protocol/ownership evidence, not a real shell or physical-iPhone demonstration. See `FrankenTermSSH/README.md` for reproduction commands.

## Shared terminal input and size permissions

Shared panes open ready to type and fitted to the phone. **More → Screen Size** offers **Fit to Phone** (the default), **Keep Desktop Size**, which enables typing, paste and pointer input while preserving the remote grid, and **View Only**. Desktop-size viewing and input initially fit the existing grid locally; keyboard, rotation, pane selection and disconnect never resize, adopt or restore a shared pane in those modes. Changing modes reconnects only after the previous owner settles. A grid beyond the supported terminal limits is fitted to the phone by itself unless the person chose a desktop size in Screen Size; then the ended card offers **Fit to Phone**. These are restrictions on this phone; other connected clients retain their own input and resize permissions.

Tap **+** beside the pane chips to open a tab on the machine's mux. The phone selects it as soon as it appears. **New Tab** is also available in More and on an empty machine. **Paste** beside the machine strip sends clipboard text directly to the selected terminal, even with the keyboard hidden. A paste drafted in Compose keeps its preview.

### Read a wide shared pane at a useful size

For **View Only** and **Keep Desktop Size**, **More → Text Size → Readable Size** shows the grid at the chosen font size and clips it to the phone's viewport. Drag to pan across the pane, pinch or choose Bigger/Smaller to change the text size, and choose **Reveal Cursor** to bring the current cursor into view. **Fit Entire Pane** returns to the overview. A deliberate text-size gesture also enters readable mode from the fitted view. The mode stays with that session controller when its native view is rebuilt; changing the font preference on another machine does not switch this pane's viewing mode.

Local pan owns canvas drags while readable mode is active. The machine/pane strips and hardware navigation remain available. Mouse targeting, links, selection, caret placement and accessibility use the same clamped offset as the drawn grid; a retired or superseded projection cannot direct input. Zoom, pan, cursor reveal and fitting use the existing bounded drawable and do not acquire input authority, reconnect, or propose a different shared PTY size.

Portable viewport regressions cover bounds, coordinate conversions and clipping. Hosted renderer and live-controller coverage checks completed projection ownership, local navigation ownership and unchanged remote dimensions. These new native paths require an Apple-hosted run; historical simulator results elsewhere in this document do not qualify them.

## Bounded shared terminal output

The canonical Rust terminal now offers `Terminal::new_bounded_output`. It uses the existing parser, keyboard/mouse encoders, terminal modes and newline semantics with fixed preallocated byte and record rings. This mode creates no writer thread or unbounded channel and retains no extra `BufWriter` buffer. User input and terminal replies have independent budgets while sharing one ordered stream. The full outer input event is admitted or refused together, including mouse-wheel operations whose nested encoders flush repeatedly. A rejected mouse/focus event preserves logical button, motion and focus state. Bounded paste reserves its complete encoded size before adding either bracket delimiter and rejects executable control bytes.

The caller drives `drain_bounded_output` with a synchronous nonblocking sink. An exact accepted prefix releases its charge; a stalled sink retains it. `bounded_output_status` exposes local acceptance watermarks and whole-reply drops. `try_bounded_focus_change` exposes refused cleanup explicitly. `close_bounded_output` returns idempotent, content-free settlement separating accepted prefixes, bytes never offered, and an uncertain offered prefix after failure. No uncertain bytes may be replayed on a replacement transport. `writer_barrier` returns unsupported in this mode because downstream acceptance is not a remote flush acknowledgment.

This generic constructor removes the hidden unbounded writer; it does not by itself establish parser, image, screen or scrollback limits. The opt-in native model described below adds its own text profile and transfers whole parser replies to the Swift coordinator without a second user-input queue. Sixteen original focused Rust tests cover real parser replies, canonical keyboard/mouse encoding, transactional paste/focus behavior, saturation, partial/stalled sinks and failure uncertainty. They received independent source review but **were not compiled or executed**: the required RCH service/toolchain was unavailable. Required development proof is:

```sh
RCH_REQUIRE_REMOTE=1 RCH_NO_SELF_HEALING=1 rch --no-self-healing exec -- env CARGO_TARGET_DIR=/tmp/ft-bounded-terminal-output cargo test --locked -p frankenterm-term --lib terminalstate::bounded_output::tests -- --nocapture
```

Run the full `frankenterm-term --lib` suite through RCH afterward for desktop regression coverage. This constructor does not claim an iOS-buildable artifact or a native terminal release.

## Canonical native model and session ownership

The existing Rust terminal crate now exposes an opt-in `native` model and `native-ffi` C boundary. `NativeTerminal` uses the canonical parser, negotiated keyboard encoder, newline policy and FTSF capture. Input encoding is pure; whole parser replies remain charged in Rust until the existing Swift coordinator admits or deliberately drops their exact sequence. The C ABI exports generation-checked integer handles and caller-owned buffers, with one immutable acquired frame per session and explicit release. It never returns a Rust pointer or writes to a transport.

The native text profile bounds parser strings across feed calls, screens/history, retained graphemes, hyperlink metadata, replies and frames. Unsupported image execution and clipboard effects are disabled, and capability replies reflect that profile. Native limits do not silently truncate a model and continue presenting it as faithful. Desktop defaults retain the existing full profile. Native state is deliberately refused by the existing checkpoint format until that format can represent its replay semantics.

The optional [`FrankenTermTerminal`](FrankenTermTerminal/README.md) Swift product implements `NativeTerminalModel` against the actual header. `TerminalModelRuntime` joins it to the live session pump, source-bound keyboard, whole-reply handoff, owned-frame delivery and outcome reconciliation. Keyboard transactions span canonical mode sampling and coordinator admission, including composition and held-key cleanup. At most one consumer and one keyboard transaction can wait; no task or unbounded byte queue is created for each event.

Hidden terminals keep parsing and answering requests without creating new snapshots. A history viewport request waits once behind output, like a presentation request. When output evicts the rows a history viewport shows, the view moves to the oldest retained row, or to the live screen when no history remains; the live model and answerbacks continue, and the terminal is never reported unavailable for it. Shutdown stops input admission, settles copied replies and joins active delivery before native release. `NativeSSHTerminalAttachment` provides the corresponding authenticated SSH source, a private driver capability, resize, close and retained acceptance accounting. The published UUID-based channel adapter remains compatible, but its UUID cannot take over the new capability-owned attachment.

Sixteen new portable runtime tests passed as part of the 401-case Kit suite. They exercise the real coordinator and ownership logic with an explicitly opaque injected model; they do not claim Rust execution. The optional Swift binding compiled with warnings treated as errors against the actual C header, and Clang accepted the header/layout assertions as C11 and C++17. The new Rust model/FFI tests are source-reviewed but remain uncompiled and unexecuted because RCH is unavailable. No C-linkable Rust artifact or Apple qualification is implied by these checks.

## Owned shared terminal frames

`frankenterm_term::render::capture_terminal_frame` captures an actual resident viewport from the canonical terminal engine into an owned FTSF version-one full replacement. Each frame reports, under header flag 16, the stable rows of the oldest retained history line and of the live screen's first line, which bound the history viewports a client may select. The desktop mux mirror now uses the same `MirrorColor`, `MirrorCell` and `MirrorRow` conversion from the terminal crate. Complete graphemes survive capture, including strings longer than the former eight-bit text-length field could represent. The capture borrows resident lines, checks geometry, cell counts, UTF-8 spans and hyperlink sizes before allocating its output, and neither parses a second terminal stream nor causes replies, hyperlink rescans, image copies or cold-scrollback reads.

The frame binds the transport and channel UUIDs, route revision, terminal sequence, frame/geometry/palette/font revisions, stable viewport rows, cursor, complete palette and semantic cell attributes. Its fixed-width little-endian tables contain checked spans into one UTF-8 pool; no pointer or Rust object layout crosses the representation. Initial limits cover 512 rows/columns, 65,536 occupied grid positions, one MiB of text, 4,096 links and eight MiB per frame. Images, bidirectional or RTL row layouts and double-size lines fail explicitly until their native representation is implemented. A full replacement avoids requiring an incremental-delta recovery protocol for this first producer. The default Legacy grid is supported; opt-in Page storage is rejected before its lazy legacy view can allocate unbudgeted text and attributes. Page capture requires a bounded native adapter.

`TerminalRenderFrame.decode` independently validates the representation, exact expected source, contiguous table/span layout, UTF-8, attribute codes and resource limits before publishing Swift values. Source identity is provided by the authenticated session owner; a decoded frame grants no authority to connect or send input. The portable slot owner tracks exact leases for the three GPU resource sets, so a stale completion cannot release a newer frame's buffers.

Ten new Rust capture and desktop mirror regression tests cover real parser output, ANSI attributes, split UTF-8, long graphemes, links, sequence consistency, palette/alternate-screen changes, admission bounds, unsupported modes/storage and capture without terminal replies. They are source-reviewed but still require compilation and execution in the authorized RCH build environment. The independent Swift decoder, shader packing, shaping map and slot ownership tests run with the existing portable package suite.

## Native Core Text and Metal display

`NativeTerminalRenderView` consumes the owned canonical frames. Its asynchronous initializer loads the checked-in desktop `background.metal` and `text.metal` resources, compiles their pipelines on one bounded worker and shares the resulting immutable pipelines. The Xcode application bundles those original files directly. The production Swift packer uses the shaders' actual 256-byte uniform allocation, four-byte background cells and 24-byte glyph records.

One serial preparation worker performs full-row Core Text shaping, maps UTF-16 shaping indices back to canonical grapheme cells and rasterizes glyphs into bounded grayscale/color atlases. Shared glyphs are clipped at terminal paint boundaries, including a block cursor covering one column of a wide cell. Palette/RGBA colors, bold/italic/half intensity, reverse video, concealment, underline styles, overline, strikethrough, super/subscript placement, color glyphs and cursor/text blinking are implemented. The v1 LTR contract is explicit; remaining RTL or cross-cell reordered clusters return unsupported. Atlas, glyph and instance overflow returns a capacity failure rather than a partial terminal image.

Each surface retains one replaceable pending full snapshot, one preparation operation and at most one submitted GPU command. Three exact resource leases prevent writes to unfinished GPU work. A process-wide six-slot reservation bounds atlas and buffer allocations to approximately 50 MiB, including resources retained by unfinished commands. Rendering uses an on-demand display link and discrete blink timers. Synchronized-output frames advance semantic state without presenting partial updates. Retirement invalidates callbacks while exact GPU completion retains ownership of submitted resources.

`NativeTerminalView` combines this display with the UIKit text responder. Successful matching-generation GPU completion publishes its caret and actual font/foreground to the input view. Resize, font changes, offscreen cursors and deactivation invalidate old geometry. New input and paste admission stop until a newer matching projection arrives; temporary layout invalidation preserves uncommitted composition. Replacement keyboard sessions must use the same source after old cleanup settles, and retain the currently displayed appearance. `onViewportChange` returns a source-bound measured grid proposal; the session owner must apply canonical terminal and SSH PTY resizing and submit revised frames. Configuration changes advance `fontRevision`, which must match the semantic frame.

This is an implemented reusable native surface, not an enabled connection in the workspace browser. The bounded SSH driver, model ABI, protected workspace authentication adapter and Swift connection owner now exist; the C-linkable iOS Rust artifact and native scene hookup remain outstanding. Apple SDK typechecking, actual shader compilation and device pixel/IME/lifecycle qualification have not run here.

## Hardware keyboard preferences

In a live terminal, **More → Hardware Keyboard** selects **Option as Meta**, **Option Types Characters** for native accents/dead keys, or **Swap Control and Option**. Backspace can send the normal Delete action or canonical Control-Backspace (Ctrl-H in the ordinary terminal protocol). Extended keyboard protocols retain their negotiated encoding. **Save** applies the choices across this device and persists them for relaunch; **Cancel** discards edits and **Use Default Keys** restores the initial choices for review.

Settings use the existing terminal input fence, including both visible iPad split slots. Opening and dismissing the sheet settles held input and restores the selected terminal without reconnecting. A physical press keeps its original mapping through repeats and release, even when another view changes preferences. Physical Command shortcuts, Control-Space, IME composition, paste, and the labelled software helper keys retain their existing ownership.

## Native terminal text input

`NativeTerminalInputView` is a UIKit `UITextInput` responder backed by the existing bounded `TerminalKeyboardSession` and `TerminalInputCoordinator`. Its local TextKit document contains only uncommitted IME text, with selection, tokenizer, delegate notifications, grapheme-safe deletion and UTF-16 boundary checks. `NativeTerminalCaret` ties candidate-window geometry to the same immutable source and monotonically identified layout as the visible renderer. Retiring the view, losing scene activity or replacing focus discards unsubmitted composition and settles source-owned cleanup.

The accessory row provides Esc, Tab, arrows, and one-shot/locked Ctrl and Alt. Its arrows repeat while held. UIKit reports a held hardware key to the terminal only once, so the terminal repeats it: a held Backspace, arrow, Return, Tab, Escape, function key or Ctrl/Alt chord repeats after 0.4 s, every 0.1 s, until released. As on a desktop keyboard, only the last key pressed repeats; a modifier does not stop it. Hardware printable text follows UIKit's text/IME path once; terminal control presses and software Return/Tab use the canonical encoder. Held keys are released through reserved cleanup before composition begins, and failed key-up admission cannot silently forget a held key. The shell can present a bounded paste preview and confirm its exact keyboard/focus-bound request. Only an encoder implementing the source's current paste policy can enable paste; the UI supplies no bracketed-paste mode and no fallback ANSI implementation.

`NativeTerminalInputSurface` supplies the SwiftUI adapter. Its owner must provide an authenticated `TerminalKeyboardSession`, canonical Rust encoder, and matching renderer caret, and finish the old focus handoff before installing a replacement session. The adapter does not create a transport or enable input in the offline workspace browser. Fifteen portable routing/admission regressions passed, including composition cleanup under saturated ordinary input capacity. Nine UIKit-gated tests cover actual text positions, delegate callbacks, composition, caret identity, canonical Return/Tab routing, retirement, and input/paste blocking across invalidated or replayed caret projections; those tests have only passed syntax parsing here and require an Apple SDK test run.

## Implemented invariants

- `WorkspaceStore` serializes the journal, Keychain ownership, and catalog publication under an exclusive persistence lease. Before deleting staged or retired identities, recovery reaffirms the selected catalog's **durability**. Reading renamed bytes after a failed fsync alone does not authorize deletion.
- Import confirmation is tied to an exact decrypted candidate and previously reviewed saved revision. Existing local revocation denies resurrection from an old recording. Missing device keys can be restored from the same backup without duplicating surviving keys.
- The durable catalog remembers accepted bundle/transfer identities, rejects conflicting reuse before staging keys, and requires separate local approval to restore an earlier accepted export. Bundle identities are bound to their exporter across workspaces; transfer IDs and envelope digests cannot be rebound across namespaces. Canonical host-key revocations and mandatory trust requirements survive renamed trust records, replacement, and approved rollback. Migrated transfer identities use the same journal; recovery checks the accepted identity as well as workspace bytes.
- Catalog version four migrates the original single-candidate store, published version-two import history, and published version-three endpoint denials. Every accepted identity, digest, first revision, and global endpoint rejection is preserved. Additional effective-host alias denials and mandatory host-policy requirements survive replacement and approved rollback. The native browser obtains actual Keychain availability and durable local policy in one revision-consistent snapshot, and clears availability on deactivation or protected-storage failure.
- Host-key rejection persists by canonical host and port, independently of imported record IDs. DNS/IDNA, IPv6, and mapped IPv4 spellings cannot remove it. Negative fingerprints take precedence over algorithm labels and positive pins, including a presented certificate authority; certificates themselves still require a future qualified implementation. Every jump hop contributes its own readiness requirements.
- Credential reuse binds both the canonical public fingerprint and algorithm. An import without private material cannot relabel an existing Keychain identity. Matching aliases share material while retaining route-specific candidate order and authentication policy. A blocked candidate does not prohibit a separate permitted candidate.
- Public and encrypted imports reuse compatible protected identities across installed workspaces after checking vault metadata under the same storage lease. Reimporting an unchanged public document can attach a key acquired later while preserving its first acceptance and enforcing the reviewed revision. Replacing one workspace never retires an identity still referenced by another; duplicate private records are not created for shared canonical identities.
- Passive SSH export supports ordinary and OpenSSH v1 hashed `known_hosts`, including nonstandard ports, exact host-key aliases, numeric IPv6 lookup, and revocations. Positive pins require the source lookup to match; negative policy also survives canonical endpoint spelling. Unrelated valid hashes do not disable routes. Malformed hashes, unsupported certificate authorities/markers, and unreadable trust sources cannot silently remove required policy. Source size, alias count, pattern work, and HMAC comparisons are bounded.
- The manifest uses the comprehensive plan's ordered `credential_refs` and `authentication_methods`. Strict core allowlists exclude untyped settings; bounded optional namespaced extensions are discarded before persistence or re-export. Route readiness evaluates every jump, available identities, host pins/revocations and required capabilities independently. The current-plan example is an executable fixture, including mux route policy; this does not implement a mux transport.
- The published catalog contains public manifest bytes and account references, not private containers. `connectLater` remains persisted through restart. Keychain items are device-only, passcode-bound, user-presence protected, nonsynchronizable, and created without overwriting existing accounts.
- `OfflineRestore` distinguishes ciphertext reconstruction, authentication, review, commit, and recovery. Wrong-code retries preserve ciphertext. Suspension discards decrypted previews and retires observation generations. An uncertain publication is reconciled, not blindly repeated.
- Recipient mode binds the exact canonical request ID, public key, advertised envelope limit, and request digest into HPKE setup and the authenticated FTAG header. Unknown modes, malformed headers, wrong requests, over-limit envelopes, and cross-mode fallback are rejected before publication. Only one recipient request exists in a restore actor. Its private key never enters a status, workspace, or persistent store. Backgrounding retains that key only in process memory and requires explicit request resume; close, reset, completed import, or process termination ends its availability. Decrypted review and prior approvals do not survive suspension.
- Native recipient approval binds the complete 32-byte request digest captured by the rendered confirmation control, not merely its displayed abbreviation or a mutable Boolean. The export engine rechecks that digest before sealing. A delayed confirmation, scanner callback, or encryption result cannot silently approve a different destination.
- The HPKE adapter delegates the KEM and key schedule to maintained CryptoKit on Apple and Swift Crypto on Linux. It bounds inputs and performs native X25519 agreement before setup to reject an all-zero result on both sender and receiver paths, including noncanonical low-order aliases. Each local sender context seals once at sequence zero; cancellation cannot return a completed result.
- Recipient envelope caps are checked before allocating an optical receiver. An unrelated destination, wrong mode, or malformed completed envelope discards that selected source and fences its observations while preserving the phone's request for another response. Decrypted packing buffers and owned session keys are cleared where Foundation permits; a private-key copy does not cross the awaited storage-review boundary. This does not guarantee erasure of every copy made by platform cryptography.
- Mac recipient capture uses bounded video buffers and serial Vision QR detection, independent of camera-specific metadata support. It discards late frames, examines at most four frames per second, limits image dimensions and extent, rejects ambiguous requests, and stops after one result or two minutes. Delivery rechecks actual application activity, window attachment, and generation. It records no images or audio.
- Closing the Mac export window clears visible material and the engine's keys, cancels work, and serializes reopening behind final cleanup. Operation identities fence every asynchronous source, key, export, and recording completion. On iOS, protected-storage refreshes run separately from lifecycle transitions, so a delayed catalog read cannot delay suspension or cancellation. Active request display and camera collection keep the screen awake while preserving the user's prior idle-timer setting.
- A QR observation cannot silently change the selected source. Eight bounded strings feed one consumer; there is no task-per-camera-frame fanout. The scanner does not open QR URLs or retain camera images.
- A malformed first optical symbol retires only that candidate and its queued observations, so the next healthy frame can start collection without **Start Over**, even for the same envelope. Stale or cancelled selections leave a healthy candidate intact. The active recipient request and offline connection exclusion survive a rejected candidate.
- An unavailable or interrupted iOS camera keeps verified pages, partial decoder progress and any active phone request, releases the stopped scanner, and exposes an explicit camera retry. Scanner generations fence late failures and observations from retired instances. Unavailability before a scanner can mount follows the same path; it never causes an automatic retry loop or permits a network connection.
- Live playback periodically repeats rotating source fragments while fresh repair sequence numbers continue increasing, so late arrivals can recover even if mixed repair frames are missed. The phone can reset one unfinished page while retaining verified pages and fencing queued callbacks from before the reset.
- Live display, APNG, and MP4 share one fixed QR version-22, level-Q profile with ECC boosting disabled. Its 105-by-105 matrix and four-module quiet zone remain constant across short source frames and long-running repair sequences. The profile admits the complete 767-character conservative framing bound (763 for the current sender), including the longest wrapper and sequence number. A pinned, unmodified Nayuki encoder supplies the matrix; shared grayscale rendering uses whole-module integer scaling with no interpolation.
- Private-key validation binds the manifest algorithm and fingerprint, outer public blob, inner public point and derived private identity. Archive construction and decoding validate bounded portability findings and inactive annotations against retained workspace entities.
- Encrypted source-key admission bounds the PEM/container extent, public-key profile, bcrypt salt (16–64 bytes), work factor (1–64 rounds), passphrase (1–1,024 UTF-8 bytes), and AES output before expensive work. One selected file owns one request and at most five attempts. Cancellation, replacement, and deactivation retire that request; stale callbacks cannot affect a newer selection. A completed key installation retains rollback ownership until the foreground UI accepts it, covering cancellation after the native KDF returns. Swift/platform allocations can retain copies, so clearing owned buffers does not claim forensic memory erasure.
- The source unlocker uses pinned upstream OpenSSH bcrypt/Blowfish, a per-call maintained SHA-512 primitive, and Apple CommonCrypto AES-CTR or AES-CBC with 128-, 192-, or 256-bit keys. Both modes preserve OpenSSH's padding for the container parser; CBC does not apply PKCS#7 unpadding. It validates every decrypted component and the ascending OpenSSH padding, including a valid complete block, before repacking the clear inner OpenSSH container under FTAG encryption. Archive decoding still refuses an encrypted inner key. Source files are never rewritten; the source passphrase is never embedded in the archive.
- Portability records must reference retained entities; required unresolved conditions block their affected routes and dependent hops. Only registered boolean/opacity public desktop annotations may enter the catalog. Unknown optional opaque values are discarded with a content-free notice; unknown required values reject. Older catalogs are sanitized and durably migrated before publication, without changing accepted export identities or allowing failed migration to delete journal-owned keys. Network imports still require the current manifest format.
- **View Backup Code** pauses live playback and shows the backup code as a QR and as text. **Resume Live Transfer** returns to the animation. APNG and MP4 files saved by the exporter contain encrypted data frames only.
- Saved recordings contain every systematic symbol and a repair set. Each APNG frame, timing, loop metadata, and reconstructed envelope are verified before its final name is published. Existing destinations are not overwritten. Larger recordings are rejected before rendering rather than truncated; the initial saved path caps 256 frames, 1024-square raster input, and 128 MiB output. Live transfer remains available for larger bounded envelopes.
- The MP4 writer consumes a typed ciphertext-only source, encodes a bounded 1024-square H.264 stream at 30 fps, then decodes every output frame and verifies its QR payload, presentation time, hold duration, and reconstructed envelope. It caps 1,024 symbols, 9,000 video frames, 256 MiB, and a cooperative 600-second deadline, uses a bounded pixel-buffer pool, and excludes audio and custom metadata. Publication refuses existing destinations, uses an exclusive rename, and synchronizes the file and containing directory. A post-publication durability error retains the valid file and is reported distinctly. Native SDK/codec and physical-camera qualification remain outstanding.

## Verification status and commands

The recorded runs below predate durable pane-identity reconnect and the two-machine iPad split. In particular, their automatic selection of the desktop's active pane after a restart describes historical behavior. The current implementation requires explicit selection when saved continuity cannot be verified; its updated reconnect and split regressions still require a fresh native run.

`MobileOpticalRestoreTests` adds hosted regressions for retaining optical progress and offline exclusion after camera failure, explicit retry, and deferred or retired scanner callbacks. These new native lifecycle tests still need an Apple SDK run; physical camera availability, interruptions and QR capture require device qualification.

**Local connection preferences, VoiceOver reading, and expanded source-key formats:** all 70 Kit source files and 88 test files typecheck on Linux with Swift 6.4.1. Focused XCTest harnesses executed 43 cases with zero failures: 18 source-key, eight accessibility, 11 connection-intent, and six persistent-preference cases. The storage cases cover relaunch, reimport/removal/reintroduction, workspace scoping, interrupted publication, catalog migration, and malformed preferences without credential deletion. The production and test sources compiled in Swift 6 mode; only temporary manual XCTest discovery used Swift 5 compatibility mode. The source-key run includes all 22 independent key pairs, 64 padding variants, and the published AES/bcrypt vectors. Its first run caught a malformed 40-byte expected bcrypt literal; both portable and Apple tests now use the independently checked OpenBSD value. The complete SwiftPM run was blocked by shared disk/memory pressure. These additions still require Apple SDK/runtime qualification; the earlier complete-package and native results below do not establish that qualification.

The new Search Output and retained-output screens, their late-keyboard fence,
and the updated app-hosted SSH assertions have Swift frontend syntax validation
in this executor. They still need an Apple SDK build and hosted run; they are
not covered by the earlier native Apple results recorded below. Portable tests
exercise the canonical history runtime and the same inspection-owner state and
methods; only Apple UI observation annotations depend on SwiftUI availability.

The complete shared package's **661 Linux XCTest cases passed**, with **zero failures or compiler warnings**, using Swift 6.2.1 and warnings as errors. Coverage includes 48 passive SSH-source cases, per-route user/global trust-file selection and revocations, nested and bounded `Include` resolution, hashed `known_hosts` interoperability, full `ProxyJump` dependency round trips, source-policy preservation in public/encrypted exports, cross-workspace identity reuse, exact public-file comparison, cryptographic and multipart-UR vectors, all 8,340 single-byte code-mode FTAG corruptions, both independently generated OpenSSH ECDSA fixture sets for all three curves, encrypted source-key unlocking and attempt ownership, fixed QR capacity/format bits/integer raster geometry, late-arrival source replay, public-document restoration, explicit group/key export decisions, exact numeric preservation, negative-fingerprint precedence, credential aliases and permitted alternatives, required-policy propagation, page repair, metadata boundaries, and portable MP4 timing/reconstruction. Publication fault tests cover shared-key retirement, original imports, migrated transfer-identity bindings, sanitization of legacy public metadata, and actual published version-three catalogs before and after migration writes. The integrated run also covers bounded terminal input ownership, keyboard/composition handoff, native input routing/admission, real SSH signatures checked independently with OpenSSL, protected-signing queue/cancellation/revocation races, session-pump cancellation and outcome delivery, and the model-owner transactions described above. Session-history cases cover source-bound evidence, genuine settlement seals, stale review, missing or replaced catalogs and anchors, legacy migration, all four initial-publication cut points, and final-write recovery after source retirement. The run includes the incoming scrollback/history selection, navigation, clipboard and presentation ownership tests. Render coverage includes source-byte mutations, malformed/bounded snapshots, long Unicode graphemes, causal revisions, exact and foreign GPU slot leases, UTF-16-to-cell mapping, and actual packed bytes against independently read canonical shader declarations. The prior transfer and workspace cases remain included. This result does not execute the Apple-only continuity-anchor test or the new native recovery-screen regression.

The current run includes 21 canonical-history runtime and inspection-owner tests: read-only search pages, exact-match reveal, stale/expired/foreign results, geometry and screen changes, bounded post-EOF capture, concealed-cell masking, joined cancellation, pre-presentation retirement, viewport return bookmarks and refreshed immutable previews. All 661 tests pass with zero skips under the normal Swift 6.2.1 dynamic runtime; no Apple-only test is represented by that count.

Recipient tests verify the exact RFC 9180 Appendix A.2.1 suite, an independently generated 4,222-byte FTAG envelope, every single-byte mutation of that envelope, wrong-recipient and cross-mode rejection, advertised size limits, canonical request parsing, ordinary fountain delivery, and explicit resume/cancellation/source-review behavior without premature storage. Independent eight-mask QR matrix fixtures cover both the complete maximum-length transfer frame and a public recipient request. The same HPKE recipient vectors and full-envelope fixture select CryptoKit on Apple, but have not yet been executed there.

An independent **pyhpke 0.6.5** check decrypted the maintained Swift sender's standalone message and full **4,222-byte FTAG envelope** to the exact expected **1,979-byte archive**, checking request binding, complete header authentication, lengths, codec, and padding. Swift also opened independently generated raw and compressed envelopes. `Tests/validate_recipient_hpke.py` reproduces the optional reverse-direction check using public synthetic fixtures emitted when `FT_HPKE_VALIDATION_DIRECTORY` points to a new directory. The check uses the complete upstream HPKE implementation; no independent tool enters the application dependency graph.

The independent **zxing-cpp 3.1.1 decoder recovered all 24 generated PNGs**, with exact payload bytes and correction level Q, including both maximum-length frames, one-pixel-per-module 113-square rasters, integer-scaled/odd canvases, and all 17 source frames of a complete encrypted workspace. `Tests/validate_fixed_qr.py` reproduces this optional decoder check from production rasters emitted by `FixedQRCodeTests`; its Python dependencies never enter an Apple product. This is a software interoperability result, not a physical-camera qualification.

```sh
swift test --package-path apps/apple/FrankenTermKit -j 2
```

This Linux command uses pinned Swift Crypto for the production HPKE path and OpenSSL for independent deterministic RFC and source-key oracles. Ordinary recipient integration tests therefore exercise the maintained adapter rather than a different test-only implementation. Apple products use CryptoKit and CommonCrypto for those paths, and the pinned CryptoExtras dependency for RSA. The independent CTestOpenSSL oracle remains Linux-only. The original source-key tests use 22 independent `ssh-keygen` encrypted/clear Ed25519/ECDSA pairs, including every such family under each newly admitted AES-192-CTR and AES-CBC profile, 64 independently generated padding variants, published bcrypt vectors for 32/40/48-byte key-and-IV material, and NIST AES-CTR/CBC vectors at all three key sizes. RSA fixtures separately cover 2048-, 4096-, and 8192-bit clear/encrypted OpenSSH and legacy PEM keys. `AppleOpenSSHSourceKeyTests`, `AppleOpticalPresentationTests`, and `AppleOpticalVideoTests` are intentionally Apple-only and are **not** included in the Linux result. The native source-key suite checks the actual CryptoKit/CommonCrypto boundary; the four video tests cover decoded pixels/timing/reconstruction, cancellation and reuse, refusal of an existing destination, and a destination created during encoding.

**Native Apple verification** (macOS 26.1, Xcode 26.1.1, Swift 6.2.1, iOS 26.1 simulator; first run 2026-10-20). Both apps build: `FrankenTerm` for the iOS Simulator and `FrankenTermExport` for macOS. On macOS, `swift test` passes the whole Kit suite including the Apple-only suites above (real H.264 encode, Vision decode, CryptoKit/CommonCrypto). On the iOS Simulator, `xcodebuild test -scheme FrankenTermKit` passes everything except five optical decode tests that skip because Vision cannot create an inference context in the Simulator (they run on macOS and devices). The UIKit input and navigation suites pass there. `FrankenTermTerminal` links the real Rust engine and its tests pass on macOS and the iOS Simulator. `FrankenTermSSH` passes its XCTests on the iOS Simulator and its loopback interop scripts on macOS. The hosted `FrankenTermTests` target draws a real Rust frame through `NativeTerminalRenderView` inside the app and checks glyph orientation. Against a live loopback sshd, it also checks typing, PTY resize, remote exit and review, blocking the server's host key while connected (the connection ends and the next is refused), switching between two connected machines, a machine whose shell printed while another was on screen marked until it is shown, Next New Output showing a machine off screen and then the scratch mux pane that printed there (not the pane that machine last showed), and not offered once that machine has disconnected with a pane still marked, both listed first by the fleet overview's New output filter, Select Output and Copy Selection, a reviewed paste that sends nothing when cancelled and adds no Return when confirmed, scrolling back through the shell's history while output continues, each machine keeping its history position across switches, a frozen server reported lost within its liveness window while an idle one stays connected, a killed server reported as lost, a scratch mux restarted while the phone was away not taken for the one it left even though a pane of the new one has the same pane, tab and window numbers (the phone says the server restarted and shows its active pane), a line the machine never answered before the relay dropped reported as possibly arrived, kept on the next session and never typed again, while answered input is not reported, a dropped machine retrying while the network is away and coming back when it returns (through a relay standing in for the network), reattached to its mux pane (on a mux route and on a plain SSH route's default mux) or signed in for a new shell, a connection that survives two network changes a second apart staying connected while one the relay strands is reported lost within one 10 s interval (direct and through the scratch mux), a retry that meets another host key (a second loopback sshd) being the last, with none after a network change either, a retry whose connection is reset before signing in finished counting as another drop and trying again, a machine whose scratch mux is gone after a drop signing in on its direct route without opening a shell, a network change while connected giving the next drop all three retries, a key typed at the prompt showing on screen in under 50 ms at the median (about 20 ms measured), a machine off screen flooding 150 MB while commands on the machine on screen answer within a second, typed keys still echo in under 50 ms (about 26 ms), and the app does not grow with what it reads, Ctrl+C from the key row stopping a flood on screen, two key-row arrows held at once each sending only what its own finger did, and twelve machines each shown, used and left in turn, all staying connected for under 4 MB each (about 1.4 MB measured; the simulator may not count GPU memory as a device does). It finds links where they are drawn, on a direct session and through a pane of a scratch mux: a link the shell prints (OSC 8), a web address in plain output, and an address that fills three rows exactly, read whole from its first cell and its last. The session-history continuity tests run here too, because their Keychain anchor needs an entitled process; unhosted Kit runs skip them for that reason only. `FrankenTermUITests` drives the M0 journey through the app's own UI: open an encrypted `.ftairgap`, enter its code, review, restore into the Keychain, Connect over direct SSH, type `echo FRANKEN-$((6*7))` and read `FRANKEN-42` back from the terminal's accessibility value, then find it under More > Select Output. The second UI test launches the app again and checks that it returns straight to that terminal and connects it with no tap; the session the ended app left behind is acknowledged without asking. It then checks shell-computed results for: Ctrl+C, Left arrow (tapped, and held so it repeats to the start of the line) and Tab from the accessory row, typed Unicode, the keyboard hidden and brought back with a tap, dragging back to the first lines of history and returning live, vim on the alternate screen exited with Esc, a wider and shorter PTY after rotating to landscape, and the same shell (a variable it set is still set) after a trip to the home screen. Last, a tap on a link the shell printed shows its address; typing goes on after a tap outside puts it away, and a second tap's **Open** hands the address to Safari, with the same shell there on return. The third, given two machines, checks that opening the first signs the second in in the background, that choosing it opens its own shell, and that each keeps its own shell and screen. It then switches between them with ⇧⌘] and ⇧⌘[ and checks that typing reaches the machine on screen, and that the machine just left is not marked for its shell's redraw. Switching by tapping the machine strip resizes neither terminal: each shell traps SIGWINCH and would print. A command that prints after a delay, started before switching away, then marks the first machine's chip with new output until it is shown again. The fleet overview's **New output** filter lists that machine and not the one on screen. **Next New Output** on the strip goes there and then goes away. ⌘J does the same for output the second machine prints while away, and a second ⌘J, with nothing unseen, stays put. Last, it opens the fleet overview with ⌘K and Compose Command with ⇧⌘D. The fourth opens a newer export of the same workspace, whose routes use changed host-trust references, over the live terminal. It checks that one tap ends the sessions, that closing the restore brings the terminal back connected, that **Replace** alone replaces the saved one, and that the terminal then comes back connected and runs a command. The last blocks the server's host key from **Keys** while that machine is connected. Keys lists the host once, though the replacement has a trust record per route for it. One confirmation ends the session and shows the key as blocked. The machine page then offers no **Connect**, and its route says why. It leaves the block saved, so it runs last. All seven, including the **Connect with Group** and killed-launch journeys described with the runner below, passed together on a fresh iPhone 17 Pro (iOS 26.1) on 2026-10-26, and again on 2026-10-27 with phone keys listed above host keys in **Keys**. Earlier that day the first four, with the held-arrow step, passed there too, as they did with the link step on 2026-10-25; before that step was added, they also passed on a fresh iPad Pro 13-inch (M5), iOS 26.1, the same day. Before the strip resize check was added, the first three passed in one run each on fresh simulators on 2026-10-24: iPhone 17 Pro (iOS 26.1), and iPad Pro 13-inch on both iOS 26.1 and iOS 27.0. The iOS 27.0 iPad run was slow, because XCTest sometimes waits 60 s for the app to go idle after keyboard interactions; the iOS 26.1 runs never did. Not yet run: a physical device, Keychain prompts with a passcode, camera capture, performance.

Native artifacts are built locally on a Mac (RCH workers cannot link Apple targets) and are gitignored:

```sh
scripts/build-apple-terminal-xcframework.sh   # frankenterm-term native-ffi -> FrankenTermTerminal/Artifacts
scripts/build-apple-ssh-xcframework.sh        # libssh2 + OpenSSL (checksum-pinned crates.io sources) -> FrankenTermSSH/Artifacts
xcodebuild test -project apps/apple/FrankenTerm.xcodeproj -scheme FrankenTerm \
  -destination 'platform=iOS Simulator,name=iPhone 17 Pro'
```

The simulator build excludes x86_64 (both artifacts ship arm64 slices only). Preserve the tracked `Package.resolved` files: both Apple and Linux builds now resolve the RSA CryptoExtras dependency. The app project keeps its own, with the same pins, at `FrankenTerm.xcodeproj/project.xcworkspace/xcshareddata/swiftpm/Package.resolved`; without it a pinned `xcodebuild` refuses to resolve. Pass `--only-use-versions-from-resolved-file` to `swift build`/`swift test` and `-onlyUsePackageVersionsFromResolvedFile` to `xcodebuild` to retain the reviewed versions. Earlier Apple builds with a system-crypto-only dependency graph could remove those lockfiles; do not commit such deletions.

**UI journey runner notes.** Use a fresh simulator and disposable keys for a first import. Later tests reuse the restored workspace and the last open terminal. Reimporting an existing workspace exercises replacement.

For the QR journey, record the Mac’s live Send display with a reachable SSH machine. Include its unlock QR and enough data frames to reconstruct the transfer. Put the recording in **On My iPhone** and run `-only-testing:FrankenTermUITests/OfflineRestoreConnectUITests/testRecordedSendOpensAFocusedShellInOneTap` with `TEST_RUNNER_FT_UI_RECORDING_NAME` set to a unique filename stem and `TEST_RUNNER_FT_UI_MACHINE_NAME` set to the machine’s name. For a transfer with several machines, also set `TEST_RUNNER_FT_UI_RESTORE_MACHINE_ID` to the desired machine’s ID in the workspace. The test picks the movie in Files, opens the chosen machine in one tap, types a command and asks the remote shell for its terminal size. The recording contains the means to unlock the test workspace.

For the saved package journey, use the following setup.

1. Run an unprivileged loopback `sshd -D -e -f <config>` on 127.0.0.1 with a scratch ed25519 host key. Its `AuthorizedKeysFile` should list only a scratch client key.
2. Seal a workspace for that host, port and user, including the client key, into a `.ftairgap`. For the strip test it needs two machines, which with their group have `auto_connect` set, as the Mac export writes. Any exporter that produces FTAG works, as does a small `FTAG.seal` tool over FrankenTermKit. Note the transfer code it prints. Set `TEST_RUNNER_FT_UI_RESTORE_AND_CONNECT=1` to exercise the combined action. For several machines, also specify `TEST_RUNNER_FT_UI_RESTORE_MACHINE_ID`. The default journey saves offline and opens the machine from the receipt.
3. Keep the simulator unlocked. Freshly imported keys sign automatically. For the strip test, dismiss the keyboard’s slide-to-type tip before testing so it cannot resize the terminal during the SIGWINCH check.
4. Run `TEST_RUNNER_FT_UI_AIRGAP_PATH=<file> TEST_RUNNER_FT_UI_AIRGAP_CODE=<code> TEST_RUNNER_FT_UI_WORKSPACE_NAME=<name> TEST_RUNNER_FT_UI_MACHINE_NAME=<name> xcodebuild test … -only-testing:FrankenTermUITests`. Set `TEST_RUNNER_FT_UI_CONNECT_ON_OPEN=1` for a package with automatic entry enabled to check opening from the list and on cold launch. Optionally also set `TEST_RUNNER_FT_UI_THEME_BACKGROUND=#RRGGBB` to the machine theme's background, and the journey test will check that the terminal renders in that color. If the package's group has a second machine, set `TEST_RUNNER_FT_UI_SECOND_MACHINE_NAME` to its name. The strip test then checks that the second machine signs in in the background and that each keeps its own shell and screen. Another test switches the second machine off **Connect with Group**. It then checks that the group opens without that machine, also after a relaunch, that Connect still connects it, and that **Use Workspace Default** puts it back in the group's background sign-in. Another test ends the app while a silent `read -s` holds typed input unanswered. It checks that the next launch comes back with no notice, sends nothing again, and still runs commands. For the re-import test, set `TEST_RUNNER_FT_UI_REIMPORT_{PATH,CODE}` to a second package of the same workspace (same workspace, machine and exporter IDs) whose routes use changed host-trust references. That test replaces the saved workspace with it in one tap, then connects again. The result bundle keeps a screenshot of every step.

**Hosted live-test runner notes.** The live tests in `FrankenTermTests` skip unless `TEST_RUNNER_FT_LIVE_SSH_{PORT,USER,KEY_PEM_B64,HOST_KEY_B64,OUT}` describe the loopback sshd above: its port and user, the base64 PEM client key, the base64 host key blob, and a host file that the remote shells write. The host-key test also needs `TEST_RUNNER_FT_LIVE_SSH_IMPOSTOR_PORT`, a second loopback sshd with its own scratch host key; set `PerSourcePenalties no` there, since none of its connections authenticate. The mux tests also need `TEST_RUNNER_FT_LIVE_MUX_COMMAND`, a command the loopback shell runs to reach a disposable mux server (`nc -U <socket>`). The restart test also needs `TEST_RUNNER_FT_LIVE_MUX_RESTART`, a script that restarts that server from one of its own panes. It takes the server's pid, a file and a marker; it writes `STOPPING-<marker>` to the file at once, ends the server 2 s later, starts it again with the same config, and writes `RESTARTED-<marker>` once the new server holds the socket. When `TEST_RUNNER_FT_LIVE_SSH_DEFAULT_MUX_PORT` is set, the reconnect test also drops and returns a plain SSH route through it: a third loopback sshd with the first one's host key, whose `ForceCommand` recognizes the app's default mux command (`ft mobile attach --stdio --no-auto-start`) and executes the updated `ft` with `--socket <disposable-socket>`; other commands run as usual. Earlier recorded qualification used the previous `nc` default and does not qualify this new attachment command. Never point it at your own mux: these tests type into its panes, stop and resume its server, and kill the processes running that command. Start the server with its own `HOME`, `FRANKENTERM_LUA_CONFIG=1`, and a config whose `mux-startup` opens one window split into two panes. Restart it before each run. One test ends a pane, and on a one-pane mux the tests that need a second pane skip.

**Isolate the test server before running the hosted tests.** A loopback
connection can still discover a live desktop. For the plain SSH fixture, set
`SetEnv FRANKENTERM_UNIX_SOCKET=/absolute/private/fixture/empty.sock` in its
temporary sshd configuration. Use a fresh directory owned by the test user
with mode 0700. Leave that socket absent. Check through the pinned SSH
connection that the variable survives shell startup and that default
discovery cannot attach. The disconnect tests send shell commands.
Use an explicit `--socket` pointing at a disposable mux for shared-pane
tests. Only supply `TEST_RUNNER_FT_LIVE_SSH_DEFAULT_MUX_PORT` for a separate
server whose default socket has been verified to belong to that disposable mux.

**Hosted Remote Files checks.** Export the five loopback SSH variables above
and enable `Subsystem sftp internal-sftp -d <absolute scratch directory>` on
that disposable server. The three live cases use a Simulator on the same Mac
so they can check the files written by SFTP. The other six cover picker and
prompt ownership. Set `XCTESTRUN` to the arm64 Simulator build's `.xctestrun`,
`UDID` to the test Simulator and `RESULT` to a new private `.xcresult` path.
Complete the host's Simulator audio safety check before running this block.

```sh
set -eu
suite=FrankenTermTests/TerminalSessionControllerTests
xcodebuild test-without-building -xctestrun "$XCTESTRUN" \
  -destination "platform=iOS Simulator,id=$UDID" -parallel-testing-enabled NO \
  -only-testing:FrankenTermTests/WorkspaceFilesScreenTests \
  -only-testing:"$suite/testRemoteFilesStagesInterruptedPickerOnceAndShowsCreatedFileWithoutRefresh" \
  -only-testing:"$suite/testRemoteFilesFreezesUploadBytesAndRejectsStalePickerAndReviewCallbacks" \
  -only-testing:"$suite/testRemoteFilesKeepsASeparateOwnerAcrossTemporaryInactivityAndClosesOnBackground" \
  -only-testing:"$suite/testFilesPasswordOwnerRejectsSameRouteTerminalRequestsAndRestoresOrdinaryPrompt" \
  -only-testing:"$suite/testFilesInteractiveOwnerRejectsSameRouteTerminalRequestsAndClearsOnRotation" \
  -resultBundlePath "$RESULT"
xcrun xcresulttool get test-results summary --path "$RESULT" |
  jq -e 'select(.result == "Passed" and .totalTestCount == 9 and
                .passedTests == 9 and .skippedTests == 0 and .failedTests == 0)'
```

If no cases start, check the Xcode session log for `Installed app`,
`AcquiredPID` and `ReportedReady` in order. A long gap after `AcquiredPID`
means the test host launched but Xcode is still waiting for XCTest. Compare
the app PID with the Simulator's `testmanagerd` session connection timestamp.
Once Simulator services respond again, rerun the same build with a fresh
result path. The count check catches skipped live cases even if Xcode exits
successfully.

**Device fleet probe.** `DeviceFleetProbeUITests` runs on a real iPhone against the FrankenTerm already installed there. It reads every machine chip's accessibility label ("Super Server, connected") and waits until all say connected, up to `TEST_RUNNER_FT_DEVICE_PROBE_WAIT` seconds (default 120). It then attaches the timeline of each machine's states and a screenshot. It never taps a terminal or types, since the panes are the operator's, and it skips unless `TEST_RUNNER_FT_DEVICE_PROBE=1`. Run it in three steps, with the phone unlocked:
1. `xcodebuild build-for-testing -scheme FrankenTerm -destination id=<udid> CODE_SIGN_STYLE=Automatic DEVELOPMENT_TEAM=<team>`.
2. In the generated `.xctestrun`, remove each test target's `UITargetAppPath`, `UITargetAppBundleIdentifier` and the `FrankenTerm.app` entry of `DependentProductPaths`. Keep the edited copy beside the original, because its paths are relative to `__TESTROOT__`.
3. `xcodebuild test-without-building -xctestrun <edited> -destination id=<udid> -only-testing:FrankenTermUITests/DeviceFleetProbeUITests`.

Without the step 2 edit, xcodebuild would install this build over the phone's app.

For an Apple release, render the `frankenterm-ios` native profile with `python3 scripts/release/apple-dsr-profile.py --help` and its listed release inputs. Install the rendered JSON as `repos.d/frankenterm-ios.yaml` in the DSR configuration for that build. Use a clean checkout, the same pinned tag on the controller and signing host, and a fresh DSR output directory. On a Mac whose signing identity is available in its logged-in session, use `--login-session` and a scratch directory accessible to that session. Run `dsr build frankenterm-ios --version <tag-without-v> --target darwin/arm64`. The Apple bundle contains the distribution IPA, Xcode archive, Developer ID exporter, component hashes and dependency inventory. The build notarizes and staples the exporter, then checks the signature, ticket and Gatekeeper assessment on a copy extracted from its buyer ZIP. Pass `--desktop-url` when the full Mac terminal belongs to a different pinned release from the exporter. Development Cargo checks use RCH.

The iPhone links to its release's `FrankenTerm-Mac-Exporter.zip`, which has its own checksum and signature. The developer bundle includes the same signed bytes as `FrankenTermExport.app.zip`. To deliver a separately built full terminal in the same release, pass `--desktop-archive` with its absolute path on the native host and `--desktop-sha256` with the digest of the qualified buyer ZIP. The build verifies its signature, notarization and identity, preserves its bytes and records its original version in `apple-release.json`.

## Critical continuation

The linked Rust artifact and the native scene hookup exist. `TerminalSessionController` (TerminalSessionScreen.swift) binds the connection manager, journal, model runtime, `TerminalViewportResize` and Metal/input surfaces to one attachment. `WorkspaceTerminalScene` keeps a primary controller per connected machine and up to three explicitly added direct-SSH controllers under Kit's navigation focus owner. The earlier UI journeys and hosted tests exercise the primary connection on the simulator, including the machine theme as the terminal's base palette. The additional-tab UI and physical-device qualification remain outstanding.

The phone attaches to existing panes through exported `frankenterm_mux` routes or the default mux socket of a plain SSH route. A dropped connection retries three times, 1, 2 and 4 seconds apart. A network change grants dropped or retrying machines three more attempts and replenishes a connected machine's next retry budget. Automatic pane return requires the complete fresh identity described above; restart, replacement and legacy/unavailable identity require explicit selection. If the mux is gone, no shell opens in its place. A direct shell reconnects signed in and waits for **New Session**. Refused credentials and changed host keys never retry; transport failures do, with host verification before each authentication.

Nothing typed before a drop is sent again. A notice distinguishes input that never left the phone, input that may have arrived, and input stopped partway. It remains on that machine through reconnects and new sessions until dismissed. For mux input, uncertainty means the server had not confirmed the write. The pane retains that fact across launches and can disclose it again on return. A killed app similarly discloses unanswered input when that machine next opens. Only the uncertainty is persisted, never the typed content.

Off-screen output marks the machine and pane without changing the selection. **Next New Output** and the fleet overview visit available marked destinations in strip order. Shown panes use server updates; never-shown panes are marked only when successive inventories show scrolling or cursor movement at the same size. Inventory polling occurs every 5 seconds on screen and every 30 seconds off screen; updates within 3 seconds of hiding a pane are ignored because restoring desktop geometry can redraw it. Hosted tests cover the scratch mux; real-desktop/device qualification remains open.

The Mac's typed live-workspace snapshot still needs to feed the export engine alongside passive SSH sources and document selection. Server-enforced mux controller leases and coherent observation snapshots remain incomplete. Further OpenSSH protection profiles, host certificates and native certificate interoperability need qualification or implementation as appropriate. Recipient mode has portable protocol evidence; CryptoKit and bidirectional-camera behavior still need native qualification.

Native qualification must specifically verify Keychain metadata-only queries under the chosen ACL, protected-storage interruption, CryptoKit ECDSA/HPKE and CommonCrypto source-key behavior, passphrase prompt/cancellation during app deactivation, recipient request confirmation/resume/cancellation and local-file handoff, Mac camera permission/interruption and window-close cleanup, source selection and page repair during camera loss, code concealment during app deactivation, current Image I/O APNG and AVFoundation/Vision MP4 behavior, fixed symbol geometry, and physical display/camera decoding at every offered speed. Device and SDK evidence must not be inferred from the portable tests.

