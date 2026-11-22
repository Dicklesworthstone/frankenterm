//! `ft mobile` subcommands for machine inventory, theme catalog, and iPhone
//! workspace export.
//!
//! Extracted from `crates/frankenterm/src/main.rs` under `ft-mgy5t2.25`
//! (`[RC4.G106]`) to shrink the CLI monolith monotonically without altering
//! flag parsing, `--help`, or stdout/JSON output.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum MobileCommands {
    /// Relay binary mux traffic to an existing same-account Unix socket;
    /// never starts a mux, opens a shell or reads executable configuration
    Attach {
        /// Use stdin/stdout exclusively for the existing mux protocol
        #[arg(long, required = true)]
        stdio: bool,
        /// Require an existing server; automatic startup is never supported
        #[arg(long, required = true)]
        no_auto_start: bool,
        /// Exact mux socket (default: FRANKENTERM_UNIX_SOCKET, then the runtime socket)
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Start a machine inventory from SSH config hosts, each in its own theme
    Init {
        /// Host aliases from ~/.ssh/config (default: every concrete Host)
        hosts: Vec<String>,
        /// Inventory to create (default: machines.toml in the FrankenTerm config directory)
        #[arg(long)]
        inventory: Option<PathBuf>,
    },
    /// Show the resolved inventory: machines, themes and routes
    Show {
        /// Inventory file (default: machines.toml in the FrankenTerm config directory)
        #[arg(long)]
        inventory: Option<PathBuf>,
    },
    /// Write the iPhone workspace document for the inventory
    Export {
        /// Only this group's machines
        #[arg(long)]
        group: Option<String>,
        /// Inventory file (default: machines.toml in the FrankenTerm config directory)
        #[arg(long)]
        inventory: Option<PathBuf>,
        /// Where to write the .ftworkspace (default: standard output)
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
        /// Report what would be exported without writing it
        #[arg(long)]
        check: bool,
    },
    /// Print what the Mac companion loads: the workspace for every group and
    /// where each credential's private key lives (paths only, never key material)
    Source {
        /// Inventory file (default: machines.toml in the FrankenTerm config directory)
        #[arg(long)]
        inventory: Option<PathBuf>,
    },
    /// Write every theme the iPhone can offer (the app bundles this catalog)
    Themes {
        /// Where to write the catalog (default: standard output)
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
    },
}

pub(crate) fn handle_mobile_command(command: &MobileCommands) -> anyhow::Result<()> {
    use ::config::machines::{self, InventoryContext, MachineInventory, MachineRoute, RouteTarget};
    use ::config::mobile_export;

    fn write_output(output: Option<&Path>, bytes: &[u8]) -> anyhow::Result<()> {
        match output {
            Some(path) => {
                frankenterm_core::lock::write_file_atomic(path, bytes)
                    .with_context(|| format!("writing {}", path.display()))?;
                eprintln!("wrote {}", path.display());
            }
            None => std::io::Write::write_all(&mut std::io::stdout(), bytes)?,
        }
        Ok(())
    }
    let context_for = |path: &Path| InventoryContext {
        directory: path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
        home: ::config::HOME_DIR.clone(),
    };
    let inventory_path =
        |explicit: &Option<PathBuf>| explicit.clone().unwrap_or_else(machines::default_path);

    match command {
        MobileCommands::Attach { .. } => {
            anyhow::bail!("mobile attachment must own stdio before runtime initialization");
        }
        MobileCommands::Init { hosts, inventory } => {
            let path = inventory_path(inventory);
            if path.exists() {
                anyhow::bail!(
                    "{} already exists; edit it, or pass --inventory for a new file",
                    path.display()
                );
            }
            let hosts = if hosts.is_empty() {
                mobile_export::ssh_config_hosts(&::config::HOME_DIR)
            } else {
                hosts.clone()
            };
            if hosts.is_empty() {
                anyhow::bail!("no hosts given and no concrete Host entries in ~/.ssh/config");
            }
            let text = machines::inventory_template(&hosts);
            // Never write an inventory that would not load.
            MachineInventory::parse(&text, &context_for(&path))?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            write_output(Some(&path), text.as_bytes())?;
            eprintln!("{} machines, each in its own theme", hosts.len());
        }
        MobileCommands::Show { inventory } => {
            let path = inventory_path(inventory);
            let context = context_for(&path);
            let inventory = MachineInventory::load(&path)?;
            println!("{} ({})", inventory.workspace_name, path.display());
            for group in &inventory.groups {
                let marker = if group.id == inventory.default_group {
                    " (default)"
                } else {
                    ""
                };
                println!(
                    "group {}{}: {}",
                    group.id,
                    marker,
                    group.machines.join(", ")
                );
            }
            for machine in &inventory.machines {
                let theme = &machine.theme;
                println!(
                    "{} \"{}\": theme {}{} (accent {}, background {})",
                    machine.id,
                    machine.name,
                    theme.name,
                    if theme.automatic { ", automatic" } else { "" },
                    theme.accent,
                    theme.palette.background
                );
                for route in &machine.routes {
                    match route {
                        MachineRoute::Ssh {
                            id,
                            target: RouteTarget::Alias(alias),
                        } => {
                            println!("  {}: ssh alias {}", id, alias);
                        }
                        MachineRoute::Ssh {
                            id,
                            target:
                                RouteTarget::Direct {
                                    host, user, port, ..
                                },
                        } => println!("  {}: ssh {}@{}:{}", id, user, host, port.unwrap_or(22)),
                        MachineRoute::FrankenTermMux { id, .. } => {
                            let command = machine
                                .mux_proxy_command(id, &context)
                                .map(|argv| argv.join(" "))
                                .unwrap_or_default();
                            println!("  {}: mux via {}", id, command);
                        }
                    }
                }
            }
        }
        MobileCommands::Export {
            group,
            inventory,
            output,
            check,
        } => {
            let path = inventory_path(inventory);
            let context = context_for(&path);
            let inventory = MachineInventory::load(&path)?;
            let sources = mobile_export::SshSources::from_disk(&inventory, &context);
            let export = mobile_export::export(&inventory, group.as_deref(), &sources, &context)?;
            for note in &export.notes {
                eprintln!("note: {}", note);
            }
            eprintln!(
                "{} machines and {} SSH routes for the phone",
                export.machines, export.routes
            );
            if !*check {
                let mut bytes = serde_json::to_vec_pretty(&export.document)?;
                bytes.push(b'\n');
                write_output(output.as_deref(), &bytes)?;
            }
        }
        MobileCommands::Source { inventory } => {
            let source = mobile_export::load_companion_source(&inventory_path(inventory))?;
            let mut bytes = serde_json::to_vec(&source)?;
            bytes.push(b'\n');
            write_output(None, &bytes)?;
        }
        MobileCommands::Themes { output } => {
            let mut bytes = serde_json::to_vec(&mobile_export::theme_catalog_json())?;
            bytes.push(b'\n');
            write_output(output.as_deref(), &bytes)?;
        }
    }
    Ok(())
}
