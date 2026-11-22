//! Storage/search workload advisor subcommands (`ft storage ...`).
//!
//! Extracted from `main.rs` as part of the `ft-mgy5t2.25` / `ft-xxfwy.26`
//! CLI modularization track.

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum StorageCommands {
    /// Recommend a storage backend and search index strategy from workload telemetry
    Advise {
        /// Output format (auto, plain, json)
        #[arg(long, short = 'f', default_value = "auto")]
        format: String,

        /// Writes observed in the sampling window
        #[arg(long, default_value_t = 0)]
        writes: u64,

        /// Reads observed in the sampling window
        #[arg(long, default_value_t = 0)]
        reads: u64,

        /// Search operations observed in the sampling window
        #[arg(long, default_value_t = 0)]
        searches: u64,

        /// FTS5 index was active in the sampling window
        #[arg(long)]
        fts5: bool,

        /// Tantivy index was active in the sampling window
        #[arg(long)]
        tantivy: bool,

        /// Estimated distinct pane IDs from storage cardinality telemetry
        #[arg(long, default_value_t = 0)]
        distinct_panes: u64,

        /// Estimated distinct session IDs from storage cardinality telemetry
        #[arg(long, default_value_t = 0)]
        distinct_sessions: u64,

        /// Estimated distinct embedder IDs from storage cardinality telemetry
        #[arg(long, default_value_t = 0)]
        distinct_embedders: u64,

        /// Cardinality-sketch standard error as a fraction
        #[arg(long, default_value_t = 0.0)]
        cardinality_standard_error: f64,

        /// Cardinality-sketch memory footprint in bytes
        #[arg(long, default_value_t = 0)]
        cardinality_memory_bytes: u64,

        /// Largest table name observed during the sampling window
        #[arg(long)]
        hot_table: Option<String>,

        /// Row count for --hot-table
        #[arg(long, default_value_t = 0)]
        hot_table_rows: u64,

        /// Observed p99 write latency in microseconds
        #[arg(long, default_value_t = 0)]
        p99_write_us: u64,

        /// Observed p99 read latency in microseconds
        #[arg(long, default_value_t = 0)]
        p99_read_us: u64,

        /// WAL checkpoint lag in bytes
        #[arg(long, default_value_t = 0)]
        checkpoint_lag_bytes: u64,
    },
}

/// Handle `ft storage` subcommands.
pub(crate) fn handle_storage_command(command: StorageCommands) -> anyhow::Result<()> {
    match command {
        StorageCommands::Advise {
            format,
            writes,
            reads,
            searches,
            fts5,
            tantivy,
            distinct_panes,
            distinct_sessions,
            distinct_embedders,
            cardinality_standard_error,
            cardinality_memory_bytes,
            hot_table,
            hot_table_rows,
            p99_write_us,
            p99_read_us,
            checkpoint_lag_bytes,
        } => {
            use frankenterm_core::output::{OutputFormat, detect_format};
            use frankenterm_core::storage_cardinality_sketch::StorageDistinctSketchSnapshot;
            use frankenterm_core::storage_workload_advisor::{
                HotTableSnapshot, SearchBackendsInUse, TailLatencySnapshot, WorkloadOpCounts,
                WorkloadProfile, classify,
            };
            use frankenterm_core::storage_workload_advisor_doctor::WorkloadAdvisorDoctor;

            if hot_table_rows > 0 && hot_table.is_none() {
                anyhow::bail!("--hot-table-rows requires --hot-table");
            }

            let output_format = if format.eq_ignore_ascii_case("json") {
                OutputFormat::Json
            } else if format.eq_ignore_ascii_case("plain") {
                OutputFormat::Plain
            } else {
                detect_format()
            };

            let cardinality = StorageDistinctSketchSnapshot {
                estimated_distinct_panes: distinct_panes,
                estimated_distinct_sessions: distinct_sessions,
                estimated_distinct_embedders: distinct_embedders,
                standard_error: cardinality_standard_error,
                memory_bytes: cardinality_memory_bytes,
            };
            let hot_table = hot_table.map(|name| HotTableSnapshot {
                name,
                row_count: hot_table_rows,
            });
            let profile = WorkloadProfile::from_snapshots(
                WorkloadOpCounts::new(writes, reads, searches),
                SearchBackendsInUse { fts5, tantivy },
                &cardinality,
                hot_table,
                TailLatencySnapshot::new(p99_write_us, p99_read_us),
                checkpoint_lag_bytes,
            );
            let report = classify(&profile);
            let doctor = WorkloadAdvisorDoctor::new();
            let rendering = doctor.render(&report);

            if output_format == OutputFormat::Json {
                let response = serde_json::json!({
                    "ok": true,
                    "version": frankenterm_core::VERSION,
                    "profile": profile,
                    "report": report,
                    "rendering": rendering,
                });
                println!("{}", serde_json::to_string_pretty(&response)?);
            } else {
                print!("{}", doctor.render_text(&report));
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_advise_rejects_hot_table_rows_without_hot_table() {
        let err = handle_storage_command(StorageCommands::Advise {
            format: "json".to_string(),
            writes: 10,
            reads: 10,
            searches: 2,
            fts5: true,
            tantivy: false,
            distinct_panes: 4,
            distinct_sessions: 1,
            distinct_embedders: 0,
            cardinality_standard_error: 0.0,
            cardinality_memory_bytes: 0,
            hot_table: None,
            hot_table_rows: 100,
            p99_write_us: 0,
            p99_read_us: 0,
            checkpoint_lag_bytes: 0,
        })
        .expect_err("hot_table_rows without hot_table must fail closed");
        assert!(err.to_string().contains("--hot-table"), "{err}");
    }
}
