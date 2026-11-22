//! `ft attestation` subcommands and retraction-index helpers.
//!
//! Extracted from `crates/frankenterm/src/main.rs` under `ft-mgy5t2.25`
//! (`[RC4.G106]`) to shrink the CLI monolith monotonically without altering
//! flag parsing, `--help`, or stdout/JSON output.

use std::path::{Path, PathBuf};
use std::process::Command;

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum AttestationCommands {
    /// Verify a release attestation bundle. Shells out to
    /// `scripts/attestation-verify.sh`.
    Verify {
        /// Path to the bundle JSON
        /// (e.g., `docs/attestations/0.2.0.json`).
        bundle: PathBuf,

        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,

        /// Fail when the bundle's required_categories list
        /// does not match the canonical manifest.
        #[arg(long)]
        strict_required: bool,
    },
    /// Create a signed retraction for one slot in a published bundle.
    Retract {
        /// Path to the original bundle JSON.
        #[arg(long)]
        bundle: PathBuf,

        /// Affected attestation slot/category, e.g. perf/lindley-bounds.
        #[arg(long)]
        slot: String,

        /// Text file explaining the invalidated claim and evidence.
        #[arg(long, value_name = "PATH")]
        rationale_file: PathBuf,

        /// Release or corrigendum that publishes the retraction.
        #[arg(long)]
        retracted_by_release: String,

        /// Optional JSON file with the corrected claim value.
        #[arg(long, value_name = "PATH")]
        corrected_claim_file: Option<PathBuf>,

        /// Signing backend for the retraction.
        #[arg(long, default_value = "ed25519")]
        sign: String,
    },
    /// List active attestation retractions.
    Retractions {
        /// Optional bundle JSON to filter by its SHA-256.
        #[arg(long)]
        bundle: Option<PathBuf>,

        /// Emit machine-readable JSON instead of human text.
        #[arg(long)]
        json: bool,
    },
    /// Show a release attestation bundle's structure
    /// without re-verifying. Pretty-prints the JSON for
    /// inspection.
    Show {
        /// Path to the bundle JSON.
        bundle: PathBuf,
    },
}

/// Shells out to the existing `scripts/attestation-verify.sh` (shipped
/// in br-ft-syqcz.1 at 29a92cc74) so the CLI surface stays thin and
/// delegates the canonical verification logic to one place. The
/// shell script is repository-relative, so the handler resolves it
/// against `workspace_root`.
fn attestation_sha256_file(path: &Path) -> anyhow::Result<String> {
    use sha2::{Digest, Sha256};

    let bytes = frankenterm_core::lock::read_file_bounded(
        path,
        frankenterm_core::lock::DEFAULT_BOUNDED_READ_MAX_BYTES,
    )
    .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", path.display()))?;
    let digest = Sha256::digest(&bytes);
    Ok(digest
        .iter()
        .fold(String::with_capacity(64), |mut acc, byte| {
            use std::fmt::Write;
            let _ = write!(&mut acc, "{byte:02x}");
            acc
        }))
}

fn attestation_retractions_root(workspace_root: &Path) -> PathBuf {
    std::env::var_os("FT_ATTESTATION_RETRACTIONS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            workspace_root
                .join("docs")
                .join("attestations")
                .join("retractions")
        })
}

#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn collect_attestation_retraction_files(
    root: &Path,
    files: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    for entry in std::fs::read_dir(root)
        .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", root.display()))?
    {
        let entry = entry
            .map_err(|e| anyhow::anyhow!("failed to read entry in {}: {e}", root.display()))?;
        let path = entry.path();
        if path
            .components()
            .any(|component| component.as_os_str() == std::ffi::OsStr::new("archive"))
        {
            continue;
        }
        if path.is_dir() {
            collect_attestation_retraction_files(&path, files)?;
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.ends_with(".json")
            && !name.ends_with(".canonical.json")
            && !name.ends_with(".payload.json")
        {
            files.push(path);
        }
    }
    Ok(())
}

fn load_attestation_retractions(
    workspace_root: &Path,
    bundle_filter: Option<&Path>,
) -> anyhow::Result<Vec<serde_json::Value>> {
    let filter_sha = bundle_filter.map(attestation_sha256_file).transpose()?;
    let root = attestation_retractions_root(workspace_root);
    let mut files = Vec::new();
    collect_attestation_retraction_files(&root, &mut files)?;
    files.sort();

    let mut rows = Vec::new();
    for path in files {
        let bytes = frankenterm_core::lock::read_file_bounded(
            &path,
            frankenterm_core::lock::DEFAULT_BOUNDED_READ_MAX_BYTES,
        )
        .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", path.display()))?;
        let mut value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("failed to parse {} as JSON: {e}", path.display()))?;
        if let Some(filter_sha) = &filter_sha {
            let original = value
                .get("original_bundle_sha256")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if original != filter_sha {
                continue;
            }
        }
        let rel = path
            .strip_prefix(workspace_root)
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_else(|_| path.to_string_lossy().to_string());
        if let Some(object) = value.as_object_mut() {
            object.insert("path".to_string(), serde_json::Value::String(rel));
        }
        rows.push(value);
    }
    Ok(rows)
}

