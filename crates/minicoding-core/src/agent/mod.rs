//! 子 Agent 模块（`SubagentRunner` trait 与兜底实现）。
//!
//! `task.spawn` 工具持有 `Arc<dyn SubagentRunner>` 反向调用 Runtime 派发子 Agent
//! （与 `plan.exit` 持有 `Arc<dyn PlanModeController>` 同构，避免 core 依赖 tools）。
//! Runtime 默认注入 `NoopSubagentRunner`（未注入实现时显式报错）；
//! 生产路径由宿主注入 `InProcessSubagentRunner`（可嵌套 `minicoding-tools::WorktreeSubagentRunner`）。

mod runner;

pub use runner::{NoopSubagentRunner, SubagentRunner};
