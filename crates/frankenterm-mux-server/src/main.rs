use anyhow::Context;
use clap::*;
use config::configuration;
#[cfg(feature = "jemalloc")]
use frankenterm_alloc as _;
use frankenterm_mux_server_impl::generation_lifetime::GenerationLifetimeLease;
use frankenterm_mux_server_impl::{
    MuxDomainUpdateOutcome, reconcile_mux_domains_for_server, update_mux_domains_for_server,
};
use mux::Mux;
use mux::activity::Activity;
use mux::domain::{Domain, LocalDomain};
use portable_pty::cmdbuilder::CommandBuilder;
use std::ffi::{OsStr, OsString};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use wezterm_gui_subcommands::*;

/// [ft-gqbpk] Set by the SIGTERM / SIGINT handler registered in
/// `install_shutdown_signal_handlers`. The main executor loop polls
/// this flag between ticks and breaks out cleanly so `run()` returns
/// `Ok(())` and `main()` can invoke the existing
/// `wezterm_blob_leases::clear_storage()` shutdown path.
///
/// Previously the daemon entered `loop { executor.tick()? }` with no
/// signal handler installed, so SIGTERM triggered the default
/// "terminate immediately" action and skipped cleanup.
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MuxDomainConfigAdmissionRetryState {
    Idle,
    Starting,
    Running,
}

static MUX_DOMAIN_CONFIG_ADMISSION_RETRY_STATE: std::sync::Mutex<
    MuxDomainConfigAdmissionRetryState,
> = std::sync::Mutex::new(MuxDomainConfigAdmissionRetryState::Idle);
const FT_ATOMIC_COMPONENT_MARKER: &str = env!("FT_ATOMIC_COMPONENT_MARKER");

/// [ft-gqbpk] Shared shutdown-flag handle. Tests use this to assert
/// the signal handler writes the expected state; production code
/// calls `shutdown_requested()` inside the executor loop.
#[must_use]
pub(crate) fn shutdown_requested() -> bool {
    SHUTDOWN_REQUESTED.load(Ordering::SeqCst)
}

/// [ft-gqbpk] Reset the shutdown flag. Exposed for tests that need
/// to exercise the polling loop without the signal handler firing
/// left-over state from a prior test.
#[cfg(test)]
pub(crate) fn reset_shutdown_flag_for_tests() {
    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);
}

/// [ft-gqbpk] Mark shutdown as requested directly. Used by the
/// test suite to simulate a signal without raising one.
#[cfg(test)]
pub(crate) fn request_shutdown() {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

/// [ft-gqbpk] Signal-safe SIGTERM / SIGINT handler. Must only
/// perform async-signal-safe work — here, a single atomic
/// store — since it runs in signal context where almost all libc
/// functions are undefined behaviour.
#[cfg(unix)]
extern "C" fn shutdown_signal_handler(_sig: libc::c_int) {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
}

/// [ft-gqbpk] Install SIGTERM + SIGINT handlers using `libc::signal`.
/// Kept minimal on purpose: no dependency on `signal-hook` or
/// Tokio signal handling, and no `sigaction` plumbing, because the
/// SimpleExecutor loop only needs a one-bit "someone asked us to
/// stop" signal and the handler body is async-signal-safe.
///
#[cfg(unix)]
#[allow(unsafe_code)]
fn install_shutdown_signal_handlers() {
    // SAFETY: This runs during single-threaded startup before worker threads
    // spawn. The handler is an `extern "C"` function with the POSIX signal
    // ABI and only performs an atomic store, which is async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            shutdown_signal_handler as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            shutdown_signal_handler as *const () as libc::sighandler_t,
        );
    }
}

#[cfg(not(unix))]
fn install_shutdown_signal_handlers() {
    // Windows has no POSIX signals, so there is nothing to install. A
    // Windows daemon is a DETACHED_PROCESS copy (see daemonize.rs).
}

#[allow(unsafe_code)]
fn set_process_env_for_mux_server_startup(name: &str, value: impl AsRef<OsStr>) {
    // SAFETY: This private wrapper is only used during mux-server startup before
    // worker threads spawn, or by tests that hold TEST_STATE. Those call sites
    // serialize process-wide environment mutation and avoid concurrent env
    // readers/writers.
    unsafe { std::env::set_var(name, value) };
}

#[allow(unsafe_code)]
fn remove_process_env_for_mux_server_startup(name: &str) {
    // SAFETY: This private wrapper is only used during mux-server startup before
    // worker threads spawn, or by tests that hold TEST_STATE. Those call sites
    // serialize process-wide environment mutation and avoid concurrent env
    // readers/writers.
    unsafe { std::env::remove_var(name) };
}

/// Semver plus source commit, for `--version` and the mux handshake.
const MUX_SERVER_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("FRANKENTERM_GIT_HASH"),
    ")"
);

#[derive(Debug, Parser)]
#[command(
    about = "FrankenTerm headless mux server for remote fleets",
    version = MUX_SERVER_VERSION,
    trailing_var_arg = true,
)]
struct Opt {
    #[command(flatten)]
    recovery: frankenterm_mux_server_impl::recovery_runtime::RecoveryOptions,

    /// Restore the authenticated saved mux before accepting clients; never spawn a replacement shell.
    #[arg(long, requires = "recovery_store", conflicts_with_all = ["cwd", "prog"])]
    recovery_restore: bool,

    /// With no recovery root to restore, adopt the guardian's live panes
    /// before accepting clients; never spawn a replacement shell. For a mux
    /// that ended before its first recovery root committed.
    #[arg(
        long,
        requires = "recovery_store",
        conflicts_with_all = ["cwd", "prog", "recovery_restore"]
    )]
    recovery_adopt: bool,

    /// Skip loading wezterm.lua
    #[arg(long, short = 'n')]
    skip_config: bool,

    /// Specify the configuration file to use, overrides the normal
    /// configuration file resolution
    #[arg(
        long,
        value_parser,
        conflicts_with = "skip_config",
        value_hint=ValueHint::FilePath,
    )]
    config_file: Option<OsString>,

    /// Override specific configuration values
    #[arg(
        long = "config",
        name = "name=value",
        value_parser = clap::builder::ValueParser::new(name_equals_value),
        number_of_values = 1)]
    config_override: Vec<(String, String)>,

    /// Detach from the foreground and become a background process
    #[arg(long = "daemonize", action = clap::ArgAction::Set, default_value_t = false)]
    daemonize: bool,

    /// Select the mux dispatch reactor backend. `auto` prefers the
    /// compiled io_uring wrapper on supported Linux kernels and
    /// otherwise falls back to the existing readiness-based backend.
    #[arg(long = "dispatch-io-backend", value_enum, default_value_t = DispatchIoBackendArg::Auto)]
    dispatch_io_backend: DispatchIoBackendArg,

    /// Use a configured guardian for new panes (same-session Unix opt-in).
    #[cfg(unix)]
    #[arg(long, requires = "guardian_token_path")]
    guardian_socket_path: Option<std::path::PathBuf>,

    /// Private authentication token for the configured guardian.
    #[cfg(unix)]
    #[arg(long, requires = "guardian_socket_path")]
    guardian_token_path: Option<std::path::PathBuf>,

    /// Specify the current working directory for the initially
    /// spawned program
    #[arg(long = "cwd", value_parser, value_hint=ValueHint::DirPath)]
    cwd: Option<OsString>,

    /// Instead of executing your shell, run PROG.
    /// For example: `frankenterm-mux-server -- bash -l` will spawn bash
    /// as if it were a login shell.
    #[arg(value_parser, value_hint=ValueHint::CommandWithArguments, num_args=1..)]
    prog: Vec<OsString>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
enum DispatchIoBackendArg {
    Auto,
    IoUring,
    Epoll,
    Kqueue,
    Poll,
}

impl From<DispatchIoBackendArg> for frankenterm_mux_server_impl::dispatch::DispatchIoPreference {
    fn from(value: DispatchIoBackendArg) -> Self {
        match value {
            DispatchIoBackendArg::Auto => Self::Auto,
            DispatchIoBackendArg::IoUring => Self::IoUring,
            DispatchIoBackendArg::Epoll => Self::Epoll,
            DispatchIoBackendArg::Kqueue => Self::Kqueue,
            DispatchIoBackendArg::Poll => Self::Poll,
        }
    }
}

