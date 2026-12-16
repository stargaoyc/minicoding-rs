"""Architecture, security, lifecycle, and code-hygiene invariant tests.

Run with:
    pytest -v eval/test_arch_invariants.py
"""
from __future__ import annotations

import json
import sys
from pathlib import Path

import pytest

EVAL_DIR = Path(__file__).resolve().parent
if str(EVAL_DIR) not in sys.path:
    sys.path.insert(0, str(EVAL_DIR))

import arch_metrics

REPORT = arch_metrics.build_report()
INVARIANT_CHECKS = REPORT["invariants"]["checks"]


@pytest.mark.parametrize("check_name", sorted(INVARIANT_CHECKS.keys()))
def test_architecture_invariant(check_name: str) -> None:
    entry = INVARIANT_CHECKS[check_name]
    assert entry["passed"], f"{check_name} failed: {entry['detail']}"


def test_eval_runner_has_no_emoji_noise() -> None:
    runner_text = (EVAL_DIR / "runner.py").read_text(encoding="utf-8")
    assert not arch_metrics.EMOJI_PATTERN.search(runner_text), (
        "eval/runner.py should use plain ASCII status markers instead of emoji"
    )


def test_eval_readme_matches_actual_tasks() -> None:
    readme = (EVAL_DIR / "README.md").read_text(encoding="utf-8")
    assert "interview/coding-agent-benchmarks.md" not in readme, (
        "eval/README.md references non-existent interview/coding-agent-benchmarks.md"
    )
    actual_dirs = sorted(
        p.name for p in (EVAL_DIR / "tasks").iterdir() if p.is_dir() and not p.name.startswith("_")
    )
    assert len(actual_dirs) >= 8, f"expected >= 8 real eval tasks, got {actual_dirs}"
    for d in actual_dirs:
        assert f"tasks/{d}" in readme, f"eval/README.md missing task directory tasks/{d}"
    for phantom in ("L1-002", "L2-002", "L3-002", "L3-003"):
        assert phantom not in readme, f"eval/README.md lists non-existent task {phantom}"


def test_no_ai_diary_comment_regression() -> None:
    diary_lines = REPORT["hygiene"]["ai_diary_comment_lines"]
    top_files = REPORT["hygiene"]["top_ai_diary_files"]
    assert diary_lines == 0, f"AI patch-diary comments found ({diary_lines}): {top_files}"


def test_metrics_report_snapshot_is_valid_json() -> None:
    report_path = EVAL_DIR / "arch_metrics_report.json"
    assert report_path.exists(), "eval/arch_metrics_report.json must be generated"
    data = json.loads(report_path.read_text(encoding="utf-8"))
    assert data["invariants"]["passed"] == data["invariants"]["total"]
    assert data["invariants"]["total"] == REPORT["invariants"]["total"]
    assert data["hygiene"]["rust_file_count"] > 100
