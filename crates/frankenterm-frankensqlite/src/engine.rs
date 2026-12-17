//! Thread-safe (`Send + Sync`) pure-Rust FrankenSQLite engine backed by a
//! dedicated single-owner worker thread running `fsqlite::blocking::Connection`.
//!
//! Why a dedicated worker thread: `fsqlite::blocking::Connection` is `!Send`
//! (it drives its engine futures inline on the owning thread with `stacker`
//! stack growth). Owning the connection on one worker thread gives callers a
//! zero-`unsafe`, `Send + Sync` facade with exclusive transaction authority,
//! reentrancy rejection (`TransactionBusy`), panic-safe rollback, lossless
//! `FsqlCell` / BLOB / NULL fidelity, and fail-closed open/storage-full guards.

use crate::types::{
    FsqlCell, FsqlError, FsqlOpenConfig, FsqlRecoveryState, FsqlTransactionState,
    SQLITE_USER_VERSION_MAX, SQLITE3_HEADER_MAGIC,
};
use fsqlite::blocking::types::{Value, ValueRef};
use fsqlite::blocking::{Connection, Error as BlockingError, ErrorCode, OpenFlags};
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Stable backend name reported in telemetry, status, and doctor surfaces.
pub const BACKEND_NAME: &str = "frankensqlite";