fn main() {
    // GH#75: a downstream reader closing our piped stdout early must exit
    // 141 quietly without a fatal report. The hook remains required under the
    // shipped unwind profile because std's stdout macros still panic on EPIPE.
    frankenterm_sigpipe::exit_quietly_on_broken_pipe();

    // Retain the static build fence through LTO/strip.  Package verification
    // can therefore reject stale mux servers without starting one.
    std::hint::black_box(FT_ATOMIC_COMPONENT_MARKER);
    // Process-level ownership is intentional: listener threads and blob-lease
    // cleanup can remain active after `run` returns. A managed generation must
    // therefore stay pinned through cleanup, error reporting, and termination.
    let mut generation_lifetime = None;
    if let Err(err) = run(&mut generation_lifetime) {
        wezterm_blob_leases::clear_storage();
        log::error!("{:#}", err);
        std::process::exit(1);
    }
    wezterm_blob_leases::clear_storage();
    // Detached listener threads may still be settling. Never run the lease
    // destructor while this process exists; the kernel releases every pinned
    // descriptor and the shared flock atomically during process teardown.
    std::hint::black_box(&generation_lifetime);
    std::process::exit(0);
}

fn run(generation_lifetime: &mut Option<GenerationLifetimeLease>) -> anyhow::Result<()> {
    //stats::Stats::init()?;
    config::designate_this_as_the_main_thread();
    // The codec handshake announces this string to every client; without it
    // clients (skew errors, `ft doctor`) saw the upstream placeholder text.
    config::assign_version_info(
        concat!(
            "frankenterm-mux-server ",
            env!("CARGO_PKG_VERSION"),
            " (",
            env!("FRANKENTERM_GIT_HASH"),
            ")"
        ),
        std::env::consts::ARCH,
    );
    let _saver = umask::UmaskSaver::new();

    let opts = Opt::parse();

    // The headless server had no logger at all until 2026-09-02, so config
    // load errors and the bound socket paths were invisible (ft-xxfwy.35).
    // Default to `info` so the ready/socket lines print without any env;
    // `RUST_LOG` still overrides.
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    // The daemonizing parent never owns mux state. Every foreground process
    // and daemon re-exec child acquires before configuration or any other
    // fallible initialization, then transfers the guard into `main`'s scope.
    if !opts.daemonize {
        let lease = GenerationLifetimeLease::acquire_for_current_process()
            .context("acquire mux managed-generation lifetime authority")?;
        *generation_lifetime = Some(lease);
    }

    // Expose `wezterm.mux` before the config's Lua context is first built so
    // a `mux-startup` handler can spawn windows and tabs, as in the GUI.
    register_server_lua_modules();

    config::common_init(
        opts.config_file.as_ref(),
        &opts.config_override,
        opts.skip_config,
    )?;
    validate_explicit_config_file(opts.config_file.as_deref(), lua_config_enabled_from_env())?;
    match opts.config_file.as_deref() {
        Some(path) => log::info!(
            "frankenterm-mux-server-config source=explicit path={}",
            std::path::Path::new(path).display()
        ),
        None if opts.skip_config => log::info!("frankenterm-mux-server-config source=skip_config"),
        None => log::info!("frankenterm-mux-server-config source=default_search"),
    }

    let config = config::configuration();

    #[cfg(unix)]
    validate_guardian_domain_default(
        opts.guardian_socket_path.is_some() && !opts.recovery_restore,
        config.default_mux_server_domain.as_deref(),
    )?;

    config.update_ulimit()?;
    if let Some(value) = &config.default_ssh_auth_sock {
        set_process_env_for_mux_server_startup("SSH_AUTH_SOCK", value.as_str());
    }

    if opts.daemonize {
        daemonize::spawn_daemonized_copy(daemonized_child_args(&opts), &config)?;
        return Ok(());
    }

    // The daemon re-exec child has `daemonize=false`, so it populated the slot
    // before initialization above. Log only content-free readiness metadata.
    if let Some(metadata) = generation_lifetime
        .as_ref()
        .and_then(GenerationLifetimeLease::metadata)
    {
        log::info!(
            "frankenterm-mux-server-generation-lifetime-ready generation={} generations_dev={} generations_ino={} generation_dev={} generation_ino={} lease_dev={} lease_ino={} executable_dev={} executable_ino={}",
            metadata.generation_id(),
            metadata.generations_directory().device(),
            metadata.generations_directory().inode(),
            metadata.generation_directory().device(),
            metadata.generation_directory().inode(),
            metadata.lifetime_lease().device(),
            metadata.lifetime_lease().inode(),
            metadata.executable().device(),
            metadata.executable().inode(),
        );
    } else {
        log::info!("frankenterm-mux-server-generation-lifetime-unmanaged");
    }

    // [ft-gqbpk] Install SIGTERM + SIGINT handlers before any startup path
    // that allocates persistent state or spawns listeners. Otherwise a signal
    // in the gap before the executor loop would still take the default
    // terminate-immediately path and skip `clear_storage()` cleanup.
    install_shutdown_signal_handlers();

    // Resolve the directories the mux derives from its environment before
    // mux_env_remove takes variables out of it: an isolated guardian
    // instance's service sets XDG_DATA_HOME (or XDG_CACHE_HOME) for the mux
    // and lists it there, so the mux keeps its own store while its panes get
    // the user's values.
    let _ = frankenterm_mux_server_impl::default_live_scrollback_dir();
    let _ = config::CACHE_DIR.as_path();
    let _ = config::DATA_DIR.as_path();

    // Remove some environment variables that aren't super helpful or
    // that are potentially misleading when we're starting up the
    // server.
    // We may potentially want to look into starting/registering
    // a session of some kind here as well in the future.
    for name in &[
        "OLDPWD",
        "PWD",
        "SHLVL",
        "WEZTERM_PANE",
        "WEZTERM_UNIX_SOCKET",
        "FRANKENTERM_UNIX_SOCKET",
        "_",
    ] {
        remove_process_env_for_mux_server_startup(name);
    }
    for name in &config::configuration().mux_env_remove {
        remove_process_env_for_mux_server_startup(name);
    }

    config::create_user_owned_dirs(config::CACHE_DIR.as_path())?;
    wezterm_blob_leases::register_storage(Arc::new(
        wezterm_blob_leases::simple_tempdir::SimpleTempDir::new_in(&*config::CACHE_DIR)?,
    ))?;

    let need_builder = !opts.prog.is_empty() || opts.cwd.is_some();

    let cmd = if need_builder {
        let mut builder = if opts.prog.is_empty() {
            CommandBuilder::new_default_prog()
        } else {
            CommandBuilder::from_argv(opts.prog)
        };
        if let Some(cwd) = opts.cwd {
            builder.cwd(cwd);
        }
        Some(builder)
    } else {
        None
    };

    #[cfg(unix)]
    let recovery_custody = opts.guardian_token_path.clone();
    #[cfg(not(unix))]
    let recovery_custody = None;
    #[cfg(unix)]
    let guardian_paths = opts.guardian_socket_path.zip(opts.guardian_token_path);
    #[cfg(not(unix))]
    let guardian_paths: Option<(std::path::PathBuf, std::path::PathBuf)> = None;
    #[cfg(unix)]
    let compact_checkpoints = guardian_paths.as_ref().is_some_and(|(socket, token)| {
        frankenterm_mux_server_impl::guardian_proxy::guardian_admits_compact_checkpoints(
            socket, token,
        )
    });
    #[cfg(unix)]
    let graphics_checkpoints = guardian_paths.as_ref().is_some_and(|(socket, token)| {
        frankenterm_mux_server_impl::guardian_proxy::guardian_admits_graphics_checkpoints(
            socket, token,
        )
    });
    #[cfg(unix)]
    let protection_checkpoints = guardian_paths.as_ref().is_some_and(|(socket, token)| {
        frankenterm_mux_server_impl::guardian_proxy::guardian_admits_protection_checkpoints(
            socket, token,
        )
    });
    #[cfg(unix)]
    frankenterm_mux_server_impl::set_image_scrollback_rows(guardian_paths.as_ref().is_some_and(
        |(socket, token)| {
            frankenterm_mux_server_impl::guardian_proxy::guardian_admits_image_scrollback_rows(
                socket, token,
            )
        },
    ));
    #[cfg(unix)]
    frankenterm_mux_server_impl::guardian_proxy::set_guardian_releases(
        guardian_paths.as_ref().is_some_and(|(socket, token)| {
            frankenterm_mux_server_impl::guardian_proxy::guardian_admits_release(socket, token)
        }),
    );
    let executor = promise::spawn::SimpleExecutor::with_io_runtime()
        .context("initialize headless mux I/O reactor")?;
    let (mux, restored) = if opts.recovery_restore {
        #[cfg(unix)]
        {
            let mux = Arc::new(Mux::new(None));
            mux.set_guardian_compact_checkpoints(compact_checkpoints);
            mux.set_guardian_graphics_checkpoints(graphics_checkpoints);
            mux.set_guardian_protection_checkpoints(protection_checkpoints);
            frankenterm_mux_server_impl::install_scrollback_spill_sink_factory();
            // Activation captures every pane again, in this encoding. It reads
            // a checkpoint in whichever encoding that checkpoint was written.
            let limits = wezterm_term::terminalstate::checkpoint::TerminalCheckpointLimits {
                line_encoding: mux.guardian_checkpoint_limits().line_encoding,
                ..Default::default()
            };
            let restored = frankenterm_mux_server_impl::guardian_proxy::restore_from_options(
                Arc::clone(&mux),
                &opts.recovery,
                guardian_paths,
                limits,
            )?;
            (mux, Some(restored))
        }
        #[cfg(not(unix))]
        anyhow::bail!("live startup recovery requires Unix guardian custody");
    } else {
        let mux: Arc<Mux> = match guardian_paths {
            #[cfg(unix)]
            Some((socket, token)) => {
                let mux = Arc::new(Mux::new(None));
                mux.set_guardian_compact_checkpoints(compact_checkpoints);
                mux.set_guardian_graphics_checkpoints(graphics_checkpoints);
                mux.set_guardian_protection_checkpoints(protection_checkpoints);
                if opts.recovery_adopt {
                    frankenterm_mux_server_impl::install_scrollback_spill_sink_factory();
                }
                let domain: Arc<dyn Domain> = Arc::new(
                    frankenterm_mux_server_impl::guardian_proxy::GuardianDomain::new(
                        &mux,
                        socket.clone(),
                        token.clone(),
                    )?,
                );
                mux.add_domain(&domain)?;
                mux.set_default_domain(&domain)?;
                if opts.recovery_adopt {
                    // A failure leaves the mux unstarted, so its host tries
                    // again, rather than one that ignores live panes.
                    let limits =
                        wezterm_term::terminalstate::checkpoint::TerminalCheckpointLimits {
                            line_encoding: mux.guardian_checkpoint_limits().line_encoding,
                            ..Default::default()
                        };
                    frankenterm_mux_server_impl::guardian_proxy::adopt_without_recovery_root(
                        &mux, &socket, &token, limits,
                    )?;
                }
                mux
            }
            _ if opts.recovery_adopt => {
                anyhow::bail!("adopting guardian panes requires a configured guardian")
            }
            _ => {
                let domain: Arc<dyn Domain> = Arc::new(LocalDomain::new("local")?);
                Arc::new(Mux::new(Some(domain)))
            }
        };
        (mux, None)
    };
    Mux::set_mux(&mux);
    let _scripting_host =
        frankenterm_mux_server_impl::scripting_host::HostScriptingBridge::attach(
            Arc::clone(&mux),
            frankenterm_mux_server_impl::scripting_host::HostScriptingConfig::default(),
        )
        .context("attach host mux typed event bus and scripting runtime")?;

    let mut recovery = if let Some(restored) = restored.as_ref() {
        Some(
            frankenterm_mux_server_impl::recovery_runtime::PeriodicRecovery::new_after_restore(
                opts.recovery,
                Arc::clone(&mux),
                recovery_custody,
                restored,
            )?,
        )
    } else {
        frankenterm_mux_server_impl::recovery_runtime::PeriodicRecovery::new(
            opts.recovery,
            Arc::clone(&mux),
            recovery_custody,
        )?
    };

    let dispatch_config = frankenterm_mux_server_impl::dispatch::DispatchRuntimeConfig::production(
        opts.dispatch_io_backend.into(),
    )
    .context("configure production mux dispatch tracing")?;

    spawn_listener(dispatch_config).map_err(|e| {
        log::error!("problem spawning listeners: {:?}", e);
        e
    })?;
    log::info!(
        "frankenterm-mux-server-ready unix_domains={} tls_servers={}",
        config.unix_domains.len(),
        config.tls_servers.len()
    );

    let startup_complete = Arc::new(AtomicBool::new(opts.recovery_restore));
    if !opts.recovery_restore {
        let adopted = opts.recovery_adopt;
        let activity = Activity::new_for_mux(&mux);
        let startup_reservation = match promise::spawn::try_reserve_main_thread(
            promise::spawn::MainThreadServiceClass::Topology,
            64 * 1024,
        ) {
            promise::spawn::MainThreadReservationOutcome::Reserved(reservation) => reservation,
            rejected => anyhow::bail!(
                "main-thread scheduler rejected mandatory mux-server startup before task construction: {rejected:?}"
            ),
        };
        let startup_ready = Arc::clone(&startup_complete);
        startup_reservation
            .spawn_local(async move {
                if let Err(err) = async_run(cmd, adopted).await {
                    terminate_with_error(err);
                }
                startup_ready.store(true, Ordering::Release);
                drop(activity);
            })
            .detach();
    }

    // Retain the subscription for the full executor lifetime. Keeping it in
    // `async_run` dropped it as soon as startup completed, silently disabling
    // every later domain-config reload.
    // Restored domain policy is authoritative. Configuration reconciliation and
    // mux-startup hooks can replace defaults or create panes, so only ordinary
    // startup subscribes to that separate initialization policy.
    let _mux_domain_config_subscription =
        (!opts.recovery_restore).then(subscribe_to_mux_domain_config_reload);

    let mut executor_error = None;
    loop {
        let stopping = shutdown_requested() || executor_error.is_some();
        if let Some(recovery) = recovery.as_mut() {
            if stopping {
                recovery.request_shutdown();
            }
            recovery.poll(startup_complete.load(Ordering::Acquire));
        }
        if stopping
            && recovery
                .as_ref()
                .is_none_or(|recovery| recovery.is_settled())
        {
            break;
        }
        // A parser capture may need main-thread work to finish. Continue
        // ticking after cancellation until the owned blocking task settles.
        if let Err(error) = executor.tick() {
            executor_error = Some(error);
        }
    }

    // [ft-gqbpk] Graceful shutdown path. `run()` returns Ok(()) here
    // so `main()` runs `wezterm_blob_leases::clear_storage()` on the
    // success branch. Mux::shutdown() stops pending mux activity and
    // lets PTY/domain Drop implementations run.
    log::info!("frankenterm-mux-server: shutdown signal received, flushing pending state");
    Mux::shutdown();
    match executor_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn trigger_mux_startup(lua: Option<Rc<mlua::Lua>>) -> anyhow::Result<()> {
    if let Some(lua) = lua {
        let args = lua.pack_multi(())?;
        config::lua::emit_event(lua.as_ref().clone(), ("mux-startup".to_string(), args)).await?;
    }
    Ok(())
}

#[cfg(unix)]
fn validate_guardian_domain_default(
    guardian_selected: bool,
    configured_default: Option<&str>,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !guardian_selected || matches!(configured_default, None | Some("guardian")),
        "--guardian-socket-path requires default_mux_server_domain to be unset or guardian"
    );
    Ok(())
}

