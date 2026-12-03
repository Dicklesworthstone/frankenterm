# Storage and Index Tuning

ft uses SQLite in WAL (Write-Ahead Logging) mode with a single-writer,
multiple-reader architecture. Full-text search is powered by FTS5. This
document covers how to monitor, tune, and maintain both.

## Architecture Overview

```
Write path:  caller → StorageHandle → mpsc queue → writer thread → SQLite (WAL)
Read path:   caller → StorageHandle → new read connection → SQLite (WAL)
Search path: caller → FTS5 query → output_segments_fts virtual table
```

- **Single writer:** All writes go through a bounded mpsc channel to a
  dedicated thread. This serializes writes and avoids SQLite lock
  contention.
- **Multiple readers:** Read operations open their own connections and
  run concurrently with the writer thanks to WAL mode.
- **Write queue:** Bounded at 1,024 commands by default. When the queue
  fills, callers experience backpressure.

### SQLite Configuration

ft sets these PRAGMAs at connection time:

| PRAGMA | Value | Purpose |
|--------|-------|---------|
| `journal_mode` | WAL | Concurrent reads during writes |
| `synchronous` | NORMAL | Balance between safety and speed |
| `foreign_keys` | ON | Enforce referential integrity |

WAL mode allows readers to proceed without blocking the writer, and vice
versa. The trade-off is a WAL file that grows until checkpointed.

## Full-Text Search (FTS5)

### What is indexed

The `output_segments_fts` virtual table indexes the `content` column of
`output_segments`. Tokenization uses Porter stemming with Unicode
normalization (`porter unicode61`), so searches match word stems across
languages.

### How indexing works

By default, FTS is updated **in the same transaction** as the source data via
SQLite triggers:

- `INSERT` on `output_segments` → corresponding FTS insert
- `UPDATE` on `output_segments` → FTS delete + insert
- `DELETE` on `output_segments` → FTS delete

This means FTS is always consistent with the source table under normal
operation. There is no indexing lag unless the FTS index is corrupt or
was rebuilt incompletely.

### Deferred indexing during ingestion

For workloads where synchronous posting work competes with capture ingestion,
enable bounded background catch-up in `ft.toml` and restart the watcher:

```toml
[storage.fts]
deferred = true
sync_interval_ms = 1000
batch_size = 100
max_batch_bytes = 1048576
integrity_interval_secs = 300
```

The storage writer owns this maintenance loop. It runs while idle and between
normal command batches, through the existing storage I/O scheduler. Each turn
examines at most the configured rows and content bytes, except that one oversized
segment may be processed alone so it cannot permanently block progress. A
durable dirty-pane frontier and a round-robin cursor let busy panes make progress
without keeping one transaction open across the whole backlog. New output is
durable before it becomes searchable; the interval is a minimum delay between
turns, not a guarantee that a large backlog will finish within that time.

Full integrity checks run on activation, after a maintenance error, and at the
configured integrity interval. They still examine the index and can take longer
than a bounded catch-up turn. Manual verification and rebuild keep their own
integrity checks. Disabling deferred indexing returns to the default inline
triggers. Changes to `[storage.fts]` require restart and are rejected by hot
reload.

The writer restores inline indexing when it shuts down or cannot safely continue
catch-up. Unfinished or uncertain work is marked durably for recovery, so a later
open repairs it instead of treating a partially populated index as complete.
An index requiring an explicit rebuild remains visibly unavailable for search;
new captures can continue under inline triggers while it is repaired.

Use `ft status --health` to inspect the running watcher's
`watcher.fts_background` receipt: state, completed turns, rows and bytes indexed,
last completion, last integrity check, `recovery_pending`, and any bounded error. `caught_up` in this
receipt describes the last completed turn; later appends can create new work.
`ft search --format json fts verify` reports current posting coverage through
`report.caught_up` and distinguishes `report.rebuild_required`. Its
`report.background_sync` belongs to that CLI storage handle, not to the separate
watcher process. The default configuration keeps deferred indexing disabled.

### FTS query syntax

