//! Live `FrankenSQLiteBackend` implementation of [`StorageBackend`] backed by
//! pure-Rust [`frankenterm_frankensqlite::FrankenSqliteEngine`] (`fsqlite = "=0.5.1"`).
//!
//! Replaces the historical `NOT_WIRED_HINT` scaffold (`ft-kcdqp` /
//! `Dicklesworthstone/frankenterm#164`) with real on-disk persistence,
//! exclusive transactions, lossless [`SqlCell`] / `BLOB` / `NULL` fidelity,
//! O(1)-memory streaming `query_visit_cells`, and fail-closed open/recovery
//! checks — with zero bundled C SQLite dependency inside `frankenterm-frankensqlite`.

#![cfg(feature = "frankensqlite-backend")]

use std::path::Path;
use std::time::Duration;

use frankenterm_frankensqlite::{
    FrankenSqliteEngine, FrankenSqliteTx, FsqlCell, FsqlError, FsqlOpenConfig, FsqlRecoveryState,
    FsqlTransactionState,
};

use crate::storage_backend_trait::{
    BackendError, BackendTransactionState, OpenConfig, SQLITE_USER_VERSION_MAX, SqlCell,
    StorageBackend, StorageBackendFactory, StorageTransaction, ToSqlValue,
};

/// Stable backend identifier for telemetry, startup logs, and diagnostic surfaces.
pub const BACKEND_NAME: &str = "frankensqlite";

fn to_fsql_open_config(config: &OpenConfig) -> FsqlOpenConfig {
    FsqlOpenConfig {
        read_only: config.read_only,
        wal_mode: config.wal_mode,
        page_size_hint: config.page_size_hint,
        busy_timeout_ms: 5_000,
        max_db_bytes: None,
    }
}

fn to_fsql_cell(param: &ToSqlValue<'_>) -> FsqlCell {
    match param {
        ToSqlValue::Null => FsqlCell::Null,
        ToSqlValue::Integer(i) => FsqlCell::Integer(*i),
        ToSqlValue::Real(f) => FsqlCell::Real(*f),
        ToSqlValue::Text(s) => FsqlCell::Text((*s).to_owned()),
        ToSqlValue::OwnedText(s) => FsqlCell::Text(s.clone()),
        ToSqlValue::Blob(b) => FsqlCell::Blob((*b).to_vec()),
        ToSqlValue::OwnedBlob(b) => FsqlCell::Blob(b.clone()),
    }
}