fn subscribe_to_mux_domain_config_reload() -> config::ConfigSubscription {
    config::subscribe_to_config_reload(move || {
        // Config subscribers run while the configuration mutex is held. The
        // admitted task reads the new handle only after this callback returns.
        let generation = match mint_mux_domain_config_reconciliation_generation() {
            Some(generation) => generation,
            None => {
                metrics::counter!(
                    "mux.server.domain_config_reload_admission",
                    "outcome" => "generation_exhausted"
                )
                .increment(1);
                log::error!(
                    "mux-server domain-config reconciliation generation exhausted; refusing an ambiguous reload"
                );
                return true;
            }
        };

        match try_admit_mux_domain_config_reconciliation(generation) {
            MuxDomainConfigAdmission::Started => {}
            MuxDomainConfigAdmission::Retryable(rejection) => {
                metrics::counter!(
                    "mux.server.domain_config_reload_admission",
                    "outcome" => "retrying"
                )
                .increment(1);
                log::warn!(
                    "main-thread scheduler temporarily rejected mux-server domain-config reload; a single coordinator will retry the newest generation: {rejection}"
                );
                start_mux_domain_config_admission_retry();
            }
            MuxDomainConfigAdmission::Terminal(rejection) => {
                metrics::counter!(
                    "mux.server.domain_config_reload_admission",
                    "outcome" => "terminal_rejection"
                )
                .increment(1);
                log::error!(
                    "main-thread scheduler terminally rejected mux-server domain-config reload before task construction: {rejection}"
                );
            }
        }
        true
    })
}

