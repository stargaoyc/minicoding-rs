# 历史文档归档

本目录保存已退役或已完成落地的历史文档（早期 18-crate 阶段设计稿与已全部落地的架构 RFC 0001–0010），仅作演进溯源参考，**不再作为当前实现规范**。

- **早期 v1.x 设计与过程稿**：`v1-*.md`、`m9-design.md`
- **已落地架构 RFC（0001–0010）**：[`rfcs/README.md`](rfcs/README.md)
- **历史评估草稿与原始日志**：`eval/`（`dry-run` 占位矩阵与副本报告，现行基准见 [`eval/ablation_report.md`](../../eval/ablation_report.md)）

当前权威文档位于 [`docs/`](../)：

| 主题 | 现行文档 |
| :--- | :--- |
| 项目总览与快速入口 | [`README.md`](../../README.md) · [`docs/getting-started.md`](../getting-started.md) |
| 架构与 `7+1` Crate 边界 | [`docs/architecture.md`](../architecture.md) |
| 安全模型、Shell AST 与沙箱 | [`docs/security.md`](../security.md) · [`docs/rules.md`](../rules.md) |
| Trait、SDK、HTTP/SSE 与配置接口 | [`docs/api.md`](../api.md) · [`docs/config.schema.json`](../config.schema.json) |
| 存储格式与数据模型 | [`docs/data-model.md`](../data-model.md) |
| Hooks 协议与可观测性 | [`docs/hooks.md`](../hooks.md) · [`docs/observability.md`](../observability.md) |
| 构建指南与常见问题 | [`docs/build-guide.md`](../build-guide.md) · [`docs/troubleshooting.md`](../troubleshooting.md) |