/// Inspect an on-disk SQLite file header before opening so corrupt/non-SQLite
/// files produce a precise `MalformedData` / `CorruptDatabaseHeader` error.
pub fn validate_sqlite_file_header(path: &Path) -> Result<(), FsqlError> {
    if !path.exists() {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(path).map_err(|err| {
        FsqlError::Unavailable(format!(
            "cannot inspect database path '{}': {err}",
            path.display()
        ))
    })?;
    if !meta.is_file() {
        return Err(FsqlError::Unavailable(format!(
            "database path '{}' is not a regular file",
            path.display()
        )));
    }
    if meta.len() == 0 {
        return Ok(());
    }
    if meta.len() < 16 {
        return Err(FsqlError::MalformedData {
            ordinal: None,
            detail: format!(
                "database file '{}' is truncated ({} bytes < 16-byte SQLite header)",
                path.display(),
                meta.len()
            ),
        });
    }
    let mut header = [0_u8; 16];
    let mut file = File::open(path).map_err(|err| {
        FsqlError::Unavailable(format!(
            "cannot open database file '{}' for header check: {err}",
            path.display()
        ))
    })?;
    file.read_exact(&mut header)
        .map_err(|err| FsqlError::MalformedData {
            ordinal: None,
            detail: format!(
                "failed to read SQLite header from '{}': {err}",
                path.display()
            ),
        })?;
    if &header != SQLITE3_HEADER_MAGIC {
        return Err(FsqlError::MalformedData {
            ordinal: None,
            detail: format!(
                "file '{}' does not begin with SQLite format 3 header",
                path.display()
            ),
        });
    }
    Ok(())
}

/// Compute total on-disk bytes occupied by a SQLite database plus its WAL/SHM sidecars.
#[must_use]
pub fn db_family_disk_bytes(path: &Path) -> u64 {
    let base = std::fs::metadata(path).map_or(0, |m| m.len());
    let wal_path = PathBuf::from(format!("{}-wal", path.display()));
    let shm_path = PathBuf::from(format!("{}-shm", path.display()));
    let wal = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    let shm = std::fs::metadata(&shm_path).map_or(0, |m| m.len());
    base.saturating_add(wal).saturating_add(shm)
}

enum WorkerCommand {
    Execute {
        sql: String,
        params: Vec<FsqlCell>,
        reply: mpsc::Sender<Result<usize, FsqlError>>,
    },
    ExecuteBatch {
        sql: String,
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
    ExecuteMany {
        sql: String,
        param_rows: Vec<Vec<FsqlCell>>,
        reply: mpsc::Sender<Result<usize, FsqlError>>,
    },
    QueryScalar {
        sql: String,
        reply: mpsc::Sender<Result<Option<String>, FsqlError>>,
    },
    QueryRowCells {
        sql: String,
        params: Vec<FsqlCell>,
        reply: mpsc::Sender<Result<Option<Vec<FsqlCell>>, FsqlError>>,
    },
    QueryMapCells {
        sql: String,
        params: Vec<FsqlCell>,
        reply: mpsc::Sender<Result<Vec<Vec<FsqlCell>>, FsqlError>>,
    },
    QueryVisitCells {
        sql: String,
        params: Vec<FsqlCell>,
        row_tx: mpsc::SyncSender<Result<Vec<FsqlCell>, FsqlError>>,
        done_tx: mpsc::Sender<Result<usize, FsqlError>>,
    },
    SetBusyTimeout {
        timeout: Duration,
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
    TransactionState {
        reply: mpsc::Sender<Result<FsqlTransactionState, FsqlError>>,
    },
    UserVersion {
        reply: mpsc::Sender<Result<u32, FsqlError>>,
    },
    SetUserVersion {
        version: u32,
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
    BeginTransaction {
        tx_rx: mpsc::Receiver<TxCommand>,
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
    Shutdown,
}

enum TxCommand {
    Execute {
        sql: String,
        params: Vec<FsqlCell>,
        reply: mpsc::Sender<Result<usize, FsqlError>>,
    },
    ExecuteBatch {
        sql: String,
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
    QueryScalar {
        sql: String,
        reply: mpsc::Sender<Result<Option<String>, FsqlError>>,
    },
    QueryRowCells {
        sql: String,
        params: Vec<FsqlCell>,
        reply: mpsc::Sender<Result<Option<Vec<FsqlCell>>, FsqlError>>,
    },
    QueryMapCells {
        sql: String,
        params: Vec<FsqlCell>,
        reply: mpsc::Sender<Result<Vec<Vec<FsqlCell>>, FsqlError>>,
    },
    UserVersion {
        reply: mpsc::Sender<Result<u32, FsqlError>>,
    },
    SetUserVersion {
        version: u32,
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
    Commit {
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
    Rollback {
        reply: mpsc::Sender<Result<(), FsqlError>>,
    },
}

/// Exclusive transaction handle scoped to a single `with_transaction` call.
pub struct FrankenSqliteTx {
    tx: mpsc::Sender<TxCommand>,
    finished: bool,
    boundary_lost: bool,
}

impl FrankenSqliteTx {
    fn ensure_active(&self) -> Result<(), FsqlError> {
        if self.boundary_lost {
            return Err(FsqlError::TransactionBoundaryLost);
        }
        Ok(())
    }

    pub fn execute(&mut self, sql: &str) -> Result<usize, FsqlError> {
        self.execute_params(sql, &[])
    }

    pub fn execute_params(&mut self, sql: &str, params: &[FsqlCell]) -> Result<usize, FsqlError> {
        self.ensure_active()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::Execute {
                sql: sql.to_owned(),
                params: params.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| FsqlError::TxPoisoned)?;
        let res = reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?;
        if matches!(res, Err(FsqlError::TransactionBoundaryLost)) {
            self.boundary_lost = true;
        }
        res
    }

    pub fn execute_batch(&mut self, sql: &str) -> Result<(), FsqlError> {
        self.ensure_active()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::ExecuteBatch {
                sql: sql.to_owned(),
                reply: reply_tx,
            })
            .map_err(|_| FsqlError::TxPoisoned)?;
        let res = reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?;
        if matches!(res, Err(FsqlError::TransactionBoundaryLost)) {
            self.boundary_lost = true;
        }
        res
    }

    pub fn query_scalar(&mut self, sql: &str) -> Result<Option<String>, FsqlError> {
        self.ensure_active()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::QueryScalar {
                sql: sql.to_owned(),
                reply: reply_tx,
            })
            .map_err(|_| FsqlError::TxPoisoned)?;
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }

    pub fn query_row_cells(
        &mut self,
        sql: &str,
        params: &[FsqlCell],
    ) -> Result<Option<Vec<FsqlCell>>, FsqlError> {
        self.ensure_active()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::QueryRowCells {
                sql: sql.to_owned(),
                params: params.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| FsqlError::TxPoisoned)?;
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }

    pub fn query_map_cells(
        &mut self,
        sql: &str,
        params: &[FsqlCell],
    ) -> Result<Vec<Vec<FsqlCell>>, FsqlError> {
        self.ensure_active()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::QueryMapCells {
                sql: sql.to_owned(),
                params: params.to_vec(),
                reply: reply_tx,
            })
            .map_err(|_| FsqlError::TxPoisoned)?;
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }

    pub fn user_version(&mut self) -> Result<u32, FsqlError> {
        self.ensure_active()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::UserVersion { reply: reply_tx })
            .map_err(|_| FsqlError::TxPoisoned)?;
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }

    pub fn set_user_version(&mut self, version: u32) -> Result<(), FsqlError> {
        self.ensure_active()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::SetUserVersion {
                version,
                reply: reply_tx,
            })
            .map_err(|_| FsqlError::TxPoisoned)?;
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }

    fn commit(mut self) -> Result<(), FsqlError> {
        self.finished = true;
        if self.boundary_lost {
            return Err(FsqlError::TransactionBoundaryLost);
        }
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(TxCommand::Commit { reply: reply_tx })
            .map_err(|_| FsqlError::TxPoisoned)?;
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }

    fn rollback(mut self) -> Result<(), FsqlError> {
        self.finished = true;
        let (reply_tx, reply_rx) = mpsc::channel();
        let _ = self.tx.send(TxCommand::Rollback { reply: reply_tx });
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }
}

impl Drop for FrankenSqliteTx {
    fn drop(&mut self) {
        if !self.finished {
            let (reply_tx, reply_rx) = mpsc::channel();
            if self
                .tx
                .send(TxCommand::Rollback { reply: reply_tx })
                .is_ok()
            {
                let _ = reply_rx.recv();
            }
        }
    }
}

struct EngineInner {
    path: String,
    config: FsqlOpenConfig,
    cmd_tx: Mutex<mpsc::Sender<WorkerCommand>>,
    in_tx: AtomicBool,
    poisoned: AtomicBool,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for EngineInner {
    fn drop(&mut self) {
        if let Ok(tx) = self.cmd_tx.lock() {
            let _ = tx.send(WorkerCommand::Shutdown);
        }
        if let Ok(mut guard) = self.worker.lock()
            && let Some(handle) = guard.take()
        {
            let _ = handle.join();
        }
    }
}

/// Live, pure-Rust FrankenSQLite database engine (`Send + Sync`).
///
/// Refuses unavailable, non-regular, unwritable, or header-corrupt paths fail-closed
/// without ever silently falling back to an in-memory database.
#[derive(Clone)]
pub struct FrankenSqliteEngine {
    inner: Arc<EngineInner>,
}

impl std::fmt::Debug for FrankenSqliteEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrankenSqliteEngine")
            .field("backend", &BACKEND_NAME)
            .field("path", &self.inner.path)
            .field("read_only", &self.inner.config.read_only)
            .field("wal_mode", &self.inner.config.wal_mode)
            .field("max_db_bytes", &self.inner.config.max_db_bytes)
            .finish()
    }
}

impl FrankenSqliteEngine {
    /// Open or create a live on-disk FrankenSQLite database (or `:memory:` when
    /// explicitly requested by tests).
    pub fn open(path: &str, config: &FsqlOpenConfig) -> Result<Self, FsqlError> {
        let is_memory = path == ":memory:";
        let path_buf = PathBuf::from(path);

        if is_memory && config.read_only {
            return Err(FsqlError::Unavailable(
                "cannot open ':memory:' database in read-only mode".to_owned(),
            ));
        }
        if !is_memory {
            if config.read_only {
                if !path_buf.exists() {
                    return Err(FsqlError::Unavailable(format!(
                        "read-only frankensqlite database does not exist: '{}'",
                        path_buf.display()
                    )));
                }
            } else if let Some(parent) = path_buf.parent()
                && !parent.as_os_str().is_empty()
                && !parent.exists()
            {
                return Err(FsqlError::Unavailable(format!(
                    "parent directory does not exist for frankensqlite database '{}'",
                    path_buf.display()
                )));
            }
            validate_sqlite_file_header(&path_buf)?;
        }

        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCommand>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), FsqlError>>();
        let owned_path = path.to_owned();
        let owned_config = config.clone();

        let worker = thread::Builder::new()
            .name("ft-fsqlite-worker".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || {
                let opened = open_blocking_connection(&owned_path, &owned_config);
                match opened {
                    Ok(conn) => {
                        let _ = init_tx.send(Ok(()));
                        run_worker_loop(&conn, &owned_path, &owned_config, cmd_rx);
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                    }
                }
            })
            .map_err(|err| FsqlError::Connect(format!("spawn frankensqlite worker: {err}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                inner: Arc::new(EngineInner {
                    path: path.to_owned(),
                    config: config.clone(),
                    cmd_tx: Mutex::new(cmd_tx),
                    in_tx: AtomicBool::new(false),
                    poisoned: AtomicBool::new(false),
                    worker: Mutex::new(Some(worker)),
                }),
            }),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(FsqlError::Connect(
                    "frankensqlite worker exited before completing open".to_owned(),
                ))
            }
        }
    }

    /// Stable backend identifier (`"frankensqlite"`).
    #[must_use]
    pub const fn backend_name(&self) -> &'static str {
        BACKEND_NAME
    }

    /// Path this engine was opened against.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.inner.path
    }

    /// Open configuration used by this engine.
    #[must_use]
    pub fn config(&self) -> &FsqlOpenConfig {
        &self.inner.config
    }

    fn check_outer_admission(&self) -> Result<(), FsqlError> {
        if self.inner.poisoned.load(Ordering::Acquire) {
            return Err(FsqlError::TxPoisoned);
        }
        if self.inner.in_tx.load(Ordering::Acquire) {
            return Err(FsqlError::TransactionBusy);
        }
        Ok(())
    }

    fn send_command<T>(
        &self,
        build: impl FnOnce(mpsc::Sender<Result<T, FsqlError>>) -> WorkerCommand,
    ) -> Result<T, FsqlError> {
        self.check_outer_admission()?;
        let (reply_tx, reply_rx) = mpsc::channel();
        let tx = self
            .inner
            .cmd_tx
            .lock()
            .map_err(|_| FsqlError::TxPoisoned)?;
        tx.send(build(reply_tx))
            .map_err(|_| FsqlError::TxPoisoned)?;
        drop(tx);
        reply_rx.recv().map_err(|_| FsqlError::TxPoisoned)?
    }

    pub fn execute(&self, sql: &str) -> Result<usize, FsqlError> {
        self.execute_params(sql, &[])
    }

    pub fn execute_params(&self, sql: &str, params: &[FsqlCell]) -> Result<usize, FsqlError> {
        let sql = sql.to_owned();
        let params = params.to_vec();
        self.send_command(|reply| WorkerCommand::Execute { sql, params, reply })
    }

    pub fn execute_batch(&self, sql: &str) -> Result<(), FsqlError> {
        let sql = sql.to_owned();
        self.send_command(|reply| WorkerCommand::ExecuteBatch { sql, reply })
    }

    pub fn execute_many(
        &self,
        sql: &str,
        param_rows: &[Vec<FsqlCell>],
    ) -> Result<usize, FsqlError> {
        let sql = sql.to_owned();
        let param_rows = param_rows.to_vec();
        self.send_command(|reply| WorkerCommand::ExecuteMany {
            sql,
            param_rows,
            reply,
        })
    }

    pub fn query_scalar(&self, sql: &str) -> Result<Option<String>, FsqlError> {
        let sql = sql.to_owned();
        self.send_command(|reply| WorkerCommand::QueryScalar { sql, reply })
    }

    pub fn query_row_cells(
        &self,
        sql: &str,
        params: &[FsqlCell],
    ) -> Result<Option<Vec<FsqlCell>>, FsqlError> {
        let sql = sql.to_owned();
        let params = params.to_vec();
        self.send_command(|reply| WorkerCommand::QueryRowCells { sql, params, reply })
    }

    pub fn query_map_cells(
        &self,
        sql: &str,
        params: &[FsqlCell],
    ) -> Result<Vec<Vec<FsqlCell>>, FsqlError> {
        let sql = sql.to_owned();
        let params = params.to_vec();
        self.send_command(|reply| WorkerCommand::QueryMapCells { sql, params, reply })
    }

    pub fn set_busy_timeout(&self, timeout: Duration) -> Result<(), FsqlError> {
        self.send_command(|reply| WorkerCommand::SetBusyTimeout { timeout, reply })
    }

    pub fn transaction_state(&self) -> Result<FsqlTransactionState, FsqlError> {
        self.send_command(|reply| WorkerCommand::TransactionState { reply })
    }

    pub fn user_version(&self) -> Result<u32, FsqlError> {
        self.send_command(|reply| WorkerCommand::UserVersion { reply })
    }

    pub fn set_user_version(&self, version: u32) -> Result<(), FsqlError> {
        if version > SQLITE_USER_VERSION_MAX {
            return Err(FsqlError::Schema(format!(
                "user_version {version} exceeds SQLite signed 32-bit maximum {SQLITE_USER_VERSION_MAX}"
            )));
        }
        self.send_command(|reply| WorkerCommand::SetUserVersion { version, reply })
    }

    /// Execute `f` inside an exclusive `BEGIN IMMEDIATE` transaction.
    ///
    /// Rejects reentrant outer calls with [`FsqlError::TransactionBusy`].
    /// Commits on `Ok`, rolls back on `Err` or unwind, and poisons the handle
    /// only if the connection cannot be verified back in autocommit mode.
    pub fn with_transaction<T, F>(&self, f: F) -> Result<T, FsqlError>
    where
        F: FnOnce(&mut FrankenSqliteTx) -> Result<T, FsqlError>,
    {
        if self.inner.poisoned.load(Ordering::Acquire) {
            return Err(FsqlError::TxPoisoned);
        }
        if self
            .inner
            .in_tx
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(FsqlError::TransactionBusy);
        }

        struct ResetFlag<'a>(&'a AtomicBool);
        impl Drop for ResetFlag<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ResetFlag(&self.inner.in_tx);

        let (tx_cmd_tx, tx_cmd_rx) = mpsc::channel::<TxCommand>();
        let (begin_tx, begin_rx) = mpsc::channel();
        {
            let outer_tx = self
                .inner
                .cmd_tx
                .lock()
                .map_err(|_| FsqlError::TxPoisoned)?;
            outer_tx
                .send(WorkerCommand::BeginTransaction {
                    tx_rx: tx_cmd_rx,
                    reply: begin_tx,
                })
                .map_err(|_| FsqlError::TxPoisoned)?;
        }
        begin_rx.recv().map_err(|_| FsqlError::TxPoisoned)??;

        let mut tx_handle = FrankenSqliteTx {
            tx: tx_cmd_tx,
            finished: false,
            boundary_lost: false,
        };

        let callback_result = f(&mut tx_handle);
        match callback_result {
            Ok(val) => {
                if let Err(err) = tx_handle.commit() {
                    if matches!(
                        err,
                        FsqlError::TxPoisoned | FsqlError::TransactionBoundaryLost
                    ) {
                        self.inner.poisoned.store(true, Ordering::Release);
                    }
                    return Err(err);
                }
                Ok(val)
            }
            Err(err) => {
                if let Err(rb_err) = tx_handle.rollback()
                    && matches!(rb_err, FsqlError::TxPoisoned)
                {
                    self.inner.poisoned.store(true, Ordering::Release);
                }
                Err(err)
            }
        }
    }

    /// Stream rows of a read-only query one row at a time with O(1) memory,
    /// holding exclusive connection admission so nested calls fail with
    /// [`FsqlError::TransactionBusy`].
    pub fn query_visit_cells<F>(
        &self,
        sql: &str,
        params: &[FsqlCell],
        mut visitor: F,
    ) -> Result<usize, FsqlError>
    where
        F: FnMut(&[FsqlCell]) -> Result<(), FsqlError>,
    {
        if sql_looks_mutating(sql) || sql_is_transaction_control(sql) || sql_looks_like_pragma(sql)
        {
            return Err(FsqlError::Query(
                "query_visit_cells only permits read-only SELECT queries".to_owned(),
            ));
        }
        if self.inner.poisoned.load(Ordering::Acquire) {
            return Err(FsqlError::TxPoisoned);
        }
        if self
            .inner
            .in_tx
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(FsqlError::TransactionBusy);
        }
        struct ResetFlag<'a>(&'a AtomicBool);
        impl Drop for ResetFlag<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _guard = ResetFlag(&self.inner.in_tx);

        let (row_tx, row_rx) = mpsc::sync_channel::<Result<Vec<FsqlCell>, FsqlError>>(1);
        let (done_tx, done_rx) = mpsc::channel::<Result<usize, FsqlError>>();
        {
            let outer_tx = self
                .inner
                .cmd_tx
                .lock()
                .map_err(|_| FsqlError::TxPoisoned)?;
            outer_tx
                .send(WorkerCommand::QueryVisitCells {
                    sql: sql.to_owned(),
                    params: params.to_vec(),
                    row_tx,
                    done_tx,
                })
                .map_err(|_| FsqlError::TxPoisoned)?;
        }

        let mut visited = 0_usize;
        while let Ok(item) = row_rx.recv() {
            let cells = item?;
            if let Err(err) = visitor(&cells) {
                drop(row_rx);
                let _ = done_rx.recv();
                return Err(err);
            }
            visited = visited.saturating_add(1);
        }
        let worker_count = done_rx.recv().map_err(|_| FsqlError::TxPoisoned)??;
        debug_assert_eq!(visited, worker_count);
        Ok(worker_count)
    }

    /// Inspect a database path and report a precise [`FsqlRecoveryState`]
    /// without mutating the database.
    #[must_use]
    pub fn inspect_path_recovery_state(path: &Path, config: &FsqlOpenConfig) -> FsqlRecoveryState {
        if let Err(err) = validate_sqlite_file_header(path) {
            return match err {
                FsqlError::MalformedData { detail, .. } => {
                    FsqlRecoveryState::CorruptDatabaseHeader {
                        db_path: path.display().to_string(),
                        detail,
                    }
                }
                other => FsqlRecoveryState::BackendUnavailable {
                    db_path: path.display().to_string(),
                    reason: other.to_string(),
                },
            };
        }
        let mut ro_cfg = config.clone();
        ro_cfg.read_only = true;
        let engine = match Self::open(&path.to_string_lossy(), &ro_cfg) {
            Ok(e) => e,
            Err(err) => {
                return FsqlRecoveryState::BackendUnavailable {
                    db_path: path.display().to_string(),
                    reason: err.to_string(),
                };
            }
        };
        let file_bytes = db_family_disk_bytes(path);
        let user_version = engine.user_version().unwrap_or(0);

        // Check for an interrupted migration journal row when recorder tables exist.
        if let Ok(Some(row)) = engine.query_row_cells(
            "SELECT migration_id, stage, source_path, migrated_count, last_ordinal, reconciled
             FROM recorder_migration_journal
             WHERE reconciled = 0
             ORDER BY updated_at_ms DESC LIMIT 1",
            &[],
        ) && row.len() >= 6
        {
            let source_path = row[2].as_str().unwrap_or("").to_owned();
            let source_preserved = !source_path.is_empty() && Path::new(&source_path).exists();
            return FsqlRecoveryState::InterruptedMigration {
                migration_id: row[0].as_str().unwrap_or("unknown").to_owned(),
                stage: row[1].as_str().unwrap_or("unknown").to_owned(),
                source_path,
                source_preserved,
                migrated_count: u64::try_from(row[3].as_i64().unwrap_or(0)).unwrap_or(0),
                last_ordinal: row[4].as_i64().and_then(|v| u64::try_from(v).ok()),
            };
        }

        let event_count = engine
            .query_row_cells("SELECT COUNT(*) FROM recorder_events", &[])
            .ok()
            .flatten()
            .and_then(|r| r.first().and_then(FsqlCell::as_i64))
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0);
        let checkpoint_count = engine
            .query_row_cells("SELECT COUNT(*) FROM recorder_checkpoints", &[])
            .ok()
            .flatten()
            .and_then(|r| r.first().and_then(FsqlCell::as_i64))
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0);

        if let Some(limit) = config.max_db_bytes
            && file_bytes > limit
        {
            return FsqlRecoveryState::StorageFull {
                db_path: path.display().to_string(),
                limit_bytes: Some(limit),
                current_bytes: file_bytes,
                detail: format!("database family size {file_bytes} exceeds cap {limit}"),
            };
        }

        FsqlRecoveryState::Clean {
            backend: BACKEND_NAME.to_owned(),
            db_path: path.display().to_string(),
            file_bytes,
            user_version,
            event_count,
            checkpoint_count,
        }
    }
}

