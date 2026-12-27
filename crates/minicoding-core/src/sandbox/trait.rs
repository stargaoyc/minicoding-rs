//! `SandboxDriver` trait + `SandboxPolicy` + `NoopDriver` 兜底（见 `api.md` §3.9）。
//!
//! M1 仅提供 `NoopDriver`，M4 实现真实 Landlock/Seatbelt 驱动。
//!
//! `SandboxDriver` 是同步 trait（`apply` 在子进程 exec 前同步调用），无需 `BoxFuture`。

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};

/// OS 级沙箱策略（第二道防线）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SandboxPolicy {
    ReadOnly,
    WorkspaceWrite {
        workdir: Utf8PathBuf,
        writable: Vec<Utf8PathBuf>,
    },
    ExternalSandbox,
    DangerFullAccess,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self::WorkspaceWrite {
            workdir: Utf8PathBuf::from("."),
            writable: Vec::new(),
        }
    }
}

impl SandboxPolicy {
    /// 返回策略 preset 标识（会话快照安全上下文持久化用）。
    ///
    /// 只标识 preset 类别（`readonly`/`workspace-write`/`external-sandbox`/
    /// `danger-full-access`），不含参数——`WorkspaceWrite` 的 workdir/writable
    /// 属机器本地路径，不入快照（跨机恢复无意义且泄露目录结构）。恢复侧仅做
    /// 对比告警，preset 变更是进程级启动决策，不做热切换（C-22）。
    #[must_use]
    pub fn preset_tag(&self) -> &'static str {
        match self {
            Self::ReadOnly => "readonly",
            Self::WorkspaceWrite { .. } => "workspace-write",
            Self::ExternalSandbox => "external-sandbox",
            Self::DangerFullAccess => "danger-full-access",
        }
    }

    /// 按会话 workdir 重锚定策略。
    ///
    /// `WorkspaceWrite` 内嵌的 workdir 决定 OS 层沙箱对子进程的可写根——server
    /// 启动时的默认策略绑定服务端默认 workdir，会话创建/恢复/工作区切换若覆盖
    /// 了 workdir 而不同步策略，landlock/Seatbelt 对 `shell.run` 子进程的可写
    /// 根与应用层路径沙箱（C-03，用会话 workdir）失配：自定义目录会话每次写
    /// 文件被内核拒绝，且拒绝计数累积误触发 C-30 熔断。其他策略形态不含
    /// workdir 参数，原样返回。
    #[must_use]
    pub fn with_workdir(&self, workdir: &Utf8PathBuf) -> Self {
        match self {
            Self::WorkspaceWrite { writable, .. } => Self::WorkspaceWrite {
                workdir: workdir.clone(),
                writable: writable.clone(),
            },
            other => other.clone(),
        }
    }
}

/// `apply` → `post_spawn` 关联句柄（修复）。
///
/// 消除 Windows FIFO 队列的策略错配：`apply` 返回本次 spawn 的关联句柄，
/// `post_spawn` 消费**同一句柄**（而非从共享队列按序弹出）——并发 spawn
/// 时 A 的 `apply`/`post_spawn` 与 B 的严格配对，不再可能"A 拿到 B 的策略"。
/// Linux/macOS 返回空句柄（沙箱在 `pre_exec` 内一次性应用，`post_spawn`
/// 为 no-op，句柄无内容）。
#[derive(Debug, Default)]
pub struct SpawnHandle {
    /// Windows：本次 spawn 的策略快照（`post_spawn` 消费）。
    #[cfg(target_os = "windows")]
    policy: Option<SandboxPolicy>,
}

impl SpawnHandle {
    /// Windows 平台：携带策略创建句柄（`apply` 使用）。
    #[cfg(target_os = "windows")]
    #[must_use]
    pub fn with_policy(policy: SandboxPolicy) -> Self {
        Self {
            policy: Some(policy),
        }
    }

    /// 取回策略快照（`post_spawn` 消费后句柄清空）。
    #[cfg(target_os = "windows")]
    pub fn take_policy(&mut self) -> Option<SandboxPolicy> {
        self.policy.take()
    }
}

