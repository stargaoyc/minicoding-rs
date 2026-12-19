//! # minicoding-server
//!
//! HTTP/SSE server + ACP stdio 适配器（多前端接入层）。
//!
//! 提供 REST + SSE 事件流接口供 Web / Desktop 多客户端并发会话；ACP stdio 适配器可被
//! 支持 Agent Client Protocol 的编辑器（如 Zed）嵌入。复用 `minicoding-protocol` 的 wire types。
//!
//! ## 设计要点
//!
//! - **SSE cursor 恢复**：事件流携带 `cursor`（event seq），客户端断连后用
//!   `Last-Event-ID` HTTP header 恢复，不丢事件；
//! - **Rehydrate 信号**：`broadcast` 溢出时发 `RehydrateRequired`，客户端重拉 snapshot；
//! - **多会话并发**：HTTP path 带 `session_id`，`SessionManager` 管理多 `Runtime`；
//! - **`ServerPrompter`**：HTTP 端权限交互——`PermissionRequested` 事件推送到 SSE，
//!   客户端通过 `POST /sessions/{id}/permissions/{pid}` 回传决策；
//! - **ACP stdio**：作为 `minicoding serve --acp` 子模式。
//!
//! ## HTTP 路由（REST 风格，body 用 JSON）
//!
//! ```text
//! POST   /sessions                          → CreateSession
//! POST   /sessions/{id}/messages            → SendUserMessage（202 Accepted，turn 异步执行，结果经 SSE 推送）
//! POST   /sessions/{id}/cancel              → Cancel
//! POST   /sessions/{id}/undo                → Undo（若 journal 可用）
//! GET    /sessions                          → ListSessions
//! GET    /sessions/{id}                     → GetSession
//! GET    /sessions/{id}/events              → SSE 事件流（Last-Event-ID 恢复）
//! POST   /sessions/{id}/permissions/{pid}   → ResolvePermission
//! ```

pub mod acp;
pub(crate) mod bounded_io;
pub mod control_api;
pub mod http;
pub mod otel_init;
pub mod prompter;
pub mod runtime_builder;
pub mod session_mgr;
pub mod sse;
#[cfg(test)]
pub(crate) mod test_support;
pub(crate) mod turn_tail;
pub mod workspace;

pub use acp::{AcpError, serve_acp};
pub use http::{ServerConfig, generate_auth_token, serve};
pub use prompter::ServerPrompter;
pub use runtime_builder::{ServerRuntimeParams, build_runtime};
pub use session_mgr::{ServerSession, SessionManager, SessionManagerError};