fn open_blocking_connection(path: &str, config: &FsqlOpenConfig) -> Result<Connection, FsqlError> {
    let conn = if path == ":memory:" {
        Connection::open_in_memory().map_err(|err| map_blocking_err(err, path, config))?
    } else if config.read_only {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| map_blocking_err(err, path, config))?
    } else {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )
        .map_err(|err| map_blocking_err(err, path, config))?
    };

    if config.busy_timeout_ms > 0 {
        let _ = conn.busy_timeout(Duration::from_millis(config.busy_timeout_ms));
    }

    if !config.read_only {
        if let Some(page_size) = config.page_size_hint {
            let _ = conn.execute_batch(&format!("PRAGMA page_size = {page_size};"));
        }
        if config.wal_mode && path != ":memory:" {
            conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")
                .map_err(|err| map_blocking_err(err, path, config))?;
        }
        conn.execute_batch("PRAGMA foreign_keys = ON;")
            .map_err(|err| map_blocking_err(err, path, config))?;
    }

    // Probe sqlite_master immediately so corrupt database pages fail closed at open().
    let _ = conn
        .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(|err| map_blocking_err(err, path, config))?;

    Ok(conn)
}

fn enforce_write_quota(
    path: &str,
    config: &FsqlOpenConfig,
    sql: &str,
    extra_bytes: usize,
) -> Result<(), FsqlError> {
    if config.read_only && sql_looks_mutating(sql) {
        return Err(FsqlError::Unavailable(format!(
            "cannot mutate read-only frankensqlite store '{path}'"
        )));
    }
    if let Some(limit) = config.max_db_bytes
        && path != ":memory:"
        && sql_looks_mutating(sql)
    {
        let current = db_family_disk_bytes(Path::new(path));
        let projected = current.saturating_add(extra_bytes as u64);
        if projected > limit {
            return Err(FsqlError::StorageFull {
                limit_bytes: Some(limit),
                current_bytes: current,
                detail: format!(
                    "write of {extra_bytes} bytes would exceed configured storage limit ({projected} > {limit})"
                ),
            });
        }
    }
    Ok(())
}

