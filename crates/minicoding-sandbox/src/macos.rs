//! macOS Seatbelt 沙箱驱动。
//!
//! 基于 `sandbox_init(3)` (deprecated but functional) FFI 实现 `SandboxDriver` trait。
//! 文件系统隔离：workdir 可写、其余只读、VCS 目录保护、系统只读路径放行。
//!
//! ## 内存直传零临时文件
//!
//! `apply()` 在**父进程**生成 Seatbelt Scheme profile 并构造 `CString`，然后通过
//! `Command::pre_exec` 在**子进程** fork 后 exec 前以 `flags = 0` 直接调用 `sandbox_init`
//! 加载内存中的 profile 字符串——父进程不受约束，子进程 exec 后约束内核级跨 exec 保持，
//! 且彻底消除临时 `.sb` 文件在写拒绝生效后的泄漏与 `/tmp` 磁盘 I/O。
//!
//! ## 限制
//!
//! `sandbox_init` 被 Apple 标记为 deprecated，但仍功能完整，是纯 Rust 中最实际的
//! Seatbelt 接入方式（`sandbox-exec` 需重写 Command 无法与现有 trait 配合）。
//! Apple 推荐的 Containerization framework 仅 Swift 可用，不适用于 Rust。

use crate::hardening::vcs_protected_dirs;
use minicoding_core::sandbox::{SandboxDriver, SandboxError, SandboxPolicy, SpawnHandle};
use std::ffi::CString;
use std::os::unix::process::CommandExt;

/// 内存直传 Seatbelt profile 标志（0 = `profile` 参数为内联 Scheme 源码字符串，见 `<sandbox.h>`）。
const SANDBOX_INLINE_PROFILE: u64 = 0;

unsafe extern "C" {
    /// 初始化沙箱（deprecated but functional，见 `<sandbox.h>`）。
    fn sandbox_init(
        profile: *const std::os::raw::c_char,
        flags: u64,
        errorbuf: *mut *mut std::os::raw::c_char,
    ) -> std::os::raw::c_int;

    /// 释放 `sandbox_init` 的 errorbuf。
    fn sandbox_free_error(errorbuf: *mut std::os::raw::c_char);
}

/// macOS Seatbelt 沙箱驱动。
///
/// 无状态（所有策略通过 `apply` 参数传入），可被 `Runtime` 以 `Arc<dyn SandboxDriver>`
/// 共享。`is_hardened()` 恒 `true`。
pub struct SeatbeltDriver;

impl SeatbeltDriver {
    /// 创建 Seatbelt 驱动。
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl Default for SeatbeltDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl SandboxDriver for SeatbeltDriver {
    fn apply(
        &self,
        policy: &SandboxPolicy,
        cmd: &mut std::process::Command,
    ) -> Result<SpawnHandle, SandboxError> {
        match policy {
            SandboxPolicy::ReadOnly | SandboxPolicy::WorkspaceWrite { .. } => {
                apply_seatbelt(policy, cmd).map(|()| SpawnHandle::default())
            }
            // ExternalSandbox / DangerFullAccess 不应用内核限制（C-22）。
            SandboxPolicy::ExternalSandbox | SandboxPolicy::DangerFullAccess => {
                Ok(SpawnHandle::default())
            }
        }
    }

    fn is_hardened(&self) -> bool {
        true
    }

    fn id(&self) -> &'static str {
        "seatbelt"
    }
}

/// 探测 macOS 是否支持 Seatbelt（`sandbox_init` 可用）。
///
/// macOS 10.5+ 均内置 Seatbelt，此函数始终返回 `true`。
#[must_use]
pub fn seatbelt_available() -> bool {
    // sandbox_init 在 macOS 10.5+ 均可用，无需运行期探测。
    true
}

/// Seatbelt profile 字符串转义：
/// `workdir`/`writable` 来自外部配置，含 `(`、`)` 或控制字符的路径可能破坏 `(subpath "...")` 表达式
/// 或注入新指令，直接 fail-closed 拒绝；其余仅对反斜杠与双引号转义。
fn seatbelt_escape(path: &str) -> std::io::Result<String> {
    if path.chars().any(char::is_control) {
        return Err(std::io::Error::other(
            "sandbox: 路径含非法控制字符，拒绝生成 Seatbelt profile",
        ));
    }
    for bad in ['(', ')'] {
        if path.contains(bad) {
            return Err(std::io::Error::other(format!(
                "sandbox: 路径含 Seatbelt 元字符 `{bad}`，拒绝生成 profile: {path}\n\
                 建议：将项目移动到不含括号的路径，或用 `ln -s` 创建无括号符号链接"
            )));
        }
    }
    Ok(path.replace('\\', "\\\\").replace('"', "\\\""))
}
fn apply_seatbelt(
    policy: &SandboxPolicy,
    cmd: &mut std::process::Command,
) -> Result<(), SandboxError> {
    let profile = build_profile(policy).map_err(|e| {
        tracing::error!(error = %e, "seatbelt profile 构建失败");
        e
    })?;
    // 在父进程预先构造 NUL 结尾 CString：消除 pre_exec 内堆分配与临时 `.sb` 文件泄漏
    // （旧版在 sandbox_init 启用写拒绝后再删临时文件会因 EPERM 持续泄漏 `.sb` 文件）。
    let profile_c = CString::new(profile)
        .map_err(|e| SandboxError::Io(std::io::Error::other(e.to_string())))?;

    unsafe {
        cmd.pre_exec(move || {
            let mut errbuf: *mut std::os::raw::c_char = std::ptr::null_mut();

            // SAFETY: profile_c 为父进程预构造的合法 NUL 结尾 Seatbelt Scheme 字符串；
            // flags = 0 表示内存直传 profile；pre_exec 运行于 fork 后单线程上下文。
            let rc = sandbox_init(profile_c.as_ptr(), SANDBOX_INLINE_PROFILE, &mut errbuf);

            if rc != 0 {
                let msg = if errbuf.is_null() {
                    "unknown sandbox_init error".to_string()
                } else {
                    // SAFETY: errbuf 由 sandbox_init 分配，非空时为有效 C 字符串。
                    let msg = std::ffi::CStr::from_ptr(errbuf)
                        .to_string_lossy()
                        .into_owned();
                    sandbox_free_error(errbuf);
                    msg
                };
                return Err(std::io::Error::other(format!(
                    "seatbelt sandbox_init failed: {msg}"
                )));
            }
            Ok(())
        });
    }
    Ok(())
}

