#!/usr/bin/env python3
"""Reproducible A/B ablation benchmark harness for minicoding-rs (RFC-0005 Track E).

Compares two harness profiles on the same 8-task benchmark suite (`eval/tasks/`):
  - `baseline`: minimal 6-tool profile, compression disabled, no verification gate
  - `v2-full`: full v2.3 harness (Hashline + repo.map + LSP + V2 compaction + stale-read mask
    + Verification Gate `--verify "cargo test --quiet"` on Rust tasks)

Usage:
  python3 eval/ablation.py --dry-run
  OPENAI_API_KEY=sk-xxx python3 eval/ablation.py --real --provider openai --model gpt-4o
"""
from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
sys.path.insert(0, str(ROOT.parent))
import eval.metrics as eval_metrics  # type: ignore[import-untyped]
import eval.runner as eval_runner  # type: ignore[import-untyped]

PROFILES: dict[str, dict] = {
    "baseline": {
        "description": "Minimal 6-tool profile, compression off, no verification gate",
        "extra_args": [],
        "verify_rust": False,
        "config_toml": '[tools]\nprofile = "minimal"\n[context]\ncompress = false\n[storage]\nbackend = "sqlite"\n',
    },
    "v2-standard": {
        "description": "Balanced Standard tool profile + V2 compaction + stale-read mask + Verification Gate",
        "extra_args": [],
        "verify_rust": True,
        "config_toml": '[tools]\nprofile = "standard"\n[context]\ncompress = true\n[storage]\nbackend = "sqlite"\n',
    },
    "v2-full": {
        "description": "Full v2.3 harness (Hashline + repo.map + V2 compaction + stale-read mask + Verification Gate)",
        "extra_args": [],
        "verify_rust": True,
        "config_toml": '[tools]\nprofile = "full"\n[context]\ncompress = true\n[storage]\nbackend = "sqlite"\n',
    },
}


def run_profile(
    profile_name: str,
    profile_cfg: dict,
    tasks: list[dict],
    base_extra: list[str],
    timeout_s: int,
    dry_run: bool,
    model_name: str = "gpt-4o",
) -> dict:
    """Execute or dry-run a single harness profile across all tasks."""
    rows: list[dict] = []
    for task in tasks:
        if dry_run:
            rows.append(
                {
                    "id": task["id"],
                    "layer": task.get("layer", "?"),
                    "passed": False,
                    "elapsed_s": 0.0,
                    "steps": 0,
                    "tool_calls": 0,
                    "cache_hit_pct": 0.0,
                    "cost_usd": 0.0,
                    "dry_run": True,
                }
            )
            continue

        with tempfile.TemporaryDirectory(
            prefix=f"minicoding-ablation-{profile_name}-",
            ignore_cleanup_errors=True,
        ) as tmp:
            tmp_path = Path(tmp)
            ws = eval_runner.prepare_workspace(task, tmp_path)
            home_dir = tmp_path / "home"
            home_dir.mkdir(parents=True, exist_ok=True)
            (home_dir / "config.toml").write_text(profile_cfg["config_toml"], encoding="utf-8")

            env = os.environ.copy()
            env["MINICODING_HOME"] = str(home_dir)

            cmd = [
                str(eval_runner.MINICODING),
                "exec",
                "--sandbox",
                "workspace-write",
                "--auto-approve",
                "--workdir",
                str(ws),
                *base_extra,
                *profile_cfg["extra_args"],
            ]
            if profile_cfg["verify_rust"] and (ws / "Cargo.toml").exists():
                cmd += ["--verify", "cargo test --quiet"]
            cmd.append(task["prompt"])

            t0 = time.time()
            try:
                proc = subprocess.run(
                    cmd,
                    check=False,
                    env=env,
                    capture_output=True,
                    text=True,
                    encoding="utf-8",
                    errors="replace",
                    timeout=timeout_s,
                )
                rc = proc.returncode
            except subprocess.TimeoutExpired:
                rc = -1
            elapsed = round(time.time() - t0, 2)
            passed = (rc == 0) and eval_runner.run_check(task, ws)[0]

            eval_metrics.MINICODING_HOME = home_dir
            eval_metrics.SESSIONS_DIR = home_dir / "sessions"
            eval_metrics.STATE_DB = home_dir / "state.db"
            m = eval_metrics.extract_metrics({})
            cost_usd = eval_metrics.cost_for(
                model_name,
                m.get("output_tokens", 0),
                input_tokens=m.get("input_tokens", 0),
                cache_read_tokens=m.get("cache_read_tokens", 0),
            )
            rows.append(
                {
                    "id": task["id"],
                    "layer": task.get("layer", "?"),
                    "passed": passed,
                    "elapsed_s": elapsed,
                    "steps": m.get("steps", 0),
                    "tool_calls": m.get("tool_calls", 0),
                    "input_tokens": m.get("input_tokens", 0),
                    "output_tokens": m.get("output_tokens", 0),
                    "cache_read_tokens": m.get("cache_read_tokens", 0),
                    "cache_hit_pct": m.get("cache_hit_pct", 0.0),
                    "cost_usd": cost_usd,
                    "dry_run": False,
                }
            )

    total = max(len(rows), 1)
    passed_cnt = sum(1 for r in rows if r["passed"])
    return {
        "profile": profile_name,
        "description": profile_cfg["description"],
        "passed": passed_cnt,
        "total": len(rows),
        "pass_rate_pct": round(100.0 * passed_cnt / total, 1),
        "avg_steps": round(sum(r["steps"] for r in rows) / total, 2),
        "avg_cache_hit_pct": round(sum(r["cache_hit_pct"] for r in rows) / total, 1),
        "total_cost_usd": round(sum(r["cost_usd"] for r in rows), 5),
        "tasks": rows,
    }