fn sql_looks_mutating(sql: &str) -> bool {
    let trimmed = sql.trim_start();
    let upper: String = trimmed
        .chars()
        .take(16)
        .collect::<String>()
        .to_ascii_uppercase();
    upper.starts_with("INSERT")
        || upper.starts_with("UPDATE")
        || upper.starts_with("DELETE")
        || upper.starts_with("REPLACE")
        || upper.starts_with("CREATE")
        || upper.starts_with("ALTER")
        || upper.starts_with("DROP")
        || upper.starts_with("VACUUM")
}

fn sql_looks_like_pragma(sql: &str) -> bool {
    let trimmed = sql.trim_start();
    let upper: String = trimmed
        .chars()
        .take(8)
        .collect::<String>()
        .to_ascii_uppercase();
    upper.starts_with("PRAGMA")
}

fn sql_has_returning(sql: &str) -> bool {
    sql.to_ascii_uppercase().contains("RETURNING")
}

fn sql_is_transaction_control(sql: &str) -> bool {
    for stmt in sql.split(';') {
        let trimmed = stmt.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let first_word: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_alphabetic())
            .collect::<String>()
            .to_ascii_uppercase();
        if matches!(
            first_word.as_str(),
            "BEGIN" | "COMMIT" | "END" | "ROLLBACK" | "SAVEPOINT" | "RELEASE"
        ) {
            return true;
        }
    }
    false
}