/// 生成 Seatbelt profile（Scheme DSL）。
///
/// - `ReadOnly`：全盘只读，仅允许 exec 系统路径；
/// - `WorkspaceWrite`：workdir + writable 可写，其余只读，VCS 目录保护。
///
/// ## 读权限模型
///
/// 采用 deny-first + 白名单：显式放行系统路径与 `workdir`，`$HOME` 默认拒绝读，
/// 仅放行工具链与缓存白名单（[`crate::hardening::home_read_allow_paths`]），
/// 并在尾部对高危凭证落点显式 deny 覆盖。Seatbelt 遵循最后匹配优先：
/// `deny $HOME` 置于系统路径 allow 之后，`workdir` allow 置于 `deny $HOME` 之后。
fn build_profile(policy: &SandboxPolicy) -> std::io::Result<String> {
    let mut p = String::from("(version 1)\n");

    // 基础：允许 exec 系统路径、允许必要系统操作。
    p.push_str("(allow process-exec (subpath \"/usr/bin\") (subpath \"/bin\") (subpath \"/usr/sbin\") (subpath \"/sbin\") (subpath \"/usr/libexec\") (subpath \"/usr/local/bin\") (subpath \"/opt/homebrew/bin\"))\n");
    p.push_str("(allow process-fork)\n");
    p.push_str("(allow signal)\n");
    p.push_str("(allow sysctl-read)\n");
    p.push_str("(allow ipc-posix-sem)\n");
    p.push_str("(allow ipc-posix-shm)\n");
    p.push_str("(allow mach-lookup)\n");
    // 网络隔离：
    // 不再 (allow network*)——Seatbelt 默认拒绝未 allow 的操作，子进程
    // TCP/UDP 全部被拦。web.fetch 在主进程内执行不受影响；需要子进程
    // 联网的场景用 external-sandbox（不套 profile）/ danger-full-access。
    p.push_str("(deny network*)\n");

    // 写权限：默认拒绝
    p.push_str("(deny file-write*)\n");

    // 读权限：系统路径显式放行（在 deny $HOME 之前，最后匹配优先）
    p.push_str("(allow file-read* (subpath \"/System\") (subpath \"/usr\") (subpath \"/bin\") (subpath \"/sbin\") (subpath \"/etc\") (subpath \"/private\") (subpath \"/dev\") (subpath \"/var\") (subpath \"/tmp\") (subpath \"/opt\") (subpath \"/Library\") (subpath \"/Applications\"))\n");
    // 显式拒绝本地特权容器 Daemon Socket（防 CVE-2026-73218 类沙箱逃逸，覆盖上方 /var 与 /private 宽放行）
    p.push_str("(deny file-read* (literal \"/var/run/docker.sock\") (literal \"/private/var/run/docker.sock\"))\n");

    // 凭证目录读保护：$HOME 默认拒绝读，仅白名单目录放行
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        let home = home.to_string_lossy();
        p.push_str(&format!(
            "(deny file-read* (subpath \"{}\"))\n",
            seatbelt_escape(&home)?
        ));
        for w in crate::hardening::home_read_allow_paths() {
            let escaped = seatbelt_escape(&w.to_string_lossy())?;
            p.push_str(&format!("(allow file-read* (subpath \"{escaped}\"))\n"));
            p.push_str(&format!("(allow process-exec (subpath \"{escaped}\"))\n"));
        }
        // 白名单内凭证高危落点尾部 deny（最后匹配优先，覆盖白名单 allow）
        for cred in crate::hardening::credential_dir_deny_paths() {
            p.push_str(&format!(
                "(deny file-read* (subpath \"{}\"))\n",
                seatbelt_escape(&cred.to_string_lossy())?
            ));
        }
    }

    match policy {
        SandboxPolicy::ReadOnly => {
            if let Ok(cwd) = std::env::current_dir() {
                p.push_str(&format!(
                    "(allow file-read* (subpath \"{}\"))\n",
                    seatbelt_escape(&cwd.to_string_lossy())?
                ));
            }
        }
        SandboxPolicy::WorkspaceWrite { workdir, writable } => {
            let escaped_wd = seatbelt_escape(workdir.as_str())?;
            p.push_str(&format!("(allow file-read* (subpath \"{escaped_wd}\"))\n"));
            p.push_str(&format!(
                "(allow process-exec (subpath \"{escaped_wd}\"))\n"
            ));
            // 额外 writable 目录可读写
            for w in writable {
                p.push_str(&format!(
                    "(allow file-read* (subpath \"{}\"))\n",
                    seatbelt_escape(w.as_str())?
                ));
                p.push_str(&format!(
                    "(allow file-write* (subpath \"{}\"))\n",
                    seatbelt_escape(w.as_str())?
                ));
            }
            // workdir 可写（路径经 seatbelt_escape 防元字符注入）
            p.push_str(&format!(
                "(allow file-write* (subpath \"{}\"))\n",
                seatbelt_escape(workdir.as_str())?
            ));
            // VCS 目录与 C-23 Harness 规则目录写保护（Seatbelt 最后匹配优先，确保 .git/.minicoding/.agents 均不可写）
            let vcs_dirs = vcs_protected_dirs(workdir.as_std_path());
            for vcs in vcs_dirs {
                p.push_str(&format!(
                    "(deny file-write* (subpath \"{}\"))\n",
                    seatbelt_escape(&vcs.to_string_lossy())?
                ));
            }
            for harness_dir in [
                ".minicoding",
                ".agents",
                ".claude",
                ".cursor",
                ".idea",
                ".mcp.json",
                ".venv/bin",
                "venv/bin",
                "node_modules/.bin",
            ] {
                let protected = workdir.as_std_path().join(harness_dir);
                p.push_str(&format!(
                    "(deny file-write* (subpath \"{}\"))\n",
                    seatbelt_escape(&protected.to_string_lossy())?
                ));
            }
        }
        SandboxPolicy::ExternalSandbox | SandboxPolicy::DangerFullAccess => {
            // 不应到达此处（apply 已提前返回 Ok）
        }
    }

    Ok(p)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn driver_id_and_hardened() {
        let d = SeatbeltDriver::new();
        assert_eq!(d.id(), "seatbelt");
        assert!(d.is_hardened());
    }

    #[test]
    fn seatbelt_available_is_true() {
        assert!(seatbelt_available());
    }

    #[test]
    fn external_and_full_access_are_noop() {
        let d = SeatbeltDriver::new();
        let mut cmd = std::process::Command::new("true");
        d.apply(&SandboxPolicy::ExternalSandbox, &mut cmd).unwrap();
        d.apply(&SandboxPolicy::DangerFullAccess, &mut cmd).unwrap();
    }

    #[test]
    fn build_profile_readonly_denies_writes() {
        let p = build_profile(&SandboxPolicy::ReadOnly).expect("profile");
        assert!(p.contains("(deny file-write*)"));
        // 读为 deny-first + 系统路径 subpath 白名单（非裸 allow file-read*）
        assert!(
            p.contains("(allow file-read* (subpath \""),
            "profile should allow read on system paths, got: {}",
            p
        );
        // 凭证目录必须显式 deny（$HOME 默认拒绝读）
        assert!(
            p.contains("(deny file-read*"),
            "profile should deny reads on credentials, got: {}",
            p
        );
        // ReadOnly 不应放行任何写路径
        assert!(!p.contains("(allow file-write*"));
    }

    #[test]
    fn build_profile_workspace_write_allows_workdir() {
        use camino::Utf8PathBuf;
        let p = build_profile(&SandboxPolicy::WorkspaceWrite {
            workdir: Utf8PathBuf::from("/tmp/test-workdir"),
            writable: vec![Utf8PathBuf::from("/tmp/test-extra")],
        })
        .expect("profile");
        assert!(p.contains("(deny file-write*)"));
        assert!(p.contains("(allow file-write* (subpath \"/tmp/test-workdir\"))"));
        assert!(p.contains("(allow file-write* (subpath \"/tmp/test-extra\"))"));
        assert!(p.contains("(deny file-write* (subpath \"/tmp/test-workdir/.minicoding\"))"));
        assert!(p.contains("(deny file-write* (subpath \"/tmp/test-workdir/.agents\"))"));
        assert!(p.contains("(deny file-write* (subpath \"/tmp/test-workdir/.claude\"))"));
        assert!(p.contains("(deny file-read* (literal \"/var/run/docker.sock\")"));
    }

    #[test]
    fn seatbelt_escape_rejects_parens_and_control_chars() {
        assert!(seatbelt_escape("/tmp/good_path").is_ok());
        assert!(seatbelt_escape("/tmp/bad(dir)").is_err());
        assert!(seatbelt_escape("/tmp/bad\ndir").is_err());
        assert!(seatbelt_escape("/tmp/bad\0dir").is_err());
    }
}
