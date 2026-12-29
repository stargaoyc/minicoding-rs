//! Agent 侧轻量 LSP Client 管理器（按语言扩展名懒启动 + 凭证白名单隔离）。
//!
//! 职责：
//! - 根据文件扩展名解析对应语言服务器命令（`.rs` → `rust-analyzer`、`.ts/.tsx/.js/.jsx` →
//!   `typescript-language-server --stdio`、`.py` → `pyright-langserver --stdio`、`.go` → `gopls`）；
//! - 懒启动并复用每工作区、每语言的常驻子进程（`env_clear()` + `SAFE_ENV_WHITELIST` 防凭证泄露）；
//! - 后台读取循环接收 `textDocument/publishDiagnostics` 推送并缓存至文件级诊断表，
//!   供 `LspDiagnosticsMiddleware` 与 `lsp.*` 只读工具低延迟消费；
//! - 若宿主机未安装对应语言服务器，所有方法静默降级（返回空结果或可读提示），绝不阻塞编辑流。

use crate::lsp::transport::{read_lsp_frame, write_lsp_frame};
use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::tool::SAFE_ENV_WHITELIST;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;
use tokio::io::BufReader;
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, Notify, oneshot};

/// 单条 LSP 诊断记录（面向模型与工具输出）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub line: u32,
    pub character: u32,
    pub severity: &'static str,
    pub message: String,
    pub source: Option<String>,
}

/// 语言服务器启动规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspServerSpec {
    pub language_id: &'static str,
    pub program: &'static str,
    pub args: &'static [&'static str],
}

/// 按文件扩展名映射默认语言服务器规格（纯函数，便于测试与扩展）。
#[must_use]
pub fn server_spec_for_path(path: &Utf8Path) -> Option<LspServerSpec> {
    let ext = path.extension()?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" => Some(LspServerSpec {
            language_id: "rust",
            program: "rust-analyzer",
            args: &[],
        }),
        "ts" | "tsx" | "mts" | "cts" => Some(LspServerSpec {
            language_id: "typescript",
            program: "typescript-language-server",
            args: &["--stdio"],
        }),
        "js" | "jsx" | "mjs" | "cjs" => Some(LspServerSpec {
            language_id: "javascript",
            program: "typescript-language-server",
            args: &["--stdio"],
        }),
        "py" | "pyi" => Some(LspServerSpec {
            language_id: "python",
            program: "pyright-langserver",
            args: &["--stdio"],
        }),
        "go" => Some(LspServerSpec {
            language_id: "go",
            program: "gopls",
            args: &[],
        }),
        _ => None,
    }
}

/// 将本地绝对路径转换为标准 RFC 8089 `file://` URI（剥离 Windows `\\?\` 扩展前缀并百分号编码空格/特殊字符）。
#[must_use]
pub fn path_to_file_uri(path: &Utf8Path) -> String {
    let raw = path.as_str().replace('\\', "/");
    let stripped = raw
        .strip_prefix("//?/UNC/")
        .map(|rest| format!("//{rest}"))
        .or_else(|| raw.strip_prefix("//?/").map(str::to_string))
        .unwrap_or(raw);
    let mut encoded = String::with_capacity(stripped.len() + 8);
    if stripped.starts_with('/') {
        encoded.push_str("file://");
    } else {
        encoded.push_str("file:///");
    }
    for b in stripped.bytes() {
        if matches!(b, b'%' | b' ' | b'#' | b'?' | b'[' | b']') || !(0x20..0x80).contains(&b) {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{b:02X}");
        } else {
            encoded.push(b as char);
        }
    }
    encoded
}

