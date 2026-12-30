#![allow(clippy::pedantic)]
use super::*;
use camino::Utf8PathBuf;
use std::io::Read as _;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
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
        pipe_stdin: false,
    };
    let mut proc = spawn_in_named_appcontainer(&profile, &policy, &spec, false)
        .expect("spawn inside AppContainer should succeed on Win10/11");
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
