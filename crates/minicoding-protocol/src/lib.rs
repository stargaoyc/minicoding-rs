//! # minicoding-protocol
//!
//! 前后端协议契约：JSON-RPC 2.0 wire types + `Event` / `Workspace` DTO。
//!
//! 独立于实现 crate，定义 CLI / TUI / HTTP Server / ACP 适配器共用的
//! 线协议类型。`Event` 携带 `seq: u64` 单调递增序列号，支持 SSE cursor 恢复；
//! broadcast 溢出时发 `RehydrateRequired` 通知客户端重拉 snapshot。
//!
//! 详见 `docs/modules.md` §15、`docs/design.md` §24。

pub mod cursor;
pub mod event;
pub mod jsonrpc;
pub mod rehydrate;
pub mod workspace;

pub use cursor::EventCursor;
pub use event::{EventDto, EventKind};
pub use jsonrpc::{Error as RpcError, Id, Notification, Request, Response, Version};
pub use rehydrate::RehydrateRequired;
pub use workspace::{
    WorkspaceDiffEntry, WorkspaceDiffResponse, WorkspaceFileChange, WorkspaceListEntry,
    WorkspaceListResponse, WorkspaceReadResponse, WorkspaceRoot, WorkspaceSwitchResponse,
};
