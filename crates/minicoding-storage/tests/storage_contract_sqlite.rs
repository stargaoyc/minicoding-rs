//! `Storage` 契约测试——SQLite WAL 后端（`sqlite` feature）。
//!
//! 与内存后端及 JSONL 后端运行同一套 `minicoding_core::testing::storage_contract` 断言。

#![cfg(feature = "sqlite")]

use std::sync::Arc;

use camino::Utf8PathBuf;
use minicoding_core::storage::Storage;
use minicoding_storage::SqliteStore;

#[tokio::test]
async fn sqlite_in_memory_storage_satisfies_contract() {
    let store = SqliteStore::in_memory().expect("open in-memory sqlite");
    let storage: Arc<dyn Storage> = Arc::new(store);
    minicoding_core::testing::storage_contract::run_all(&storage).await;
}

#[tokio::test]
async fn sqlite_disk_wal_storage_satisfies_contract() {
    let dir = tempfile::tempdir().expect("create tempdir");
    let db_path = Utf8PathBuf::from_path_buf(dir.path().join("state.db")).expect("utf8 path");
    let store = SqliteStore::open(&db_path).expect("open disk sqlite");
    let storage: Arc<dyn Storage> = Arc::new(store);
    minicoding_core::testing::storage_contract::run_all(&storage).await;
}