fn to_fsql_params(params: &[ToSqlValue<'_>]) -> Vec<FsqlCell> {
    params.iter().map(to_fsql_cell).collect()
}

fn to_fsql_str_params(params: &[&str]) -> Vec<FsqlCell> {
    params
        .iter()
        .map(|s| FsqlCell::Text((*s).to_owned()))
        .collect()
}

fn from_fsql_cell(cell: FsqlCell) -> SqlCell {
    match cell {
        FsqlCell::Null => SqlCell::Null,
        FsqlCell::Integer(i) => SqlCell::Integer(i),
        FsqlCell::Real(f) => SqlCell::Real(f),
        FsqlCell::Text(s) => SqlCell::Text(s),
        FsqlCell::Blob(b) => SqlCell::Blob(b),
    }
}

fn map_fsql_error(err: FsqlError) -> BackendError {
    match err {
        FsqlError::Connect(msg) | FsqlError::Unavailable(msg) => BackendError::Connect(msg),
        FsqlError::SqliteBusy => BackendError::SqliteBusy,
        FsqlError::TxPoisoned => BackendError::TxPoisoned,
        FsqlError::TransactionBusy => BackendError::TransactionBusy,
        FsqlError::TransactionBoundaryLost => BackendError::TransactionBoundaryLost,
        FsqlError::Schema(msg) => BackendError::Schema(msg),
        FsqlError::Query(msg) => BackendError::Query(msg),
        FsqlError::StorageFull { .. }
        | FsqlError::MalformedData { .. }
        | FsqlError::IdempotencyConflict { .. }
        | FsqlError::CheckpointRegression { .. }
        | FsqlError::MigrationInterrupted { .. }
        | FsqlError::ReconciliationFailed(_)
        | FsqlError::Other(_) => BackendError::Other(err.to_string()),
    }
}

fn validate_user_version(version: u32) -> Result<(), BackendError> {
    if version > SQLITE_USER_VERSION_MAX {
        return Err(BackendError::Other(format!(
            "user_version {version} exceeds SQLite signed 32-bit maximum {SQLITE_USER_VERSION_MAX}"
        )));
    }
    Ok(())
}

/// Live implementation of [`StorageBackend`] backed by pure-Rust FrankenSQLite
/// (`fsqlite = "=0.5.1"`).
///
/// Opens real on-disk (or explicit `:memory:`) SQLite databases without falling
/// back to stubs or in-memory substitutes, and refuses unavailable, non-regular,
/// or header-corrupt paths fail-closed.
#[derive(Debug, Clone)]
pub struct FrankenSQLiteBackend {
    engine: FrankenSqliteEngine,
}

impl FrankenSQLiteBackend {
    /// Open or create a live FrankenSQLite database at `path`.
    pub fn open(path: &str, config: &OpenConfig) -> Result<Self, BackendError> {
        let fsql_cfg = to_fsql_open_config(config);
        Self::open_with_fsql_config(path, &fsql_cfg)
    }

    /// Open or create a live FrankenSQLite database with full [`FsqlOpenConfig`]
    /// controls (including optional `max_db_bytes` storage-full enforcement).
    pub fn open_with_fsql_config(
        path: &str,
        config: &FsqlOpenConfig,
    ) -> Result<Self, BackendError> {
        let engine = FrankenSqliteEngine::open(path, config).map_err(map_fsql_error)?;
        Ok(Self { engine })
    }

    /// Open a database path from [`Path`].
    pub fn open_path(path: &Path, config: &OpenConfig) -> Result<Self, BackendError> {
        let path_str = path.to_string_lossy();
        Self::open(path_str.as_ref(), config)
    }

    /// Diagnostic accessor: the path this backend was constructed over.
    #[must_use]
    pub fn path(&self) -> &str {
        self.engine.path()
    }

    /// Borrow the underlying pure-Rust [`FrankenSqliteEngine`].
    #[must_use]
    pub const fn engine(&self) -> &FrankenSqliteEngine {
        &self.engine
    }

    /// Inspect a database path and return its precise [`FsqlRecoveryState`]
    /// without mutating the file.
    #[must_use]
    pub fn inspect_recovery_state(path: &Path, config: &FsqlOpenConfig) -> FsqlRecoveryState {
        FrankenSqliteEngine::inspect_path_recovery_state(path, config)
    }
}

impl StorageBackendFactory for FrankenSQLiteBackend {
    type Backend = Self;

    fn open(path: &Path, config: OpenConfig) -> Result<Self::Backend, BackendError> {
        Self::open_path(path, &config)
    }
}

struct FrankenSQLiteTransactionHandle<'a> {
    tx: &'a mut FrankenSqliteTx,
}

impl StorageTransaction for FrankenSQLiteTransactionHandle<'_> {
    fn execute(&mut self, sql: &str) -> Result<usize, BackendError> {
        self.tx.execute(sql).map_err(map_fsql_error)
    }

    fn execute_batch(&mut self, sql: &str) -> Result<(), BackendError> {
        self.tx.execute_batch(sql).map_err(map_fsql_error)
    }

    fn query_scalar(&mut self, sql: &str) -> Result<Option<String>, BackendError> {
        self.tx.query_scalar(sql).map_err(map_fsql_error)
    }

    fn query_row_strings(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Option<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_str_params(params);
        let row = self
            .tx
            .query_row_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(row.map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect()))
    }

    fn query_map_strings(
        &mut self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_str_params(params);
        let rows = self
            .tx
            .query_map_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(rows
            .into_iter()
            .map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect())
            .collect())
    }

    fn query_row_typed(
        &mut self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Option<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let row = self
            .tx
            .query_row_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(row.map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect()))
    }

    fn query_map_typed(
        &mut self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Vec<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let rows = self
            .tx
            .query_map_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(rows
            .into_iter()
            .map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect())
            .collect())
    }

    fn query_row_cells(
        &mut self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Option<Vec<SqlCell>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let row = self
            .tx
            .query_row_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(row.map(|cells| cells.into_iter().map(from_fsql_cell).collect()))
    }

    fn query_map_cells(
        &mut self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Vec<Vec<SqlCell>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let rows = self
            .tx
            .query_map_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(rows
            .into_iter()
            .map(|cells| cells.into_iter().map(from_fsql_cell).collect())
            .collect())
    }

    fn user_version(&mut self) -> Result<u32, BackendError> {
        self.tx.user_version().map_err(map_fsql_error)
    }

    fn set_user_version(&mut self, version: u32) -> Result<(), BackendError> {
        validate_user_version(version)?;
        self.tx.set_user_version(version).map_err(map_fsql_error)
    }
}

