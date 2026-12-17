//! `minicoding backup` 子命令：打包 `~/.minicoding/` 为 tar.gz。
//!
//! 见 `docs/data-model.md` §12 备份与导出、`docs/features.md`。
//!
//! ## 用法
//!
//! ```text
//! minicoding backup create [--output <path>]   # 打包 ~/.minicoding/ 为 tar.gz
//! minicoding backup list                       # 列出 ~/.minicoding/backups/ 下的备份
//! ```
//!
//! 不构建 `Runtime`，无需 API key——仅做文件 IO 与终端渲染。

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use clap::{Args, Subcommand};
use flate2::Compression;
use flate2::write::GzEncoder;
use std::fs::File;
use time::OffsetDateTime;

/// `backup` 顶层子命令。
#[derive(Args, Debug)]
pub struct BackupCommand {
    #[command(subcommand)]
    pub action: BackupAction,
}

/// `backup` 子命令动作。
#[derive(Subcommand, Debug)]
pub enum BackupAction {
    /// 创建备份：打包 `~/.minicoding/` 为 tar.gz。
    Create {
        /// 输出路径（默认 `~/.minicoding/backups/minicoding-<timestamp>.tar.gz`）。
        #[arg(long, value_name = "PATH")]
        output: Option<String>,
    },
    /// 列出已有备份（`~/.minicoding/backups/` 下的 tar.gz 文件）。
    List,
}

/// 执行 `backup` 子命令。
///
/// # Errors
/// IO 失败（创建/写入 tar.gz、读取目录）时返回错误。
pub fn run_backup_command(cmd: &BackupCommand) -> Result<()> {
    let home =
        minicoding_core::paths::minicoding_home().context("无法确定 minicoding home 目录")?;
    match &cmd.action {
        BackupAction::Create { output } => {
            let output_path = output.as_deref().map(Utf8PathBuf::from);
            create_backup(&home, output_path)
        }
        BackupAction::List => list_backups(&home),
    }
}

/// 创建 tar.gz 备份。
///
/// 打包 `home` 下所有文件（排除 `backups/` 自身避免递归），
/// 输出到 `--output` 指定路径或默认 `<home>/backups/minicoding-<timestamp>.tar.gz`。
///
/// # Errors
/// 创建/写入备份文件、读取目录失败时返回错误。
fn create_backup(home: &Utf8Path, output: Option<Utf8PathBuf>) -> Result<()> {
    // 默认输出路径：<home>/backups/minicoding-<timestamp>.tar.gz
    let output_path = if let Some(p) = output {
        p
    } else {
        let backups_dir = home.join("backups");
        minicoding_core::paths::ensure_private_dir(&backups_dir)
            .with_context(|| format!("创建备份目录失败: {backups_dir}"))?;
        let timestamp = OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| "unknown".to_string())
            .replace(':', "-");
        backups_dir.join(format!("minicoding-{timestamp}.tar.gz"))
    };

    // 若存在 SQLite 数据库且启用了 sqlite feature，打包前先执行 WAL checkpoint 刷回主库文件
    #[cfg(feature = "sqlite")]
    {
        let db_path = home.join("state.db");
        if db_path.exists()
            && let Ok(store) = minicoding_store::SqliteStore::open(&db_path)
            && let Err(e) = store.checkpoint_truncate()
        {
            tracing::warn!(error = %e, "SQLite WAL checkpoint before backup failed");
        }
    }

    // 以 0600 权限创建备份归档，防止多用户主机上同机其他用户读取会话与审计数据
    let file = create_private_archive(&output_path)
        .with_context(|| format!("创建备份文件失败: {output_path}"))?;
    let canonical_output = std::fs::canonicalize(output_path.as_std_path()).ok();
    let encoder = GzEncoder::new(file, Compression::default());
    let mut builder = tar::Builder::new(encoder);

    // 排除 backups/（避免递归）、credentials（明文凭证不入归档）、tmp/logs（瞬态溢出与日志）及输出归档自身
    add_dir_to_tar(
        &mut builder,
        home,
        home,
        &["backups", "credentials", "tmp", "logs"],
        canonical_output.as_deref(),
    )?;

    builder.finish()?;
    builder.into_inner()?.finish()?;

    let size = std::fs::metadata(&output_path)?.len();
    println!("备份已创建: {} ({})", output_path, format_size(size));
    Ok(())
}

