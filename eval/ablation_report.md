# minicoding-rs Harness Ablation Report

> **Benchmark Mode: `real`** | Provider: `openai` | Model: `agnes-3.0-flash` | Generated (UTC): `2026-12-27T09:28:22Z`

| Profile | Mode | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `baseline` | `real` | 8/10 (80.0%) | 5.4 | 88.5% | $0.00790 | Minimal 6-tool profile, compression off, no verification gate |
| `v2-standard` | `real` | 9/10 (90.0%) | 9.1 | 92.3% | $0.01738 | Balanced Standard tool profile + V2 compaction + stale-read mask + cross-language Verification Gate |
| `v2-full` | `real` | 10/10 (100.0%) | 10.5 | 94.3% | $0.01797 | Full harness (Hashline + unified repo.map + V2 compaction + stale-read mask + cross-language Verification Gate) |
