//! Linux `bubblewrap` (`bwrap --unshare-net`) 沙箱驱动。
//!
//! 在以下场景提供网络命名空间级断网隔离（阻断 TCP/UDP/DNS 旁路，补足 Linux < 6.7
//! Landlock 缺少网络原语的缺口）与显式 VCS 目录只读覆盖：
//! - Linux 内核不支持 Landlock ABI>=4 网络限制，或旧内核无 Landlock，但系统已安装 `bwrap`；
//! - 通过 `--unshare-net --die-with-parent --ro-bind / /` 隔离网络与根文件系统，仅对
//!   `WorkspaceWrite` 放行 `workdir`/`writable`，并将存在的 `.git`/`.hg`/`.svn` 覆盖为只读。

use crate::hardening::{credential_dir_deny_paths, vcs_protected_dirs};
use minicoding_core::sandbox::SandboxPolicy;
use std::ffi::OsString;
use std::path::Path;

/// 构造 `bwrap` 参数列表（纯函数，跨平台可测）。
///
/// 对 `ExternalSandbox` 与 `DangerFullAccess` 返回 `None`（不包装子进程）。
#[must_use]
pub fn build_bwrap_args(
    policy: &SandboxPolicy,
    program: &std::ffi::OsStr,
    args: &[OsString],
) -> Option<Vec<OsString>> {
    match policy {
        SandboxPolicy::ExternalSandbox | SandboxPolicy::DangerFullAccess => return None,
        SandboxPolicy::ReadOnly | SandboxPolicy::WorkspaceWrite { .. } => {}
    }

    let mut out: Vec<OsString> = vec![
        OsString::from("--die-with-parent"),
        OsString::from("--unshare-net"),
        OsString::from("--ro-bind"),
        OsString::from("/"),
        OsString::from("/"),
        OsString::from("--dev"),
        OsString::from("/dev"),
        OsString::from("--proc"),
        OsString::from("/proc"),
        OsString::from("--tmpfs"),
        OsString::from("/tmp"),
    ];

    // C-04 宿主机凭证遮蔽：在 `--ro-bind / /` 之上用空 `--tmpfs`（目录）或 `--ro-bind /dev/null`（文件）
    // 遮蔽 `~/.ssh`/`~/.aws`/`~/.kube`/`~/.cargo/credentials.toml`/`~/.minicoding/credentials` 等活凭证，
    // 补齐 Bubblewrap 与 Landlock/Seatbelt 的读隔离一致性（跳过包含 workdir 的路径）。
    let workdir_opt = match policy {
        SandboxPolicy::WorkspaceWrite { workdir, .. } => Some(Path::new(workdir.as_str())),
        _ => None,
    };
    for cred in credential_dir_deny_paths() {
        if workdir_opt.is_some_and(|wd| wd.starts_with(&cred)) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&cred) else {
            continue;
        };
        if meta.file_type().is_dir() {
            out.push(OsString::from("--tmpfs"));
            out.push(cred.into_os_string());
        } else if meta.file_type().is_file() {
            out.push(OsString::from("--ro-bind"));
            out.push(OsString::from("/dev/null"));
            out.push(cred.into_os_string());
        }
    }

    // 容器 Daemon Socket 遮蔽（防 CVE-2026-73218 类特权容器逃逸，与 macOS Seatbelt 对齐）
    for sock in [
        "/var/run/docker.sock",
        "/run/docker.sock",
        "/run/podman/podman.sock",
    ] {
        let sock_path = Path::new(sock);
        if let Ok(meta) = std::fs::symlink_metadata(sock_path)
            && !meta.file_type().is_dir()
        {
            out.push(OsString::from("--ro-bind"));
            out.push(OsString::from("/dev/null"));
            out.push(OsString::from(sock));
        }
    }

    if let SandboxPolicy::WorkspaceWrite { workdir, writable } = policy {
        let wd_path = Path::new(workdir.as_str());
        if wd_path.exists() {
            out.push(OsString::from("--bind"));
            out.push(OsString::from(workdir.as_str()));
            out.push(OsString::from(workdir.as_str()));
            // 在可写 workdir 之上将真实存在的 VCS 元数据目录、C-23 规则/IDE 目录及工作区可执行 shim
            // 重新覆盖为只读（OS 层纵深防御，弥补 Landlock 并集语义限制并防御 Trust Handoff 攻击）。
            for vcs in vcs_protected_dirs(wd_path) {
                if vcs.exists() {
                    out.push(OsString::from("--ro-bind"));
                    out.push(vcs.as_os_str().to_os_string());
                    out.push(vcs.as_os_str().to_os_string());
                }
            }
            for protected_rel in [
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
                let p = protected_rel
                    .split('/')
                    .fold(wd_path.to_path_buf(), |acc, seg| acc.join(seg));
                if let Ok(meta) = std::fs::symlink_metadata(&p)
                    && !meta.file_type().is_symlink()
                {
                    out.push(OsString::from("--ro-bind"));
                    out.push(p.as_os_str().to_os_string());
                    out.push(p.as_os_str().to_os_string());
                }
            }
        }
        for extra in writable {
            let p = Path::new(extra.as_str());
            if p.exists() {
                out.push(OsString::from("--bind"));
                out.push(OsString::from(extra.as_str()));
                out.push(OsString::from(extra.as_str()));
            }
        }
    }

    out.push(OsString::from("--"));
    out.push(program.to_os_string());
    out.extend(args.iter().cloned());
    Some(out)
}

