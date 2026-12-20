//! `minicoding doctor --security` 子命令。
//!
//! 自检沙箱驱动类型、硬化状态、VCS 保护、权限配置，输出人类可读报告。
//! 不构建 `Runtime`，仅调用 `minicoding-sandbox` 的探测函数。
//!
//! ## 输出示例
//!
//! ```text
//! minicoding security doctor
//! ─────────────────────────────
//! platform:        linux
//! sandbox driver:  landlock
//! hardened:        yes
//! vcs protected:   .git, .hg, .svn
//! landlock abi:    V3 (Linux 6.2+)
//! ```

use clap::Args;

/// `doctor` 子命令选项。
#[derive(Args, Debug)]
pub struct DoctorCommand {
    /// 仅输出安全自检（沙箱驱动/硬化/VCS 保护）。
    #[arg(long)]
    pub security: bool,
    /// 打印 `config.toml` 的 JSON Schema（Draft 2020-12，供编辑器补全与校验）。
    #[arg(long)]
    pub schema: bool,
}

/// 执行 `doctor` 子命令。
pub fn run_doctor_command(cmd: &DoctorCommand) {
    if cmd.schema {
        let schema = minicoding_core::config::config_json_schema();
        if let Ok(pretty) = serde_json::to_string_pretty(&schema) {
            println!("{pretty}");
        }
        return;
    }
    if cmd.security {
        print_security_report();
    } else {
        println!("minicoding doctor");
        println!("─────────────────────");
        print_security_report();
    }
    print_capabilities();
}

/// 打印编译期启用的能力清单（按 `cfg!(feature = ...)` 实报）。
fn print_capabilities() {
    let mut caps: Vec<&str> = Vec::new();
    if cfg!(feature = "memory") {
        caps.push("memory");
    }
    if cfg!(feature = "hooks") {
        caps.push("hooks");
    }
    if cfg!(feature = "file-undo") {
        caps.push("file-undo");
    }
    if cfg!(feature = "sandbox") {
        caps.push("sandbox");
    }
    if cfg!(feature = "mcp") {
        caps.push("mcp");
    }
    if cfg!(feature = "serve") {
        caps.push("serve");
    }
    if cfg!(feature = "web") {
        caps.push("web");
    }
    if cfg!(feature = "lsp-client") {
        caps.push("lsp-client");
    }
    if cfg!(feature = "extensions") {
        caps.push("extensions");
    }
    if cfg!(feature = "otel") {
        caps.push("otel");
    }
    if cfg!(feature = "sqlite") {
        caps.push("sqlite");
    }
    if cfg!(feature = "tui") {
        caps.push("tui");
    }
    let joined = if caps.is_empty() {
        "(none)".to_string()
    } else {
        caps.join(" ")
    };
    println!("capabilities:    {joined}");
}

/// 打印安全自检报告。
fn print_security_report() {
    let platform = current_platform();

    #[cfg(feature = "sandbox")]
    {
        let kind = minicoding_sandbox::detect_driver_kind();
        let driver = minicoding_sandbox::detect_driver();
        let hardened = driver.is_hardened();

        println!("platform:        {platform}");
        println!("sandbox driver:  {}", kind.as_str());
        println!("hardened:        {}", if hardened { "yes" } else { "no" });

        // VCS 保护目录（应用层 builtin 黑名单补充，见 security.md §3）
        let vcs_dirs = minicoding_sandbox::vcs_protected_dirs(std::path::Path::new("."));
        let vcs_list = vcs_dirs
            .iter()
            .filter_map(|p| p.file_name())
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(", ");
        println!("vcs protected:   {vcs_list}");

        // Landlock 特定信息（仅 Linux）：按实际探测结果报告 ABI 与网络限制可用性（ABI>=4 覆盖 TCP）。
        #[cfg(target_os = "linux")]
        {
            match kind {
                minicoding_sandbox::DriverKind::Landlock => {
                    let abi_str = minicoding_sandbox::linux::probe_fs_abi()
                        .map_or_else(|| "unknown".to_string(), |abi| format!("{abi:?}"));
                    println!("landlock abi:    {abi_str} (probed)");
                    let net = minicoding_sandbox::linux::net_restriction_supported();
                    if net {
                        println!(
                            "net restrict:    tcp-deny (UDP/DNS NOT restricted; seccomp pending)"
                        );
                    } else {
                        println!("net restrict:    unavailable (requires Linux 6.7+)");
                    }
                }
                minicoding_sandbox::DriverKind::Bubblewrap => {
                    println!("bwrap sandbox:   active (--unshare-net + read-only VCS overlay)");
                    println!("net restrict:    namespace-isolated (TCP/UDP/DNS blocked)");
                }
                _ => {
                    println!("landlock abi:    unavailable (kernel < 5.13 or disabled)");
                }
            }
        }

        #[cfg(target_os = "windows")]
        print_windows_security_report(hardened);

        if !hardened {
            println!();
            println!("warning: 沙箱未硬化，副作用工具仅受应用层权限约束（C-22）。");
            println!("         在 CI/容器内可用 --preset external-sandbox 显式声明外部隔离。");
        }
    }

    #[cfg(not(feature = "sandbox"))]
    {
        println!("platform:        {platform}");
        println!("sandbox driver:  (disabled, rebuild with --features sandbox)");
        println!("hardened:        no");
    }
}

/// 打印 Windows 10/11 专属多层沙箱能力与容器/WSL 建议。
#[cfg(all(feature = "sandbox", target_os = "windows"))]
fn print_windows_security_report(hardened: bool) {
    let win_caps = minicoding_sandbox::windows::probe_capabilities();
    println!("job containment: active (64 procs max, 4 GiB memory cap, UI isolated)");
    println!(
        "token hardening: {} (privileges stripped; ReadOnly -> Low Integrity MIC S-1-16-4096)",
        if win_caps.low_integrity_token_active {
            "active"
        } else {
            "inactive"
        }
    );
    println!(
        "win10/11 tiers:  appcontainer={} lpac={} mxc={}",
        if win_caps.appcontainer_available {
            if hardened {
                "active (MINICODING_WINDOWS_APPCONTAINER=1; FS+net isolated)"
            } else {
                "available (set MINICODING_WINDOWS_APPCONTAINER=1 to enable FS+net isolation)"
            }
        } else {
            "no"
        },
        if minicoding_sandbox::windows_appcontainer::lpac_opt_in_enabled() {
            "active (MINICODING_WINDOWS_LPAC=1)"
        } else {
            "available (set MINICODING_WINDOWS_LPAC=1)"
        },
        if win_caps.mxc_available {
            "available"
        } else {
            "no"
        }
    );
    let has_wsl = probe_command_exists("wsl");
    let has_docker = probe_command_exists("docker");
    println!(
        "container/wsl:   wsl={} docker={}",
        if has_wsl { "available" } else { "no" },
        if has_docker { "available" } else { "no" }
    );
    if has_docker || has_wsl {
        println!(
            "recommendation:  for full WorkspaceWrite FS+network isolation, run unattended `minicoding exec` inside Docker/WSL2 with `--sandbox external-sandbox`."
        );
    }
}

/// 当前平台字符串。
fn current_platform() -> &'static str {
    #[cfg(target_os = "linux")]
    {
        "linux"
    }
    #[cfg(target_os = "macos")]
    {
        "macos"
    }
    #[cfg(target_os = "windows")]
    {
        "windows"
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        "unknown"
    }
}

#[cfg(all(feature = "sandbox", target_os = "windows"))]
fn probe_command_exists(program: &str) -> bool {
    std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
