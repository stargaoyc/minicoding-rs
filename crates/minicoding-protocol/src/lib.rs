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

#[cfg(all(test, feature = "ts"))]
mod ts_export {
    use std::path::Path;
    use ts_rs::TS;

    /// 显式按需导出 `minicoding-protocol` 的 TypeScript 契约到 `crates/minicoding-web/src/api/generated/`。
    #[test]
    #[ignore = "run via `pnpm --dir crates/minicoding-web run gen-types`"]
    fn export_ts_bindings() -> Result<(), ts_rs::ExportError> {
        let out_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../minicoding-web/src/api/generated");
        crate::EventDto::export_all_to(&out_dir)?;
        crate::EventKind::export_all_to(&out_dir)?;
        crate::Version::export_all_to(&out_dir)?;
        crate::Id::export_all_to(&out_dir)?;
        crate::Request::export_all_to(&out_dir)?;
        crate::Notification::export_all_to(&out_dir)?;
        crate::Response::export_all_to(&out_dir)?;
        crate::RpcError::export_all_to(&out_dir)?;
        crate::RehydrateRequired::export_all_to(&out_dir)?;
        crate::WorkspaceRoot::export_all_to(&out_dir)?;
        crate::WorkspaceListEntry::export_all_to(&out_dir)?;
        crate::WorkspaceListResponse::export_all_to(&out_dir)?;
        crate::WorkspaceReadResponse::export_all_to(&out_dir)?;
        crate::WorkspaceFileChange::export_all_to(&out_dir)?;
        crate::WorkspaceDiffEntry::export_all_to(&out_dir)?;
        crate::WorkspaceDiffResponse::export_all_to(&out_dir)?;
        crate::WorkspaceSwitchResponse::export_all_to(&out_dir)?;
        Ok(())
    }
}