pub(crate) fn build_attestation_doctor_report(workspace_root: &Path) -> serde_json::Value {
    let root = attestation_retractions_root(workspace_root);
    match load_attestation_retractions(workspace_root, None) {
        Ok(retractions) => serde_json::json!({
            "schema_version": "ft.attestation.doctor.v1",
            "retractions_root": root.to_string_lossy(),
            "active_retractions": retractions.len(),
            "retractions": retractions,
        }),
        Err(error) => serde_json::json!({
            "schema_version": "ft.attestation.doctor.v1",
            "retractions_root": root.to_string_lossy(),
            "active_retractions": 0,
            "retractions": [],
            "error": error.to_string(),
        }),
    }
}

pub(crate) fn attestation_doctor_check(
    report: &serde_json::Value,
) -> crate::doctor::DiagnosticCheck {
    if let Some(error) = report.get("error").and_then(serde_json::Value::as_str) {
        return crate::doctor::DiagnosticCheck::warning(
            "Attestation retractions",
            format!("Could not load active retractions: {error}"),
            "Check docs/attestations/retractions JSON records",
        );
    }

    let active_retractions = report
        .get("active_retractions")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    crate::doctor::DiagnosticCheck::ok_with_detail(
        "Attestation retractions",
        format!("{active_retractions} active signed retraction(s) indexed"),
    )
}

pub(crate) fn print_attestation_doctor_section(report: &serde_json::Value) {
    println!();
    println!("Attestations:");
    let active_retractions = report
        .get("active_retractions")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    println!("  active retractions: {active_retractions}");
    if let Some(error) = report.get("error").and_then(serde_json::Value::as_str) {
        println!("  error: {error}");
    }
}

pub(crate) fn handle_attestation_command(
    command: AttestationCommands,
    workspace_root: &Path,
) -> anyhow::Result<()> {
    match command {
        AttestationCommands::Verify {
            bundle,
            json,
            strict_required,
        } => {
            let script = workspace_root.join("scripts").join("attestation-verify.sh");
            if !script.exists() {
                anyhow::bail!("attestation-verify.sh not found at {}", script.display());
            }
            let mut cmd = Command::new("bash");
            cmd.arg(&script).arg(&bundle);
            if json {
                cmd.arg("--json");
            }
            if strict_required {
                cmd.arg("--strict-required");
            }
            let status = cmd
                .status()
                .map_err(|e| anyhow::anyhow!("failed to spawn {}: {e}", script.display()))?;
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
            Ok(())
        }
        AttestationCommands::Retract {
            bundle,
            slot,
            rationale_file,
            retracted_by_release,
            corrected_claim_file,
            sign,
        } => {
            let script = workspace_root
                .join("scripts")
                .join("retract-bundle-slot.sh");
            if !script.exists() {
                anyhow::bail!("retract-bundle-slot.sh not found at {}", script.display());
            }
            let mut cmd = Command::new("bash");
            cmd.arg(&script)
                .arg("--bundle")
                .arg(&bundle)
                .arg("--slot")
                .arg(&slot)
                .arg("--rationale-file")
                .arg(&rationale_file)
                .arg("--retracted-by-release")
                .arg(&retracted_by_release)
                .arg("--sign")
                .arg(&sign);
            if let Some(corrected_claim_file) = corrected_claim_file {
                cmd.arg("--corrected-claim-file").arg(&corrected_claim_file);
            }
            let status = cmd
                .status()
                .map_err(|e| anyhow::anyhow!("failed to spawn {}: {e}", script.display()))?;
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
            Ok(())
        }
        AttestationCommands::Retractions { bundle, json } => {
            let rows = load_attestation_retractions(workspace_root, bundle.as_deref())?;
            if json {
                let root = attestation_retractions_root(workspace_root)
                    .to_string_lossy()
                    .to_string();
                let bundle_sha256 = bundle.as_deref().map(attestation_sha256_file).transpose()?;
                let payload = serde_json::json!({
                    "ok": true,
                    "root": root,
                    "bundle_sha256": bundle_sha256,
                    "retractions": rows,
                });
                println!("{}", serde_json::to_string_pretty(&payload)?);
            } else if rows.is_empty() {
                println!("No active attestation retractions.");
            } else {
                for row in rows {
                    let slot = row
                        .get("affected_slot")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("<unknown>");
                    let original = row
                        .get("original_bundle_sha256")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("<unknown>");
                    let rationale = row
                        .get("retraction_rationale")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    let path = row
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("");
                    println!("{slot} retracted for {original}");
                    println!("  path: {path}");
                    println!("  rationale: {rationale}");
                }
            }
            Ok(())
        }
        AttestationCommands::Show { bundle } => {
            let bytes = frankenterm_core::lock::read_file_bounded(
                &bundle,
                frankenterm_core::lock::DEFAULT_BOUNDED_READ_MAX_BYTES,
            )
            .map_err(|e| anyhow::anyhow!("failed to read {}: {e}", bundle.display()))?;
            let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| {
                anyhow::anyhow!("failed to parse {} as JSON: {e}", bundle.display())
            })?;
            let pretty = serde_json::to_string_pretty(&value)
                .map_err(|e| anyhow::anyhow!("failed to format JSON: {e}"))?;
            println!("{pretty}");
            Ok(())
        }
    }
}