/// 归一化 `file://` URI 用作诊断表键：解码 `%3A`/`%3a` 并统一 Windows 盘符为小写，
/// 防止 `rust-analyzer` / `tsserver` 返回 `file:///e%3A/...` 与 `file:///E:/...` 键失配。
fn normalize_uri_key(uri: &str) -> String {
    let decoded_colon = uri.replace("%3A", ":").replace("%3a", ":");
    if let Some(rest) = decoded_colon.strip_prefix("file:///") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let drive = (bytes[0] as char).to_ascii_lowercase();
            return format!("file:///{drive}{}", &rest[1..]);
        }
    }
    decoded_colon
}

/// 单个语言服务器实例在内存中最多缓存的诊断文件 URI 数（防长驻服务内存无界增长，C-07）。
const MAX_CACHED_DIAG_URIS: usize = 512;

/// 归一化 URI 到 `(monotonic_generation, diagnostics)` 的共享诊断缓存表。
type DiagnosticsMap = Arc<Mutex<HashMap<String, (u64, Vec<LspDiagnostic>)>>>;

struct RunningServer {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    /// 按归一化 URI 缓存 `(monotonic_generation, diagnostics)`，用于精准等待目标文件自身更新，避免其他文件诊断引发虚假唤醒。
    diagnostics: DiagnosticsMap,
    diag_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    doc_versions: Mutex<HashMap<String, i32>>,
    next_id: AtomicI64,
    child_pid: Option<u32>,
    child: Mutex<Child>,
}

/// 单次 LSP 文档同步最大允许字节数（2 MiB，防巨型生成文件 OOM 或阻塞语言服务器 stdin，C-07）。
const MAX_LSP_SYNC_DOC_BYTES: u64 = 2 * 1024 * 1024;

/// 文档同步结果：区分正常同步、超大/非普通文件跳过（服务器仍健康）与 LSP 传输故障。
enum SyncDocOutcome {
    Synced(String),
    Skipped,
}

