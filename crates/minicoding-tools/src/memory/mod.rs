//! 跨会话持久化记忆工具组（`memory.read` 只读按需展开 + `memory.write` 写入单一 SQLite 记忆池）。
//!
//! 设计要点（见 `docs/data-model.md` 与 `docs/rules.md` C-27）：
//! - **`memory.read`（`SideEffect::None`）**：配合 `AutoMemoryContributor` 注入的主题索引指针表，
//!   由模型按 `topic` 或 BM25 `query` 按需拉取完整记忆正文，避免每轮全量灌入系统提示；
//! - **`memory.write`（`SideEffect::FileWrite`）**：统一写入 SQLite `auto_memories` 持久化记忆池，
//!   按 `topic` 去重更新，含指令性内容按 C-27 降级受限 `Ask`。

mod read;
mod write;

pub use read::{AutoMemoryReader, MemoryRead};
pub use write::{
    AutoMemoryWriter, InMemoryAutoMemory, MemoryCategory, MemoryWrite, MemoryWriteTarget,
};

use minicoding_core::tool::ToolRegistry;
use std::sync::Arc;

/// 注册 `memory.read` 与 `memory.write` 工具到 `registry`（默认使用内存 [`InMemoryAutoMemory`]，生产路径注入持久化适配器）。
pub fn register_memory_tools(registry: &mut ToolRegistry) {
    let mem = Arc::new(InMemoryAutoMemory::new());
    let reader: Arc<dyn AutoMemoryReader> = Arc::clone(&mem) as Arc<dyn AutoMemoryReader>;
    let writer: Arc<dyn AutoMemoryWriter> = mem;
    registry.register(Arc::new(MemoryRead::new(reader)));
    registry.register(Arc::new(MemoryWrite::new(writer)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_memory_tools_registers_read_and_write() {
        let mut registry = ToolRegistry::new();
        register_memory_tools(&mut registry);
        assert!(registry.get("memory.read").is_some());
        assert!(registry.get("memory.write").is_some());
        assert_eq!(registry.len(), 2);
    }

    #[test]
    fn register_memory_tools_sets_expected_side_effects() {
        let mut registry = ToolRegistry::new();
        register_memory_tools(&mut registry);
        let read_tool = registry
            .get("memory.read")
            .expect("memory.read should be registered");
        assert_eq!(
            read_tool.side_effect(),
            minicoding_core::model::SideEffect::None
        );

        let write_tool = registry
            .get("memory.write")
            .expect("memory.write should be registered");
        assert_eq!(
            write_tool.side_effect(),
            minicoding_core::model::SideEffect::FileWrite
        );
    }
}