fn params_byte_estimate(params: &[FsqlCell]) -> usize {
    params
        .iter()
        .map(|p| match p {
            FsqlCell::Null => 1,
            FsqlCell::Integer(_) | FsqlCell::Real(_) => 8,
            FsqlCell::Text(s) => s.len(),
            FsqlCell::Blob(b) => b.len(),
        })
        .sum()
}

fn run_worker_loop(
    conn: &Connection,
    path: &str,
    config: &FsqlOpenConfig,
    rx: mpsc::Receiver<WorkerCommand>,
) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            WorkerCommand::Execute { sql, params, reply } => {
                let res = enforce_write_quota(path, config, &sql, params_byte_estimate(&params))
                    .and_then(|()| exec_params(conn, &sql, &params, path, config));
                let _ = reply.send(res);
            }
            WorkerCommand::ExecuteBatch { sql, reply } => {
                let res = enforce_write_quota(path, config, &sql, sql.len()).and_then(|()| {
                    conn.execute_batch(&sql)
                        .map_err(|e| map_blocking_err(e, path, config))
                });
                let _ = reply.send(res);
            }
            WorkerCommand::ExecuteMany {
                sql,
                param_rows,
                reply,
            } => {
                let total_bytes: usize = param_rows.iter().map(|r| params_byte_estimate(r)).sum();
                let res = enforce_write_quota(path, config, &sql, total_bytes).and_then(|()| {
                    let mut count = 0_usize;
                    for row in &param_rows {
                        exec_params(conn, &sql, row, path, config)?;
                        count = count.saturating_add(1);
                    }
                    Ok(count)
                });
                let _ = reply.send(res);
            }
            WorkerCommand::QueryScalar { sql, reply } => {
                let _ = reply.send(query_scalar_conn(conn, &sql, path, config));
            }
            WorkerCommand::QueryRowCells { sql, params, reply } => {
                let res = enforce_write_quota(path, config, &sql, params_byte_estimate(&params))
                    .and_then(|()| query_row_cells_conn(conn, &sql, &params, path, config));
                let _ = reply.send(res);
            }
            WorkerCommand::QueryMapCells { sql, params, reply } => {
                let res = enforce_write_quota(path, config, &sql, params_byte_estimate(&params))
                    .and_then(|()| query_map_cells_conn(conn, &sql, &params, path, config));
                let _ = reply.send(res);
            }
            WorkerCommand::QueryVisitCells {
                sql,
                params,
                row_tx,
                done_tx,
            } => {
                let res = query_visit_cells_conn(conn, &sql, &params, &row_tx, path, config);
                drop(row_tx);
                let _ = done_tx.send(res);
            }
            WorkerCommand::SetBusyTimeout { timeout, reply } => {
                let res = conn
                    .busy_timeout(timeout)
                    .map_err(|e| map_blocking_err(e, path, config));
                let _ = reply.send(res);
            }
            WorkerCommand::TransactionState { reply } => {
                let state = if conn.is_autocommit() {
                    FsqlTransactionState::Autocommit
                } else {
                    FsqlTransactionState::Transaction
                };
                let _ = reply.send(Ok(state));
            }
            WorkerCommand::UserVersion { reply } => {
                let _ = reply.send(read_user_version(conn, path, config));
            }
            WorkerCommand::SetUserVersion { version, reply } => {
                let res = write_user_version(conn, version, path, config);
                let _ = reply.send(res);
            }
            WorkerCommand::BeginTransaction { tx_rx, reply } => {
                if let Err(err) = conn.execute_batch("BEGIN IMMEDIATE") {
                    let _ = reply.send(Err(map_blocking_err(err, path, config)));
                    continue;
                }
                let _ = reply.send(Ok(()));
                run_tx_loop(conn, path, config, tx_rx);
            }
            WorkerCommand::Shutdown => break,
        }
    }
}

