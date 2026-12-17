//! Agent 侧轻量 LSP Client 管理器（按语言扩展名懒启动 + 凭证白名单隔离，RFC-0003 Stage 5）。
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

/// 将本地绝对路径转换为标准 `file://` URI（兼容 Unix 与 Windows 盘符）。
#[must_use]
pub fn path_to_file_uri(path: &Utf8Path) -> String {
    let normalized = path.as_str().replace('\\', "/");
    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}

struct RunningServer {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>>,
    diagnostics: Arc<Mutex<HashMap<String, Vec<LspDiagnostic>>>>,
    diag_notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    doc_versions: Mutex<HashMap<String, i32>>,
    next_id: AtomicI64,
    _child: Mutex<Child>,
}

impl RunningServer {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    async fn spawn(spec: &LspServerSpec, workdir: &Utf8Path) -> std::io::Result<Arc<Self>> {
        let mut cmd = Command::new(spec.program);
        cmd.args(spec.args)
            .current_dir(workdir.as_std_path())
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for var in SAFE_ENV_WHITELIST {
            if let Ok(val) = std::env::var(var) {
                cmd.env(var, val);
            }
        }
        let mut child = cmd.spawn()?;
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
        let diagnostics: Arc<Mutex<HashMap<String, Vec<LspDiagnostic>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let diag_notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));

        let pending_bg = Arc::clone(&pending);
        let diag_bg = Arc::clone(&diagnostics);
        let notify_bg = Arc::clone(&diag_notify);
        let alive_bg = Arc::clone(&alive);
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_lsp_frame(&mut reader).await {
                if let Some(id) = msg.get("id").and_then(Value::as_i64) {
                    if let Some(tx) = pending_bg.lock().await.remove(&id) {
                        let _ = tx.send(msg);
                    }
                    continue;
                }
                if msg.get("method").and_then(Value::as_str)
                    == Some("textDocument/publishDiagnostics")
                    && let Some(params) = msg.get("params")
                    && let Some(uri) = params.get("uri").and_then(Value::as_str)
                {
                    let parsed = parse_diagnostics(params.get("diagnostics"));
                    diag_bg.lock().await.insert(uri.to_string(), parsed);
                    notify_bg.notify_waiters();
                }
            }
            // 子进程退出或管道中断：标记失活并唤醒所有等待中的请求，防止僵尸实例永久驻留缓存。
            alive_bg.store(false, Ordering::Release);
            pending_bg.lock().await.clear();
            notify_bg.notify_waiters();
        });

        let server = Arc::new(Self {
            stdin: Arc::new(Mutex::new(stdin)),
            pending,
            diagnostics,
            diag_notify,
            alive,
            doc_versions: Mutex::new(HashMap::new()),
            next_id: AtomicI64::new(1),
            _child: Mutex::new(child),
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
        let _ = server
            .request("initialize", init_params, Duration::from_secs(5))
            .await;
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

    async fn sync_document(&self, path: &Utf8Path, language_id: &str) -> std::io::Result<String> {
        let uri = path_to_file_uri(path);
        let text = tokio::fs::read_to_string(path.as_std_path()).await?;
        let mut versions = self.doc_versions.lock().await;
        if let Some(ver) = versions.get_mut(&uri) {
            *ver += 1;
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
        Ok(uri)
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
            let line = u32::try_from(start.get("line")?.as_u64()?).ok()? + 1;
            let character = u32::try_from(start.get("character")?.as_u64()?).ok()? + 1;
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
#[derive(Default, Clone)]
pub struct LspClientManager {
    servers: Arc<Mutex<ServerMap>>,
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

    async fn get_or_spawn(
        &self,
        workdir: &Utf8Path,
        spec: &LspServerSpec,
    ) -> Option<Arc<RunningServer>> {
        let key = (workdir.to_owned(), spec.language_id);
        {
            let mut guard = self.servers.lock().await;
            if let Some(existing) = guard.get(&key) {
                if existing.is_alive() {
                    return Some(Arc::clone(existing));
                }
                guard.remove(&key);
            }
        }
        match RunningServer::spawn(spec, workdir).await {
            Ok(srv) => {
                let mut guard = self.servers.lock().await;
                let entry = guard.entry(key).or_insert_with(|| Arc::clone(&srv));
                if !entry.is_alive() {
                    *entry = Arc::clone(&srv);
                }
                Some(Arc::clone(entry))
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
        // 先注册通知等待再同步文档，避免诊断在 sync 与等待之间抢先到达而盲等完整超时窗口。
        let notified = server.diag_notify.notified();
        let Ok(uri) = server.sync_document(path, spec.language_id).await else {
            server.alive.store(false, Ordering::Release);
            return Vec::new();
        };
        if !wait.is_zero() {
            let _ = tokio::time::timeout(wait.min(Duration::from_millis(500)), notified).await;
        }
        server
            .diagnostics
            .lock()
            .await
            .get(&uri)
            .cloned()
            .unwrap_or_default()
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
        let uri = server.sync_document(path, spec.language_id).await.ok()?;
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
        let uri = server.sync_document(path, spec.language_id).await.ok()?;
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
        let uri = server.sync_document(path, spec.language_id).await.ok()?;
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