/// 递归添加目录到 tar builder。
///
/// `base` 为相对路径基准（用于生成归档内条目名），`dir` 为当前遍历目录，
/// `exclude` 为相对于 `base` 的排除项（按路径组件前缀匹配）。
fn add_dir_to_tar(
    builder: &mut tar::Builder<GzEncoder<File>>,
    base: &Utf8Path,
    dir: &Utf8Path,
    exclude: &[&str],
    skip_canonical: Option<&std::path::Path>,
) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("读取目录失败: {dir}"))?;
    for entry in entries {
        let entry = entry?;
        let path = Utf8PathBuf::from_path_buf(entry.path())
            .map_err(|e| anyhow::anyhow!("路径非 UTF-8: {}", e.display()))?;
        let path_ref: &Utf8Path = &path;
        let name = path_ref.strip_prefix(base).unwrap_or(path_ref);

        // 若输出归档路径位于 home 目录内，跳过自身防止自递归写爆磁盘
        if let Some(skip) = skip_canonical
            && std::fs::canonicalize(path.as_std_path()).is_ok_and(|c| c == skip)
        {
            continue;
        }

        // 排除项、临时锁文件与 SQLite 瞬态 WAL/SHM 文件不入归档
        let file_name = path.file_name().unwrap_or("");
        if exclude
            .iter()
            .any(|&ex| name.as_str() == ex || name.starts_with(ex))
            || path.extension().is_some_and(|ext| ext == "lock")
            || file_name.ends_with("-wal")
            || file_name.ends_with("-shm")
        {
            continue;
        }

        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            builder.append_dir(name, &path)?;
            add_dir_to_tar(builder, base, path_ref, exclude, skip_canonical)?;
        } else if file_type.is_file() {
            let mut f = File::open(&path)?;
            builder.append_file(name, &mut f)?;
        }
        // 符号链接等特殊文件跳过（避免递归/越界）
    }
    Ok(())
}

/// 列出已有备份（`<home>/backups/` 下的 .tar.gz 文件）。
///
/// # Errors
/// 读取备份目录失败时返回错误。
fn list_backups(home: &Utf8Path) -> Result<()> {
    let backups_dir = home.join("backups");

    if !backups_dir.exists() {
        println!("暂无备份");
        return Ok(());
    }

    let mut backups: Vec<_> = std::fs::read_dir(&backups_dir)
        .with_context(|| format!("读取备份目录失败: {backups_dir}"))?
        .filter_map(std::result::Result::ok)
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "gz"))
        .collect();
    backups.sort_by_key(|e| std::cmp::Reverse(e.metadata().ok().and_then(|m| m.modified().ok())));

    if backups.is_empty() {
        println!("暂无备份");
        return Ok(());
    }

    println!("{:<40} {:>12}", "文件名", "大小");
    println!("{}", "-".repeat(54));
    for entry in &backups {
        let name = entry.file_name().to_string_lossy().into_owned();
        let size = entry.metadata().map_or(0, |m| m.len());
        println!("{:<40} {:>12}", name, format_size(size));
    }
    Ok(())
}

/// 创建私有权限归档文件（Unix 0600，覆盖已存在宽权限文件时主动收紧）。
fn create_private_archive(path: &Utf8Path) -> std::io::Result<File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path.as_std_path())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = file.metadata()?;
        if meta.permissions().mode() & 0o777 != 0o600 {
            let mut perm = meta.permissions();
            perm.set_mode(0o600);
            file.set_permissions(perm)?;
        }
    }
    Ok(file)
}

/// 格式化文件大小为人类可读字符串。
#[allow(clippy::cast_precision_loss)] // u64 → f64 精度损失可接受（文件大小远小于 2^53）
fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use tempfile::TempDir;

    #[test]
    fn create_and_list_backup() {
        let tmp = TempDir::new().expect("创建临时目录");
        let home =
            Utf8PathBuf::from_path_buf(tmp.path().to_owned()).expect("tempdir 路径应为 UTF-8");

        // 准备测试文件
        std::fs::write(home.join("config.toml"), "test = true\n").expect("写 config.toml");
        std::fs::create_dir_all(home.join("sessions")).expect("创建 sessions 目录");
        std::fs::write(home.join("sessions/test.jsonl"), "{}\n").expect("写 test.jsonl");

        // 创建备份（默认输出路径）
        create_backup(&home, None).expect("创建备份失败");

        // 验证备份文件存在
        let backups_dir = home.join("backups");
        let mut entries: Vec<_> = std::fs::read_dir(&backups_dir)
            .expect("读取 backups 目录")
            .filter_map(std::result::Result::ok)
            .collect();
        assert_eq!(entries.len(), 1, "应恰好有一个备份文件");

        let archive_path = entries.remove(0).path();
        assert_eq!(
            archive_path.extension().and_then(|e| e.to_str()),
            Some("gz"),
            "备份文件应为 .tar.gz"
        );

        // 读取 tar.gz 验证内容
        let file = std::fs::File::open(&archive_path).expect("打开备份文件");
        let decoder = flate2::read::GzDecoder::new(file);
        let mut archive = tar::Archive::new(decoder);
        let names: Vec<String> = archive
            .entries()
            .expect("读取 tar 条目")
            .filter_map(std::result::Result::ok)
            .filter_map(|e| e.path().ok().and_then(|p| p.to_str().map(String::from)))
            .collect();
        assert!(
            names.iter().any(|n| n == "config.toml"),
            "应包含 config.toml，实际: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "sessions/test.jsonl"),
            "应包含 sessions/test.jsonl，实际: {names:?}"
        );
        // backups/ 自身不应被打包（避免递归）
        assert!(
            !names.iter().any(|n| n.starts_with("backups")),
            "不应包含 backups/ 目录，实际: {names:?}"
        );

        // 验证 list_backups 不报错
        list_backups(&home).expect("列出备份失败");
    }
}