impl RunningServer {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// 立即终止当前 LSP 子进程树（供短生命周期 CLI/exec 退出前调用，防止 `LazyLock` 单例遗留孤儿进程与目录锁）。
    fn kill_sync(&self) {
        self.alive.store(false, Ordering::Release);
        if let Ok(mut child) = self.child.try_lock() {
            let _ = child.start_kill();
        }
        if let Some(pid) = self.child_pid {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new("taskkill")
                    .args(["/PID", &pid.to_string(), "/T", "/F"])
                    .creation_flags(0x0800_0000)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            #[cfg(unix)]
            {
                // 优先向独立进程组发 SIGKILL（回收 rust-analyzer 派生的 cargo/rustc 子树），再兜底杀主 PID。
                let _ = std::process::Command::new("kill")
                    .args(["-9", &format!("-{pid}")])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn spawn(spec: &LspServerSpec, workdir: &Utf8Path) -> std::io::Result<Arc<Self>> {
        let mut cmd = Command::new(spec.program);
        cmd.args(spec.args)
            .current_dir(workdir.as_std_path())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }
        for var in SAFE_ENV_WHITELIST {
            if let Ok(val) = std::env::var(var) {
                cmd.env(var, val);
            }
        }
        let mut child = cmd.spawn()?;
        let child_pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("LSP child stdin missing"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("LSP child stdout missing"))?;

        let pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let diagnostics: DiagnosticsMap = Arc::new(Mutex::new(HashMap::new()));
        let diag_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));

        let stdin_shared = Arc::new(Mutex::new(stdin));
        let stdin_bg = Arc::clone(&stdin_shared);
        let pending_bg = Arc::clone(&pending);
        let diag_bg = Arc::clone(&diagnostics);
        let notify_bg = Arc::clone(&diag_notify);
        let alive_bg = Arc::clone(&alive);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_lsp_frame(&mut reader).await {
                let has_method = msg.get("method").and_then(Value::as_str);
                let has_id = msg.get("id");
                // 仅无 `method` 字段的帧才是对客户端请求的 JSON-RPC 响应；
                // 含 `id` + `method` 为服务端发起的反向请求（如 window/workDoneProgress/create、
                // workspace/configuration），绝不能误吞客户端同号 pending 请求。
                if let (Some(id_val), Some(method)) = (has_id, has_method) {
                    let result = if method == "workspace/configuration" {
                        json!([])
                    } else {
                        Value::Null
                    };
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id_val,
                        "result": result,
                    });
                    let mut stdin_guard = stdin_bg.lock().await;
                    let _ = write_lsp_frame(&mut *stdin_guard, &reply).await;
                    continue;
                }
                if let Some(id) = has_id.and_then(Value::as_i64) {
                    if let Some(tx) = pending_bg.lock().await.remove(&id) {
                        let _ = tx.send(msg);
                    }
                    continue;
                }
                if has_method == Some("textDocument/publishDiagnostics")
                    && let Some(params) = msg.get("params")
                    && let Some(uri) = params.get("uri").and_then(Value::as_str)
                {
                    let parsed = parse_diagnostics(params.get("diagnostics"));
                    let key = normalize_uri_key(uri);
                    let mut guard = diag_bg.lock().await;
                    if !guard.contains_key(&key) && guard.len() >= MAX_CACHED_DIAG_URIS {
                        guard.clear();
                    }
                    let next_gen = guard.get(&key).map_or(1, |(g, _)| g.saturating_add(1));
                    guard.insert(key, (next_gen, parsed));
                    drop(guard);
                    notify_bg.notify_waiters();
                }
            }
            // 子进程退出或管道中断：标记失活并唤醒所有等待中的请求，防止僵尸实例永久驻留缓存。
            alive_bg.store(false, Ordering::Release);
            pending_bg.lock().await.clear();
            notify_bg.notify_waiters();
        });

        let server = Arc::new(Self {
            stdin: stdin_shared,
            pending,
            diagnostics,
            diag_notify,
            alive,
            doc_versions: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            child_pid,
            child: Mutex::new(child),
        });

        let root_uri = path_to_file_uri(workdir);
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": { "relatedInformation": false }
                }
            }
        });
        server
            .request("initialize", init_params, Duration::from_secs(5))
            .await?;
        let _ = server.notify("initialized", json!({})).await;
        Ok(server)
    }

    async fn notify(&self, method: &str, params: Value) -> std::io::Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut stdin = self.stdin.lock().await;
        write_lsp_frame(&mut *stdin, &msg).await
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::io::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        {
            let mut stdin = self.stdin.lock().await;
            if let Err(e) = write_lsp_frame(&mut *stdin, &msg).await {
                self.pending.lock().await.remove(&id);
                return Err(e);
            }
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(resp)) => Ok(resp),
            Ok(Err(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "LSP server closed before responding",
            )),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("LSP request `{method}` timed out"),
                ))
            }
        }
    }

    async fn sync_document(
        &self,
        path: &Utf8Path,
        language_id: &str,
    ) -> std::io::Result<SyncDocOutcome> {
        let Ok(meta) = tokio::fs::symlink_metadata(path.as_std_path()).await else {
            return Ok(SyncDocOutcome::Skipped);
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_LSP_SYNC_DOC_BYTES {
            return Ok(SyncDocOutcome::Skipped);
        }
        let Ok(text) = minicoding_core::util::read_file_strict_bounded_utf8_async(
            path.as_std_path(),
            usize::try_from(MAX_LSP_SYNC_DOC_BYTES).unwrap_or(512 * 1024),
        )
        .await
        else {
            return Ok(SyncDocOutcome::Skipped);
        };
        let uri = path_to_file_uri(path);
        let mut versions = self.doc_versions.lock().await;
        if let Some(ver) = versions.get_mut(&uri) {
            *ver = ver.saturating_add(1);
            let next_ver = *ver;
            drop(versions);
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": next_ver },
                    "contentChanges": [{ "text": text }]
                }),
            )
            .await?;
        } else {
            versions.insert(uri.clone(), 1);
            drop(versions);
            self.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": text
                    }
                }),
            )
            .await?;
        }
        Ok(SyncDocOutcome::Synced(uri))
    }
}

