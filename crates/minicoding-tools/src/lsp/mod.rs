//! Agent 侧 LSP Client 与 Post-Edit 自动诊断中间件（feature `lsp-client`，RFC-0003 Stage 5）。

pub mod manager;
pub mod middleware;
pub mod tools;
pub mod transport;

pub use manager::{
    LspClientManager, LspDiagnostic, LspServerSpec, LspShutdownGuard, format_diagnostics,
    path_to_file_uri, server_spec_for_path,
};
pub use middleware::LspDiagnosticsMiddleware;
pub use tools::{
    LspDefinitionTool, LspDiagnosticsTool, LspReferencesTool, LspSymbolsTool, register_lsp_tools,
};
pub use transport::{MAX_LSP_FRAME_BYTES, read_lsp_frame, write_lsp_frame};
