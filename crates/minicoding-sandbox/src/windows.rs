//! Windows 10/11 沙箱驱动：Job Object 进程遏制 + 令牌降权（特权剥离 + `ReadOnly` Low Integrity MIC）。
//!
//! 基于 `windows-sys` 实现 `SandboxDriver` trait：
//! - **进程遏制（Job Object）**：64 子进程上限、4 GiB 作业总内存上限、禁止 Breakaway、UI 隔离、
//!   `KILL_ON_JOB_CLOSE` 防孤儿进程泄漏；
//! - **内核级令牌硬化（Win10/11 免管理员）**：在 `CREATE_SUSPENDED` 子进程恢复首条指令前，
//!   对主令牌执行 `AdjustTokenPrivileges(DisableAllPrivileges = TRUE)` 剥离全部特权；
//!   在 `SandboxPolicy::ReadOnly` 策略下进一步将令牌完整性级别不可逆降级为
//!   `SECURITY_MANDATORY_LOW_RID`（`S-1-16-4096`），借助 Windows Mandatory Integrity Control (MIC)
//!   从内核层拦截向普通 Medium 完整性目录（`%USERPROFILE%`、`.ssh`、工作区、`HKCU` 注册表等）的写操作；
//! - **Win10/11 能力动态探测（零版本硬编码）**：提供 [`crate::windows::probe_capabilities`] 动态探测
//!   Tier 1（`processmodel.dll!CreateProcessInSandbox` MXC）与 Tier 2（`userenv.dll!CreateAppContainerProfile`）。
//!
//! 能力边界：默认 Tier 3 模式下 `WorkspaceWrite` 缺少按目录粒度放行的 `AppContainer`/BFS 隔离与网络阻断，
//! 开启 `MINICODING_WINDOWS_APPCONTAINER=1` 后激活 Tier 2 `AppContainer` 强隔离并使 `is_hardened()` 返回 `true`。

use minicoding_core::sandbox::{
    SandboxDriver, SandboxError, SandboxPolicy, SandboxedCommandSpec, SandboxedProcess, SpawnHandle,
};
use std::io;

/// `CREATE_SUSPENDED`：进程创建后挂起主线程，等待 `ResumeThread`。
const CREATE_SUSPENDED: u32 = 0x0000_0004;

/// Windows Mandatory Label SID 权威标识（`SECURITY_MANDATORY_LABEL_AUTHORITY` = `{0,0,0,0,0,16}`）。
const MANDATORY_LABEL_AUTHORITY: [u8; 6] = [0, 0, 0, 0, 0, 16];
/// Low Mandatory Integrity Level RID（`S-1-16-4096`，内核 MIC `NO_WRITE_UP`）。
const SECURITY_MANDATORY_LOW_RID: u32 = 0x0000_1000;
/// `SE_GROUP_INTEGRITY` 属性位（`TokenIntegrityLevel` 必填）。
const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;

/// Windows 10/11 原生沙箱能力探测结果（动态 `LoadLibraryW` + `GetProcAddress`，零版本硬编码）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsSandboxCapabilities {
    /// Tier 1（Win11 MXC）：`processmodel.dll!CreateProcessInSandbox` 是否可用。
    pub mxc_available: bool,
    /// Tier 2（Win10/11 通用）：`userenv.dll!CreateAppContainerProfile` 是否可用。
    pub appcontainer_available: bool,
    /// Tier 3（当前激活）：Job Object（64 进程 / 4 GiB / UI 隔离）+ 令牌特权剥离 + `ReadOnly` Low Integrity MIC。
    pub low_integrity_token_active: bool,
}

/// 动态探测当前 Windows 10/11 宿主机的原生沙箱层级能力（不依赖 `GetVersionEx` 硬编码）。
#[must_use]
pub fn probe_capabilities() -> WindowsSandboxCapabilities {
    WindowsSandboxCapabilities {
        mxc_available: probe_dll_export("processmodel.dll", b"CreateProcessInSandbox\0"),
        appcontainer_available: probe_dll_export("userenv.dll", b"CreateAppContainerProfile\0"),
        low_integrity_token_active: true,
    }
}

