//! 架构守卫：L3 应用宿主 crate 只允许依赖 L0/L1/L2 核心与能力 crate，不依赖桌面壳。
#[test]
fn architecture_deps_whitelist() {
    minicoding_core::testing::manifest_guard::assert_workspace_deps(&[
        "minicoding-core",
        "minicoding-protocol",
        "minicoding-providers",
        "minicoding-sandbox",
        "minicoding-store",
        "minicoding-tools",
    ]);
}

/// 能力矩阵守卫：确保 server 工具装配与 SDK 单一装配根完全一致。
#[cfg(feature = "serve")]
#[test]
fn capability_matrix_server_matches_sdk_assembly() {
    let event_bus_sdk = minicoding_core::runtime::EventBus::new();
    let sdk = minicoding_app::sdk::builder::assemble_sdk_tool_registry(
        &event_bus_sdk,
        std::sync::Arc::new(minicoding_store::LongTermMemory::default()),
        std::sync::Arc::new(minicoding_store::AutoMemory::default()),
        std::sync::Arc::new(minicoding_core::skill::NoopSkillStore),
    );

    let event_bus_server = minicoding_core::runtime::EventBus::new();
    let server = minicoding_app::server::runtime_builder::assemble_server_tool_registry(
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