fn parse_diagnostics(raw: Option<&Value>) -> Vec<LspDiagnostic> {
    let Some(arr) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let message = item.get("message")?.as_str()?.to_string();
            let start = item.get("range")?.get("start")?;
            let line = u32::try_from(start.get("line")?.as_u64()?)
                .ok()?
                .saturating_add(1);
            let character = u32::try_from(start.get("character")?.as_u64()?)
                .ok()?
                .saturating_add(1);
            let severity = match item.get("severity").and_then(Value::as_u64) {
                Some(1) => "error",
                Some(2) => "warning",
                Some(3) => "info",
                Some(4) => "hint",
                _ => "diagnostic",
            };
            let source = item
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(LspDiagnostic {
                line,
                character,
                severity,
                message,
                source,
            })
        })
        .collect()
}

type ServerMap = HashMap<(Utf8PathBuf, &'static str), Arc<RunningServer>>;

/// 跨语言、跨工作区的共享 LSP Client 管理器（`Clone + Send + Sync`）。
///
/// `servers` 锁仅在短临界区内查/插/摘除，不跨 `.await`，故使用 `std::sync::Mutex`
/// 保证同步退出清理（[`Self::shutdown_all_sync`]）永不因 `try_lock` 竞争失败而泄漏子进程。
#[derive(Default, Clone)]
pub struct LspClientManager {
    servers: Arc<std::sync::Mutex<ServerMap>>,
}

/// RAII 退出守卫：作用域结束（含 `?` 早退）时自动调用 [`LspClientManager::shutdown_all_sync`]。
#[derive(Debug)]
pub struct LspShutdownGuard;

impl Drop for LspShutdownGuard {
    fn drop(&mut self) {
        LspClientManager::shared().shutdown_all_sync();
    }
}

impl std::fmt::Debug for LspClientManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspClientManager").finish_non_exhaustive()
    }
}

impl LspClientManager {
    /// 创建空管理器（所有语言服务器按需懒启动）。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 返回进程内共享的 `LspClientManager` 实例，使 `lsp.*` 工具与 `LspDiagnosticsMiddleware`
    /// 复用同一份常驻语言服务器，避免对同一工作区重复启动多个进程。
    #[must_use]
    pub fn shared() -> Arc<Self> {
        static SHARED: std::sync::LazyLock<Arc<LspClientManager>> =
            std::sync::LazyLock::new(|| Arc::new(LspClientManager::new()));
        Arc::clone(&SHARED)
    }

    /// 返回 RAII 退出守卫，确保离开作用域（含提前错误返回）时自动终止全部常驻 LSP 子进程。
    #[must_use]
    pub fn shutdown_guard() -> LspShutdownGuard {
        LspShutdownGuard
    }

    async fn get_or_spawn(
        &self,
        workdir: &Utf8Path,
        spec: &LspServerSpec,
    ) -> Option<Arc<RunningServer>> {
        let key = (workdir.to_owned(), spec.language_id);
        {
            let mut guard = self
                .servers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = guard.get(&key) {
                if existing.is_alive() {
                    return Some(Arc::clone(existing));
                }
                guard.remove(&key);
            }
        }
        match RunningServer::spawn(spec, workdir).await {
            Ok(srv) => {
                let (selected, evicted) = {
                    let mut guard = self
                        .servers
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(existing) = guard.get(&key) {
                        if existing.is_alive() {
                            // 并发冷启动竞争落败：保留先入表的活跃实例，锁外立即终止多余子进程树防孤儿泄漏
                            (Arc::clone(existing), Some(srv))
                        } else {
                            let old = guard.insert(key, Arc::clone(&srv));
                            (srv, old)
                        }
                    } else {
                        guard.insert(key, Arc::clone(&srv));
                        (srv, None)
                    }
                };
                if let Some(unused) = evicted {
                    unused.kill_sync();
                }
                Some(selected)
            }
            Err(e) => {
                tracing::debug!(
                    program = spec.program,
                    error = %e,
                    "LSP server unavailable; falling back to no-op"
                );
                None
            }
        }
    }

