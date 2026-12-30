"""Modular architecture and code-hygiene checks for minicoding-rs."""

from arch_checks.hygiene import (
    AI_DIARY_PATTERNS,
    CRATES_DIR,
    EMOJI_PATTERN,
    REPO_ROOT,
    TEST_MOD_PATTERN,
    collect_size_and_hygiene_metrics,
    read_text,
    strip_test_module,
)

__all__ = [
    "AI_DIARY_PATTERNS",
    "CRATES_DIR",
    "EMOJI_PATTERN",
    "REPO_ROOT",
    "TEST_MOD_PATTERN",
    "collect_size_and_hygiene_metrics",
    "read_text",
    "strip_test_module",
]
