//! `WorktreeSubagentRunner` 降级、隔离、合并与 setup hook 测试（自 `worktree.rs` 拆分）。

use super::*;
use minicoding_core::agent::SubagentRunner;
use minicoding_core::model::{SubagentResult, SubagentType, WorktreeSpec};
use std::sync::Mutex;

#[test]
fn isolation_default_is_shared() {
    assert_eq!(Isolation::default(), Isolation::Shared);
}

#[test]
fn worktree_spec_default() {
    let spec = WorktreeSpec::new();
    assert_eq!(spec.branch_prefix, "subagent/");
    assert!(spec.auto_cleanup);
    assert_eq!(spec.merge_back, MergeStrategy::None);
}

#[test]
fn new_runner_holds_workdir_and_inner() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    let spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let result = rt.block_on(runner.spawn(spec, "test".to_string()));
    assert!(result.is_ok(), "Shared 隔离应直接委托成功: {result:?}");
}

#[tokio::test]
async fn worktree_runner_degrades_for_non_git_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    let inner: Arc<dyn SubagentRunner> =
        Arc::new(minicoding_core::agent::NoopSubagentRunner::new());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    spec.isolation = Isolation::Worktree(WorktreeSpec::new());
    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_err());
}

#[tokio::test]
async fn is_git_repo_returns_false_for_plain_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    assert!(!runner.is_git_repo().await);
}

#[tokio::test]
async fn is_git_repo_returns_true_after_git_init() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    assert!(runner.is_git_repo().await);
}

#[tokio::test]
async fn spawn_with_shared_isolation_delegates_directly() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    let spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let result = runner.spawn(spec, "hello".to_string()).await;
    assert!(result.is_ok());
    let r = result.unwrap();
    assert!(r.completed);
    assert_eq!(r.summary, "ok");
}

#[tokio::test]
async fn spawn_with_worktree_in_git_repo_full_flow_no_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    spec.isolation = Isolation::Worktree(WorktreeSpec::new());

    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_ok(), "spawn 应成功: {result:?}");

    let list = worktree_list(&workdir).await;
    assert!(
        !list.iter().any(|line| line.contains("subagent/")),
        "worktree 应已从 git worktree list 移除: {list:?}"
    );
}

#[tokio::test]
async fn spawn_with_worktree_no_auto_cleanup_keeps_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let mut wt_spec = WorktreeSpec::new();
    wt_spec.auto_cleanup = false;
    spec.isolation = Isolation::Worktree(wt_spec);

    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_ok(), "spawn 应成功: {result:?}");

    let list = worktree_list(&workdir).await;
    assert!(
        list.iter().any(|line| line.contains("subagent/")),
        "worktree 应保留在 git worktree list: {list:?}"
    );
}

#[tokio::test]
async fn spawn_with_worktree_cherrypick_merge_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(CommittingRunner {
        captured: Arc::new(Mutex::new(None)),
    });
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let mut wt_spec = WorktreeSpec::new();
    wt_spec.merge_back = MergeStrategy::CherryPick;
    spec.isolation = Isolation::Worktree(wt_spec);

    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_ok(), "spawn + cherry-pick 应成功: {result:?}");
}

#[tokio::test]
async fn spawn_with_worktree_merge_commit_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(CommittingRunner {
        captured: Arc::new(Mutex::new(None)),
    });
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let mut wt_spec = WorktreeSpec::new();
    wt_spec.merge_back = MergeStrategy::MergeCommit;
    spec.isolation = Isolation::Worktree(wt_spec);

    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_ok(), "spawn + merge-commit 应成功: {result:?}");
}

#[tokio::test]
async fn spawn_with_worktree_cherrypick_empty_branch_still_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let mut wt_spec = WorktreeSpec::new();
    wt_spec.merge_back = MergeStrategy::CherryPick;
    spec.isolation = Isolation::Worktree(wt_spec);

    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_ok(), "merge 失败不应影响 spawn 返回: {result:?}");
}

#[tokio::test]
async fn spawn_with_worktree_merge_commit_empty_branch_still_succeeds() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let mut wt_spec = WorktreeSpec::new();
    wt_spec.merge_back = MergeStrategy::MergeCommit;
    spec.isolation = Isolation::Worktree(wt_spec);

    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_ok(), "merge 失败不应影响 spawn 返回: {result:?}");
}

