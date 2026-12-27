#!/usr/bin/env python3
"""Reproducible A/B ablation benchmark harness for minicoding-rs (RFC-0005 Track E).

Compares harness profiles on the benchmark suite (`eval/tasks/`, 10 cross-language tasks):
  - `baseline`: minimal 6-tool profile, compression disabled, no verification gate
  - `v2-standard`: balanced standard profile + V2 compaction + stale-read mask + auto language Verification Gate
  - `v2-full`: full harness (Hashline + unified repo.map + LSP + V2 compaction + stale-read mask
    + cross-language Verification Gate: `cargo test --quiet` / `python -m unittest` / `node --test`)

Usage:
  python3 eval/ablation.py --dry-run
  OPENAI_API_KEY=sk-xxx python3 eval/ablation.py --real --provider openai --model gpt-4o
"""
from __future__ import annotations

import argparse
import datetime
import json
import os
import shutil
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
        "verify_auto": False,
        "config_toml": '[tools]\nprofile = "minimal"\n[context]\ncompress = false\n[storage]\nbackend = "sqlite"\n',
    },
    "v2-standard": {
        "description": "Balanced Standard tool profile + V2 compaction + stale-read mask + cross-language Verification Gate",
        "extra_args": [],
        "verify_auto": True,
        "config_toml": '[tools]\nprofile = "standard"\n[context]\ncompress = true\n[storage]\nbackend = "sqlite"\n',
    },
    "v2-full": {
        "description": "Full harness (Hashline + unified repo.map + V2 compaction + stale-read mask + cross-language Verification Gate)",
        "extra_args": [],
        "verify_auto": True,
        "config_toml": '[tools]\nprofile = "full"\n[context]\ncompress = true\n[storage]\nbackend = "sqlite"\n',
    },
}


def verify_command_for_workspace(ws: Path) -> str | None:
    """按任务工作区语言自动匹配 Verification Gate 验证命令（Rust / Python / JS-TS）。"""
    if (ws / "Cargo.toml").is_file():
        return "cargo test --quiet"
    if any(ws.glob("test_*.py")):
        py = "python" if os.name == "nt" else ("python3" if shutil.which("python3") else "python")
        return f"{py} -m unittest discover -s . -p test_*.py"
    js_tests = sorted(p.name for p in ws.glob("*.test.mjs"))
    if js_tests:
        return f"node --test {' '.join(js_tests)}"
    return None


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
            if profile_cfg.get("verify_auto"):
                verify_cmd = verify_command_for_workspace(ws)
                if verify_cmd:
                    cmd += ["--verify", verify_cmd]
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


def render_markdown_table(
    summaries: list[dict],
    mode: str = "dry-run",
    provider: str = "none",
    model: str = "none",
    generated_at_utc: str = "",
) -> str:
    """渲染带明确运行模式声明（dry-run / mock / real）的消融对比报告，杜绝 Mock 冒充真实基线。"""
    if mode == "real":
        banner = (
            f"> **Benchmark Mode: `real`** | Provider: `{provider}` | Model: `{model}` "
            f"| Generated (UTC): `{generated_at_utc}`"
        )
    elif mode == "mock":
        banner = (
            "> **Benchmark Mode: `mock` (Harness Verification Only)** — "
            "Executed against deterministic `eval/mock_server.py`. "
            "NOT real LLM capability data; run `python eval/ablation.py --real --provider <p> --model <m>` "
            "to publish a real public baseline."
        )
    else:
        banner = (
            "> **Benchmark Mode: `dry-run` (Placeholder Matrix Only)** — "
            "No LLM was invoked. Run `OPENAI_API_KEY=... python eval/ablation.py --real --provider openai --model gpt-4o` "
            "to collect and publish a real public baseline."
        )

    lines = [
        "# minicoding-rs Harness Ablation Report",
        "",
        banner,
        "",
        "| Profile | Mode | Pass Rate | Avg Steps | Avg Cache Hit % | Total Cost (USD) | Description |",
        "| :--- | :---: | :---: | :---: | :---: | :---: | :--- |",
    ]
    for s in summaries:
        lines.append(
            f"| `{s['profile']}` | `{mode}` | {s['passed']}/{s['total']} ({s['pass_rate_pct']}%) "
            f"| {s['avg_steps']} | {s['avg_cache_hit_pct']}% | ${s['total_cost_usd']:.5f} | {s['description']} |"
        )
    lines.append("")
    return "\n".join(lines)


def _existing_report_is_real(results_path: Path) -> bool:
    if not results_path.is_file():
        return False
    try:
        data = json.loads(results_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return False
    return isinstance(data, list) and any(
        isinstance(item, dict) and item.get("mode") == "real" for item in data
    )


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
    ap.add_argument(
        "--force-overwrite-real",
        action="store_true",
        help="Allow non-real runs (dry-run/mock) to overwrite an existing real baseline report",
    )
    args = ap.parse_args()

    tasks = eval_runner.load_tasks(args.layer)
    if not tasks:
        print("No tasks found under eval/tasks/")
        sys.exit(1)

    run_mode = "dry-run" if args.dry_run else ("real" if args.real else "mock")
    provider_label = args.provider or ("none" if args.dry_run else "openai")
    model_name = args.model or (
        "none" if args.dry_run else os.environ.get("OPENAI_MODEL", "gpt-4o")
    )
    generated_at = datetime.datetime.now(datetime.UTC).strftime("%Y-%m-%dT%H:%M:%SZ")

    base_extra: list[str] = []
    if not args.dry_run:
        eval_runner.build_minicoding()
        if args.real:
            effective_base = args.api_base or os.environ.get("OPENAI_API_BASE", "")
            is_loopback = any(
                h in effective_base.lower()
                for h in ("://127.0.0.1", "://localhost", "://[::1]")
            )
            if not os.environ.get("OPENAI_API_KEY") and not is_loopback:
                print("Error: --real requires OPENAI_API_KEY (unless --api-base is a loopback endpoint)")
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
                "--model", model_name,
                "--api-base", mock_base,
                "--api-key", "sk-mock",
            ]

    summaries = [
        {
            **run_profile(
                name, cfg, tasks, base_extra, args.timeout, args.dry_run, model_name=model_name
            ),
            "mode": run_mode,
            "provider": provider_label,
            "model": model_name,
            "generated_at_utc": generated_at,
        }
        for name, cfg in PROFILES.items()
    ]
    md = render_markdown_table(
        summaries,
        mode=run_mode,
        provider=provider_label,
        model=model_name,
        generated_at_utc=generated_at,
    )
    print(md)

    results_path = ROOT / "ablation_results.json"
    report_path = ROOT / "ablation_report.md"
    if run_mode != "real" and not args.force_overwrite_real and _existing_report_is_real(results_path):
        results_path = ROOT / f"ablation_{run_mode}_results.json"
        report_path = ROOT / f"ablation_{run_mode}_report.md"
        print(
            f"[guard] Preserving published real baseline; wrote {run_mode} output to {report_path.name}"
        )

    results_path.write_text(
        json.dumps(summaries, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )
    report_path.write_text(md, encoding="utf-8")


if __name__ == "__main__":
    main()