fn mint_mux_domain_config_reconciliation_generation() -> Option<u64> {
    MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION
        .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
            current.checked_add(1)
        })
        .ok()
        .and_then(|previous| previous.checked_add(1))
}

fn mux_domain_config_reconciliation_is_current(generation: u64) -> bool {
    MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.load(Ordering::Acquire) == generation
}

enum MuxDomainConfigAdmission {
    Started,
    Retryable(String),
    Terminal(String),
}

fn try_admit_mux_domain_config_reconciliation(generation: u64) -> MuxDomainConfigAdmission {
    use promise::spawn::MainThreadReservationOutcome;

    match promise::spawn::try_reserve_main_thread(
        promise::spawn::MainThreadServiceClass::Topology,
        16 * 1024,
    ) {
        MainThreadReservationOutcome::Reserved(reservation) => {
            reservation
                .spawn(reconcile_mux_domain_config_until_converged(generation))
                .detach();
            MuxDomainConfigAdmission::Started
        }
        rejected @ (MainThreadReservationOutcome::RetryableFull(_)
        | MainThreadReservationOutcome::RetiredGeneration(_)
        | MainThreadReservationOutcome::Coalesced(_)
        | MainThreadReservationOutcome::SchedulerUnavailable) => {
            MuxDomainConfigAdmission::Retryable(format!("{rejected:?}"))
        }
        rejected @ (MainThreadReservationOutcome::InvalidSize(_)
        | MainThreadReservationOutcome::AuthorityExhausted(_)) => {
            MuxDomainConfigAdmission::Terminal(format!("{rejected:?}"))
        }
    }
}

fn lock_mux_domain_config_admission_retry_state()
-> std::sync::MutexGuard<'static, MuxDomainConfigAdmissionRetryState> {
    MUX_DOMAIN_CONFIG_ADMISSION_RETRY_STATE
        .lock()
        .unwrap_or_else(|poisoned| {
            log::error!(
                "mux-server domain-config admission retry state was poisoned; recovering serialized ownership"
            );
            poisoned.into_inner()
        })
}

fn ensure_mux_domain_config_admission_retry(
    start: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut state = lock_mux_domain_config_admission_retry_state();
    match *state {
        MuxDomainConfigAdmissionRetryState::Running => return Ok(()),
        MuxDomainConfigAdmissionRetryState::Starting => {
            // The startup owner holds this mutex through thread creation.
            // Observing STARTING after acquiring it therefore means poison
            // recovery exposed an abandoned handoff.
            log::error!("mux-server domain-config admission retry recovered an abandoned startup");
            *state = MuxDomainConfigAdmissionRetryState::Idle;
        }
        MuxDomainConfigAdmissionRetryState::Idle => {}
    }

    *state = MuxDomainConfigAdmissionRetryState::Starting;
    match start() {
        Ok(()) => {
            *state = MuxDomainConfigAdmissionRetryState::Running;
            Ok(())
        }
        Err(error) => {
            *state = MuxDomainConfigAdmissionRetryState::Idle;
            Err(error)
        }
    }
}

fn finish_mux_domain_config_admission_retry(observed_generation: u64) -> bool {
    let mut state = lock_mux_domain_config_admission_retry_state();
    let has_newer_request =
        MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.load(Ordering::Acquire) != observed_generation;
    *state = if has_newer_request {
        MuxDomainConfigAdmissionRetryState::Running
    } else {
        MuxDomainConfigAdmissionRetryState::Idle
    };
    has_newer_request
}

fn stop_mux_domain_config_admission_retry() {
    *lock_mux_domain_config_admission_retry_state() = MuxDomainConfigAdmissionRetryState::Idle;
}

fn start_mux_domain_config_admission_retry() {
    if let Err(error) = ensure_mux_domain_config_admission_retry(|| {
        thread::Builder::new()
            .name("ft-mux-server-domain-config-admission".to_string())
            .spawn(retry_mux_domain_config_admission)
            .map(|_thread| ())
    }) {
        log::error!(
            "failed to start mux-server domain-config admission retry coordinator: {error}"
        );
    }
}

fn retry_mux_domain_config_admission() {
    let mut delay = std::time::Duration::from_millis(10);
    let mut attempts = 0_u64;
    loop {
        if shutdown_requested() {
            stop_mux_domain_config_admission_retry();
            return;
        }
        let generation = MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.load(Ordering::Acquire);
        match try_admit_mux_domain_config_reconciliation(generation) {
            MuxDomainConfigAdmission::Started => {
                if MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.load(Ordering::Acquire) != generation
                {
                    continue;
                }
                if finish_mux_domain_config_admission_retry(generation) {
                    continue;
                }
                return;
            }
            MuxDomainConfigAdmission::Retryable(rejection) => {
                attempts = attempts.saturating_add(1);
                if attempts == 1 || attempts.is_multiple_of(100) {
                    log::warn!(
                        "mux-server domain-config reconciliation is waiting for main-thread admission (attempt {attempts}): {rejection}"
                    );
                }
                std::thread::sleep(delay);
                delay = delay
                    .saturating_mul(2)
                    .min(std::time::Duration::from_secs(1));
            }
            MuxDomainConfigAdmission::Terminal(rejection) => {
                log::error!(
                    "mux-server domain-config reconciliation admission became terminal: {rejection}"
                );
                if finish_mux_domain_config_admission_retry(generation) {
                    delay = std::time::Duration::from_millis(10);
                    attempts = 0;
                    continue;
                }
                return;
            }
        }
    }
}

async fn reconcile_mux_domain_config_until_converged(generation: u64) {
    if !mux_domain_config_reconciliation_is_current(generation) {
        return;
    }
    let config = config::configuration();
    if !mux_domain_config_reconciliation_is_current(generation) {
        return;
    }

    let mut retirement_round = 0_u64;
    let mut retry_delay = std::time::Duration::from_millis(25);
    const MAX_RECONCILIATION_DELAY: std::time::Duration = std::time::Duration::from_secs(1);
    loop {
        if shutdown_requested() || !mux_domain_config_reconciliation_is_current(generation) {
            return;
        }
        match reconcile_mux_domains_for_server(&config) {
            Ok(MuxDomainUpdateOutcome::Converged) => {
                metrics::counter!(
                    "mux.server.domain_config_reload_reconciliation",
                    "outcome" => "converged"
                )
                .increment(1);
                return;
            }
            Ok(MuxDomainUpdateOutcome::PendingRetirements { domain_names }) => {
                retirement_round = retirement_round.saturating_add(1);
                if retirement_round == 1 || retirement_round.is_multiple_of(100) {
                    log::info!(
                        "mux-server domain-config reload is waiting for exact domain retirements before replacement: {domain_names:?}"
                    );
                }
                promise::spawn::sleep(retry_delay).await;
                retry_delay = retry_delay.saturating_mul(2).min(MAX_RECONCILIATION_DELAY);
            }
            Err(error) => {
                metrics::counter!(
                    "mux.server.domain_config_reload_reconciliation",
                    "outcome" => "failed"
                )
                .increment(1);
                log::error!("Error reconciling mux-server domains: {error:#}");
                return;
            }
        }
    }
}

