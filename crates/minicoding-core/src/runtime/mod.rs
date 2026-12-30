//! Runtime 聚合根 + Agent 循环 + 事件总线。
//!
//! `Runtime` 持有所有可替换能力（`Arc<dyn Trait>`），驱动单轮对话循环。
//! `rt.rs` 保留循环主链（`run_turn`/stream/工具分桶），内聚单元按职责拆分：
//! `sourcing`（事件溯源）/`permission`（权限+Hook 管道）/`denial`（沙箱拒绝与
//! 回退）/`hot_config`（白名单热更新）/`workdir`（工作区切换）。
//!
//! 详见 `docs/architecture.md`。

mod accumulator;
mod actor;
mod builder;
mod denial;
mod dispatch;
mod event;
pub mod harness;
pub(crate) mod hot_config;
mod permission;
mod permission_exec;
mod plan_handle;
pub mod repair;
pub mod repeat_guard;
mod rt;
mod rt_checkpoint;
mod rt_stream;
mod rt_turn;
mod sourcing;
mod workdir;

pub use accumulator::DeltaAccumulator;
pub use actor::{SessionActor, SessionCommand, SessionHandle, SessionStatus, WorkspaceSnapshot};
pub use builder::RuntimeBuilder;
pub use event::{Event, EventBus};
pub use harness::{
    ALLOWED_IMAGE_MIMES, MAX_FILE_ATTACHMENT_BYTES, MAX_IMAGE_ATTACHMENT_BYTES,
    build_permission_diff_preview, build_user_message_from_input, encode_base64,
    is_allowed_image_mime,
};
pub use rt::{Runtime, TurnPhase};