/// 由沙箱驱动直接启动的隔离进程规格（供 Win10/11 `AppContainer` 等需要自定义 `CreateProcessW` 的后端使用）。
#[derive(Debug, Clone)]
pub struct SandboxedCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub workdir: Utf8PathBuf,
    pub env: std::collections::HashMap<String, String>,
    /// 为 `true` 时保持子进程 `stdin` 写端开启并经 [`SandboxedProcess::stdin`] 返回（如 `git.apply` 喂入 patch）；
    /// 为 `false` 时立即关闭写端实现 EOF（如 `shell.run` 防止交互式命令挂起）。
    pub pipe_stdin: bool,
}

/// 沙箱驱动直接启动的子进程生命周期句柄抽象（跨平台屏蔽 OS 句柄细节）。
pub trait SandboxedChildHandle: Send + Sync {
    /// 子进程 PID。
    fn pid(&self) -> u32;
    /// 阻塞等待子进程退出并返回退出码（供 `tokio::task::spawn_blocking` 调用）。
    ///
    /// # Errors
    /// OS 等待失败时返回 `SandboxError`。
    fn wait_exit_code(&self) -> Result<Option<i32>, SandboxError>;
    /// 强制终止子进程及其所属 Job/进程树。
    ///
    /// # Errors
    /// 终止失败时返回 `SandboxError`。
    fn kill(&self) -> Result<(), SandboxError>;
}

/// 沙箱驱动直接启动的隔离进程（携带可选标准输入管道、标准输出/错误管道与受管生命周期句柄）。
pub struct SandboxedProcess {
    pub pid: u32,
    pub stdin: Option<std::fs::File>,
    pub stdout: Option<std::fs::File>,
    pub stderr: Option<std::fs::File>,
    pub handle: Box<dyn SandboxedChildHandle>,
}

/// 沙箱驱动 trait（同步、`dyn` 兼容）。
///
/// `apply` 在子进程 `exec` 前同步调用，应用内核级限制，并返回关联句柄
/// [`SpawnHandle`]（Windows 携带策略供 `post_spawn` 消费）。
/// `post_spawn` 在 `spawn()` 后调用，供需要 post-spawn 设置的平台（如 Windows
/// Job Object）使用；默认 no-op，Linux/macOS 不需覆写。
pub trait SandboxDriver: Send + Sync {
    /// 在子进程 exec 前应用沙箱策略。
    ///
    /// 调用契约：调用方应在调用 `apply` **之前**设置 `program`、`args`、`current_dir` 与
    /// `env`，在 `apply` **之后**再配置 `stdin`/`stdout`/`stderr`、`kill_on_drop` 与 Unix
    /// 进程组（`setpgid`/`process_group`），以兼容包装型驱动（如 `BubblewrapDriver` 替换 `*cmd`）。
    ///
    /// 返回 [`SpawnHandle`]：Linux/macOS 为空句柄；Windows 携带策略快照
    /// 供随后的 [`Self::post_spawn`] 消费（替代 FIFO 队列，
    /// 消除并发 spawn 策略错配）。
    ///
    /// # Errors
    /// 沙箱策略应用失败（如内核限制不可用、IO 失败）时返回 `SandboxError`。
    fn apply(
        &self,
        policy: &SandboxPolicy,
        cmd: &mut std::process::Command,
    ) -> Result<SpawnHandle, SandboxError>;

    /// 当前平台是否原生支持硬隔离。
    fn is_hardened(&self) -> bool;

    /// 平台名。
    fn id(&self) -> &'static str;

    /// 在 `spawn()` 后调用，供需要 post-spawn 设置的平台使用。
    ///
    /// 消费 [`Self::apply`] 返回的关联句柄（Windows Job Object 驱动在此创建
    /// Job Object、分配子进程、恢复线程）。Linux/macOS 不需覆写（沙箱在
    /// `pre_exec` 内一次性应用完成），句柄为空。
    ///
    /// # Errors
    /// post-spawn 设置失败（如 Job Object 创建/分配失败）时返回 `SandboxError`。
    fn post_spawn(&self, _handle: &mut SpawnHandle, _pid: u32) -> Result<(), SandboxError> {
        Ok(())
    }

