# minicoding-rs Harness Ablation Report

| Profile | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `baseline` | 0/8 (0.0%) | 2.25 | 0.0% | $0.00000 | Minimal 6-tool profile, compression off, no verification gate |
| `v2-full` | 0/8 (0.0%) | 2.25 | 0.0% | $0.00000 | Full v2.3 harness (Hashline + repo.map + V2 compaction + stale-read mask + Verification Gate) |
