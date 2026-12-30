//! Windows `AppContainer` Win32 `userenv.dll` 动态绑定、匿名管道与 RAII 句柄守卫（自 `windows_appcontainer.rs` 拆分）。

use crate::windows::JobHandle;
use minicoding_core::sandbox::{SandboxError, SandboxedChildHandle};
use std::ffi::c_void;
use std::io;
use windows_sys::Win32::Foundation::{
    CloseHandle, FreeLibrary, HANDLE, HANDLE_FLAG_INHERIT, HMODULE, INVALID_HANDLE_VALUE,
    SetHandleInformation, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::{FreeSid, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    DeleteProcThreadAttributeList, GetExitCodeProcess, INFINITE, LPPROC_THREAD_ATTRIBUTE_LIST,
    TerminateProcess, WaitForSingleObject,
};

/// `HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)` (`0x8007_00B7`).
const HRESULT_ALREADY_EXISTS: i32 = -2_147_024_713;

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

pub(super) struct UserenvApi {
    module: HMODULE,
    create_profile: CreateAppContainerProfileFn,
    derive_sid: DeriveAppContainerSidFn,
    #[cfg(test)]
    delete_profile: DeleteAppContainerProfileFn,
}

impl UserenvApi {
    pub(super) fn load() -> Result<Self, SandboxError> {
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

    pub(super) fn ensure_profile_sid(&self, profile_name: &str) -> Result<SidGuard, SandboxError> {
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
    pub(super) fn delete_profile(&self, profile_name: &str) {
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

pub(super) struct SidGuard(pub(super) *mut c_void);

impl Drop for SidGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                FreeSid(self.0);
            }
        }
    }
}

pub(super) struct RawHandleGuard(pub(super) HANDLE);

impl RawHandleGuard {
    pub(super) fn into_raw(mut self) -> HANDLE {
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
pub(super) struct ProcessHandle(pub(super) HANDLE);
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

pub(super) struct AppContainerChildHandle {
    pub(super) pid: u32,
    pub(super) process: ProcessHandle,
    pub(super) _job: JobHandle,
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

pub(super) struct AttrListGuard(pub(super) LPPROC_THREAD_ATTRIBUTE_LIST);

impl Drop for AttrListGuard {
    fn drop(&mut self) {
        unsafe {
            DeleteProcThreadAttributeList(self.0);
        }
    }
}

/// 创建匿名管道对：`child_writes == true` 表示子进程写/父进程读（stdout/stderr），否则子进程读/父进程写（stdin）。
pub(super) fn create_pipe_pair(
    child_writes: bool,
) -> Result<(RawHandleGuard, RawHandleGuard), SandboxError> {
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

pub(super) fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