    /// 可选：直接以平台原生隔离原语启动子进程（如 Win10/11 `AppContainer` `CreateProcessW` + `STARTUPINFOEXW`）。
    ///
    /// 返回 `Ok(None)` 表示交由调用方走常规 `apply` → `Command::spawn` → `post_spawn` 流程；
    /// Linux/macOS/Noop 驱动均无需覆写。
    ///
    /// # Errors
    /// 原生沙箱启动失败时返回 `SandboxError`（fail-closed）。
    fn spawn_sandboxed(
        &self,
        _policy: &SandboxPolicy,
        _spec: &SandboxedCommandSpec,
    ) -> Result<Option<SandboxedProcess>, SandboxError> {
        Ok(None)
    }
}

/// 沙箱拒绝类型（结构化事实）。
///
/// 由 denial 签名检测（`DenialMatch.kind`）与路径沙箱（C-03）共同产出，
/// 经 `ToolResultMeta.sandbox_denied` 透传到各协议层，前端渲染"沙箱拒绝"卡片。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SandboxDenyKind {
    /// 路径越界（C-03，`path_sandbox` 产出）。
    PathEscape {
        attempted: String,
        allowed_root: String,
    },
    /// seccomp/EPERM 等系统调用被内核拒绝。
    SyscallBlocked { syscall: String },
    /// landlock/Seatbelt 写路径被拒。
    WriteForbidden { path: String },
    /// 资源配额（超时/内存/输出上限）。
    ResourceLimit { limit: String },
    /// macOS/Windows 兜底（签名成熟度不足，避免误判）。
    External,
}

/// 沙箱错误。
#[derive(thiserror::Error, Debug)]
pub enum SandboxError {
    #[error("sandbox: {0}")]
    Sandbox(String),
    #[error("sandbox denied ({kind:?}): {detail}")]
    Denied {
        kind: SandboxDenyKind,
        detail: String,
        stderr_tail: String,
    },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// 无操作驱动（兜底，未启用 sandbox feature 时使用）。
pub struct NoopDriver;

impl SandboxDriver for NoopDriver {
    fn apply(
        &self,
        _policy: &SandboxPolicy,
        _cmd: &mut std::process::Command,
    ) -> Result<SpawnHandle, SandboxError> {
        Ok(SpawnHandle::default())
    }

    fn is_hardened(&self) -> bool {
        false
    }

    fn id(&self) -> &'static str {
        "noop"
    }
}

#[cfg(test)]
mod tests {
    //! `SandboxPolicy` 默认值、`NoopDriver` 与 `SandboxError` 测试（覆盖率补全）。

    use super::*;

    #[test]
    fn sandbox_policy_default_is_workspace_write_dot() {
        let p = SandboxPolicy::default();
        match p {
            SandboxPolicy::WorkspaceWrite { workdir, writable } => {
                assert_eq!(workdir, camino::Utf8PathBuf::from("."));
                assert!(writable.is_empty(), "expected empty: writable");
            }
            other => panic!("expected WorkspaceWrite, got {other:?}"),
        }
    }

    #[test]
    fn sandbox_policy_serde_roundtrip() {
        let p = SandboxPolicy::ReadOnly;
        let json = serde_json::to_string(&p).expect("serialize");
        assert!(json.contains("\"kind\":\"read_only\""));
        let decoded: SandboxPolicy = serde_json::from_str(&json).expect("deserialize");
        assert!(matches!(decoded, SandboxPolicy::ReadOnly));

        let p = SandboxPolicy::WorkspaceWrite {
            workdir: camino::Utf8PathBuf::from("/tmp/proj"),
            writable: vec![camino::Utf8PathBuf::from("/tmp")],
        };
        let json = serde_json::to_string(&p).expect("serialize");
        assert!(json.contains("\"kind\":\"workspace_write\""));
        let decoded: SandboxPolicy = serde_json::from_str(&json).expect("deserialize");
        match decoded {
            SandboxPolicy::WorkspaceWrite { workdir, writable } => {
                assert_eq!(workdir, camino::Utf8PathBuf::from("/tmp/proj"));
                assert_eq!(writable.len(), 1);
            }
            other => panic!("expected WorkspaceWrite, got {other:?}"),
        }
    }