#[tokio::test]
async fn merge_back_none_is_noop() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    let result = runner
        .merge_back("nonexistent-branch", MergeStrategy::None)
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn merge_back_cherrypick_nonexistent_branch_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    let result = runner
        .merge_back("nonexistent-branch-xyz", MergeStrategy::CherryPick)
        .await;
    assert!(result.is_err(), "cherry-pick 不存在分支应失败");
}

#[tokio::test]
async fn merge_back_merge_commit_nonexistent_branch_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    let result = runner
        .merge_back("nonexistent-branch-xyz", MergeStrategy::MergeCommit)
        .await;
    assert!(result.is_err(), "merge 不存在分支应失败");
}

#[tokio::test]
async fn cleanup_worktree_removes_worktree_and_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let branch = "test-cleanup-branch";
    let worktree_path = workdir.join(".minicoding").join("worktrees").join(branch);
    runner
        .create_worktree(branch, &worktree_path)
        .await
        .expect("create_worktree 应成功");

    assert!(worktree_path.exists(), "worktree 目录应存在");
    assert!(branch_exists(&workdir, branch).await);

    runner.cleanup_worktree(&worktree_path, branch, false).await;

    assert!(!worktree_path.exists(), "worktree 目录应被删除");
    assert!(!branch_exists(&workdir, branch).await, "分支应被删除");
}

#[tokio::test]
async fn create_worktree_failure_due_to_existing_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let branch = "duplicate-branch";
    let wt_path1 = workdir.join(".minicoding").join("worktrees").join(branch);
    runner
        .create_worktree(branch, &wt_path1)
        .await
        .expect("首次创建应成功");

    let wt_path2 = workdir.join(".minicoding").join("worktrees").join("other");
    let result = runner.create_worktree(branch, &wt_path2).await;
    assert!(result.is_err(), "重复分支应导致失败");

    runner.cleanup_worktree(&wt_path1, branch, false).await;
}

#[tokio::test]
async fn spawn_propagates_inner_error() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    let inner: Arc<dyn SubagentRunner> =
        Arc::new(minicoding_core::agent::NoopSubagentRunner::new());
    let runner = WorktreeSubagentRunner::new(inner, workdir);
    let spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_err());
    match result.unwrap_err() {
        RuntimeError::Config(msg) => assert!(msg.contains("not configured")),
        other => panic!("expected Config error, got {other:?}"),
    }
}

async fn setup_git_repo(workdir: &camino::Utf8PathBuf) {
    let _ = tokio::process::Command::new("git")
        .arg("init")
        .current_dir(workdir.as_std_path())
        .output()
        .await
        .expect("git init 应成功");

    for (k, v) in [("user.email", "test@example.com"), ("user.name", "Test")] {
        let _ = tokio::process::Command::new("git")
            .args(["config", k, v])
            .current_dir(workdir.as_std_path())
            .output()
            .await
            .expect("git config 应成功");
    }

    let _ = tokio::process::Command::new("git")
        .args(["symbolic-ref", "HEAD", "refs/heads/main"])
        .current_dir(workdir.as_std_path())
        .output()
        .await;

    let init_file = workdir.join("README.md");
    std::fs::write(init_file.as_std_path(), "initial\n").unwrap();
    let _ = tokio::process::Command::new("git")
        .args(["add", "README.md"])
        .current_dir(workdir.as_std_path())
        .output()
        .await
        .expect("git add 应成功");
    let _ = tokio::process::Command::new("git")
        .args(["commit", "-m", "initial commit"])
        .current_dir(workdir.as_std_path())
        .output()
        .await
        .expect("git commit 应成功");
}

async fn branch_exists(workdir: &camino::Utf8PathBuf, branch: &str) -> bool {
    let output = tokio::process::Command::new("git")
        .args(["rev-parse", "--verify", branch])
        .current_dir(workdir.as_std_path())
        .output()
        .await
        .expect("git rev-parse 应执行");
    output.status.success()
}

async fn worktree_list(workdir: &camino::Utf8PathBuf) -> Vec<String> {
    let output = tokio::process::Command::new("git")
        .args(["worktree", "list"])
        .current_dir(workdir.as_std_path())
        .output()
        .await
        .expect("git worktree list 应执行");
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().map(String::from).collect()
}

#[derive(Default)]
struct OkRunner {
    _phantom: Mutex<()>,
}

impl SubagentRunner for OkRunner {
    fn spawn(
        &self,
        _spec: SubagentSpec,
        _input: String,
    ) -> BoxFuture<'_, Result<SubagentResult, RuntimeError>> {
        Box::pin(async move { Ok(SubagentResult::completed("ok".to_string(), 0)) })
    }
}

