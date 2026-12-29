//! 压缩后状态保留断言（见 `docs/architecture.md`）。
//!
//! 压缩会改写历史消息（L1 遮罩、L2 摘要、L3 硬截断），`StateKeep` 在压缩前快照
//! 不可变状态（如 `system_prompt`），并在 debug 构建中于压缩后断言未被意外篡改。

/// 压缩状态保留快照。
///
/// 在 `compress_pipeline` 前通过 [`StateKeep::snapshot`] 捕获跨压缩不可丢失的
/// 状态，压缩后通过 [`StateKeep::assert_unchanged`] 断言未被篡改。
///
/// 断言仅在 debug 构建生效（`debug_assert_eq!`），release 构建为空操作。
#[derive(Debug, Clone)]
pub struct StateKeep {
    /// 系统 prompt 快照（压缩管道仅操作 `messages`，不应触碰）。
    system_prompt: String,
}

impl StateKeep {
    /// 快照当前跨压缩状态（`system_prompt` 不参与消息压缩）。
    #[must_use]
    pub fn snapshot(system_prompt: &str) -> Self {
        Self {
            system_prompt: system_prompt.to_string(),
        }
    }

    /// 断言压缩后跨压缩状态未被篡改（debug 模式）。
    ///
    /// 若压缩管道意外修改了 `system_prompt`，debug 构建立即 panic 暴露缺陷；release 为空操作。
    pub fn assert_unchanged(&self, current_system_prompt: &str) {
        debug_assert_eq!(
            self.system_prompt, current_system_prompt,
            "system_prompt 被压缩管道篡改"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_captures_system_prompt() {
        let keep = StateKeep::snapshot("you are an assistant");
        assert_eq!(keep.system_prompt, "you are an assistant");
    }

    #[test]
    fn assert_unchanged_passes_on_same_prompt() {
        let keep = StateKeep::snapshot("system prompt");
        // 不 panic 即通过
        keep.assert_unchanged("system prompt");
    }

    // debug_assert_eq! 仅在 debug 构建触发 panic，release 构建为空操作。
    // 此测试仅在 debug 构建运行（cargo test 默认 debug）。
    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "system_prompt 被压缩管道篡改")]
    fn assert_unchanged_panics_on_different_prompt() {
        let keep = StateKeep::snapshot("original");
        keep.assert_unchanged("mutated");
    }
}