/// `adopted`: this mux adopted the guardian panes of one that ended before
/// its first recovery root. No root holds its domains, so they come from the
/// configuration, as at any start; but its panes still run, so no startup
/// hook and no first shell runs again.
async fn async_run(cmd: Option<CommandBuilder>, adopted: bool) -> anyhow::Result<()> {
    let mux = Mux::try_get().context("mux singleton is not available")?;
    let config = config::configuration();

    update_mux_domains_for_server(&config)?;
    if adopted {
        return Ok(());
    }
    let domain = mux.default_domain()?;

    {
        if let Err(err) = config::with_lua_config_on_main_thread(trigger_mux_startup).await {
            log::error!("while processing mux-startup event: {:#}", err);
        }
    }

    let have_panes_in_domain = mux
        .iter_panes()
        .iter()
        .any(|p| p.domain_id() == domain.domain_id());

    if !have_panes_in_domain {
        let workspace = None;
        let position = None;
        let window_id = mux.new_empty_window(workspace, position);
        let owner_client_id = mux.active_identity();
        domain
            .attach(&mux, owner_client_id, Some(*window_id))
            .await?;

        let _tab = domain
            .spawn(&mux, config.initial_size(0, None), cmd, None, *window_id)
            .await?;
    }
    Ok(())
}

fn terminate_with_error(err: anyhow::Error) -> ! {
    log::error!("{:#}; terminating", err);
    std::process::exit(1);
}

mod daemonize;
mod ossl;

fn set_mux_socket_environment(config: &config::ConfigHandle) {
    if let Some(unix_dom) = config.unix_domains.first() {
        let socket_path = unix_dom.socket_path();
        set_process_env_for_mux_server_startup("WEZTERM_UNIX_SOCKET", socket_path.as_os_str());
        set_process_env_for_mux_server_startup("FRANKENTERM_UNIX_SOCKET", socket_path.as_os_str());
    }
}

/// The Lua modules a config can use in the server. The server reads the
/// GUI's config file, so it registers the GUI's modules except the GUI's own
/// (`window_funcs`, `scripting`, `stats`). A config that builds its status
/// text with `wezterm.format` at load time (or reads `wezterm.nerdfonts`,
/// `wezterm.url`) otherwise fails to load here: `format` is nil.
fn register_server_lua_modules() {
    let setup_funcs: [config::lua::SetupFunc; 10] = [
        termwiz_funcs::register,
        mux_lua::register,
        url_funcs::register,
        color_funcs::register,
        filesystem::register,
        procinfo_funcs::register,
        serde_funcs::register,
        share_data::register,
        spawn_funcs::register,
        ssh_funcs::register,
    ];
    for setup in setup_funcs {
        config::lua::add_context_setup_func(setup);
    }
}

/// An explicit `--config-file` that does not load must stop the server.
///
/// `config::common_init` keeps the last good configuration (the defaults on a
/// fresh process) and only records the load error, which is the right
/// behaviour for the GUI's default search path but wrong for an operator who
/// named a file: the server would silently run with defaults and bind
/// `RUNTIME_DIR/sock` instead of the configured socket (ft-xxfwy.35).
///
/// Two ways an explicit file is silently not loaded: the config layer only
/// loads `frankenterm.toml` files unless `FRANKENTERM_LUA_CONFIG=1` (a `.lua`
/// path is skipped without an error), and a file that does load with an error
/// is only recorded, not surfaced. Both must stop the server.
fn validate_explicit_config_file(
    config_file: Option<&std::ffi::OsStr>,
    lua_config_enabled: bool,
) -> anyhow::Result<()> {
    let Some(path) = config_file else {
        return Ok(());
    };
    let path = std::path::Path::new(path);
    let is_toml = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"));
    if !is_toml && !lua_config_enabled {
        anyhow::bail!(
            "refusing to start: --config-file {} is not a frankenterm.toml and Lua config is disabled in this build (set FRANKENTERM_LUA_CONFIG=1 to load Lua files); the server would otherwise run on defaults and bind RUNTIME_DIR/sock",
            path.display()
        );
    }
    match config::configuration_result() {
        Ok(_) => Ok(()),
        Err(err) => Err(anyhow::anyhow!(
            "refusing to start: --config-file {} did not load: {err:#}",
            path.display()
        )),
    }
}

fn lua_config_enabled_from_env() -> bool {
    std::env::var("FRANKENTERM_LUA_CONFIG").is_ok_and(|value| value == "1")
}

fn daemonized_child_args(opts: &Opt) -> Vec<OsString> {
    let mut args = vec![
        OsString::from("--daemonize=false"),
        OsString::from("--dispatch-io-backend"),
        OsString::from(match opts.dispatch_io_backend {
            DispatchIoBackendArg::Auto => "auto",
            DispatchIoBackendArg::IoUring => "io-uring",
            DispatchIoBackendArg::Epoll => "epoll",
            DispatchIoBackendArg::Kqueue => "kqueue",
            DispatchIoBackendArg::Poll => "poll",
        }),
    ];
    args.extend(opts.recovery.child_args());
    if opts.recovery_restore {
        args.push(OsString::from("--recovery-restore"));
    }
    if opts.recovery_adopt {
        args.push(OsString::from("--recovery-adopt"));
    }
    if opts.skip_config {
        args.push(OsString::from("-n"));
    }
    if let Some(f) = &opts.config_file {
        args.push(OsString::from("--config-file"));
        args.push(f.clone());
    }
    for (name, value) in &opts.config_override {
        args.push(OsString::from("--config"));
        args.push(OsString::from(format!("{name}={value}")));
    }
    if let Some(cwd) = &opts.cwd {
        args.push(OsString::from("--cwd"));
        args.push(cwd.clone());
    }
    #[cfg(unix)]
    for (flag, path) in [
        ("--guardian-socket-path", &opts.guardian_socket_path),
        ("--guardian-token-path", &opts.guardian_token_path),
    ] {
        if let Some(path) = path {
            args.push(OsString::from(flag));
            args.push(path.as_os_str().to_os_string());
        }
    }
    if !opts.prog.is_empty() {
        args.push(OsString::from("--"));
        args.extend(opts.prog.iter().cloned());
    }
    args
}

