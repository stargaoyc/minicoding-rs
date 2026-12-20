# minicoding-rs Harness Ablation Report

| Profile | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `baseline` | 8/8 (100.0%) | 2.25 | 37.4% | $0.05108 | Minimal 6-tool profile, compression off, no verification gate |
| `v2-standard` | 8/8 (100.0%) | 2.25 | 37.4% | $0.05108 | Balanced Standard tool profile + V2 compaction + stale-read mask + Verification Gate |
| `v2-full` | 8/8 (100.0%) | 2.25 | 37.4% | $0.05108 | Full v2.3 harness (Hashline + repo.map + V2 compaction + stale-read mask + Verification Gate) |
