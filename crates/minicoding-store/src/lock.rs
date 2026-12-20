//! 跨进程会话文件锁（基于 Rust 1.89+ 标准库 `std::fs::File` 原生排他锁，零外部依赖，RFC-0007）。
//!
//! 设计意图：
//! - **同会话互斥**：两个进程同时访问同一历史 JSONL 会话时，第二个 `acquire` 立即返回 `StorageError::Locked`；
//! - **RAII 释放**：`SessionLock` 持有底层 `File`，`Drop` 时调用 `File::unlock()` 并关闭文件句柄；
//! - **防跨进程死锁**：`acquire_blocking` 采用 `try_lock` + 轮询 + 10s 超时，避免持锁进程卡死时永久阻塞。

use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::storage::StorageError;
use std::fs::File;

/// `acquire_blocking` 等待排他锁的默认超时（持锁进程卡住时防永久挂起）。
const BLOCKING_LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 会话排他锁的 RAII 守卫（不可 `Clone`，语义上单点持有）。
#[derive(Debug)]
pub struct SessionLock {
    file: File,
    path: Utf8PathBuf,
}

impl SessionLock {
    /// 对 `{session_id}.lock` 加非阻塞排他锁（原生 `std::fs::File::try_lock`）。
    ///
    /// # Errors
    /// - `StorageError::Locked`：锁被其他进程或句柄占用；
    /// - `StorageError::Io`：文件创建或加锁时其他 IO 错误。
    pub fn acquire(path: impl Into<Utf8PathBuf>) -> Result<Self, StorageError> {
        let path = path.into();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path.as_std_path())?;
        file.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => {
                StorageError::Locked(format!("{}: lock already held", path.as_str()))
            }
            std::fs::TryLockError::Error(io_err) => StorageError::Io(io_err),
        })?;
        Ok(Self { file, path })
    }

    /// 对 `{session_id}.lock` 加带超时的阻塞排他锁（调用方应在 `spawn_blocking` 中调用）。
    ///
    /// # Errors
    /// - `StorageError::Io`：文件创建或 IO 错误；
    /// - `StorageError::Locked`：超过 10s 仍未获得锁。
    pub fn acquire_blocking(path: impl Into<Utf8PathBuf>) -> Result<Self, StorageError> {
        Self::acquire_blocking_timeout(path, BLOCKING_LOCK_TIMEOUT)
    }

    fn acquire_blocking_timeout(
        path: impl Into<Utf8PathBuf>,
        timeout: std::time::Duration,
    ) -> Result<Self, StorageError> {
        let path = path.into();
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path.as_std_path())?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { file, path }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(StorageError::Locked(format!(
                            "{}: 等待排他锁超时（持锁进程可能卡住）",
                            path.as_str()
                        )));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(std::fs::TryLockError::Error(io_err)) => return Err(StorageError::Io(io_err)),
            }
        }
    }

    /// 显式释放锁（等价于 drop）。
    pub fn release(self) {
        drop(self);
    }

    /// 返回锁文件路径。
    #[must_use]
    pub fn path(&self) -> &Utf8Path {
        &self.path
    }
}

impl Drop for SessionLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn lock_path(dir: &tempfile::TempDir, id: &str) -> Utf8PathBuf {
        dir.path().join(format!("{id}.lock")).try_into().unwrap()
    }

    #[test]
    fn acquire_then_release_allows_reacquire() {
        let dir = tempdir().unwrap();
        let p = lock_path(&dir, "01AA");
        let lock = SessionLock::acquire(&p).expect("first acquire");
        drop(lock);
        let _lock2 = SessionLock::acquire(&p).expect("reacquire after release");
    }

    #[test]
    fn second_acquire_on_held_lock_fails_with_locked() {
        let dir = tempdir().unwrap();
        let p = lock_path(&dir, "01BB");
        let _first = SessionLock::acquire(&p).expect("first acquire");
        let second = SessionLock::acquire(&p);
        match second {
            Err(StorageError::Locked(_)) => {}
            other => panic!("expected StorageError::Locked, got {other:?}"),
        }
    }

    #[test]
    fn different_sessions_lock_independently() {
        let dir = tempdir().unwrap();
        let p1 = lock_path(&dir, "01CC");
        let p2 = lock_path(&dir, "01DD");
        let _l1 = SessionLock::acquire(&p1).unwrap();
        let _l2 = SessionLock::acquire(&p2).unwrap();
    }
}