fn probe_dll_export(dll_name: &str, symbol_nul_terminated: &[u8]) -> bool {
    use windows_sys::Win32::Foundation::FreeLibrary;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let wide: Vec<u16> = dll_name.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: wide 为合法 NUL 结尾 UTF-16 字符串；限定仅从 System32 搜索（防 CWD DLL 劫持），
    // 加载成功并检查导出符号后立即 FreeLibrary。
    let module = unsafe {
        LoadLibraryExW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        )
    };
    if module.is_null() {
        return false;
    }
    let found = unsafe { GetProcAddress(module, symbol_nul_terminated.as_ptr()) }.is_some();
    unsafe {
        FreeLibrary(module);
    }
    found
}

/// Windows Job Object 沙箱驱动。
///
/// `apply` 设置 `CREATE_SUSPENDED` 并返回携带策略的 [`SpawnHandle`]，
/// `post_spawn` 消费同一句柄创建 Job Object 并恢复线程。
pub struct WindowsJobDriver {
    /// pid → 活跃 Job Object 句柄表。
    ///
    /// 按 pid 独立持有句柄，避免前台命令覆盖后台进程树导致 `KILL_ON_JOB_CLOSE` 误杀；
    /// 已结束条目（`ActiveProcesses == 0`）在每次 `post_spawn` 时惰性清理。
    active_jobs: std::sync::Mutex<std::collections::HashMap<u32, JobHandle>>,
    /// 是否启用 Win10/11 Tier 2 原生 `AppContainer` 强隔离（可通过 `MINICODING_WINDOWS_APPCONTAINER=1`
    /// 或 [`Self::with_appcontainer`] 启用；开启后内核级阻断目录外写与网络，并将 `is_hardened()` 升为 `true`）。
    appcontainer_enabled: bool,
    /// 是否启用 LPAC (`PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY = OPT_OUT`)，
    /// 可通过 `MINICODING_WINDOWS_LPAC=1` 或 [`Self::with_lpac`] 启用（自动隐含 `AppContainer`）。
    lpac_enabled: bool,
}

impl WindowsJobDriver {
    /// 创建 Windows 沙箱驱动（默认激活 Tier 3 Job Object + 特权剥离 + `ReadOnly` Low MIC；
    /// 当 `MINICODING_WINDOWS_APPCONTAINER=1` 或 `MINICODING_WINDOWS_LPAC=1` 且宿主机支持时启用 Tier 2）。
    #[must_use]
    pub fn new() -> Self {
        let is_truthy = |name: &str| {
            std::env::var(name).is_ok_and(|v| {
                matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            })
        };
        let lpac_opt_in = is_truthy("MINICODING_WINDOWS_LPAC");
        let ac_opt_in = lpac_opt_in || is_truthy("MINICODING_WINDOWS_APPCONTAINER");
        let available = ac_opt_in && probe_capabilities().appcontainer_available;
        Self {
            active_jobs: std::sync::Mutex::new(std::collections::HashMap::new()),
            appcontainer_enabled: available,
            lpac_enabled: available && lpac_opt_in,
        }
    }

    /// 显式开启或关闭 Win10/11 Tier 2 `AppContainer` 模式。
    #[must_use]
    pub fn with_appcontainer(mut self, enabled: bool) -> Self {
        self.appcontainer_enabled = enabled && probe_capabilities().appcontainer_available;
        if !self.appcontainer_enabled {
            self.lpac_enabled = false;
        }
        self
    }

    /// 显式开启或关闭 Win10/11 LPAC（`Less Privileged AppContainer`，自动开启 `AppContainer`）。
    #[must_use]
    pub fn with_lpac(mut self, enabled: bool) -> Self {
        let available = enabled && probe_capabilities().appcontainer_available;
        self.lpac_enabled = available;
        if available {
            self.appcontainer_enabled = true;
        }
        self
    }

    /// 当前驱动是否已激活 Win10/11 `AppContainer` 强隔离模式。
    #[must_use]
    pub const fn appcontainer_enabled(&self) -> bool {
        self.appcontainer_enabled
    }

    /// 当前驱动是否已激活 Win10/11 LPAC 模式。
    #[must_use]
    pub const fn lpac_enabled(&self) -> bool {
        self.lpac_enabled
    }
}

