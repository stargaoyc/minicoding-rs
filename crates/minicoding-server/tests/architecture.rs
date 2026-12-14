//! 架构守卫：server 是多前端接入层，依赖 core/protocol/sdk（统一装配根）及必要实现 crate，
//! 不依赖 cli/tui/desktop。
#[test]
fn architecture_deps_whitelist() {
    minicoding_core::testing::manifest_guard::assert_workspace_deps(&[
        "minicoding-core",
        "minicoding-protocol",
        "minicoding-policy",
        "minicoding-tools",
        "minicoding-context",
        "minicoding-storage",
        "minicoding-providers",
        "minicoding-memory",
        "minicoding-journal",
        "minicoding-sandbox",
        "minicoding-sdk",
    ]);
}

/// 能力矩阵守卫：确保 server 工具装配与 SDK 装配完全一致。
#[test]
fn capability_matrix_server_matches_sdk_assembly() {
    // SDK 装配（真实生产函数）：readonly + ui + write + shell + git + web + task + memory + skill
    let event_bus_sdk = minicoding_core::runtime::EventBus::new();
    let sdk = minicoding_sdk::builder::assemble_sdk_tool_registry(
        &event_bus_sdk,
        std::sync::Arc::new(minicoding_memory::LongTermMemory::default()),
        std::sync::Arc::new(minicoding_memory::AutoMemory::default()),
        std::sync::Arc::new(minicoding_core::skill::NoopSkillStore),
    );

    // server 装配（真实生产函数）：readonly + write + shell + task + git + web + ui + memory + skill
    let event_bus_server = minicoding_core::runtime::EventBus::new();
    let server = minicoding_server::runtime_builder::assemble_server_tool_registry(
        &event_bus_server,
        std::sync::Arc::new(minicoding_core::skill::NoopSkillStore),
    );

    let sdk_names: std::collections::BTreeSet<String> =
        sdk.schemas().into_iter().map(|s| s.name).collect();
    let server_names: std::collections::BTreeSet<String> =
        server.schemas().into_iter().map(|s| s.name).collect();

    assert_eq!(
        server_names,
        sdk_names,
        "server 与 SDK 工具集漂移：server 独有={:?} SDK 独有={:?}",
        server_names.difference(&sdk_names).collect::<Vec<_>>(),
        sdk_names.difference(&server_names).collect::<Vec<_>>(),
    );
}