impl StorageBackend for FrankenSQLiteBackend {
    fn execute(&self, sql: &str) -> Result<usize, BackendError> {
        self.engine.execute(sql).map_err(map_fsql_error)
    }

    fn execute_batch(&self, sql: &str) -> Result<(), BackendError> {
        self.engine.execute_batch(sql).map_err(map_fsql_error)
    }

    fn set_busy_timeout(&self, timeout: Duration) -> Result<(), BackendError> {
        self.engine
            .set_busy_timeout(timeout)
            .map_err(map_fsql_error)
    }

    fn query_scalar(&self, sql: &str) -> Result<Option<String>, BackendError> {
        self.engine.query_scalar(sql).map_err(map_fsql_error)
    }

    fn transaction_state(&self) -> Result<BackendTransactionState, BackendError> {
        match self.engine.transaction_state().map_err(map_fsql_error)? {
            FsqlTransactionState::Autocommit => Ok(BackendTransactionState::Autocommit),
            FsqlTransactionState::Transaction => Ok(BackendTransactionState::Transaction),
        }
    }

    fn with_transaction_dyn(
        &self,
        f: &mut dyn FnMut(&mut dyn StorageTransaction) -> Result<(), BackendError>,
    ) -> Result<(), BackendError> {
        let mut callback_err: Option<BackendError> = None;
        let tx_res = self.engine.with_transaction(|tx| {
            let mut handle = FrankenSQLiteTransactionHandle { tx };
            match f(&mut handle) {
                Ok(()) => Ok(()),
                Err(err) => {
                    callback_err = Some(err);
                    Err(FsqlError::Other(
                        "transaction callback returned error".to_owned(),
                    ))
                }
            }
        });
        if let Some(err) = callback_err {
            return Err(err);
        }
        tx_res.map_err(map_fsql_error)
    }

    fn user_version(&self) -> Result<u32, BackendError> {
        self.engine.user_version().map_err(map_fsql_error)
    }

    fn set_user_version(&self, version: u32) -> Result<(), BackendError> {
        validate_user_version(version)?;
        self.engine
            .set_user_version(version)
            .map_err(map_fsql_error)
    }