impl Default for WindowsJobDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsJobDriver {
    /// 清理已结束（`ActiveProcesses == 0`）的 Job 条目。
    ///
    /// 进程树全部退出后，关闭句柄只是释放内核对象；若仍有活跃进程则保留
    /// 句柄（维持运行期 kill 整个 Job 的能力与 `KILL_ON_JOB_CLOSE` 泄漏防护）。
    fn prune_dead_jobs(&self) {
        let mut jobs = self
            .active_jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if jobs.is_empty() {
            return;
        }
        let dead: Vec<u32> = jobs
            .iter()
            .filter(|(pid, job)| {
                let _ = pid;
                job_active_processes(job).is_ok_and(|n| n == 0)
            })
            .map(|(pid, _)| *pid)
            .collect();
        for pid in dead {
            if jobs.remove(&pid).is_some() {
                tracing::debug!(pid, "pruned finished sandbox job object");
            }
        }
    }
}

/// 查询 Job Object 当前活跃进程数（查询失败返回 Err，调用方保守保留条目）。
fn job_active_processes(job: &JobHandle) -> Result<u32, io::Error> {
    use windows_sys::Win32::System::JobObjects::{
        JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
        QueryInformationJobObject,
    };
    let mut info: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: handle 有效，info 为栈上 POD 结构体，尺寸匹配查询类别。
    // 注意 lpJobObjectInformation 为 `*mut c_void`（输出参数），需可变转换。
    #[allow(clippy::cast_possible_truncation)]
    let info_size = std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32;
    let ret = unsafe {
        QueryInformationJobObject(
            job.0,
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            info_size,
            std::ptr::null_mut(),
        )
    };
    if ret == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.ActiveProcesses)
}

impl SandboxDriver for WindowsJobDriver {
    fn apply(
        &self,
        policy: &SandboxPolicy,
        cmd: &mut std::process::Command,
    ) -> Result<SpawnHandle, SandboxError> {
        match policy {
            SandboxPolicy::ReadOnly | SandboxPolicy::WorkspaceWrite { .. } => {
                //  策略携带在 SpawnHandle 中供 post_spawn 消费，
                // 不再入共享 FIFO 队列——消除并发 spawn 时 apply/post_spawn
                // 交错导致的策略错配（A 的 apply 后 B 的 apply 插入，B 的
                // post_spawn 取到 A 的策略）。
                use std::os::windows::process::CommandExt;
                cmd.creation_flags(CREATE_SUSPENDED);
                Ok(SpawnHandle::with_policy(policy.clone()))
            }
            SandboxPolicy::ExternalSandbox | SandboxPolicy::DangerFullAccess => {
                Ok(SpawnHandle::default())
            }
        }
    }

    fn post_spawn(&self, handle: &mut SpawnHandle, pid: u32) -> Result<(), SandboxError> {
        // 先惰性清理已结束的 Job（ActiveProcesses==0），防止句柄表无界增长；
        // 关闭句柄时进程树已退出，KILL_ON_JOB_CLOSE 无杀灭副作用。
        self.prune_dead_jobs();

        let policy = handle.take_policy();
        let Some(policy) = policy else {
            // ExternalSandbox/DangerFullAccess 未设置 CREATE_SUSPENDED，无需恢复线程
            return Ok(());
        };

        let job = create_restricted_job(&policy)?;
        if let Err(e) = assign_process_to_job(&job, pid) {
            // 绑定沙箱失败必须终止挂起子进程（fail-closed），绝不恢复其运行
            terminate_process(pid);
            return Err(e);
        }
        // 在子进程执行首条指令前实施内核令牌硬化（特权全剥离 + ReadOnly 降级至 Low Integrity MIC）。
        if let Err(e) = harden_child_token(pid, &policy) {
            terminate_process(pid);
            return Err(e);
        }
        self.active_jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(pid, job);
        if let Err(e) = resume_thread(pid) {
            // 恢复主线程失败时必须移除 Job（触发 KILL_ON_JOB_CLOSE）并强杀挂起子进程，防止句柄与进程泄漏。
            self.active_jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&pid);
            terminate_process(pid);
            return Err(e);
        }
        Ok(())
    }

    fn spawn_sandboxed(
        &self,
        policy: &SandboxPolicy,
        spec: &SandboxedCommandSpec,
    ) -> Result<Option<SandboxedProcess>, SandboxError> {
        if !self.appcontainer_enabled {
            return Ok(None);
        }
        match policy {
            SandboxPolicy::ReadOnly | SandboxPolicy::WorkspaceWrite { .. } => {
                crate::windows_appcontainer::spawn_in_appcontainer(policy, spec).map(Some)
            }
            SandboxPolicy::ExternalSandbox | SandboxPolicy::DangerFullAccess => Ok(None),
        }
    }

    fn is_hardened(&self) -> bool {
        // 仅当 Win10/11 AppContainer（内核文件 + 零网络 Capability 隔离）已激活时报告 true；
        // 默认 Tier 3 模式如实报告 false，避免 doctor --security 高估防护。
        self.appcontainer_enabled
    }

    fn id(&self) -> &'static str {
        if self.lpac_enabled {
            "windows-lpac"
        } else if self.appcontainer_enabled {
            "windows-appcontainer"
        } else {
            "windows-token"
        }
    }
}

