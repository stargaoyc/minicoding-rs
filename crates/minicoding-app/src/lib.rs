//! # minicoding-app
//!
//! 统一应用宿主层（RFC-0002 Stage 3 合并自 `sdk` + `server` + `cli` + `tui`）：
//! - `sdk`：嵌入 API 与单一 Runtime 装配根；
//! - `server`：HTTP/SSE + ACP 多前端接入层（`serve` feature）；
//! - `cli`：命令行子命令与交互式 REPL；
//! - `tui`：`ratatui` 全屏终端交互界面（`tui` feature）。

pub mod cli;
pub mod sdk;
#[cfg(feature = "serve")]
pub mod server;
pub mod telemetry;
#[cfg(feature = "tui")]
pub mod tui;

pub use sdk::{Client, ClientBuilder, DeltaStream, InProcessSubagentRunner, SdkError};

/// 全 crate 测试共享的 `MINICODING_HOME` 串行化锁与 RAII 守卫。
///
/// 合并 `cli` / `sdk` / `server` / `tui` 至同一 `minicoding-app` crate 后，所有修改
/// 全局环境变量 `MINICODING_HOME` 的同步/异步测试必须共享同一把锁，避免并行竞态与
/// 临时目录提前释放引发 `os error 3`。
#[cfg(test)]
pub(crate) mod test_env {
    pub static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    pub struct EnvGuard {
        original: Option<String>,
    }

    impl EnvGuard {
        pub fn set(value: &str) -> Self {
            let original = std::env::var("MINICODING_HOME").ok();
            // SAFETY: ENV_LOCK 串行化本 crate 内全部 MINICODING_HOME 读写。
            unsafe { std::env::set_var("MINICODING_HOME", value) };
            Self { original }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: 同 `set()`，Drop 时恢复原值，即使测试 panic 也不会污染后续用例。
            match &self.original {
                Some(v) => unsafe { std::env::set_var("MINICODING_HOME", v) },
                None => unsafe { std::env::remove_var("MINICODING_HOME") },
            }
        }
    }
}
