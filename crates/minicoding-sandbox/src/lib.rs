//! # minicoding-sandbox
//!
//! OS 级沙箱驱动层（L2）：实现 `minicoding_core::sandbox::SandboxDriver`。
//!
//! ## 平台实现
//!
//! - **Linux**：`landlock`（Landlock LSM，内核 5.13+ 文件系统隔离，6.7+ TCP 限制）、
//!   `bubblewrap`（`bwrap --unshare-net` 命名空间断网与只读 VCS/Harness 覆盖）及可选 `seccomp` feature；
//! - **macOS**：`sandbox_init(3)` Seatbelt 隔离（默认断网、工作区可写 + 宿主机凭证/VCS/Harness 拒写）；
//! - **Windows**：默认 Tier 3（Job Object 64 进程/4 GiB/UI 隔离 + 特权剥离 + `ReadOnly` Low Integrity MIC），
//!   开启 `MINICODING_WINDOWS_APPCONTAINER=1` / `MINICODING_WINDOWS_LPAC=1` 后激活 Tier 2 原生 `AppContainer`/LPAC 强隔离。
//!
//! `detect_driver()` 按目标平台在运行期探测实际可用隔离能力；无内核强隔离时如实报告 `is_hardened() == false`
//! 并提示在容器/WSL 中使用 `ExternalSandbox`（C-22）。
//!
//! 详见 `docs/security.md`。

pub mod bwrap;
mod denial;
mod driver;
mod external;
mod hardening;

/// Linux Landlock 驱动（`probe_fs_abi`/`net_restriction_supported` 供 doctor
/// 如实报告内核实际能力）。
#[cfg(target_os = "linux")]
pub mod linux;

/// seccomp 危险 syscall 拒绝过滤器（feature gate `seccomp`，仅 Linux）。
#[cfg(all(target_os = "linux", feature = "seccomp"))]
mod seccomp;

#[cfg(target_os = "macos")]
mod macos;

/// Windows 10/11 沙箱驱动（Job Object + 受限令牌/Low Integrity MIC + 原生 `AppContainer`）。
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(target_os = "windows")]
pub mod windows_appcontainer;

pub use denial::{DenialDetector, PLATFORM_SIGNATURES, SandboxCircuitBreaker};
pub use driver::{DriverKind, detect_driver, detect_driver_kind};
pub use external::ExternalSandboxDriver;
pub use hardening::{harden_process, vcs_protected_dirs};

/// re-export core 的 trait 与类型，便于调用方单点导入。
pub use minicoding_core::sandbox::{
    BreakerState, DenialMatch, DenialSignature, NoopDriver, SandboxDenialDetector,
    SandboxDenialTracker, SandboxDriver, SandboxError, SandboxPolicy, SpawnHandle,
};