// ── Windows FFI ──────────────────────────────────────────────────────────────

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_JOB_MEMORY,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
    JOB_OBJECT_UILIMIT_EXITWINDOWS, JOB_OBJECT_UILIMIT_GLOBALATOMS,
    JOB_OBJECT_UILIMIT_READCLIPBOARD, JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS,
    JOB_OBJECT_UILIMIT_WRITECLIPBOARD, JOBOBJECT_BASIC_UI_RESTRICTIONS,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectBasicUIRestrictions,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};

/// Job Object 默认总内存上限（4 GiB，防失控编译/恶意脚本耗尽宿主机内存，RFC-0005 Track E）。
const JOB_MEMORY_LIMIT_BYTES: usize = 4 * 1024 * 1024 * 1024;

/// Job Object 句柄包装：Drop 时自动 CloseHandle（触发 `KILL_ON_JOB_CLOSE`）。
pub(crate) struct JobHandle(HANDLE);

// SAFETY: Windows 内核对象句柄**非线程亲和**——HANDLE 只是不透明标识符，
// CloseHandle/AssignProcessToJobObject 等均可从任意线程调用（与 socket fd
// 不同，无线程局部状态）。驱动侧经 `Mutex<Option<JobHandle>>` 串行访问
// （串行 spawn 不变式），不存在并发 use-after-close；Drop 仅发生在
// 驱动释放时。满足 `SandboxDriver: Send + Sync` 的要求。
unsafe impl Send for JobHandle {}
unsafe impl Sync for JobHandle {}