#[cfg(target_os = "linux")]
mod linux_driver {
    use super::build_bwrap_args;
    use minicoding_core::sandbox::{SandboxDriver, SandboxError, SandboxPolicy, SpawnHandle};
    use std::ffi::OsString;
    use std::process::{Command, Stdio};

    /// 探测当前环境是否可实际运行 `bwrap --unshare-net`（排除受限容器禁止 user namespace 的情况）。
    #[must_use]
    pub fn bwrap_available() -> bool {
        Command::new("bwrap")
            .args(["--unshare-net", "--ro-bind", "/", "/", "--", "/bin/true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Linux `bubblewrap` 沙箱驱动（文件系统只读 + `--unshare-net` 完整断网隔离）。
    pub struct BubblewrapDriver;

    impl BubblewrapDriver {
        #[must_use]
        pub fn new() -> Self {
            Self
        }
    }

    impl Default for BubblewrapDriver {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SandboxDriver for BubblewrapDriver {
        fn apply(
            &self,
            policy: &SandboxPolicy,
            cmd: &mut Command,
        ) -> Result<SpawnHandle, SandboxError> {
            let orig_program = cmd.get_program().to_os_string();
            let orig_args: Vec<OsString> = cmd.get_args().map(ToOwned::to_owned).collect();
            let Some(wrapped_args) = build_bwrap_args(policy, &orig_program, &orig_args) else {
                return Ok(SpawnHandle::default());
            };

            let mut wrapped = Command::new("bwrap");
            wrapped.args(wrapped_args);
            if let Some(dir) = cmd.get_current_dir() {
                wrapped.current_dir(dir);
            }
            let envs: Vec<(OsString, Option<OsString>)> = cmd
                .get_envs()
                .map(|(k, v)| (k.to_os_string(), v.map(ToOwned::to_owned)))
                .collect();
            // C-04: always clear inherited host env so credentials never leak even when caller passed an empty env map.
            wrapped.env_clear();
            if envs.is_empty() {
                for (k, v) in minicoding_core::tool::sanitized_env() {
                    wrapped.env(k, v);
                }
            } else {
                for (k, v_opt) in envs {
                    if let Some(v) = v_opt {
                        wrapped.env(k, v);
                    }
                }
            }
            *cmd = wrapped;
            Ok(SpawnHandle::default())
        }

        fn is_hardened(&self) -> bool {
            true
        }

        fn id(&self) -> &'static str {
            "bubblewrap"
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_driver::{BubblewrapDriver, bwrap_available};

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;

    #[test]
    fn bwrap_args_enforce_unshare_net_and_ro_vcs_overlay() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let git_dir = tmp.path().join(".git");
        let agents_dir = tmp.path().join(".agents");
        let claude_dir = tmp.path().join(".claude");
        let venv_bin = tmp.path().join(".venv").join("bin");
        let nm_bin = tmp.path().join("node_modules").join(".bin");
        std::fs::create_dir(&git_dir).expect("mkdir .git");
        std::fs::create_dir(&agents_dir).expect("mkdir .agents");
        std::fs::create_dir(&claude_dir).expect("mkdir .claude");
        std::fs::create_dir_all(&venv_bin).expect("mkdir .venv/bin");
        std::fs::create_dir_all(&nm_bin).expect("mkdir node_modules/.bin");
        let wd = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");

        let policy = SandboxPolicy::WorkspaceWrite {
            workdir: wd.clone(),
            writable: Vec::new(),
        };
        let args = build_bwrap_args(
            &policy,
            std::ffi::OsStr::new("/bin/sh"),
            &[OsString::from("-c"), OsString::from("echo ok")],
        )
        .expect("args");

        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(rendered.contains(&"--unshare-net".to_string()));
        assert!(rendered.contains(&"--die-with-parent".to_string()));
        assert!(
            rendered
                .windows(3)
                .any(|w| w[0] == "--bind" && w[1] == wd.as_str())
        );
        let git_str = git_dir.to_string_lossy().into_owned();
        assert!(
            rendered
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == git_str),
            "existing .git directory must be overlaid read-only: {rendered:?}"
        );
        for (label, dir) in [
            (".agents", agents_dir),
            (".claude", claude_dir),
            (".venv/bin", venv_bin),
            ("node_modules/.bin", nm_bin),
        ] {
            let dir_str = dir.to_string_lossy().into_owned();
            assert!(
                rendered
                    .windows(3)
                    .any(|w| w[0] == "--ro-bind" && w[1] == dir_str),
                "existing {label} directory must be overlaid read-only: {rendered:?}"
            );
        }
    }

    #[test]
    fn bwrap_skips_external_and_full_access_policies() {
        assert!(
            build_bwrap_args(
                &SandboxPolicy::ExternalSandbox,
                std::ffi::OsStr::new("sh"),
                &[],
            )
            .is_none()
        );
        assert!(
            build_bwrap_args(
                &SandboxPolicy::DangerFullAccess,
                std::ffi::OsStr::new("sh"),
                &[],
            )
            .is_none()
        );
    }
}