fn run_tx_loop(
    conn: &Connection,
    path: &str,
    config: &FsqlOpenConfig,
    tx_rx: mpsc::Receiver<TxCommand>,
) {
    let mut committed_or_rolled_back = false;
    while let Ok(cmd) = tx_rx.recv() {
        match cmd {
            TxCommand::Execute { sql, params, reply } => {
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else if sql_is_transaction_control(&sql) {
                    Err(FsqlError::Query(
                        "nested transaction or savepoint control is forbidden inside with_transaction"
                            .to_owned(),
                    ))
                } else {
                    enforce_write_quota(path, config, &sql, params_byte_estimate(&params))
                        .and_then(|()| exec_params(conn, &sql, &params, path, config))
                };
                let _ = reply.send(res);
            }
            TxCommand::ExecuteBatch { sql, reply } => {
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else if sql_is_transaction_control(&sql) {
                    Err(FsqlError::Query(
                        "nested transaction or savepoint control is forbidden inside with_transaction"
                            .to_owned(),
                    ))
                } else {
                    enforce_write_quota(path, config, &sql, sql.len()).and_then(|()| {
                        conn.execute_batch(&sql)
                            .map_err(|e| map_blocking_err(e, path, config))
                    })
                };
                let _ = reply.send(res);
            }
            TxCommand::QueryScalar { sql, reply } => {
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else {
                    query_scalar_conn(conn, &sql, path, config)
                };
                let _ = reply.send(res);
            }
            TxCommand::QueryRowCells { sql, params, reply } => {
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else {
                    query_row_cells_conn(conn, &sql, &params, path, config)
                };
                let _ = reply.send(res);
            }
            TxCommand::QueryMapCells { sql, params, reply } => {
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else {
                    query_map_cells_conn(conn, &sql, &params, path, config)
                };
                let _ = reply.send(res);
            }
            TxCommand::UserVersion { reply } => {
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else {
                    read_user_version(conn, path, config)
                };
                let _ = reply.send(res);
            }
            TxCommand::SetUserVersion { version, reply } => {
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else {
                    write_user_version(conn, version, path, config)
                };
                let _ = reply.send(res);
            }
            TxCommand::Commit { reply } => {
                committed_or_rolled_back = true;
                let res = if conn.is_autocommit() {
                    Err(FsqlError::TransactionBoundaryLost)
                } else {
                    conn.execute_batch("COMMIT")
                        .map_err(|e| map_blocking_err(e, path, config))
                        .and_then(|()| {
                            if conn.is_autocommit() {
                                Ok(())
                            } else {
                                Err(FsqlError::TxPoisoned)
                            }
                        })
                };
                let _ = reply.send(res);
                break;
            }
            TxCommand::Rollback { reply } => {
                committed_or_rolled_back = true;
                let res = if conn.is_autocommit() {
                    Ok(())
                } else {
                    conn.execute_batch("ROLLBACK")
                        .map_err(|e| map_blocking_err(e, path, config))
                        .and_then(|()| {
                            if conn.is_autocommit() {
                                Ok(())
                            } else {
                                Err(FsqlError::TxPoisoned)
                            }
                        })
                };
                let _ = reply.send(res);
                break;
            }
        }
    }
    if !committed_or_rolled_back && !conn.is_autocommit() {
        let _ = conn.execute_batch("ROLLBACK");
    }
}