    /// 同步文件并采集当前诊断（等待最多 `wait` 以接收最新 `publishDiagnostics` 推送）。
    pub async fn diagnostics_for_file(
        &self,
        workdir: &Utf8Path,
        path: &Utf8Path,
        wait: Duration,
    ) -> Vec<LspDiagnostic> {
        let Some(spec) = server_spec_for_path(path) else {
            return Vec::new();
        };
        let Some(server) = self.get_or_spawn(workdir, &spec).await else {
            return Vec::new();
        };
        // 同步注册 `Notify` waiter 并记录目标 URI 当前诊断代次后再发送文档变更，
        // 避免：① 信号抢先到达导致盲等；② 其他无关文件的 `publishDiagnostics` 虚假唤醒导致读取旧诊断。
        let target_key = normalize_uri_key(&path_to_file_uri(path));
        let prev_gen = server
            .diagnostics
            .lock()
            .await
            .get(&target_key)
            .map_or(0, |(g, _)| *g);
        let uri = match server.sync_document(path, spec.language_id).await {
            Ok(SyncDocOutcome::Synced(u)) => u,
            Ok(SyncDocOutcome::Skipped) => return Vec::new(),
            Err(_) => {
                server.alive.store(false, Ordering::Release);
                return Vec::new();
            }
        };
        let uri_key = normalize_uri_key(&uri);
        if !wait.is_zero() {
            let deadline = tokio::time::Instant::now() + wait.min(Duration::from_millis(500));
            loop {
                let notified = server.diag_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let ready = !server.is_alive()
                    || server
                        .diagnostics
                        .lock()
                        .await
                        .get(&uri_key)
                        .is_some_and(|(g, _)| *g > prev_gen);
                if ready {
                    break;
                }
                if tokio::time::timeout_at(deadline, notified).await.is_err() {
                    break;
                }
            }
        }
        server
            .diagnostics
            .lock()
            .await
            .get(&uri_key)
            .map_or_default(|(_, d)| d.clone())
    }

    /// 查询给定位置的定义跳转（`textDocument/definition`）。
    pub async fn definition(
        &self,
        workdir: &Utf8Path,
        path: &Utf8Path,
        line_1based: u32,
        character_1based: u32,
    ) -> Option<Value> {
        let spec = server_spec_for_path(path)?;
        let server = self.get_or_spawn(workdir, &spec).await?;
        let SyncDocOutcome::Synced(uri) =
            server.sync_document(path, spec.language_id).await.ok()?
        else {
            return None;
        };
        let resp = server
            .request(
                "textDocument/definition",
                json!({
                    "textDocument": { "uri": uri },
                    "position": {
                        "line": line_1based.saturating_sub(1),
                        "character": character_1based.saturating_sub(1),
                    }
                }),
                Duration::from_secs(3),
            )
            .await
            .ok()?;
        resp.get("result").cloned()
    }