ft supports FTS5 query syntax:

```bash
# Simple term
ft search "error"

# Phrase
ft search '"connection refused"'

# Prefix
ft search "timeout*"

# Boolean
ft search "error AND NOT warning"

# Combined
ft search '"api key" OR "access token"'
```

Invalid syntax is caught by the query linter before execution. Use
`ft search fts verify` to check index health if queries return
unexpected results.

## Monitoring Storage Health

### Quick health check

```bash
ft db check
```

Runs five checks and reports pass/fail:

1. **SQLite integrity** — `PRAGMA quick_check` (fast, not full)
2. **Schema version** — validates `PRAGMA user_version` matches expected
3. **Foreign key consistency** — `PRAGMA foreign_key_check`
4. **FTS index integrity** — FTS5 `integrity-check` command
5. **WAL checkpoint status** — checks WAL frame count against threshold

Exit codes: 0 = OK, 1 = errors found, 2 = warnings only.

For machine-readable output:

```bash
ft db check -f json
```

### FTS index health

```bash
ft search fts verify
```

Reports:
- Total segments and FTS rows (should match)
- Number of inconsistent panes (should be zero)
- Per-pane details in verbose mode

If `inconsistent_panes > 0`, the FTS index is out of sync with the
source data. Run a rebuild (see below).

### Doctor diagnostics

```bash
ft doctor
```

Includes storage checks alongside environment, config, and runtime
health. The `--circuits` flag adds circuit breaker status for WezTerm
CLI calls.

## Maintenance Commands

### Recorder byte and sealed-segment age retention

The watcher records a separate event stream under `.ft/recorder-log`. Its
retention budget is independent of `ft.db` event-retention days and tiers.
Configure the recorder in `ft.toml`:

```toml
[storage]
recorder_max_total_mb = 2048
recorder_roll_mb = 256
# Optional append-log time policy; both default to 0 (disabled).
recorder_backend = "append_log"
recorder_max_age_hours = 168
recorder_roll_interval_secs = 3600
```

`recorder_max_total_mb` and `recorder_roll_mb` are binary MiB (1,048,576 bytes), must be positive, and
`recorder_roll_mb` must not exceed `recorder_max_total_mb`. The defaults preserve
the previous 2 GiB budget and 256 MiB append-log segment threshold. A running
watcher requires a restart to adopt changed limits; hot reload reports that
requirement rather than silently keeping the previous policy.

The optional age policy applies only to `append_log`. With the example above,
the watcher rolls a nonempty active log after one hour and can delete sealed
segments seven days after their durable seal. It runs the policy immediately
on watcher startup and on the minute maintenance tick, including when no new
terminal output arrives. Consequently a timer deadline can wait for the next
tick or an in-progress storage operation. Empty active logs are never rolled.
`recorder_max_age_hours = 0` disables age deletion, and
`recorder_roll_interval_secs = 0` disables duration rolling. A positive age
window requires a positive roll interval no longer than that window. Selecting
either time setting with `rusqlite` is rejected before opening storage.

Age means **time since the file was durably sealed**, not time since an event
was captured. The writer publishes each exact segment ID, ordinal range, byte
length and seal timestamp in its existing durable state. It does not derive
ages from event timestamps or file modification times. A backward clock step
or a timestamp in the future delays expiration. Legacy segments and rolls that
crashed before metadata publication have unknown ages and cannot be deleted
by age. An unavailable wall clock also leaves the seal age unknown; recovering
the clock does not suddenly make that segment expired.

The append-log backend rolls the active file at `recorder_roll_mb` and prunes
old sealed segments toward the total budget. Registered consumer checkpoints
prevent rolling and pruning, and the newest sealed recovery anchor is retained
even if it exceeds the budget. The rusqlite backend uses only
`recorder_max_total_mb`: it prunes old events according to database pages in use,
retains unacknowledged consumer data and the newest appended batch, and performs
bounded reclamation after appends. A pre-retention database may reuse freed
pages without shrinking its file. These protections make the byte budget soft;
a checkpoint hold or oversized newest batch can exceed it.