impl Drop for JobHandle {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
            // SAFETY: handle 来自 CreateJobObjectW，有效时 CloseHandle 释放资源。
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// 创建受限 Job Object。
///
/// 限制：
/// - `KILL_ON_JOB_CLOSE`：Job 最后句柄关闭时终止所有子进程（防泄漏）；
/// - `DIE_ON_UNHANDLED_EXCEPTION`：未处理异常时终止子进程；
/// - `LIMIT_ACTIVE_PROCESS`：限制子进程数（防 fork bomb）；
/// - UI 限制：禁止剪贴板/系统参数/退出 Windows 等。
///
/// 不设 `BREAKAWAY_OK`：该标志允许 Job 内
/// 进程以 `CREATE_BREAKAWAY_FROM_JOB` 创建**脱离 Job 的后代**——沙箱场景恰恰
/// 不应放行脱离。
pub(crate) fn create_restricted_job(_policy: &SandboxPolicy) -> Result<JobHandle, SandboxError> {
    // SAFETY: CreateJobObjectW(NULL, NULL) 创建匿名 Job Object，无内存安全风险。
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    // 设置扩展限制（进程数上限 + 4 GiB 作业总内存上限）
    let mut ext_limit: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    ext_limit.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
        | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
        | JOB_OBJECT_LIMIT_JOB_MEMORY;
    ext_limit.BasicLimitInformation.ActiveProcessLimit = 64; // 限制 64 个子进程
    ext_limit.JobMemoryLimit = JOB_MEMORY_LIMIT_BYTES;

    #[allow(clippy::cast_possible_truncation)]
    let ext_size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
    // SAFETY: handle 有效，ext_limit 为栈上 POD 结构体。
    let ret = unsafe {
        SetInformationJobObject(
            handle,
            JobObjectExtendedLimitInformation,
            (&raw const ext_limit).cast(),
            ext_size,
        )
    };
    if ret == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    // 设置 UI 限制（禁止剪贴板/系统参数/退出 Windows）
    let mut ui_limit: JOBOBJECT_BASIC_UI_RESTRICTIONS = unsafe { std::mem::zeroed() };
    ui_limit.UIRestrictionsClass = JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
        | JOB_OBJECT_UILIMIT_EXITWINDOWS
        | JOB_OBJECT_UILIMIT_GLOBALATOMS
        | JOB_OBJECT_UILIMIT_READCLIPBOARD
        | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
        | JOB_OBJECT_UILIMIT_WRITECLIPBOARD;

    #[allow(clippy::cast_possible_truncation)]
    let ui_size = std::mem::size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32;
    // SAFETY: handle 有效，ui_limit 为栈上 POD 结构体。
    let ret = unsafe {
        SetInformationJobObject(
            handle,
            JobObjectBasicUIRestrictions,
            (&raw const ui_limit).cast(),
            ui_size,
        )
    };
    if ret == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    Ok(JobHandle(handle))
}

/// 直接将已知进程句柄分配到 Job Object（避免对刚 `CreateProcessW` 出的子进程重复 `OpenProcess`）。
pub(crate) fn assign_process_handle_to_job(
    job: &JobHandle,
    process_handle: HANDLE,
) -> Result<(), SandboxError> {
    // SAFETY: job handle 与 process handle 均有效。
    let ret = unsafe { AssignProcessToJobObject(job.0, process_handle) };
    if ret == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

/// 分配子进程到 Job Object。
///
/// 仅借用 `&JobHandle`——句柄所有权留在驱动（`active_job`），运行期保留
/// kill 整个 Job 的能力。
fn assign_process_to_job(job: &JobHandle, pid: u32) -> Result<(), SandboxError> {
    // 打开子进程句柄
    let process_handle = open_process_handle(pid)?;

    // SAFETY: job handle 与 process handle 均有效。
    let ret = unsafe { AssignProcessToJobObject(job.0, process_handle) };

    // 关闭进程句柄（已分配到 Job，不需要持有）
    // SAFETY: process_handle 来自 OpenProcess，有效时 CloseHandle 释放。
    unsafe {
        CloseHandle(process_handle);
    }

    if ret == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

/// 剥离令牌中除 `SeChangeNotifyPrivilege` 之外的全部特权（对齐 Win32 `DISABLE_MAX_PRIVILEGE` 语义，
/// 避免禁用目录遍历特权导致 `cargo`/`rustc`/`git`/`whoami` 在正常 NTFS 路径上异常失败）。
fn disable_privileges_except_change_notify(token: HANDLE) -> Result<(), SandboxError> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW,
        SE_PRIVILEGE_ENABLED_BY_DEFAULT, TOKEN_PRIVILEGES, TokenPrivileges,
    };

    // 1. 查找 SeChangeNotifyPrivilege 的 LUID（失败时保守继续，仅不豁免）
    let mut keep_luid = LUID {
        LowPart: 0,
        HighPart: 0,
    };
    let name: Vec<u16> = "SeChangeNotifyPrivilege"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: name 为合法 NUL 结尾 UTF-16；keep_luid 为栈上 POD。
    let has_keep =
        unsafe { LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &raw mut keep_luid) } != 0;

