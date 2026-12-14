//! 架构守卫：L1 能力实现 crate 只允许依赖 L0 `minicoding-core`。
#[test]
fn workspace_deps_stay_within_whitelist() {
    minicoding_core::testing::manifest_guard::assert_workspace_deps(&["minicoding-core"]);
}