Age deletion preserves the same consumer checkpoint and newest recovery-anchor
holds. Pending recorder-delivery ledger rows also postpone the maintenance
tick, preserving old records needed to reconcile an ambiguous append after
restart. It deletes only an oldest contiguous prefix, so an unknown-age legacy
segment also holds newer segments behind it; the independent byte budget can
still retire that prefix. The newest sealed anchor can outlive the configured
age indefinitely while the recorder is idle. These exceptions mean the window
is a retention preference, not a strict maximum lifetime for every recorded
event. Each maintenance turn deletes at most 32 segments solely because of
age; later ticks continue an expired backlog. Deletion retires the affected
idempotency receipts and emits `recorder_segment_pruned` with the segment's
ordinal range, bytes and `sealed_age` or `byte_budget` reason.

The durable clock registry is limited to 4,096 retained segments and the
existing 16 MiB state limit. If no eligible prefix can free registry space, the
writer reports a retention error and defers a roll instead of guessing an age
or evicting a retained clock. Normal default-sized segments fit well below
this bound; a consumer hold can still prevent reclamation.

Recorder recovery and CASR export use an explicit snapshot allowance for this
registry plus the active file (4,097 segments), retaining their independent
byte, record and payload limits. The generic snapshot reader keeps its smaller
default allowance. Snapshot reads still require enough process file descriptors
to pin the admitted files until the snapshot is dropped.

`ft doctor` reports the resolved budget for each recorder backend whose files
exist. It warns when their total file size reaches the configured budget plus
the greater of one segment threshold or half the budget (3 GiB with defaults).
Changing recorder limits does not change the independent free-disk-space
warning reserve. Stop the watcher before archiving recorder files, and inspect
consumer checkpoints if retention cannot reclaim space.

The separate `RetentionManager` hot/warm/cold phase transitions, sensitivity
classification and T3-specific purge deadlines remain unwired (`ft-y7x56`).
The append-log time settings above do not enable those governance policies.

### Checkpoint and optimize (routine)

Under normal operation, SQLite checkpoints the WAL automatically. ft
also runs periodic maintenance:

- **Passive checkpoint** — non-blocking, runs during the normal write
  cycle
- **Full checkpoint** — triggered when WAL exceeds 10,000 frames,
  truncates WAL to reclaim space
- **Query planner update** — `PRAGMA optimize` refreshes statistics for
  better query plans

This happens automatically. Manual intervention is rarely needed.

### FTS rebuild (when index is unhealthy)

```bash
ft search fts rebuild
```

Drops the FTS index and reindexes all segments from scratch. This runs
in batches (100 segments / 1 MiB per batch) with progress tracking per
pane. The operation is safe to interrupt — progress is committed after
each batch, so a restart resumes from the last committed position.

Output includes:
- Panes processed
- Segments indexed
- Duration in milliseconds
- Any non-fatal warnings

### Database repair (when checks fail)

```bash
ft db repair              # interactive — prompts for confirmation
ft db repair --dry-run    # preview repairs without executing
ft db repair --yes        # skip confirmation
ft db repair -f json      # machine-readable output
```

Repair performs:
1. **Backup** — creates `db.bak.{timestamp}` unless `--no-backup`
2. **FTS rebuild** — reindexes all full-text data
3. **WAL checkpoint** — forces truncation checkpoint
4. **VACUUM** — rewrites the database file to reclaim space and defragment

Each step reports success or failure. Exit code 1 on any failure.

### VACUUM (space reclamation)

VACUUM is the most expensive operation — it rewrites the entire database
file. Use it only when:
- The database has grown significantly from deletions (retention cleanup)
- You need to reduce the on-disk footprint
- `ft db repair` includes it as part of a full repair

VACUUM blocks all access while running. For large databases, schedule it
during maintenance windows.

The periodic `[gc]` cycle only samples page statistics and emits an advisory
when the configured free-page threshold is crossed. It never starts VACUUM
automatically.

### Schema migrations

