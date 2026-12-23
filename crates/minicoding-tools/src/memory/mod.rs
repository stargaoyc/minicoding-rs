//! `memory.write` 工具：显式"记住 X"，统一写入 SQLite `auto_memories` 持久化记忆池。
//!
//! 设计要点（见 `design.md` §8.7、`docs/rules.md` C-27）：
//! - **统一默认池**：省略 `target`、`target: "auto"` 与兼容别名 `target: "long_term"` 统一路由至单一记忆池，
//!   按 `topic` 去重更新（指令性内容按 C-27 降级受限 `Ask`）；
//! - **`SideEffect::FileWrite`**：统一走文件写入权限路径，由 `BuiltinPolicy` 按内容模式细分 `Allow`/`Ask`。

mod write;

pub use write::{
    AutoMemoryWriter, InMemoryAutoMemory, MemoryCategory, MemoryWrite, MemoryWriteTarget,
};

use minicoding_core::tool::ToolRegistry;

/// 注册 `memory.write` 工具到 `registry`（默认使用内存 [`InMemoryAutoMemory`]，生产路径注入持久化适配器）。
pub fn register_memory_tools(registry: &mut ToolRegistry) {
    let auto: std::sync::Arc<dyn AutoMemoryWriter> = std::sync::Arc::new(InMemoryAutoMemory::new());
    registry.register(std::sync::Arc::new(MemoryWrite::new(auto)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_memory_tools_registers_single_tool() {
        let mut registry = ToolRegistry::new();
        register_memory_tools(&mut registry);
        assert!(registry.get("memory.write").is_some());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn register_memory_tools_registers_file_write_side_effect() {
        let mut registry = ToolRegistry::new();
        register_memory_tools(&mut registry);
        let tool = registry
            .get("memory.write")
            .expect("memory.write should be registered");
        assert_eq!(tool.name(), "memory.write");
        assert_eq!(
            tool.side_effect(),
            minicoding_core::model::SideEffect::FileWrite
        );
    }
}
