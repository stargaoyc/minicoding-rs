# minicoding-rs Harness Ablation Report

> **Benchmark Mode: `real`** | Provider: `openai` | Model: `agnes-3.0-flash` | Generated (UTC): `2026-12-20T08:46:12Z`

| Profile | Mode | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `baseline` | `real` | 7/8 (87.5%) | 5.38 | 89.2% | $0.00669 | Minimal 6-tool profile, compression off, no verification gate |
| `v2-standard` | `real` | 8/8 (100.0%) | 7.12 | 90.6% | $0.01069 | Balanced Standard tool profile + V2 compaction + stale-read mask + Verification Gate |
| `v2-full` | `real` | 7/8 (87.5%) | 5.75 | 94.5% | $0.00809 | Full v2.3 harness (Hashline + repo.map + V2 compaction + stale-read mask + Verification Gate) |
