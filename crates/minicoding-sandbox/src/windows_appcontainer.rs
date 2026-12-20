//! Windows 10/11 原生 Tier 2 `AppContainer` 隔离引擎（零 Docker、零 WSL、无需管理员，RFC-0006 Track 1）。
//!
//! 实现原理：
//! 1. 通过 `LoadLibraryExW("userenv.dll", LOAD_LIBRARY_SEARCH_SYSTEM32)` 动态解析
//!    `CreateAppContainerProfile` / `DeriveAppContainerSidFromAppContainerName` / `DeleteAppContainerProfile`；
//! 2. 按 `workdir` SHA-256 派生可复用的稳定 `AppContainer` Profile SID（零网络 Capability，内核自动断网）；
//! 3. 仅对策略允许的目录（`ReadOnly` → workdir RX；`WorkspaceWrite` → workdir/writable RWX）授予作用域 NTFS ACE
//!    并按 `(profile, dir, write)` 进程内去重缓存，绝不污染 `%USERPROFILE%`；
//! 4. 以 `STARTUPINFOEXW` (`PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`, `CapabilityCount = 0`)
//!    及 `CREATE_SUSPENDED | EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT`
//!    拉起子进程，并叠加现有 Job Object（64 进程 / 4 GiB / UI 隔离 / `KILL_ON_JOB_CLOSE`）后恢复主线程。

