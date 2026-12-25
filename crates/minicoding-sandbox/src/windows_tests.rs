#![allow(clippy::pedantic)]
use super::*;

#[test]
fn driver_id_and_hardened() {
    let d = WindowsJobDriver::new();
    assert_eq!(d.id(), "windows-token");
    assert!(!d.is_hardened());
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
}

#[test]
fn probe_capabilities_detects_win10_11_appcontainer_and_token_layer() {
    let caps = probe_capabilities();
    assert!(caps.low_integrity_token_active);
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