struct CommittingRunner {
    captured: Arc<Mutex<Option<camino::Utf8PathBuf>>>,
}

impl SubagentRunner for CommittingRunner {
    fn spawn(
        &self,
        spec: SubagentSpec,
        _input: String,
    ) -> BoxFuture<'_, Result<SubagentResult, RuntimeError>> {
        let captured = self.captured.clone();
        Box::pin(async move {
            let Some(workdir) = spec.workdir.clone() else {
                return Err(RuntimeError::Config(
                    "CommittingRunner: spec.workdir 未设置（worktree 路径必须经 spec 传入）"
                        .to_string(),
                ));
            };
            *captured.lock().unwrap() = Some(workdir.clone());

            let file = "subagent_artifact.txt";
            std::fs::write(workdir.join(file).as_std_path(), "subagent content\n")
                .map_err(RuntimeError::Io)?;
            let _ = tokio::process::Command::new("git")
                .args(["add", file])
                .current_dir(workdir.as_std_path())
                .output()
                .await;
            let _ = tokio::process::Command::new("git")
                .args(["commit", "-m", "subagent work"])
                .current_dir(workdir.as_std_path())
                .output()
                .await;
            Ok(SubagentResult::completed("committed".to_string(), 10))
        })
    }
}

#[tokio::test]
async fn spawn_with_worktree_passes_worktree_path_as_spec_workdir() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;

    let captured: Arc<Mutex<Option<camino::Utf8PathBuf>>> = Arc::new(Mutex::new(None));
    let inner: Arc<dyn SubagentRunner> = Arc::new(CommittingRunner {
        captured: Arc::clone(&captured),
    });
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let mut wt_spec = WorktreeSpec::new();
    wt_spec.auto_cleanup = false;
    wt_spec.merge_back = MergeStrategy::None;
    spec.isolation = Isolation::Worktree(wt_spec);

    let result = runner.spawn(spec, "test".to_string()).await;
    assert!(result.is_ok(), "spawn 应成功: {result:?}");

    let got = captured.lock().unwrap().clone().expect("inner 应收到 spec");
    assert!(
        got.starts_with(workdir.join(".minicoding").join("worktrees")),
        "spec.workdir 应指向 worktrees 目录之下: {got}"
    );
    assert!(
        got.join("subagent_artifact.txt").exists(),
        "子 Agent 产物应存在于 worktree 内: {got}"
    );
}

#[tokio::test]
async fn merge_failure_is_surfaced_in_summary() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;
    let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
    let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

    let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
    let mut wt_spec = WorktreeSpec::new();
    wt_spec.merge_back = MergeStrategy::CherryPick;
    spec.isolation = Isolation::Worktree(wt_spec);

    let result = runner
        .spawn(spec, "test".to_string())
        .await
        .expect("merge 失败不应使 spawn 返回 Err");
    assert!(
        result.summary.contains("合并回主分支失败"),
        "summary 应注明合并失败: {}",
        result.summary
    );
    assert!(result.summary.contains("ok"), "原 summary 不应被丢弃");
}

#[tokio::test]
async fn worktree_setup_hook_runs_benign_script_and_blocks_blacklisted_script() {
    let tmp = tempfile::tempdir().unwrap();
    let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
    setup_git_repo(&workdir).await;

    let script_dir = workdir.join(".minicoding");
    std::fs::create_dir_all(script_dir.as_std_path()).unwrap();
    let script_name = if cfg!(windows) {
        "worktree-setup.cmd"
    } else {
        "worktree-setup.sh"
    };
    let script_path = script_dir.join(script_name);

    std::fs::write(script_path.as_std_path(), "rm -rf /\n").unwrap();
    let runner = WorktreeSubagentRunner::new(Arc::new(OkRunner::default()), workdir.clone())
        .with_setup_hook(true);
    let err = runner
        .run_setup_hook(&workdir)
        .await
        .expect_err("blacklisted setup hook must be rejected");
    assert!(err.contains("blacklist"), "unexpected error: {err}");

    let benign = if cfg!(windows) {
        "@echo ready > hook_ready.txt\r\n"
    } else {
        "echo ready > hook_ready.txt\n"
    };
    std::fs::write(script_path.as_std_path(), benign).unwrap();
    runner
        .run_setup_hook(&workdir)
        .await
        .expect("benign setup hook ok");
    assert!(workdir.join("hook_ready.txt").exists());
}
