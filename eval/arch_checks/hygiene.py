"""Workspace size, god-file, unwrap/expect, and comment-hygiene collectors."""
from __future__ import annotations

import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent.parent
CRATES_DIR = REPO_ROOT / "crates"

AI_DIARY_PATTERNS = [
    re.compile(r"此前[^。\n]{0,40}(?:现改为|已修|导致|漏|未)"),
    re.compile(r"§\d+-P[0-3]"),
    re.compile(r"\b(?:F|A|B|S)-(?!1-\d+-)\w+\b"),
    re.compile(r"2026-\d{2}-\d{2}\s*(?:收尾|修复|发布修复|更新|二次修复|CI 修复|用户反馈)"),
    re.compile(r"已实测复现"),
    re.compile(r"理论不可达"),
    re.compile(r"拆分反而降低"),
    re.compile(r"口径修正|能力矩阵收拢|诚实边界"),
]

EMOJI_PATTERN = re.compile(r"[\U0001F300-\U0001FAFF\u2600-\u27BF]")

TEST_MOD_PATTERN = re.compile(
    r"(?m)^#\[cfg\((?:test|all\(test,\s*[^)]+\))\)\]\s*\r?\n\s*mod\s+"
)


def read_text(rel_path: str) -> str:
    return (REPO_ROOT / rel_path).read_text(encoding="utf-8", errors="replace")


def strip_test_module(content: str) -> str:
    match = TEST_MOD_PATTERN.search(content)
    return content if match is None else content[: match.start()]


def collect_size_and_hygiene_metrics() -> dict:
    rs_files = sorted(CRATES_DIR.rglob("*.rs"))
    total_loc = 0
    god_files_1000: list[dict] = []
    prod_god_files_1000: list[dict] = []
    large_files_500: list[dict] = []
    max_file = {"path": "", "loc": 0}

    ai_diary_lines = 0
    ai_diary_by_file: dict[str, int] = {}
    non_test_unwrap_expect = 0
    unwrap_expect_by_file: dict[str, int] = {}
    emoji_hits = 0

    for path in rs_files:
        rel = path.relative_to(REPO_ROOT).as_posix()
        text = path.read_text(encoding="utf-8", errors="replace")
        lines = text.splitlines()
        loc = len(lines)
        total_loc += loc
        if loc > max_file["loc"]:
            max_file = {"path": rel, "loc": loc}
        is_test_only_file = (
            "/tests/" in rel
            or "/src/testing/" in rel
            or "/benches/" in rel
            or rel.endswith("_tests.rs")
        )
        if loc > 1000:
            god_files_1000.append({"path": rel, "loc": loc})
            if not is_test_only_file:
                prod_god_files_1000.append({"path": rel, "loc": loc})
        elif loc > 500:
            large_files_500.append({"path": rel, "loc": loc})

        file_diary = 0
        for line in lines:
            stripped = line.lstrip()
            if stripped.startswith("//") and any(
                p.search(stripped) for p in AI_DIARY_PATTERNS
            ):
                file_diary += 1
            if EMOJI_PATTERN.search(line):
                emoji_hits += 1
        if file_diary:
            ai_diary_lines += file_diary
            ai_diary_by_file[rel] = file_diary

        prod_code = strip_test_module(text)
        if not is_test_only_file:
            file_unwraps = len(re.findall(r"\.(?:unwrap|expect)\(", prod_code))
            if file_unwraps:
                non_test_unwrap_expect += file_unwraps
                unwrap_expect_by_file[rel] = file_unwraps

    for py_path in sorted((REPO_ROOT / "eval").glob("*.py")):
        if py_path.name in {"arch_metrics.py", "test_arch_invariants.py"}:
            continue
        py_text = py_path.read_text(encoding="utf-8", errors="replace")
        emoji_hits += len(EMOJI_PATTERN.findall(py_text))

    top_diary_files = sorted(
        ai_diary_by_file.items(), key=lambda kv: kv[1], reverse=True
    )[:10]
    top_unwrap_files = sorted(
        unwrap_expect_by_file.items(), key=lambda kv: kv[1], reverse=True
    )[:20]

    return {
        "rust_file_count": len(rs_files),
        "total_rust_loc": total_loc,
        "god_files_gt_1000_loc": len(god_files_1000),
        "prod_god_files_gt_1000_loc": len(prod_god_files_1000),
        "prod_god_files_list": prod_god_files_1000,
        "large_files_501_1000_loc": len(large_files_500),
        "max_file": max_file,
        "ai_diary_comment_lines": ai_diary_lines,
        "top_ai_diary_files": [
            {"path": p, "lines": c} for p, c in top_diary_files
        ],
        "non_test_unwrap_expect_calls": non_test_unwrap_expect,
        "top_unwrap_expect_files": [
            {"path": p, "calls": c} for p, c in top_unwrap_files
        ],
        "emoji_occurrences": emoji_hits,
    }