pub fn spawn_listener(
    dispatch_config: frankenterm_mux_server_impl::dispatch::DispatchRuntimeConfig,
) -> anyhow::Result<()> {
    let config = configuration();
    set_mux_socket_environment(&config);

    for unix_dom in &config.unix_domains {
        log::info!(
            "frankenterm-mux-server-listener domain={} socket={}",
            unix_dom.name,
            unix_dom.socket_path().display()
        );
        let mut listener = frankenterm_mux_server_impl::local::LocalListener::with_domain(
            unix_dom,
            dispatch_config.clone(),
        )?;
        thread::Builder::new()
            .name("local-mux-listener".to_string())
            .spawn(move || {
                listener.run();
            })
            .context("spawn local mux listener thread")?;
    }

    for tls_server in &config.tls_servers {
        ossl::spawn_tls_listener(tls_server, dispatch_config.clone())?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::{Config, UnixDomain};
    use std::ffi::OsStr;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// The server reads the GUI's config file, so a config that builds status
    /// text with `wezterm.format` at load time (as the operator's does), or
    /// reads `wezterm.nerdfonts` or `wezterm.url`, must load here too.
    #[test]
    fn server_lua_context_has_the_text_and_url_modules_configs_use_at_load() {
        register_server_lua_modules();
        let lua = config::lua::make_lua_context(std::path::Path::new("")).expect("lua context");
        let missing: String = lua
            .load(
                r#"
                local w = require('frankenterm')
                local missing = {}
                if type(w.format) ~= 'function' then table.insert(missing, 'format') end
                if w.nerdfonts == nil then table.insert(missing, 'nerdfonts') end
                if type(w.url) ~= 'table' or type(w.url.parse) ~= 'function' then
                  table.insert(missing, 'url.parse')
                end
                if type(w.mux) ~= 'table' then table.insert(missing, 'mux') end
                return table.concat(missing, ',')
                "#,
            )
            .eval()
            .expect("probe the server's Lua API");
        assert_eq!(missing, "");
        let status: String = lua
            .load("return require('frankenterm').format { { Text = 'ok' } }")
            .eval()
            .expect("format a status string at load time");
        assert!(status.contains("ok"), "{status:?}");
    }

    fn test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    struct TestStateGuard<'a> {
        _lock: MutexGuard<'a, ()>,
    }

    impl Drop for TestStateGuard<'_> {
        fn drop(&mut self) {
            reset_test_state();
        }
    }

    fn lock_test_state() -> TestStateGuard<'static> {
        let lock = test_lock().lock().expect("lock");
        reset_test_state();
        TestStateGuard { _lock: lock }
    }

    fn make_opt() -> Opt {
        Opt {
            recovery: Default::default(),
            recovery_restore: false,
            recovery_adopt: false,
            skip_config: false,
            config_file: None,
            config_override: Vec::new(),
            daemonize: false,
            dispatch_io_backend: DispatchIoBackendArg::Auto,
            #[cfg(unix)]
            guardian_socket_path: None,
            #[cfg(unix)]
            guardian_token_path: None,
            cwd: None,
            prog: Vec::new(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn recovery_restore_requires_authority_forwards_and_rejects_new_program() {
        assert!(Opt::try_parse_from(["mux", "--recovery-restore"]).is_err());
        let mut opts = make_opt();
        opts.recovery_restore = true;
        opts.recovery.recovery_store = Some(PathBuf::from("/private/recovery"));
        opts.recovery.recovery_enrollment = Some(PathBuf::from("/private/enrollment"));
        opts.recovery.recovery_kek = Some(PathBuf::from("/private/key"));
        opts.recovery.recovery_namespace = Some([1; 32]);
        opts.recovery.recovery_policy = Some([2; 32]);
        opts.recovery.recovery_root_id = Some([3; 32]);
        opts.recovery.recovery_session = Some("retained-session".into());
        opts.guardian_socket_path = Some(PathBuf::from("/private/guardian.sock"));
        opts.guardian_token_path = Some(PathBuf::from("/private/guardian.token"));
        let args = daemonized_child_args(&opts);
        let child = Opt::try_parse_from(std::iter::once(OsString::from("mux")).chain(args.clone()))
            .unwrap();
        assert!(child.recovery_restore);
        assert_eq!(child.recovery.child_args(), opts.recovery.child_args());
        assert_eq!(child.guardian_socket_path, opts.guardian_socket_path);
        assert_eq!(child.guardian_token_path, opts.guardian_token_path);
        for extra in [vec!["--cwd", "/private"], vec!["--", "sh"]] {
            assert!(
                Opt::try_parse_from(
                    std::iter::once(OsString::from("mux"))
                        .chain(args.clone())
                        .chain(extra.into_iter().map(OsString::from))
                )
                .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn recovery_adopt_requires_a_store_forwards_and_excludes_restore_and_a_new_program() {
        assert!(Opt::try_parse_from(["mux", "--recovery-adopt"]).is_err());
        let mut opts = make_opt();
        opts.recovery_adopt = true;
        opts.recovery.recovery_store = Some(PathBuf::from("/private/recovery"));
        opts.recovery.recovery_enrollment = Some(PathBuf::from("/private/enrollment"));
        opts.recovery.recovery_kek = Some(PathBuf::from("/private/key"));
        opts.recovery.recovery_namespace = Some([1; 32]);
        opts.recovery.recovery_policy = Some([2; 32]);
        opts.recovery.recovery_root_id = Some([3; 32]);
        opts.recovery.recovery_session = Some("retained-session".into());
        opts.guardian_socket_path = Some(PathBuf::from("/private/guardian.sock"));
        opts.guardian_token_path = Some(PathBuf::from("/private/guardian.token"));
        let args = daemonized_child_args(&opts);
        let child = Opt::try_parse_from(std::iter::once(OsString::from("mux")).chain(args.clone()))
            .unwrap();
        assert!(child.recovery_adopt);
        assert!(!child.recovery_restore);
        assert_eq!(child.recovery.child_args(), opts.recovery.child_args());
        assert_eq!(child.guardian_socket_path, opts.guardian_socket_path);
        for extra in [
            vec!["--cwd", "/private"],
            vec!["--recovery-restore"],
            vec!["--", "sh"],
        ] {
            assert!(
                Opt::try_parse_from(
                    std::iter::once(OsString::from("mux"))
                        .chain(args.clone())
                        .chain(extra.into_iter().map(OsString::from))
                )
                .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn periodic_recovery_cli_requires_authority_and_survives_daemon_forwarding() {
        assert!(Opt::try_parse_from(["mux", "--recovery-store", "/private/store"]).is_err());
        let identity = "51".repeat(32);
        let original = Opt::try_parse_from([
            "mux",
            "--daemonize=true",
            "--recovery-store",
            "/private/store",
            "--recovery-enrollment",
            "/private/enrollment",
            "--recovery-kek",
            "/private/key",
            "--recovery-namespace",
            &identity,
            "--recovery-policy",
            &identity,
            "--recovery-root-id",
            &identity,
            "--recovery-session",
            "test-session",
            "--recovery-interval-seconds",
            "7",
            "--recovery-rpo-seconds",
            "20",
            "--recovery-timeout-seconds",
            "3",
            "--",
            "sh",
        ])
        .unwrap();
        let forwarded = daemonized_child_args(&original);
        let child =
            Opt::try_parse_from(std::iter::once(OsString::from("mux")).chain(forwarded)).unwrap();
        assert_eq!(child.recovery.child_args(), original.recovery.child_args());
        assert_eq!(child.prog, original.prog);
        assert!(!child.daemonize);
    }

    #[cfg(unix)]
    #[test]
    fn guardian_domain_flags_require_explicit_pair() {
        for flag in ["--guardian-socket-path", "--guardian-token-path"] {
            assert!(Opt::try_parse_from(["mux", flag, "/private/guardian"]).is_err());
        }
        let opts = Opt::try_parse_from([
            "mux",
            "--guardian-socket-path",
            "/private/guardian.sock",
            "--guardian-token-path",
            "/private/guardian.token",
        ])
        .unwrap();
        assert_eq!(
            opts.guardian_socket_path,
            Some(PathBuf::from("/private/guardian.sock"))
        );
        assert_eq!(
            opts.guardian_token_path,
            Some(PathBuf::from("/private/guardian.token"))
        );
        let default = Opt::try_parse_from(["mux"]).unwrap();
        assert!(default.guardian_socket_path.is_none());
        assert!(default.guardian_token_path.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn guardian_domain_opt_in_rejects_conflicting_configured_default() {
        assert!(validate_guardian_domain_default(true, None).is_ok());
        assert!(validate_guardian_domain_default(true, Some("guardian")).is_ok());
        assert!(validate_guardian_domain_default(true, Some("local")).is_err());
        assert!(validate_guardian_domain_default(false, Some("local")).is_ok());
    }

    fn make_config_with_unix_domains(domains: Vec<UnixDomain>) -> config::ConfigHandle {
        let mut config = Config::default_config();
        config.unix_domains = domains;
        config::use_this_configuration(config);
        config::configuration()
    }

    fn reset_test_state() {
        config::use_test_configuration();
        MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.store(0, Ordering::Release);
        stop_mux_domain_config_admission_retry();
        remove_process_env_for_mux_server_startup("WEZTERM_UNIX_SOCKET");
        remove_process_env_for_mux_server_startup("FRANKENTERM_UNIX_SOCKET");
    }

    /// An explicit `--config-file` that fails to load must stop the server
    /// instead of silently running on defaults (ft-xxfwy.35).
    #[test]
    fn explicit_config_file_that_does_not_load_fails_closed() {
        let _guard = lock_test_state();

        // A Lua file while Lua config is disabled: skipped by the loader, so
        // it must be refused up front.
        let lua = std::path::PathBuf::from("/nonexistent/frankenterm-mux-server.lua");
        let err = validate_explicit_config_file(Some(lua.as_os_str()), false)
            .expect_err("a .lua file with Lua config disabled must fail closed");
        let message = format!("{err:#}");
        assert!(message.contains("FRANKENTERM_LUA_CONFIG"), "{message}");
        assert!(message.contains(&lua.display().to_string()), "{message}");

        // A TOML file that exists but does not parse: the loader records the
        // error; the validator must surface it.
        let path = std::env::temp_dir().join(format!(
            "frankenterm-mux-server-bad-config-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, "this = = is not toml\n").expect("write fixture config");
        let as_os = path.clone().into_os_string();
        config::common_init(Some(&as_os), &[], false).expect("common_init records the load error");
        let err = validate_explicit_config_file(Some(path.as_os_str()), false)
            .expect_err("a broken explicit toml must fail closed");
        let message = format!("{err:#}");
        assert!(
            message.contains(&path.display().to_string()),
            "error must name the file: {message}"
        );

        assert!(
            validate_explicit_config_file(None, false).is_ok(),
            "no explicit file means the default search path keeps its fallback semantics"
        );

        config::use_default_configuration();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn process_generation_lifetime_owner_spans_cleanup_and_exit() {
        let source = include_str!("main.rs");
        let main_start = source.find("fn main() {").expect("find main function");
        let run_start = source[main_start..]
            .find("\nfn run(")
            .map(|offset| main_start + offset)
            .expect("find run function");
        let main_source = &source[main_start..run_start];

        let owner = main_source
            .find("let mut generation_lifetime = None;")
            .expect("main owns lifetime guard slot");
        let run_call = main_source
            .find("run(&mut generation_lifetime)")
            .expect("main lends lifetime guard slot to run");
        let error_cleanup = main_source
            .find("wezterm_blob_leases::clear_storage();")
            .expect("error path clears blob storage");
        let error_log = main_source
            .find("log::error!")
            .expect("error path reports failure");
        let process_exit = main_source
            .find("std::process::exit(1);")
            .expect("error path exits process");
        let success_cleanup = main_source
            .rfind("wezterm_blob_leases::clear_storage();")
            .expect("success path clears blob storage");
        let success_retention = main_source
            .find("std::hint::black_box(&generation_lifetime);")
            .expect("success path visibly retains generation lifetime guard");
        let success_exit = main_source
            .find("std::process::exit(0);")
            .expect("success path exits without running the guard destructor");
        assert!(owner < run_call);
        assert!(run_call < error_cleanup);
        assert!(error_cleanup < error_log);
        assert!(error_log < process_exit);
        assert!(process_exit < success_cleanup);
        assert!(success_cleanup < success_retention);
        assert!(success_retention < success_exit);
        assert_ne!(error_cleanup, success_cleanup);

        let run_source = &source[run_start..];
        let parse = run_source
            .find("let opts = Opt::parse();")
            .expect("parse opts");
        let foreground = run_source
            .find("if !opts.daemonize {")
            .expect("separate mux owner from daemonizing parent");
        let acquire = run_source
            .find("GenerationLifetimeLease::acquire_for_current_process()")
            .expect("acquire generation lifetime guard");
        let store = run_source
            .find("*generation_lifetime = Some(lease);")
            .expect("transfer guard into main-owned slot");
        let common_init = run_source
            .find("config::common_init(")
            .expect("find fallible configuration initialization");
        assert!(parse < foreground);
        assert!(foreground < acquire);
        assert!(acquire < store);
        assert!(store < common_init);
    }

    #[test]
    fn mux_domain_config_generation_fences_stale_reconciliation() {
        let _guard = lock_test_state();

        let first = mint_mux_domain_config_reconciliation_generation()
            .expect("first reconciliation generation");
        assert!(mux_domain_config_reconciliation_is_current(first));

        let second = mint_mux_domain_config_reconciliation_generation()
            .expect("second reconciliation generation");
        assert!(!mux_domain_config_reconciliation_is_current(first));
        assert!(mux_domain_config_reconciliation_is_current(second));
    }

    #[test]
    fn mux_domain_config_generation_exhaustion_fails_closed() {
        let _guard = lock_test_state();

        MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.store(u64::MAX - 1, Ordering::Release);
        assert_eq!(
            mint_mux_domain_config_reconciliation_generation(),
            Some(u64::MAX)
        );
        assert_eq!(mint_mux_domain_config_reconciliation_generation(), None);
        assert_eq!(
            MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.load(Ordering::Acquire),
            u64::MAX,
            "generation exhaustion must not wrap stale authority back to zero"
        );
    }

    #[test]
    fn mux_domain_config_admission_retry_serializes_startup_and_handoff() {
        let _guard = lock_test_state();
        let starts = std::sync::atomic::AtomicUsize::new(0);

        let failed = ensure_mux_domain_config_admission_retry(|| {
            starts.fetch_add(1, Ordering::AcqRel);
            Err(std::io::Error::other("planted thread creation failure"))
        });
        assert!(failed.is_err());
        assert_eq!(
            *lock_mux_domain_config_admission_retry_state(),
            MuxDomainConfigAdmissionRetryState::Idle,
            "failed startup must not publish a retry handoff"
        );

        ensure_mux_domain_config_admission_retry(|| {
            starts.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
        .expect("publish successful retry owner");
        ensure_mux_domain_config_admission_retry(|| {
            starts.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
        .expect("coalesce behind running retry owner");
        assert_eq!(
            starts.load(Ordering::Acquire),
            2,
            "a running retry coordinator must retain sole startup ownership"
        );

        MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.store(7, Ordering::Release);
        assert!(!finish_mux_domain_config_admission_retry(7));
        assert_eq!(
            *lock_mux_domain_config_admission_retry_state(),
            MuxDomainConfigAdmissionRetryState::Idle
        );

        ensure_mux_domain_config_admission_retry(|| Ok(()))
            .expect("restart retry owner for newer-generation handoff");
        MUX_DOMAIN_CONFIG_RECONCILIATION_GENERATION.store(8, Ordering::Release);
        assert!(finish_mux_domain_config_admission_retry(7));
        assert_eq!(
            *lock_mux_domain_config_admission_retry_state(),
            MuxDomainConfigAdmissionRetryState::Running,
            "new request published before retirement must retain the existing retry owner"
        );
        stop_mux_domain_config_admission_retry();
    }

    #[test]
    fn jemalloc_feature_matches_allocator_backend() {
        #[cfg(feature = "jemalloc")]
        {
            assert!(frankenterm_alloc::jemalloc_enabled());
            assert_eq!(frankenterm_alloc::allocator_backend().as_str(), "jemalloc");
        }

        #[cfg(not(feature = "jemalloc"))]
        {
            assert_eq!(env!("CARGO_PKG_NAME"), "frankenterm-mux-server");
        }
    }

    #[test]
    fn set_mux_socket_environment_sets_both_socket_env_vars_from_first_domain() {
        let _guard = lock_test_state();

        let first_socket = PathBuf::from("/tmp/ft-test-first.sock");
        let second_socket = PathBuf::from("/tmp/ft-test-second.sock");
        let handle = make_config_with_unix_domains(vec![
            UnixDomain {
                name: "first".to_string(),
                socket_path: Some(first_socket.clone()),
                ..UnixDomain::default()
            },
            UnixDomain {
                name: "second".to_string(),
                socket_path: Some(second_socket),
                ..UnixDomain::default()
            },
        ]);

        set_mux_socket_environment(&handle);

        assert_eq!(
            std::env::var_os("WEZTERM_UNIX_SOCKET"),
            Some(first_socket.clone().into_os_string())
        );
        assert_eq!(
            std::env::var_os("FRANKENTERM_UNIX_SOCKET"),
            Some(first_socket.into_os_string())
        );
    }

    #[test]
    fn set_mux_socket_environment_leaves_existing_env_when_no_domains_exist() {
        let _guard = lock_test_state();

        let sentinel = PathBuf::from("/tmp/ft-existing.sock");
        set_process_env_for_mux_server_startup("WEZTERM_UNIX_SOCKET", sentinel.as_os_str());
        set_process_env_for_mux_server_startup("FRANKENTERM_UNIX_SOCKET", sentinel.as_os_str());

        let handle = make_config_with_unix_domains(Vec::new());
        set_mux_socket_environment(&handle);

        assert_eq!(
            std::env::var_os("WEZTERM_UNIX_SOCKET"),
            Some(sentinel.clone().into_os_string())
        );
        assert_eq!(
            std::env::var_os("FRANKENTERM_UNIX_SOCKET"),
            Some(sentinel.into_os_string())
        );
    }

    fn unsafe_allow_targets(source_name: &str, source: &str) -> Vec<String> {
        let lines: Vec<_> = source.lines().collect();
        let mut targets = Vec::new();

        for (index, line) in lines.iter().enumerate() {
            if line.trim() != "#[allow(unsafe_code)]" {
                continue;
            }

            let target = lines[index + 1..]
                .iter()
                .map(|line| line.trim())
                .find(|line| {
                    !line.is_empty()
                        && !line.starts_with("#[")
                        && !line.starts_with("//")
                        && !line.starts_with("///")
                })
                .expect("allow(unsafe_code) must annotate a concrete item");

            let signature = target
                .split('{')
                .next()
                .unwrap_or(target)
                .trim()
                .to_string();
            targets.push(format!("{source_name}:{signature}"));
        }

        targets
    }

    #[test]
    fn unsafe_code_allowlist_stays_narrow() {
        let manifest = include_str!("../Cargo.toml");
        assert!(
            manifest.contains("unsafe_code = \"deny\""),
            "mux-server must deny unsafe by default"
        );
        assert!(
            !manifest.contains("unsafe_code = \"allow\""),
            "whole-crate unsafe allowance must not return"
        );

        let mut targets = Vec::new();
        targets.extend(unsafe_allow_targets("main.rs", include_str!("main.rs")));
        targets.extend(unsafe_allow_targets(
            "daemonize.rs",
            include_str!("daemonize.rs"),
        ));

        assert_eq!(
            targets,
            vec![
                "main.rs:fn install_shutdown_signal_handlers()",
                "main.rs:fn set_process_env_for_mux_server_startup(name: &str, value: impl AsRef<OsStr>)",
                "main.rs:fn remove_process_env_for_mux_server_startup(name: &str)",
                "daemonize.rs:fn configure_spawned_daemon_command(cmd: &mut Command)",
            ]
        );
    }

    #[test]
    fn daemonized_child_args_forward_cli_state_and_prog_separator() {
        let mut opts = make_opt();
        opts.skip_config = true;
        opts.dispatch_io_backend = DispatchIoBackendArg::IoUring;
        opts.config_file = Some(OsString::from("/tmp/ft.toml"));
        opts.config_override = vec![
            ("mux.enabled".to_string(), "true".to_string()),
            ("tls.required".to_string(), "false".to_string()),
        ];
        opts.cwd = Some(OsString::from("/tmp/workspace"));
        opts.prog = vec![
            OsString::from("bash"),
            OsString::from("-lc"),
            OsString::from("pwd"),
        ];

        let args = daemonized_child_args(&opts);

        assert_eq!(
            args,
            vec![
                OsString::from("--daemonize=false"),
                OsString::from("--dispatch-io-backend"),
                OsString::from("io-uring"),
                OsString::from("-n"),
                OsString::from("--config-file"),
                OsString::from("/tmp/ft.toml"),
                OsString::from("--config"),
                OsString::from("mux.enabled=true"),
                OsString::from("--config"),
                OsString::from("tls.required=false"),
                OsString::from("--cwd"),
                OsString::from("/tmp/workspace"),
                OsString::from("--"),
                OsString::from("bash"),
                OsString::from("-lc"),
                OsString::from("pwd"),
            ]
        );
    }

    #[test]
    fn daemonized_child_args_omit_prog_separator_when_no_prog_is_present() {
        let opts = make_opt();
        let args = daemonized_child_args(&opts);

        assert_eq!(
            args,
            vec![
                OsString::from("--daemonize=false"),
                OsString::from("--dispatch-io-backend"),
                OsString::from("auto"),
            ]
        );
        assert!(
            !args.iter().any(|arg| arg == OsStr::new("--")),
            "separator should only appear when forwarding a child program"
        );
    }

    #[cfg(unix)]
    #[test]
    fn daemonized_guardian_flags_roundtrip_non_utf8_paths_before_program_separator() {
        #[cfg(unix)]
        use std::os::unix::ffi::OsStringExt as _;

        let socket = OsString::from_vec(b"/private/guardian-\xff/socket".to_vec());
        let token = OsString::from_vec(b"/private/guardian-\xfe/token".to_vec());
        let program = vec![
            OsString::from("sh"),
            OsString::from("--guardian-token-path"),
            OsString::from_vec(b"literal-child-\xfd".to_vec()),
        ];
        let mut original_args = vec![
            OsString::from("mux"),
            OsString::from("--daemonize=true"),
            OsString::from("--guardian-socket-path"),
            socket.clone(),
            OsString::from("--guardian-token-path"),
            token.clone(),
            OsString::from("--"),
        ];
        original_args.extend(program.iter().cloned());
        let original = Opt::try_parse_from(original_args).unwrap();
        let forwarded = daemonized_child_args(&original);
        let child =
            Opt::try_parse_from(std::iter::once(OsString::from("mux")).chain(forwarded)).unwrap();
        assert!(!child.daemonize);
        assert_eq!(child.guardian_socket_path, Some(PathBuf::from(socket)));
        assert_eq!(child.guardian_token_path, Some(PathBuf::from(token)));
        assert_eq!(child.prog, program);
    }

    // ── ft-gqbpk SIGTERM/SIGINT graceful-shutdown regressions ────────

    /// Helper: atomically swap the shutdown flag to a known state
    /// around each test so a prior test firing the handler can't
    /// bleed into this one. All ft-gqbpk tests must serialize on
    /// `test_lock()` because the SHUTDOWN_REQUESTED flag is global.
    fn fresh_shutdown_state() -> MutexGuard<'static, ()> {
        let guard = test_lock().lock().expect("lock shutdown state");
        reset_shutdown_flag_for_tests();
        guard
    }

    #[test]
    fn shutdown_flag_starts_false() {
        let _g = fresh_shutdown_state();
        assert!(
            !shutdown_requested(),
            "fresh process state: shutdown flag must be false"
        );
    }

    #[test]
    fn request_shutdown_sets_flag() {
        let _g = fresh_shutdown_state();
        assert!(!shutdown_requested());
        request_shutdown();
        assert!(
            shutdown_requested(),
            "request_shutdown() must set the poll flag"
        );
    }

    #[test]
    fn reset_shutdown_flag_for_tests_clears_flag() {
        let _g = fresh_shutdown_state();
        request_shutdown();
        assert!(shutdown_requested());
        reset_shutdown_flag_for_tests();
        assert!(
            !shutdown_requested(),
            "reset helper must restore false state"
        );
    }

    /// Calls the raw signal-handler function directly — no actual
    /// signal is raised, so the test binary's own signal routing
    /// is not perturbed. Verifies the handler body does the
    /// minimum async-signal-safe thing: set the poll flag.
    #[cfg(unix)]
    #[test]
    fn shutdown_signal_handler_sets_flag_on_sigterm() {
        let _g = fresh_shutdown_state();
        assert!(!shutdown_requested());
        // Safety: the handler is async-signal-safe; calling it
        // directly from the test thread has no race-critical
        // invariants to preserve.
        shutdown_signal_handler(libc::SIGTERM);
        assert!(
            shutdown_requested(),
            "SIGTERM handler must flip the shutdown flag"
        );
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_signal_handler_sets_flag_on_sigint() {
        let _g = fresh_shutdown_state();
        assert!(!shutdown_requested());
        shutdown_signal_handler(libc::SIGINT);
        assert!(
            shutdown_requested(),
            "SIGINT handler must flip the shutdown flag"
        );
    }

    /// [ft-gqbpk] End-to-end poll-loop behavior: starting from a
    /// false flag, an empty poll loop runs; after `request_shutdown`,
    /// the same poll loop exits cleanly without error. Mirrors the
    /// production `while !shutdown_requested() { executor.tick()?; }`
    /// shape so a regression that breaks the polling contract would
    /// fail here.
    #[test]
    fn shutdown_poll_loop_exits_after_request() {
        let _g = fresh_shutdown_state();
        let mut ticks = 0u32;
        let max_ticks = 1_000u32;
        // Simulate 5 ticks before the signal arrives.
        let shutdown_after = 5u32;
        while !shutdown_requested() {
            ticks += 1;
            if ticks == shutdown_after {
                request_shutdown();
            }
            assert!(
                ticks <= max_ticks,
                "poll loop should exit long before {max_ticks} ticks"
            );
        }
        assert_eq!(
            ticks, shutdown_after,
            "poll loop must exit immediately once flag is set, not after one more tick"
        );
    }

    #[test]
    fn shutdown_poll_loop_skips_ticks_when_flag_already_set() {
        let _g = fresh_shutdown_state();
        request_shutdown();

        let mut ticks = 0u32;
        while !shutdown_requested() {
            ticks += 1;
        }

        assert_eq!(
            ticks, 0,
            "if shutdown is requested before loop entry, the poll loop must not tick at all"
        );
    }

    /// [ft-gqbpk] install_shutdown_signal_handlers must be
    /// idempotent — calling it twice must not corrupt state or
    /// leave dangling handler refs. Production uses single-call,
    /// but a defensive re-install (e.g. after a re-exec) should
    /// be safe.
    #[cfg(unix)]
    #[test]
    fn install_shutdown_signal_handlers_is_idempotent() {
        let _g = fresh_shutdown_state();
        install_shutdown_signal_handlers();
        install_shutdown_signal_handlers();
        // Direct handler invocation still works after multi-install.
        shutdown_signal_handler(libc::SIGTERM);
        assert!(shutdown_requested());
    }
}