    /// 查询给定位置的引用列表（`textDocument/references`）。
    pub async fn references(
        &self,
        workdir: &Utf8Path,
        path: &Utf8Path,
        line_1based: u32,
        character_1based: u32,
    ) -> Option<Value> {
        let spec = server_spec_for_path(path)?;
        let server = self.get_or_spawn(workdir, &spec).await?;
        let SyncDocOutcome::Synced(uri) =
            server.sync_document(path, spec.language_id).await.ok()?
        else {
            return None;
        };
        let resp = server
            .request(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": {
                        "line": line_1based.saturating_sub(1),
                        "character": character_1based.saturating_sub(1),
                    },
                    "context": { "includeDeclaration": true }
                }),
                Duration::from_secs(3),
            )
            .await
            .ok()?;
        resp.get("result").cloned()
    }

    /// 查询文档符号大纲（`textDocument/documentSymbol`）。
    pub async fn document_symbols(&self, workdir: &Utf8Path, path: &Utf8Path) -> Option<Value> {
        let spec = server_spec_for_path(path)?;
        let server = self.get_or_spawn(workdir, &spec).await?;
        let SyncDocOutcome::Synced(uri) =
            server.sync_document(path, spec.language_id).await.ok()?
        else {
            return None;
        };
        let resp = server
            .request(
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": uri } }),
                Duration::from_secs(3),
            )
            .await
            .ok()?;
        resp.get("result").cloned()
    }

    /// 同步关闭并回收所有已启动的常驻 LSP 子进程（供 `minicoding exec`/CLI/TUI/Server 退出前清理，避免静态单例残留孤儿进程）。
    pub fn shutdown_all_sync(&self) {
        let drained: Vec<Arc<RunningServer>> = self
            .servers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
            .map(|(_, srv)| srv)
            .collect();
        for srv in drained {
            srv.kill_sync();
        }
    }
}

/// 将诊断列表格式化为紧凑可读文本（最多展示前 `max_items` 条）。
#[must_use]
pub fn format_diagnostics(diags: &[LspDiagnostic], max_items: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for d in diags.iter().take(max_items) {
        let src = d.source.as_deref().map_or_default(|s| format!("[{s}] "));
        let _ = writeln!(
            out,
            "L{}:{} {}: {src}{}",
            d.line, d.character, d.severity, d.message
        );
    }
    if diags.len() > max_items {
        let _ = writeln!(
            out,
            "... ({} more diagnostics omitted)",
            diags.len() - max_items
        );
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn maps_common_extensions_to_language_servers() {
        assert_eq!(
            server_spec_for_path(Utf8Path::new("src/main.rs"))
                .unwrap()
                .program,
            "rust-analyzer"
        );
        assert_eq!(
            server_spec_for_path(Utf8Path::new("web/app.tsx"))
                .unwrap()
                .program,
            "typescript-language-server"
        );
        assert_eq!(
            server_spec_for_path(Utf8Path::new("eval/run.py"))
                .unwrap()
                .program,
            "pyright-langserver"
        );
        assert_eq!(
            server_spec_for_path(Utf8Path::new("cmd/main.go"))
                .unwrap()
                .program,
            "gopls"
        );
        assert!(server_spec_for_path(Utf8Path::new("README.md")).is_none());
    }

    #[test]
    fn path_to_file_uri_strips_windows_verbatim_prefix_and_normalizes_keys() {
        let win_verbatim = Utf8Path::new(r"\\?\E:\My Project\src\main.rs");
        let uri = path_to_file_uri(win_verbatim);
        assert_eq!(uri, "file:///E:/My%20Project/src/main.rs");
        assert_eq!(
            normalize_uri_key(&uri),
            normalize_uri_key("file:///e%3A/My%20Project/src/main.rs")
        );
        assert_eq!(
            path_to_file_uri(Utf8Path::new("/home/user/my app/lib.rs")),
            "file:///home/user/my%20app/lib.rs"
        );
    }

    #[test]
    fn parses_and_formats_lsp_diagnostics() {
        let raw = json!([
            {
                "range": { "start": { "line": 41, "character": 8 }, "end": { "line": 41, "character": 12 } },
                "severity": 1,
                "source": "rustc",
                "message": "mismatched types: expected Duration, found u64"
            }
        ]);
        let diags = parse_diagnostics(Some(&raw));
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].line, 42);
        assert_eq!(diags[0].severity, "error");
        let rendered = format_diagnostics(&diags, 20);
        assert!(rendered.contains("L42:9 error: [rustc] mismatched types"));
    }
}