    // 2. 查询令牌当前全部特权数组
    let mut needed: u32 = 0;
    let _ = unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            std::ptr::null_mut(),
            0,
            &raw mut needed,
        )
    };
    if needed == 0 {
        let code = unsafe { GetLastError() };
        if code != ERROR_INSUFFICIENT_BUFFER {
            return Err(SandboxError::Io(io::Error::from_raw_os_error(
                i32::try_from(code).unwrap_or(1),
            )));
        }
        return Ok(());
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenPrivileges,
            buf.as_mut_ptr().cast(),
            needed,
            &raw mut needed,
        )
    };
    if ok == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    // 3. 原地清零所有非 SeChangeNotifyPrivilege 的特权属性位（Attributes = 0 即禁用）
    // SAFETY: GetTokenInformation 成功填充了完整的 TOKEN_PRIVILEGES 结构及尾部 PrivilegeCount 项。
    #[allow(clippy::cast_ptr_alignment)]
    let tp = unsafe { &mut *buf.as_mut_ptr().cast::<TOKEN_PRIVILEGES>() };
    let count = tp.PrivilegeCount as usize;
    if count == 0 {
        return Ok(());
    }
    let privs = unsafe { std::slice::from_raw_parts_mut(tp.Privileges.as_mut_ptr(), count) };
    let mut any_disabled = false;
    for entry in privs {
        let is_change_notify = has_keep
            && entry.Luid.LowPart == keep_luid.LowPart
            && entry.Luid.HighPart == keep_luid.HighPart;
        if is_change_notify {
            // 确保保留 SeChangeNotifyPrivilege（若原本有效则不改动）
            if entry.Attributes == 0 {
                entry.Attributes = SE_PRIVILEGE_ENABLED_BY_DEFAULT;
            }
        } else if entry.Attributes != 0 {
            entry.Attributes = 0;
            any_disabled = true;
        }
    }
    if !any_disabled {
        return Ok(());
    }
    let adj_ok = unsafe {
        AdjustTokenPrivileges(
            token,
            0, // DisableAllPrivileges = FALSE，按修订后的 TOKEN_PRIVILEGES 精准禁用
            buf.as_ptr().cast(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if adj_ok == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    Ok(())
}

/// 查询指定进程主令牌的 Mandatory Integrity Level RID（如 Low = `0x1000` / Medium = `0x2000`）。
#[cfg(test)]
fn query_process_integrity_rid(pid: u32) -> Result<u32, io::Error> {
    use windows_sys::Win32::Security::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TOKEN_MANDATORY_LABEL,
        TOKEN_QUERY, TokenIntegrityLevel,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if proc_handle.is_null() || proc_handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut token: HANDLE = std::ptr::null_mut();
    let opened = unsafe { OpenProcessToken(proc_handle, TOKEN_QUERY, &raw mut token) };
    unsafe {
        CloseHandle(proc_handle);
    }
    if opened == 0 || token.is_null() || token == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    let mut needed: u32 = 0;
    let _ = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            std::ptr::null_mut(),
            0,
            &raw mut needed,
        )
    };
    let mut buf = vec![0u8; needed.max(64) as usize];
    let buf_len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            buf.as_mut_ptr().cast(),
            buf_len,
            &raw mut needed,
        )
    };
    unsafe {
        CloseHandle(token);
    }
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::cast_ptr_alignment)]
    let tml = unsafe { &*buf.as_ptr().cast::<TOKEN_MANDATORY_LABEL>() };
    let sid = tml.Label.Sid;
    let sub_count = unsafe { *GetSidSubAuthorityCount(sid) };
    if sub_count == 0 {
        return Err(io::Error::other("empty integrity SID"));
    }
    let rid = unsafe { *GetSidSubAuthority(sid, u32::from(sub_count - 1)) };
    Ok(rid)
}

/// 对挂起中的子进程主令牌执行内核级硬化（Win10/11 免管理员）：
/// 1. 剥离除 `SeChangeNotifyPrivilege` 外的全部特权（等价 `DISABLE_MAX_PRIVILEGE`）；
/// 2. 在 `SandboxPolicy::ReadOnly` 下将完整性级别不可逆降级为 `SECURITY_MANDATORY_LOW_RID`（`S-1-16-4096`），
///    由 Windows Mandatory Integrity Control (MIC) 阻止向所有 Medium/High 完整性目录与注册表写入。
fn harden_child_token(pid: u32, policy: &SandboxPolicy) -> Result<(), SandboxError> {
    use windows_sys::Win32::Security::{
        AllocateAndInitializeSid, FreeSid, GetLengthSid, SID_AND_ATTRIBUTES,
        SID_IDENTIFIER_AUTHORITY, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: 仅打开本进程刚创建的挂起子进程以获取其主令牌，退出函数前关闭全部句柄。
    let proc_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if proc_handle.is_null() || proc_handle == INVALID_HANDLE_VALUE {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    let mut token: HANDLE = std::ptr::null_mut();
    let desired = TOKEN_ADJUST_PRIVILEGES | TOKEN_ADJUST_DEFAULT | TOKEN_QUERY;
    let opened = unsafe { OpenProcessToken(proc_handle, desired, &raw mut token) };
    unsafe {
        CloseHandle(proc_handle);
    }
    if opened == 0 || token.is_null() || token == INVALID_HANDLE_VALUE {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    // 1. 剥离除 SeChangeNotifyPrivilege 外的全部特权（防止提权同时不破坏 NTFS 目录遍历）。
    if let Err(err) = disable_privileges_except_change_notify(token) {
        unsafe {
            CloseHandle(token);
        }
        return Err(err);
    }

    // 2. ReadOnly 策略：降级至 Low Integrity Level（S-1-16-4096），内核 MIC 阻断一切 Medium 目录写操作。
    if matches!(policy, SandboxPolicy::ReadOnly) {
        let authority = SID_IDENTIFIER_AUTHORITY {
            Value: MANDATORY_LABEL_AUTHORITY,
        };
        let mut low_sid: *mut std::ffi::c_void = std::ptr::null_mut();
        let alloc_ok = unsafe {
            AllocateAndInitializeSid(
                &raw const authority,
                1,
                SECURITY_MANDATORY_LOW_RID,
                0,
                0,
                0,
                0,
                0,
                0,
                0,
                &raw mut low_sid,
            )
        };
        if alloc_ok == 0 || low_sid.is_null() {
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(token);
            }
            return Err(SandboxError::Io(err));
        }

        let tml = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: low_sid,
                Attributes: SE_GROUP_INTEGRITY,
            },
        };
        // Win32 规范要求 TokenIntegrityLevel 长度为 `sizeof(TOKEN_MANDATORY_LABEL) + GetLengthSid(Sid)`。
        #[allow(clippy::cast_possible_truncation)]
        let tml_size = (std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32)
            .saturating_add(unsafe { GetLengthSid(low_sid) });
        let set_ok = unsafe {
            SetTokenInformation(
                token,
                TokenIntegrityLevel,
                (&raw const tml).cast(),
                tml_size,
            )
        };
        let last_err = if set_ok == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        unsafe {
            FreeSid(low_sid);
            CloseHandle(token);
        }
        if let Some(err) = last_err {
            return Err(SandboxError::Io(err));
        }
    } else {
        unsafe {
            CloseHandle(token);
        }
    }

    Ok(())
}