fn to_blocking_values(params: &[FsqlCell]) -> Vec<Value> {
    params
        .iter()
        .map(|cell| match cell {
            FsqlCell::Null => Value::Null,
            FsqlCell::Integer(i) => Value::Integer(*i),
            FsqlCell::Real(f) => Value::Real(*f),
            FsqlCell::Text(s) => Value::Text(s.clone()),
            FsqlCell::Blob(b) => Value::Blob(b.clone()),
        })
        .collect()
}

fn from_value_ref(v: ValueRef<'_>) -> FsqlCell {
    match v {
        ValueRef::Null => FsqlCell::Null,
        ValueRef::Integer(i) => FsqlCell::Integer(i),
        ValueRef::Real(f) => FsqlCell::Real(f),
        ValueRef::Text(bytes) => FsqlCell::Text(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::Blob(bytes) => FsqlCell::Blob(bytes.to_vec()),
    }
}

fn exec_params(
    conn: &Connection,
    sql: &str,
    params: &[FsqlCell],
    path: &str,
    config: &FsqlOpenConfig,
) -> Result<usize, FsqlError> {
    let vals = to_blocking_values(params);
    conn.execute(sql, fsqlite::blocking::params_from_iter(vals))
        .map_err(|e| map_blocking_err(e, path, config))
}

fn query_scalar_conn(
    conn: &Connection,
    sql: &str,
    path: &str,
    config: &FsqlOpenConfig,
) -> Result<Option<String>, FsqlError> {
    let row = query_row_cells_conn(conn, sql, &[], path, config)?;
    Ok(row
        .and_then(|cells| cells.into_iter().next())
        .map(|c| c.to_canonical_string()))
}

fn query_row_cells_conn(
    conn: &Connection,
    sql: &str,
    params: &[FsqlCell],
    path: &str,
    config: &FsqlOpenConfig,
) -> Result<Option<Vec<FsqlCell>>, FsqlError> {
    let mut rows = query_map_cells_conn(conn, sql, params, path, config)?;
    if rows.is_empty() {
        Ok(None)
    } else {
        Ok(Some(rows.swap_remove(0)))
    }
}

fn query_map_cells_conn(
    conn: &Connection,
    sql: &str,
    params: &[FsqlCell],
    path: &str,
    config: &FsqlOpenConfig,
) -> Result<Vec<Vec<FsqlCell>>, FsqlError> {
    if sql_looks_mutating(sql) && !sql_has_returning(sql) {
        let _ = exec_params(conn, sql, params, path, config)?;
        return Ok(Vec::new());
    }
    let vals = to_blocking_values(params);
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| map_blocking_err(e, path, config))?;
    let col_count = stmt.column_count();
    let mut rows = stmt
        .query(fsqlite::blocking::params_from_iter(vals))
        .map_err(|e| map_blocking_err(e, path, config))?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(|e| map_blocking_err(e, path, config))? {
        let mut cells = Vec::with_capacity(col_count);
        for idx in 0..col_count {
            let vref = row
                .get_ref(idx)
                .map_err(|e| map_blocking_err(e, path, config))?;
            cells.push(from_value_ref(vref));
        }
        out.push(cells);
    }
    Ok(out)
}