def render_markdown_table(summaries: list[dict]) -> str:
    lines = [
        "# minicoding-rs Harness Ablation Report",
        "",
        "| Profile | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |",
        "| :--- | :---: | :---: | :---: | :---: | :--- |",
    ]
    for s in summaries:
        lines.append(
            f"| `{s['profile']}` | {s['passed']}/{s['total']} ({s['pass_rate_pct']}%) "
            f"| {s['avg_steps']} | {s['avg_cache_hit_pct']}% | ${s['total_cost_usd']:.5f} | {s['description']} |"
        )
    lines.append("")
    return "\n".join(lines)


def main() -> None:
    ap = argparse.ArgumentParser(description="minicoding-rs A/B ablation benchmark")
    ap.add_argument("--layer", default=None, help="Filter tasks by layer prefix (L1|L2|L3|L4)")
    ap.add_argument(
        "--dry-run",
        action="store_true",
        help="Validate task matrix and report format without invoking LLM",
    )
    ap.add_argument("--real", action="store_true", help="Run against real LLM using OPENAI_API_KEY")
    ap.add_argument("--provider", default=None)
    ap.add_argument("--model", default=None)
    ap.add_argument("--api-base", default=None)
    ap.add_argument("--timeout", type=int, default=300)
    args = ap.parse_args()

    tasks = eval_runner.load_tasks(args.layer)
    if not tasks:
        print("No tasks found under eval/tasks/")
        sys.exit(1)

    base_extra: list[str] = []
    if not args.dry_run:
        eval_runner.build_minicoding()
        if args.real:
            if not os.environ.get("OPENAI_API_KEY"):
                print("Error: --real requires OPENAI_API_KEY")
                sys.exit(1)
            if args.provider:
                base_extra += ["--provider", args.provider]
            if args.model:
                base_extra += ["--model", args.model]
            if args.api_base:
                base_extra += ["--api-base", args.api_base]
        else:
            mock_base = os.environ.get("MINICODING_EVAL_MOCK_BASE", "")
            if not mock_base:
                print("Error: set MINICODING_EVAL_MOCK_BASE or pass --real / --dry-run")
                sys.exit(1)
            base_extra += [
                "--provider", "openai",
                "--model", args.model or "gpt-4o",
                "--api-base", mock_base,
                "--api-key", "sk-mock",
            ]

    model_name = args.model or os.environ.get("OPENAI_MODEL", "gpt-4o")
    summaries = [
        run_profile(name, cfg, tasks, base_extra, args.timeout, args.dry_run, model_name=model_name)
        for name, cfg in PROFILES.items()
    ]
    md = render_markdown_table(summaries)
    print(md)

    (ROOT / "ablation_results.json").write_text(
        json.dumps(summaries, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    (ROOT / "ablation_report.md").write_text(md, encoding="utf-8")


if __name__ == "__main__":
    main()