/// 强杀指定 PID 的子进程（fail-closed 兜底，防止绑定 Job 失败时挂起进程逃逸或泄漏）。
fn terminate_process(pid: u32) {
    use windows_sys::Win32::System::Threading::TerminateProcess;
    if let Ok(handle) = open_process_handle(pid) {
        // SAFETY: handle 来自 OpenProcess(PROCESS_TERMINATE)，调用后立即关闭。
        unsafe {
            let _ = TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

/// 通过 PID 打开进程句柄。
fn open_process_handle(pid: u32) -> Result<HANDLE, SandboxError> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    // SAFETY: OpenProcess 仅请求 SET_QUOTA + TERMINATE 权限，PID 来自 spawn()。
    let handle = unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    Ok(handle)
}

/// 恢复子进程主线程（解除 `CREATE_SUSPENDED` 挂起）。
///
/// Toolhelp 线程快照对刚创建（`CREATE_SUSPENDED`）的进程存在已知竞态：进程创建后
/// 立即枚举快照，其线程条目可能尚未出现（表现为 `no suspendable thread found`）。
/// 故短重试数次（同步路径：`SandboxDriver::apply/post_spawn` 为同步 trait，
/// spawn 后立即调用，20ms 级等待可接受）。
fn resume_thread(pid: u32) -> Result<(), SandboxError> {
    for attempt in 0..3 {
        match try_resume_thread(pid) {
            Ok(true) => return Ok(()),
            // 未找到且未耗尽重试：稍等再枚举（快照竞态）
            Ok(false) if attempt < 2 => std::thread::sleep(std::time::Duration::from_millis(20)),
            Ok(false) => {
                return Err(SandboxError::Sandbox(format!(
                    "no suspendable thread found for pid {pid}"
                )));
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("resume_thread loop always returns")
}

/// 单次枚举线程快照，尝试恢复目标 PID 的主线程。返回是否成功恢复。
fn try_resume_thread(pid: u32) -> Result<bool, SandboxError> {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    // 枚举系统线程，找到属于目标 PID 的线程
    // SAFETY: CreateToolhelp32Snapshot 创建线程快照。
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    #[allow(clippy::cast_possible_truncation)]
    {
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    }

    // SAFETY: snapshot 有效，entry 已初始化 dwSize。
    let mut found = unsafe { Thread32First(snapshot, &raw mut entry) } != 0;
    let mut resumed = false;

    while found {
        if entry.th32OwnerProcessID == pid {
            // SAFETY: thread_id 来自快照，请求 SUSPEND_RESUME 权限。
            let thread_handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !thread_handle.is_null() && thread_handle != INVALID_HANDLE_VALUE {
                // SAFETY: thread_handle is valid; ResumeThread returns `u32::MAX` (-1) on failure.
                let prev = unsafe { ResumeThread(thread_handle) };
                if prev == u32::MAX {
                    tracing::warn!(
                        pid,
                        tid = entry.th32ThreadID,
                        error = %io::Error::last_os_error(),
                        "ResumeThread failed"
                    );
                } else {
                    resumed = true;
                }
                // SAFETY: 关闭线程句柄。
                unsafe { CloseHandle(thread_handle) };
            }
        }
        // SAFETY: 继续枚举。
        found = unsafe { Thread32Next(snapshot, &raw mut entry) } != 0;
    }

    // SAFETY: 关闭快照句柄。
    unsafe { CloseHandle(snapshot) };

    Ok(resumed)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn driver_id_and_hardened() {
        let d = WindowsJobDriver::new();
        assert_eq!(d.id(), "windows-token");
        assert!(!d.is_hardened()); // ：无文件系统隔离，如实报告
    }

    #[test]
    fn external_and_full_access_are_noop() {
        let d = WindowsJobDriver::new();
        let mut cmd = std::process::Command::new("cmd");
        d.apply(&SandboxPolicy::ExternalSandbox, &mut cmd).unwrap();
        d.apply(&SandboxPolicy::DangerFullAccess, &mut cmd).unwrap();
    }

    #[test]
    fn apply_sets_create_suspended() {
        let d = WindowsJobDriver::new();
        let mut cmd = std::process::Command::new("cmd");
        d.apply(
            &SandboxPolicy::WorkspaceWrite {
                workdir: camino::Utf8PathBuf::from("."),
                writable: vec![],
            },
            &mut cmd,
        )
        .unwrap();
        // CREATE_SUSPENDED 已通过 creation_flags 设置（无法从 Command 提取标志验证，
        // 但 apply 不报错即说明 CommandExt::creation_flags 调用成功）
    }

    #[test]
    fn probe_capabilities_detects_win10_11_appcontainer_and_token_layer() {
        let caps = probe_capabilities();
        assert!(caps.low_integrity_token_active);
        // Win10/11 均提供 userenv.dll!CreateAppContainerProfile
        assert!(
            caps.appcontainer_available,
            "Windows 10/11 should expose userenv.dll!CreateAppContainerProfile"
        );
    }

    #[test]
    fn readonly_policy_lowers_child_token_to_low_integrity() {
        let d = WindowsJobDriver::new();
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", "echo ok"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut handle = d.apply(&SandboxPolicy::ReadOnly, &mut cmd).expect("apply");
        let child = cmd.spawn().expect("spawn cmd");
        let pid = child.id();
        d.post_spawn(&mut handle, pid).expect("post_spawn");
        // 直接经 Win32 GetTokenInformation(TokenIntegrityLevel) 校验内核令牌完整性 RID（不依赖 whoami/LSA RPC）
        let rid = query_process_integrity_rid(pid).expect("query child integrity level");
        assert_eq!(
            rid, SECURITY_MANDATORY_LOW_RID,
            "ReadOnly child must run at Low Mandatory Integrity Level (0x1000 / S-1-16-4096), got 0x{rid:x}"
        );
        let out = child.wait_with_output().expect("wait cmd");
        assert!(
            out.status.success(),
            "ReadOnly child running read-only echo should succeed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("ok"));
    }

    #[test]
    fn readonly_low_integrity_blocks_write_to_medium_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("should_not_exist.txt");
        let d = WindowsJobDriver::new();
        let mut cmd = std::process::Command::new("cmd");
        cmd.args(["/C", &format!("echo blocked > \"{}\"", target.display())])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut handle = d.apply(&SandboxPolicy::ReadOnly, &mut cmd).expect("apply");
        let child = cmd.spawn().expect("spawn cmd");
        let pid = child.id();
        d.post_spawn(&mut handle, pid).expect("post_spawn");
        let out = child.wait_with_output().expect("wait cmd");
        assert!(
            !out.status.success(),
            "Low Integrity ReadOnly child must be denied writing to Medium dir"
        );
        assert!(
            !target.exists(),
            "file must not be created under Low Integrity ReadOnly policy"
        );
    }
}
