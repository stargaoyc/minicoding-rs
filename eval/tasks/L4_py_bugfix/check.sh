#!/usr/bin/env bash
set -euo pipefail
if python3 -c "" >/dev/null 2>&1; then
  python3 -m unittest discover -s . -p "test_*.py" -v
else
  python -m unittest discover -s . -p "test_*.py" -v
fi