    fn backend_name(&self) -> &'static str {
        BACKEND_NAME
    }

    fn supports_lossless_cells(&self) -> bool {
        true
    }

    fn query_row_strings(
        &self,
        sql: &str,
        params: &[&str],
    ) -> Result<Option<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_str_params(params);
        let row = self
            .engine
            .query_row_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(row.map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect()))
    }

    fn query_map_strings(
        &self,
        sql: &str,
        params: &[&str],
    ) -> Result<Vec<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_str_params(params);
        let rows = self
            .engine
            .query_map_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(rows
            .into_iter()
            .map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect())
            .collect())
    }

    fn query_row_typed(
        &self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Option<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let row = self
            .engine
            .query_row_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(row.map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect()))
    }

    fn query_map_typed(
        &self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Vec<Vec<String>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let rows = self
            .engine
            .query_map_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(rows
            .into_iter()
            .map(|cells| cells.iter().map(FsqlCell::to_canonical_string).collect())
            .collect())
    }

    fn query_row_cells(
        &self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Option<Vec<SqlCell>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let row = self
            .engine
            .query_row_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(row.map(|cells| cells.into_iter().map(from_fsql_cell).collect()))
    }

    fn query_map_cells(
        &self,
        sql: &str,
        params: &[ToSqlValue<'_>],
    ) -> Result<Vec<Vec<SqlCell>>, BackendError> {
        let fsql_params = to_fsql_params(params);
        let rows = self
            .engine
            .query_map_cells(sql, &fsql_params)
            .map_err(map_fsql_error)?;
        Ok(rows
            .into_iter()
            .map(|cells| cells.into_iter().map(from_fsql_cell).collect())
            .collect())
    }

    fn query_visit_cells(
        &self,
        sql: &str,
        params: &[ToSqlValue<'_>],
        visitor: &mut dyn FnMut(&[SqlCell]) -> Result<(), BackendError>,
    ) -> Result<usize, BackendError> {
        let fsql_params = to_fsql_params(params);
        let mut visitor_err: Option<BackendError> = None;
        let count_res = self
            .engine
            .query_visit_cells(sql, &fsql_params, |fsql_row| {
                let cells: Vec<SqlCell> = fsql_row.iter().cloned().map(from_fsql_cell).collect();
                match visitor(&cells) {
                    Ok(()) => Ok(()),
                    Err(err) => {
                        visitor_err = Some(err);
                        Err(FsqlError::Other("visitor aborted scan".to_owned()))
                    }
                }
            });
        if let Some(err) = visitor_err {
            return Err(err);
        }
        count_res.map_err(map_fsql_error)
    }

    fn execute_many(
        &self,
        sql: &str,
        param_rows: &[Vec<ToSqlValue<'_>>],
    ) -> Result<usize, BackendError> {
        let rows: Vec<Vec<FsqlCell>> = param_rows.iter().map(|r| to_fsql_params(r)).collect();
        self.engine.execute_many(sql, &rows).map_err(map_fsql_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage_backend_converter::{convert_db, verify_equivalence};
    use crate::storage_backend_trait::RusqliteBackend;
    use tempfile::tempdir;

    #[test]
    fn live_backend_persists_across_reopen_and_preserves_lossless_cells() {
        let dir = tempdir().expect("tempdir");
        let db_path = dir.path().join("live_fsqlite.db");
        let path_str = db_path.to_string_lossy().into_owned();

        {
            let backend = FrankenSQLiteBackend::open(&path_str, &OpenConfig::default())
                .expect("open live frankensqlite backend");
            assert_eq!(backend.backend_name(), "frankensqlite");
            assert_eq!(backend.path(), path_str);
            assert!(backend.supports_lossless_cells());

            backend
                .execute_batch(
                    "CREATE TABLE items (
                        id INTEGER PRIMARY KEY,
                        label TEXT,
                        raw BLOB,
                        score REAL
                    );",
                )
                .expect("create table");
            backend.set_user_version(17).expect("set user_version");
            assert_eq!(backend.user_version().expect("user_version"), 17);
            assert!(
                backend
                    .set_user_version(SQLITE_USER_VERSION_MAX + 1)
                    .is_err(),
                "user_version > i32::MAX must fail closed"
            );

            backend
                .with_transaction(|tx| {
                    tx.query_row_cells(
                        "INSERT INTO items (id, label, raw, score) VALUES (?1, ?2, ?3, ?4)",
                        &[
                            ToSqlValue::Integer(1),
                            ToSqlValue::Null,
                            ToSqlValue::Blob(&[0x00, 0x7f, 0xff]),
                            ToSqlValue::Real(3.5),
                        ],
                    )?;
                    tx.query_row_cells(
                        "INSERT INTO items (id, label, raw, score) VALUES (?1, ?2, ?3, ?4)",
                        &[
                            ToSqlValue::Integer(2),
                            ToSqlValue::Text(""),
                            ToSqlValue::Null,
                            ToSqlValue::Real(9.25),
                        ],
                    )?;
                    Ok(())
                })
                .expect("commit tx");

            // Rolled-back transaction must leave zero persisted changes.
            let rb: Result<(), BackendError> = backend.with_transaction(|tx| {
                tx.execute(
                    "INSERT INTO items (id, label, raw, score) VALUES (99, 'bad', NULL, 0.0)",
                )?;
                Err(BackendError::Other("abort".to_owned()))
            });
            assert!(rb.is_err());
            assert_eq!(
                backend.transaction_state().expect("tx state"),
                BackendTransactionState::Autocommit
            );
        }

        // Reopen fresh from disk through Box<dyn StorageBackend> and StorageBackendFactory.
        let reopened: Box<dyn StorageBackend> = Box::new(
            <FrankenSQLiteBackend as StorageBackendFactory>::open(&db_path, OpenConfig::default())
                .expect("reopen via factory"),
        );
        assert_eq!(reopened.backend_name(), "frankensqlite");
        assert_eq!(
            reopened.user_version().expect("user_version after reopen"),
            17
        );

        let rows = reopened
            .query_map_cells("SELECT id, label, raw, score FROM items ORDER BY id", &[])
            .expect("query_map_cells");
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            vec![
                SqlCell::Integer(1),
                SqlCell::Null,
                SqlCell::Blob(vec![0x00, 0x7f, 0xff]),
                SqlCell::Real(3.5),
            ]
        );
        assert_eq!(
            rows[1],
            vec![
                SqlCell::Integer(2),
                SqlCell::Text(String::new()),
                SqlCell::Null,
                SqlCell::Real(9.25),
            ]
        );

        let mut visited_ids = Vec::new();
        let count = reopened
            .query_visit_cells("SELECT id FROM items ORDER BY id", &[], &mut |row| {
                visited_ids.push(row[0].as_i64().unwrap());
                Ok(())
            })
            .expect("query_visit_cells");
        assert_eq!(count, 2);
        assert_eq!(visited_ids, vec![1, 2]);
    }

    #[test]
    fn convert_db_roundtrips_rusqlite_to_frankensqlite_losslessly() {
        let dir = tempdir().expect("tempdir");
        let src_path = dir.path().join("src_rusqlite.db");
        let dst_path = dir.path().join("dst_frankensqlite.db");

        let ddl = "CREATE TABLE panes (
            pane_id INTEGER PRIMARY KEY,
            title TEXT,
            payload BLOB
        );";

        let src = RusqliteBackend::open_path(&src_path, &OpenConfig::default()).expect("open src");
        src.execute_batch(ddl).expect("src ddl");
        src.execute_many(
            "INSERT INTO panes (pane_id, title, payload) VALUES (?1, ?2, ?3)",
            &[
                vec![
                    ToSqlValue::Integer(10),
                    ToSqlValue::Text("builder"),
                    ToSqlValue::Blob(&[1, 2, 3, 4]),
                ],
                vec![ToSqlValue::Integer(20), ToSqlValue::Null, ToSqlValue::Null],
                vec![
                    ToSqlValue::Integer(30),
                    ToSqlValue::Text(""),
                    ToSqlValue::Blob(&[]),
                ],
            ],
        )
        .expect("populate src");

        let dst =
            FrankenSQLiteBackend::open_path(&dst_path, &OpenConfig::default()).expect("open dst");
        dst.execute_batch(ddl).expect("dst ddl");

        let outcome = convert_db(&src, &dst, &["panes"]).expect("convert_db");
        assert_eq!(outcome.total_rows, 3);
        verify_equivalence(&src, &dst, &["panes"]).expect("verify_equivalence");

        // Reopen destination from disk and re-verify equivalence.
        drop(dst);
        let dst_reopened =
            FrankenSQLiteBackend::open_path(&dst_path, &OpenConfig::default()).expect("reopen dst");
        verify_equivalence(&src, &dst_reopened, &["panes"]).expect("verify after reopen");
    }

    #[test]
    fn open_refuses_corrupt_header_and_missing_parent_fail_closed() {
        let dir = tempdir().expect("tempdir");

        let missing_parent = dir.path().join("does-not-exist").join("store.db");
        assert!(
            FrankenSQLiteBackend::open_path(&missing_parent, &OpenConfig::default()).is_err(),
            "missing parent must fail closed"
        );
        assert!(
            !missing_parent.exists(),
            "failed open must not create database file"
        );

        let corrupt = dir.path().join("corrupt.db");
        std::fs::write(&corrupt, b"NOT_A_VALID_SQLITE_FILE_HEADER_BYTES").expect("write corrupt");
        assert!(
            FrankenSQLiteBackend::open_path(&corrupt, &OpenConfig::default()).is_err(),
            "corrupt header must fail closed"
        );
        assert!(matches!(
            FrankenSQLiteBackend::inspect_recovery_state(&corrupt, &FsqlOpenConfig::default()),
            FsqlRecoveryState::CorruptDatabaseHeader { .. }
        ));
    }
}
