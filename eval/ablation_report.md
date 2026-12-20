# minicoding-rs Harness Ablation Report

> **Benchmark Mode: `dry-run` (Placeholder Matrix Only)** — No LLM was invoked. Run `OPENAI_API_KEY=... python eval/ablation.py --real --provider openai --model gpt-4o` to collect and publish a real public baseline.

| Profile | Mode | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |
| :--- | :---: | :---: | :---: | :---: | :---: | :--- |
| `baseline` | `dry-run` | 0/8 (0.0%) | 0.0 | 0.0% | $0.00000 | Minimal 6-tool profile, compression off, no verification gate |
| `v2-full` | `dry-run` | 0/8 (0.0%) | 0.0 | 0.0% | $0.00000 | Full v2.3 harness (Hashline + repo.map + V2 compaction + stale-read mask + Verification Gate) |