use crate::windows::{JobHandle, assign_process_handle_to_job, create_restricted_job};
use camino::Utf8Path;
use minicoding_core::sandbox::{
    SandboxError, SandboxPolicy, SandboxedChildHandle, SandboxedCommandSpec, SandboxedProcess,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::fmt::Write as _;
use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;
use std::path::Path;
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, FreeLibrary, HANDLE, HANDLE_FLAG_INHERIT, HMODULE,
    INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GRANT_ACCESS, GetNamedSecurityInfoW, SE_FILE_OBJECT, SetEntriesInAclW,
    SetNamedSecurityInfoW, TRUSTEE_IS_SID, TRUSTEE_IS_UNKNOWN, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, FreeSid, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    SECURITY_CAPABILITIES, SUB_CONTAINERS_AND_OBJECTS_INHERIT,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
    InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
    PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)` (`0x8007_00B7`).
const HRESULT_ALREADY_EXISTS: i32 = -2_147_024_713;
/// `PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY` (`ProcThreadAttributeValue(15, FALSE, TRUE, FALSE)`).
const PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY: usize = 0x0002_000F;
/// 退出 `ALL APPLICATION PACKAGES` (S-1-15-2-1) 宽泛授权，启用 LPAC (Less Privileged `AppContainer`).
const PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT: u32 = 1;
/// NTFS 只读 + 执行访问掩码（`FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`）。
const NTFS_READ_EXEC_MASK: u32 = 0x0012_00A9;
/// NTFS 读写 + 执行 + 删除访问掩码（`FILE_GENERIC_READ | FILE_GENERIC_WRITE | FILE_GENERIC_EXECUTE | DELETE`）。
const NTFS_RWX_MASK: u32 = 0x0013_01BF;

type CreateAppContainerProfileFn = unsafe extern "system" fn(
    psz_app_container_name: *const u16,
    psz_display_name: *const u16,
    psz_description: *const u16,
    p_capabilities: *const c_void,
    dw_capability_count: u32,
    pp_sid_app_container_sid: *mut *mut c_void,
) -> i32;

type DeriveAppContainerSidFn = unsafe extern "system" fn(
    psz_app_container_name: *const u16,
    ppsid_app_container_sid: *mut *mut c_void,
) -> i32;

#[cfg(test)]
type DeleteAppContainerProfileFn =
    unsafe extern "system" fn(psz_app_container_name: *const u16) -> i32;

struct UserenvApi {
    module: HMODULE,
    create_profile: CreateAppContainerProfileFn,
    derive_sid: DeriveAppContainerSidFn,
    #[cfg(test)]
    delete_profile: DeleteAppContainerProfileFn,
}

impl UserenvApi {
    fn load() -> Result<Self, SandboxError> {
        let wide = to_wide("userenv.dll");
        // SAFETY: 仅从 System32 加载系统 DLL，杜绝工作目录 DLL 劫持。
        let module = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(SandboxError::Sandbox(
                "userenv.dll unavailable for AppContainer".into(),
            ));
        }
        // SAFETY: 导出名均为合法 NUL 结尾 ASCII 符号名；签名与 Win32 userenv.h 一致。
        let create_ptr =
            unsafe { GetProcAddress(module, c"CreateAppContainerProfile".as_ptr().cast()) };
        let derive_ptr = unsafe {
            GetProcAddress(
                module,
                c"DeriveAppContainerSidFromAppContainerName".as_ptr().cast(),
            )
        };
        #[cfg(test)]
        let delete_ptr =
            unsafe { GetProcAddress(module, c"DeleteAppContainerProfile".as_ptr().cast()) };
        let (Some(c_fn), Some(d_fn)) = (create_ptr, derive_ptr) else {
            unsafe {
                FreeLibrary(module);
            }
            return Err(SandboxError::Sandbox(
                "AppContainer exports missing in userenv.dll".into(),
            ));
        };
        #[cfg(test)]
        let Some(del_fn) = delete_ptr else {
            unsafe {
                FreeLibrary(module);
            }
            return Err(SandboxError::Sandbox(
                "DeleteAppContainerProfile export missing in userenv.dll".into(),
            ));
        };
        Ok(Self {
            module,
            // SAFETY: FARPROC 转换为精确匹配的 stdcall/system 函数指针。
            create_profile: unsafe {
                std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    CreateAppContainerProfileFn,
                >(c_fn)
            },
            derive_sid: unsafe {
                std::mem::transmute::<unsafe extern "system" fn() -> isize, DeriveAppContainerSidFn>(
                    d_fn,
                )
            },
            #[cfg(test)]
            delete_profile: unsafe {
                std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    DeleteAppContainerProfileFn,
                >(del_fn)
            },
        })
    }

    fn ensure_profile_sid(&self, profile_name: &str) -> Result<SidGuard, SandboxError> {
        let name_w = to_wide(profile_name);
        let display_w = to_wide("minicoding sandbox");
        let desc_w = to_wide("minicoding isolated workspace AppContainer");
        let mut sid: *mut c_void = std::ptr::null_mut();
        // SAFETY: 传入有效 NUL 结尾 UTF-16 参数，零 Capability（默认内核断网）。
        let hr = unsafe {
            (self.create_profile)(
                name_w.as_ptr(),
                display_w.as_ptr(),
                desc_w.as_ptr(),
                std::ptr::null(),
                0,
                &raw mut sid,
            )
        };
        if hr == 0 && !sid.is_null() {
            return Ok(SidGuard(sid));
        }
        if hr == HRESULT_ALREADY_EXISTS {
            let hr2 = unsafe { (self.derive_sid)(name_w.as_ptr(), &raw mut sid) };
            if hr2 == 0 && !sid.is_null() {
                return Ok(SidGuard(sid));
            }
            return Err(SandboxError::Sandbox(format!(
                "DeriveAppContainerSidFromAppContainerName failed: HRESULT 0x{hr2:08x}"
            )));
        }
        Err(SandboxError::Sandbox(format!(
            "CreateAppContainerProfile failed: HRESULT 0x{hr:08x}"
        )))
    }

    #[cfg(test)]
    fn delete_profile(&self, profile_name: &str) {
        let name_w = to_wide(profile_name);
        unsafe {
            let _ = (self.delete_profile)(name_w.as_ptr());
        }
    }
}

impl Drop for UserenvApi {
    fn drop(&mut self) {
        if !self.module.is_null() {
            unsafe {
                FreeLibrary(self.module);
            }
        }
    }
}

struct SidGuard(*mut c_void);

impl Drop for SidGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                FreeSid(self.0);
            }
        }
    }
}

struct RawHandleGuard(HANDLE);

impl RawHandleGuard {
    fn into_raw(mut self) -> HANDLE {
        let h = self.0;
        self.0 = std::ptr::null_mut();
        h
    }
}

impl Drop for RawHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// 进程句柄包装（`Send + Sync`：Windows 内核句柄非线程亲和）。
struct ProcessHandle(HANDLE);
unsafe impl Send for ProcessHandle {}
unsafe impl Sync for ProcessHandle {}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct AppContainerChildHandle {
    pid: u32,
    process: ProcessHandle,
    _job: JobHandle,
}

impl SandboxedChildHandle for AppContainerChildHandle {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn wait_exit_code(&self) -> Result<Option<i32>, SandboxError> {
        // SAFETY: self.process.0 来自 CreateProcessW，对象存活至结构体 Drop。
        let wait_res = unsafe { WaitForSingleObject(self.process.0, INFINITE) };
        if wait_res != WAIT_OBJECT_0 {
            return Err(SandboxError::Io(io::Error::last_os_error()));
        }
        let mut code: u32 = 0;
        let ok = unsafe { GetExitCodeProcess(self.process.0, &raw mut code) };
        if ok == 0 {
            return Err(SandboxError::Io(io::Error::last_os_error()));
        }
        #[allow(clippy::cast_possible_wrap)]
        Ok(Some(code as i32))
    }

    fn kill(&self) -> Result<(), SandboxError> {
        let ok = unsafe { TerminateProcess(self.process.0, 1) };
        if ok == 0 {
            // 进程可能已先一步自然退出，忽略失败但返回 Ok 保持幂等
            tracing::debug!(
                pid = self.pid,
                "TerminateProcess returned 0 (likely exited)"
            );
        }
        Ok(())
    }
}

struct AttrListGuard(LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for AttrListGuard {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

/// 缓存已授 ACE 的 `(profile_name, canonical_dir, writable)` 组合，避免重复遍历 NTFS ACL。
static GRANTED_ACES: std::sync::LazyLock<Mutex<HashSet<(String, String, bool)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// 按工作目录生成稳定的 `AppContainer` Profile 名称（`minicoding.ac.<16-hex>`）。
#[must_use]
pub fn profile_name_for_workdir(workdir: &Utf8Path) -> String {
    let canon = std::fs::canonicalize(workdir.as_std_path())
        .ok()
        .map_or_else(
            || workdir.as_str().to_ascii_lowercase(),
            |p| p.to_string_lossy().to_ascii_lowercase(),
        );
    let digest = Sha256::digest(canon.as_bytes());
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        let _ = write!(hex, "{b:02x}");
    }
    format!("minicoding.ac.{hex}")
}

/// 在 Win10/11 `AppContainer` 内启动隔离进程（零网络 Capability + 作用域 NTFS ACE + Job Object）。
///
/// # Errors
/// Profile 创建、ACE 授权、管道构造、进程启动或 Job 绑定失败时返回 `SandboxError`。
pub fn spawn_in_appcontainer(
    policy: &SandboxPolicy,
    spec: &SandboxedCommandSpec,
) -> Result<SandboxedProcess, SandboxError> {
    let profile_name = profile_name_for_workdir(&spec.workdir);
    spawn_in_named_appcontainer(&profile_name, policy, spec)
}

#[allow(clippy::too_many_lines)]
fn spawn_in_named_appcontainer(
    profile_name: &str,
    policy: &SandboxPolicy,
    spec: &SandboxedCommandSpec,
) -> Result<SandboxedProcess, SandboxError> {
    let api = UserenvApi::load()?;
    let sid = api.ensure_profile_sid(profile_name)?;

    // 1. 仅按策略精确授予目录 ACE，绝不触碰用户主目录。
    match policy {
        SandboxPolicy::ReadOnly => {
            if spec.workdir.as_std_path().exists() {
                grant_dir_ace_cached(profile_name, spec.workdir.as_std_path(), sid.0, false)?;
            }
        }
        SandboxPolicy::WorkspaceWrite { workdir, writable } => {
            if workdir.as_std_path().exists() {
                grant_dir_ace_cached(profile_name, workdir.as_std_path(), sid.0, true)?;
            }
            for extra in writable {
                if extra.as_std_path().exists() {
                    grant_dir_ace_cached(profile_name, extra.as_std_path(), sid.0, true)?;
                }
            }
        }
        SandboxPolicy::ExternalSandbox | SandboxPolicy::DangerFullAccess => {
            return Err(SandboxError::Sandbox(
                "AppContainer only applies to ReadOnly or WorkspaceWrite policies".into(),
            ));
        }
    }

    // 1b. 工具链只读目录策略（借鉴 Chromium / Codex）：仅对不含凭证的安全工具链子目录授只读 ACE
    //     （如 `.rustup/toolchains`、`.cargo/bin`、`.cargo/registry`），跳过 `.cargo` 根目录防泄露 `credentials.toml`。
    //     属 best-effort（系统级目录无修改 ACL 权限时静默跳过，不阻断启动）。
    for tool_dir in discover_safe_toolchain_ro_dirs() {
        if let Err(e) = grant_dir_ace_cached(profile_name, &tool_dir, sid.0, false) {
            tracing::debug!(dir = %tool_dir.display(), error = %e, "skip toolchain RO ACE grant");
        }
    }

    // 2. 构造标准管道（stdin 立即关闭写端实现 EOF；仅子进程端标记可继承）。
    let (stdin_read, stdin_write_eof) = create_pipe_pair(false)?;
    drop(stdin_write_eof);
    let (stdout_read, stdout_write) = create_pipe_pair(true)?;
    let (stderr_read, stderr_write) = create_pipe_pair(true)?;

    // 3. 构造多属性 STARTUPINFOEXW：
    //    - `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`（`AppContainer` SID + 零网络 Capability）；
    //    - `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`（仅允许子进程继承 3 个标准管道，杜绝并发线程句柄泄漏）；
    //    - 可选 LPAC（`MINICODING_WINDOWS_LPAC=1`）：附加 `PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY`
    //      剥离宽泛的 `ALL APPLICATION PACKAGES` SID，实现更紧的 Less Privileged `AppContainer`。
    let lpac_enabled = lpac_opt_in_enabled();
    let attr_count: u32 = if lpac_enabled { 3 } else { 2 };
    let mut attr_size: usize = 0;
    unsafe {
        InitializeProcThreadAttributeList(std::ptr::null_mut(), attr_count, 0, &raw mut attr_size);
    }
    if attr_size == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    let word_len = attr_size.div_ceil(std::mem::size_of::<usize>());
    let mut attr_buf = vec![0usize; word_len];
    let attr_list: LPPROC_THREAD_ATTRIBUTE_LIST = attr_buf.as_mut_ptr().cast();
    let init_ok =
        unsafe { InitializeProcThreadAttributeList(attr_list, attr_count, 0, &raw mut attr_size) };
    if init_ok == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    // 重要：所有传入 `UpdateProcThreadAttribute` 的栈对象均早于 `_attr_guard` 声明，
    // 保证逆序 Drop 时先 `DeleteProcThreadAttributeList` 再释放这些缓冲区。
    let sec_caps = SECURITY_CAPABILITIES {
        AppContainerSid: sid.0,
        Capabilities: std::ptr::null_mut(),
        CapabilityCount: 0, // 零 Capability：内核阻断出站/入站网络
        Reserved: 0,
    };
    let mut inherited_handles: [HANDLE; 3] = [stdin_read.0, stdout_write.0, stderr_write.0];
    let lpac_policy: u32 = PROCESS_CREATION_ALL_APPLICATION_PACKAGES_OPT_OUT;
    let _attr_guard = AttrListGuard(attr_list);

    let upd_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES as usize,
            (&raw const sec_caps).cast(),
            std::mem::size_of::<SECURITY_CAPABILITIES>(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if upd_ok == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    let handle_list_ok = unsafe {
        UpdateProcThreadAttribute(
            attr_list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherited_handles.as_mut_ptr().cast(),
            std::mem::size_of_val(&inherited_handles),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if handle_list_ok == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }

    if lpac_enabled {
        let lpac_ok = unsafe {
            UpdateProcThreadAttribute(
                attr_list,
                0,
                PROC_THREAD_ATTRIBUTE_ALL_APPLICATION_PACKAGES_POLICY,
                (&raw const lpac_policy).cast(),
                std::mem::size_of::<u32>(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if lpac_ok == 0 {
            return Err(SandboxError::Io(io::Error::last_os_error()));
        }
    }

    let mut si: STARTUPINFOEXW = unsafe { std::mem::zeroed() };
    #[allow(clippy::cast_possible_truncation)]
    {
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
    }
    si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    si.StartupInfo.hStdInput = stdin_read.0;
    si.StartupInfo.hStdOutput = stdout_write.0;
    si.StartupInfo.hStdError = stderr_write.0;
    si.lpAttributeList = attr_list;

    let mut cmdline = to_wide(&build_windows_command_line(&spec.program, &spec.args));
    let effective_env = prepare_appcontainer_env(&spec.env);
    let mut env_block = build_unicode_env_block(&effective_env);
    let cwd_w = to_wide(spec.workdir.as_str());
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let flags = EXTENDED_STARTUPINFO_PRESENT
        | CREATE_SUSPENDED
        | CREATE_NO_WINDOW
        | CREATE_UNICODE_ENVIRONMENT;

    // SAFETY: 所有缓冲区（含 sec_caps 与 inherited_handles）在 CreateProcessW 返回及 AttrListGuard 销毁前保持有效。
    let created = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // bInheritHandles = TRUE（受 PROC_THREAD_ATTRIBUTE_HANDLE_LIST 严格限定为 3 个标准管道）
            flags,
            env_block.as_mut_ptr().cast(),
            cwd_w.as_ptr(),
            (&raw const si.StartupInfo).cast(),
            &raw mut pi,
        )
    };
    // 必须在关闭管道句柄之前立即捕获 LastError，避免后续 CloseHandle 覆盖错误码。
    let create_err = if created == 0 {
        Some(io::Error::last_os_error())
    } else {
        None
    };

    // 无论成功与否立即关闭父进程持有的子端句柄，避免读取管道永不 EOF。
    drop(stdin_read);
    drop(stdout_write);
    drop(stderr_write);

    if let Some(err) = create_err {
        return Err(SandboxError::Io(err));
    }

    let proc_handle = ProcessHandle(pi.hProcess);
    let thread_guard = RawHandleGuard(pi.hThread);
    let pid = pi.dwProcessId;

    // 4. 绑定现有受限 Job Object（64 进程 / 4 GiB / UI 隔离 / KILL_ON_JOB_CLOSE），失败 fail-closed 强杀。
    let job = match create_restricted_job(policy) {
        Ok(j) => j,
        Err(e) => {
            unsafe {
                let _ = TerminateProcess(proc_handle.0, 1);
            }
            return Err(e);
        }
    };
    if let Err(e) = assign_process_handle_to_job(&job, proc_handle.0) {
        unsafe {
            let _ = TerminateProcess(proc_handle.0, 1);
        }
        return Err(e);
    }

    // 5. 恢复子进程主线程。
    let prev = unsafe { ResumeThread(thread_guard.0) };
    drop(thread_guard);
    if prev == u32::MAX {
        let err = io::Error::last_os_error();
        unsafe {
            let _ = TerminateProcess(proc_handle.0, 1);
        }
        return Err(SandboxError::Io(err));
    }

    // SAFETY: stdout_read / stderr_read 为有效的独占 OS 管道读端句柄。
    let stdout_file = unsafe { File::from_raw_handle(stdout_read.into_raw().cast()) };
    let stderr_file = unsafe { File::from_raw_handle(stderr_read.into_raw().cast()) };

    Ok(SandboxedProcess {
        pid,
        stdout: Some(stdout_file),
        stderr: Some(stderr_file),
        handle: Box::new(AppContainerChildHandle {
            pid,
            process: proc_handle,
            _job: job,
        }),
    })
}

fn grant_dir_ace_cached(
    profile_name: &str,
    dir: &Path,
    sid: *mut c_void,
    writable: bool,
) -> Result<(), SandboxError> {
    let key_dir = std::fs::canonicalize(dir)
        .unwrap_or_else(|_| dir.to_path_buf())
        .to_string_lossy()
        .to_ascii_lowercase();
    let cache_key = (profile_name.to_string(), key_dir, writable);
    if GRANTED_ACES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&cache_key)
    {
        return Ok(());
    }

    let mut path_w = to_wide(&dir.to_string_lossy());
    let mut old_dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let get_err = unsafe {
        GetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &raw mut old_dacl,
            std::ptr::null_mut(),
            &raw mut sd,
        )
    };
    if get_err != ERROR_SUCCESS {
        return Err(SandboxError::Io(io::Error::from_raw_os_error(
            i32::try_from(get_err).unwrap_or(1),
        )));
    }

    let ea = EXPLICIT_ACCESS_W {
        grfAccessPermissions: if writable {
            NTFS_RWX_MASK
        } else {
            NTFS_READ_EXEC_MASK
        },
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: 0,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_UNKNOWN,
            ptstrName: sid.cast(),
        },
    };
    let mut new_dacl: *mut ACL = std::ptr::null_mut();
    let set_acl_err = unsafe { SetEntriesInAclW(1, &raw const ea, old_dacl, &raw mut new_dacl) };
    if set_acl_err != ERROR_SUCCESS {
        if !sd.is_null() {
            unsafe {
                LocalFree(sd);
            }
        }
        return Err(SandboxError::Io(io::Error::from_raw_os_error(
            i32::try_from(set_acl_err).unwrap_or(1),
        )));
    }

    let apply_err = unsafe {
        SetNamedSecurityInfoW(
            path_w.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            new_dacl,
            std::ptr::null_mut(),
        )
    };
    unsafe {
        if !new_dacl.is_null() {
            LocalFree(new_dacl.cast());
        }
        if !sd.is_null() {
            LocalFree(sd);
        }
    }
    if apply_err != ERROR_SUCCESS {
        return Err(SandboxError::Io(io::Error::from_raw_os_error(
            i32::try_from(apply_err).unwrap_or(1),
        )));
    }

    GRANTED_ACES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cache_key);
    Ok(())
}

/// 创建匿名管道对：`child_writes == true` 表示子进程写/父进程读（stdout/stderr），否则子进程读/父进程写（stdin）。
fn create_pipe_pair(child_writes: bool) -> Result<(RawHandleGuard, RawHandleGuard), SandboxError> {
    #[allow(clippy::cast_possible_truncation)]
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let mut read_h: HANDLE = std::ptr::null_mut();
    let mut write_h: HANDLE = std::ptr::null_mut();
    let ok = unsafe { CreatePipe(&raw mut read_h, &raw mut write_h, &raw const sa, 0) };
    if ok == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    let read_guard = RawHandleGuard(read_h);
    let write_guard = RawHandleGuard(write_h);
    let parent_end = if child_writes {
        read_guard.0
    } else {
        write_guard.0
    };
    let inher_ok = unsafe { SetHandleInformation(parent_end, HANDLE_FLAG_INHERIT, 0) };
    if inher_ok == 0 {
        return Err(SandboxError::Io(io::Error::last_os_error()));
    }
    Ok((read_guard, write_guard))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 判断是否显式启用 LPAC（Less Privileged `AppContainer`）模式。
#[must_use]
pub fn lpac_opt_in_enabled() -> bool {
    std::env::var("MINICODING_WINDOWS_LPAC")
        .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

/// 探测宿主机上不含凭证的安全工具链只读目录（供 `AppContainer` / LPAC 内运行 `cargo`/`rustc`/`git`）。
///
/// 安全边界（C-04）：**绝不**授权 `%USERPROFILE%` 根目录、`.ssh`、`.aws`、`.kube` 或 `.cargo` 根目录
/// （防止读取 `.cargo/credentials.toml`）；仅精确下探到 `.cargo/bin`、`.cargo/registry`、
/// `.cargo/git` 及 `.rustup/toolchains` 等只读执行子目录。
#[must_use]
pub fn discover_safe_toolchain_ro_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs = Vec::new();
    let user_profile = std::env::var_os("USERPROFILE").map(std::path::PathBuf::from);

    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| user_profile.as_ref().map(|u| u.join(".cargo")));
    if let Some(cargo_dir) = cargo_home {
        for sub in ["bin", "registry", "git"] {
            let candidate = cargo_dir.join(sub);
            if candidate.is_dir() {
                dirs.push(candidate);
            }
        }
    }

    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| user_profile.as_ref().map(|u| u.join(".rustup")));
    if let Some(rustup_dir) = rustup_home {
        for sub in ["toolchains", "settings.toml"] {
            let candidate = rustup_dir.join(sub);
            if candidate.is_dir() {
                dirs.push(candidate);
            }
        }
    }

    dirs
}

/// 为 Win10/11 `AppContainer` 补齐必需的系统路径环境变量（不引入任何凭证变量，C-04）。
///
/// Windows `CreateProcessW` 在启用 `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` 且传入自定义
/// `lpEnvironment` 时，内部需定位 `LOCALAPPDATA`（及 `TEMP`/`TMP`）以将容器路径重定向至
/// `%LOCALAPPDATA%\Packages\<profile>\AC`；若自定义环境块缺失 `LOCALAPPDATA`，Win32 会直接失败
/// 并返回 `ERROR_ENVVAR_NOT_FOUND` (os error 203)。
fn prepare_appcontainer_env(spec_env: &HashMap<String, String>) -> HashMap<String, String> {
    const REQUIRED_OS_VARS: &[&str] = &[
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "PATH",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "USERPROFILE",
    ];
    let mut env = spec_env.clone();
    let mut present_upper: HashSet<String> = env.keys().map(|k| k.to_ascii_uppercase()).collect();
    for &key in REQUIRED_OS_VARS {
        if !present_upper.contains(key)
            && let Ok(val) = std::env::var(key)
            && !val.is_empty()
        {
            env.insert(key.to_string(), val);
            present_upper.insert(key.to_string());
        }
    }
    env
}

fn build_unicode_env_block(env: &HashMap<String, String>) -> Vec<u16> {
    let mut pairs: Vec<(&String, &String)> = env.iter().collect();
    pairs.sort_by_key(|a| a.0.to_ascii_uppercase());
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in pairs {
        block.extend(k.encode_utf16());
        block.push(u16::from(b'='));
        block.extend(v.encode_utf16());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

fn build_windows_command_line(program: &str, args: &[String]) -> String {
    let prog_quoted = quote_win_arg(program);
    if args.len() == 2
        && (program.eq_ignore_ascii_case("cmd") || program.eq_ignore_ascii_case("cmd.exe"))
        && args[0].eq_ignore_ascii_case("/C")
    {
        return format!("{prog_quoted} /C {}", args[1]);
    }
    let mut out = prog_quoted;
    for arg in args {
        out.push(' ');
        out.push_str(&quote_win_arg(arg));
    }
    out
}

fn quote_win_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..=(backslashes * 2) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;
    use std::io::Read as _;
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TokenIsAppContainer};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn is_process_appcontainer(pid: u32) -> io::Result<bool> {
        let proc_h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if proc_h.is_null() || proc_h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut token: HANDLE = std::ptr::null_mut();
        let ok = unsafe { OpenProcessToken(proc_h, TOKEN_QUERY, &raw mut token) };
        unsafe {
            CloseHandle(proc_h);
        }
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut flag: u32 = 0;
        let mut ret_len: u32 = 0;
        let q_ok = unsafe {
            GetTokenInformation(
                token,
                TokenIsAppContainer,
                (&raw mut flag).cast(),
                std::mem::size_of::<u32>() as u32,
                &raw mut ret_len,
            )
        };
        unsafe {
            CloseHandle(token);
        }
        if q_ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(flag != 0)
    }

    #[test]
    fn appcontainer_executes_with_kernel_token_isolation_and_scoped_write() {
        let granted_tmp = tempfile::tempdir().expect("granted tempdir");
        let denied_tmp = tempfile::tempdir().expect("denied tempdir");
        let workdir = Utf8PathBuf::from_path_buf(granted_tmp.path().to_path_buf()).expect("utf8");
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let profile = format!("minicoding.ac.test.{}.{nonce}", std::process::id());
        let policy = SandboxPolicy::WorkspaceWrite {
            workdir: workdir.clone(),
            writable: Vec::new(),
        };
        let mut env = HashMap::new();
        for k in ["SYSTEMROOT", "COMSPEC", "PATH"] {
            if let Ok(v) = std::env::var(k) {
                env.insert(k.to_string(), v);
            }
        }
        let allowed_file = granted_tmp.path().join("ok.txt");
        let denied_file = denied_tmp.path().join("blocked.txt");
        let cmd_str = format!(
            "echo ac_ok > \"{}\" && (echo no > \"{}\" 2>NUL & echo done)",
            allowed_file.display(),
            denied_file.display()
        );
        let spec = SandboxedCommandSpec {
            program: "cmd.exe".to_string(),
            args: vec!["/C".to_string(), cmd_str],
            workdir,
            env,
        };
        let mut proc = spawn_in_named_appcontainer(&profile, &policy, &spec)
            .expect("spawn inside AppContainer should succeed on Win10/11");
        // 在子进程退出前或退出瞬间尽量校验 AppContainer 令牌标记；同时用文件写边界做决定性内核断言
        if let Ok(in_ac) = is_process_appcontainer(proc.pid) {
            assert!(in_ac, "child process must have TokenIsAppContainer == 1");
        }
        let mut stdout_str = String::new();
        if let Some(mut out) = proc.stdout.take() {
            let _ = out.read_to_string(&mut stdout_str);
        }
        let code = proc.handle.wait_exit_code().expect("wait exit code");
        assert_eq!(code, Some(0), "command should exit 0; stdout={stdout_str}");
        assert!(
            allowed_file.exists(),
            "AppContainer child must be able to write inside granted workdir"
        );
        assert!(
            !denied_file.exists(),
            "AppContainer child must be denied writing outside granted workdir"
        );
        if let Ok(api) = UserenvApi::load() {
            api.delete_profile(&profile);
        }
    }

    #[test]
    fn prepare_appcontainer_env_fills_localappdata_without_leaking_secrets() {
        let mut minimal = HashMap::new();
        minimal.insert("PATH".to_string(), "C:\\Windows\\System32".to_string());
        let prepared = prepare_appcontainer_env(&minimal);
        assert!(
            prepared
                .keys()
                .any(|k| k.eq_ignore_ascii_case("LOCALAPPDATA")),
            "prepare_appcontainer_env must ensure LOCALAPPDATA is present to prevent Win32 Error 203"
        );
        assert!(!prepared.contains_key("OPENAI_API_KEY"));
        assert!(!prepared.contains_key("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn discover_safe_toolchain_ro_dirs_never_exposes_cargo_root_or_credentials() {
        let dirs = discover_safe_toolchain_ro_dirs();
        for dir in dirs {
            let name = dir
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert_ne!(name, ".cargo", "must never grant .cargo root dir");
            assert_ne!(name, ".ssh", "must never grant .ssh");
            assert!(!name.contains("credential"), "must never grant credentials");
        }
    }
}
