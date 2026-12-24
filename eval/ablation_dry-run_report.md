# minicoding-rs Harness Ablation Report

> **Benchmark Mode: `dry-run` (Placeholder Matrix Only)** — No LLM was invoked. Run `OPENAI_API_KEY=... python eval/ablation.py --real --provider openai --model gpt-4o` to collect and publish a real public baseline.

| Profile | Mode | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `baseline` | `dry-run` | 0/10 (0.0%) | 0.0 | 0.0% | $0.00000 | Minimal 6-tool profile, compression off, no verification gate |
| `v2-standard` | `dry-run` | 0/10 (0.0%) | 0.0 | 0.0% | $0.00000 | Balanced Standard tool profile + V2 compaction + stale-read mask + cross-language Verification Gate |
| `v2-full` | `dry-run` | 0/10 (0.0%) | 0.0 | 0.0% | $0.00000 | Full harness (Hashline + repo.map + repo.symbol + V2 compaction + stale-read mask + cross-language Verification Gate) |