    #[test]
    fn sandbox_policy_serde_external_sandbox_and_danger() {
        let p = SandboxPolicy::ExternalSandbox;
        let json = serde_json::to_string(&p).expect("serialize");
        assert!(json.contains("\"kind\":\"external_sandbox\""));

        let p = SandboxPolicy::DangerFullAccess;
        let json = serde_json::to_string(&p).expect("serialize");
        assert!(json.contains("\"kind\":\"danger_full_access\""));
    }

    #[test]
    fn sandbox_policy_preset_tag_covers_all_variants() {
        // preset 标识与快照持久化约定一致（不含参数）
        assert_eq!(SandboxPolicy::ReadOnly.preset_tag(), "readonly");
        assert_eq!(
            SandboxPolicy::WorkspaceWrite {
                workdir: camino::Utf8PathBuf::from("."),
                writable: Vec::new(),
            }
            .preset_tag(),
            "workspace-write"
        );
        assert_eq!(
            SandboxPolicy::ExternalSandbox.preset_tag(),
            "external-sandbox"
        );
        assert_eq!(
            SandboxPolicy::DangerFullAccess.preset_tag(),
            "danger-full-access"
        );
    }

    #[test]
    fn sandbox_policy_with_workdir_reanchors_workspace_write() {
        // 自定义 workdir 会话/工作区切换必须
        // 重锚定 OS 沙箱可写根，否则 landlock/Seatbelt 与 C-03 应用层失配。
        let p = SandboxPolicy::WorkspaceWrite {
            workdir: camino::Utf8PathBuf::from("/server/default"),
            writable: vec![camino::Utf8PathBuf::from("/server/default/tmp")],
        };
        let reanchored = p.with_workdir(&camino::Utf8PathBuf::from("/project/custom"));
        match reanchored {
            SandboxPolicy::WorkspaceWrite { workdir, writable } => {
                assert_eq!(workdir, camino::Utf8PathBuf::from("/project/custom"));
                assert_eq!(writable.len(), 1, "writable 列表应保留");
            }
            other => panic!("expected WorkspaceWrite, got {other:?}"),
        }
        // 非 WorkspaceWrite 形态原样返回
        assert!(matches!(
            SandboxPolicy::ReadOnly.with_workdir(&camino::Utf8PathBuf::from("/x")),
            SandboxPolicy::ReadOnly
        ));
        assert!(matches!(
            SandboxPolicy::DangerFullAccess.with_workdir(&camino::Utf8PathBuf::from("/x")),
            SandboxPolicy::DangerFullAccess
        ));
    }

    #[test]
    fn noop_driver_apply_returns_ok() {
        let driver = NoopDriver;
        let mut cmd = std::process::Command::new("echo");
        let policy = SandboxPolicy::default();
        let mut handle = driver.apply(&policy, &mut cmd).expect("noop apply ok");
        let result = driver.post_spawn(&mut handle, 12345);
        assert!(result.is_ok());
    }

    #[test]
    fn noop_driver_is_not_hardened_and_has_id_noop() {
        let driver = NoopDriver;
        assert!(!driver.is_hardened());
        assert_eq!(driver.id(), "noop");
    }

    #[test]
    fn noop_driver_post_spawn_default_is_ok() {
        let driver = NoopDriver;
        // 默认实现的 `post_spawn` 应返回 Ok
        let result = driver.post_spawn(&mut SpawnHandle::default(), 12345);
        assert!(result.is_ok());
    }

    #[test]
    fn sandbox_error_display_sandbox() {
        let e = SandboxError::Sandbox("kernel not supported".to_string());
        assert_eq!(e.to_string(), "sandbox: kernel not supported");
    }

    #[test]
    fn sandbox_error_display_io() {
        let e = SandboxError::Io(std::io::Error::other("disk full"));
        let s = e.to_string();
        assert!(s.starts_with("io:"));
        assert!(s.contains("disk full"));
    }

    #[test]
    fn sandbox_error_from_io() {
        let io_err = std::io::Error::other("test");
        let sandbox_err: SandboxError = io_err.into();
        assert!(matches!(sandbox_err, SandboxError::Io(_)));
    }
}