```bash
ft db migrate              # run pending migrations
ft db migrate --status     # check current version and pending migrations
ft db migrate --to 5       # migrate to a specific version
ft db migrate --dry-run    # preview without applying
```

Migrations are versioned and support rollback. The schema version is
tracked in `PRAGMA user_version`.

## Tuning for Performance

### Write throughput

The write queue bounds how many operations can be pending before
backpressure kicks in. The default (1,024) handles most workloads. If
you observe frequent backpressure under heavy capture:

- Increase the write queue size (requires code change in `StorageConfig`)
- Reduce capture frequency via tailer configuration
- Check that the storage device has adequate I/O bandwidth

### Search performance

FTS5 queries are fast for typical workloads. If search feels slow:

1. **Check index health:** `ft search fts verify`
2. **Rebuild if needed:** `ft search fts rebuild`
3. **Check WAL size:** A large WAL can slow reads. Force a checkpoint
   with `ft db repair` or wait for the automatic 10,000-frame trigger.
4. **Check database size:** Very large databases benefit from retention
   cleanup to remove old segments.

### WAL growth

The WAL file grows with write activity and shrinks when checkpointed.
Under normal operation:

- Passive checkpoints run automatically during writes
- Full checkpoint + truncation triggers at 10,000 frames
- After repair or explicit checkpoint, WAL shrinks to near zero

If the WAL file is unexpectedly large, check for long-running read
transactions that prevent checkpointing.

### Retention cleanup

Remove old segments to control database growth:

```rust
// Programmatic: delete segments older than a threshold
storage.retention_cleanup(before_ts_epoch_ms).await?;
```

The retention system is documented separately in the retention tiers
policy. Cleanup events are logged to the `maintenance_log` table for
auditing. The global retention window also prunes only the explicitly
allowlisted high-frequency `cache_gc` and `fleet_scrollback_coordinator`
advisories from that table, in bounded FIFO batches. Cleanup receipts
(`retention_cleanup`, `tiered_cleanup`, and `size_retention`) and unknown future
event classes remain fail-safe retained.

## Collecting Performance Evidence

When filing a bug report about storage performance:

1. Run `ft db check -f json` and include the output
2. Run `ft search fts verify` and include the output
3. Note the database file size (`ls -lh` on the `.db` file)
4. Note the WAL file size (`ls -lh` on the `.db-wal` file)
5. Generate a diagnostic bundle: `ft diag bundle`

The diagnostic bundle captures database metadata, row counts, WAL
status, and recent events automatically.

## Internal Tables

For reference, these are the tables relevant to storage tuning:

| Table | Purpose |
|-------|---------|
| `panes` | Active and observed pane metadata |
| `output_segments` | Captured pane output (content, timestamps, sequence) |
| `output_segments_fts` | FTS5 virtual table indexing `output_segments.content` |
| `fts_index_state` | Singleton: FTS version, last rebuild timestamp |
| `fts_pane_progress` | Per-pane FTS sync progress (last indexed sequence) |
| `events` | Detected events (matches, patterns, annotations) |
| `maintenance_log` | Maintenance advisories plus retained cleanup/retention audit receipts |
| `reservations` | Pane reservation tracking |

## Troubleshooting

### "Database locked" errors

The single-writer architecture should prevent lock contention. If you
see `FT-2001` (database locked):

1. Check for external tools accessing the same database file
2. Ensure only one ft instance is running per database
3. Use `ft robot why FT-2001` for recovery guidance

### FTS returns stale results

Run `ft search fts verify`. If inconsistent panes are reported, rebuild:

```bash
ft search fts rebuild
```

### Database grows unexpectedly

Check the maintenance log for retention cleanup events. If cleanup is
not running, verify retention configuration. Run `ft db repair` to
VACUUM and reclaim space from deleted rows.

### WAL file is very large

A large WAL indicates the checkpoint is not keeping up. Possible causes:
- Long-running read transactions blocking checkpoint
- Very high write throughput exceeding checkpoint capacity
- Checkpoint disabled or failing silently

Force a checkpoint: `ft db repair --yes`