fn query_visit_cells_conn(
    conn: &Connection,
    sql: &str,
    params: &[FsqlCell],
    row_tx: &mpsc::SyncSender<Result<Vec<FsqlCell>, FsqlError>>,
    path: &str,
    config: &FsqlOpenConfig,
) -> Result<usize, FsqlError> {
    let vals = to_blocking_values(params);
    let mut stmt = conn
        .prepare(sql)
        .map_err(|e| map_blocking_err(e, path, config))?;
    let col_count = stmt.column_count();
    let mut rows = stmt
        .query(fsqlite::blocking::params_from_iter(vals))
        .map_err(|e| map_blocking_err(e, path, config))?;
    let mut count = 0_usize;
    while let Some(row) = rows.next().map_err(|e| map_blocking_err(e, path, config))? {
        let mut cells = Vec::with_capacity(col_count);
        for idx in 0..col_count {
            let vref = row
                .get_ref(idx)
                .map_err(|e| map_blocking_err(e, path, config))?;
            cells.push(from_value_ref(vref));
        }
        if row_tx.send(Ok(cells)).is_err() {
            return Ok(count);
        }
        count = count.saturating_add(1);
    }
    Ok(count)
}

fn read_user_version(
    conn: &Connection,
    path: &str,
    config: &FsqlOpenConfig,
) -> Result<u32, FsqlError> {
    let v: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|e| map_blocking_err(e, path, config))?;
    u32::try_from(v).map_err(|_| FsqlError::Schema(format!("negative PRAGMA user_version: {v}")))
}

fn write_user_version(
    conn: &Connection,
    version: u32,
    path: &str,
    config: &FsqlOpenConfig,
) -> Result<(), FsqlError> {
    if version > SQLITE_USER_VERSION_MAX {
        return Err(FsqlError::Schema(format!(
            "user_version {version} exceeds SQLite signed 32-bit maximum {SQLITE_USER_VERSION_MAX}"
        )));
    }
    conn.execute_batch(&format!("PRAGMA user_version = {version};"))
        .map_err(|e| map_blocking_err(e, path, config))
}

fn map_blocking_err(err: BlockingError, path: &str, config: &FsqlOpenConfig) -> FsqlError {
    if let Some(code) = err.sqlite_error_code() {
        match code {
            ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => return FsqlError::SqliteBusy,
            ErrorCode::DiskFull => {
                let current = if path == ":memory:" {
                    0
                } else {
                    db_family_disk_bytes(Path::new(path))
                };
                return FsqlError::StorageFull {
                    limit_bytes: config.max_db_bytes,
                    current_bytes: current,
                    detail: err.to_string(),
                };
            }
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => {
                return FsqlError::MalformedData {
                    ordinal: None,
                    detail: err.to_string(),
                };
            }
            ErrorCode::CannotOpen | ErrorCode::PermissionDenied | ErrorCode::ReadOnly => {
                return FsqlError::Unavailable(err.to_string());
            }
            _ => {}
        }
    }
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    if lower.contains("busy") || lower.contains("locked") {
        FsqlError::SqliteBusy
    } else if lower.contains("database or disk is full") || lower.contains("no space left") {
        FsqlError::StorageFull {
            limit_bytes: config.max_db_bytes,
            current_bytes: if path == ":memory:" {
                0
            } else {
                db_family_disk_bytes(Path::new(path))
            },
            detail: msg,
        }
    } else if lower.contains("not a database") || lower.contains("corrupt") {
        FsqlError::MalformedData {
            ordinal: None,
            detail: msg,
        }
    } else {
        FsqlError::Query(msg)
    }
}
