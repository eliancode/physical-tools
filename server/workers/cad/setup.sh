#!/usr/bin/env bash
# Creates .venv (Python 3.12) and installs the worker's dependencies. Safe to re-run.
set -euo pipefail
cd "$(dirname "$0")"

if ! command -v uv >/dev/null 2>&1; then
    echo "uv is required: https://docs.astral.sh/uv/" >&2
    exit 1
fi

if [ ! -x .venv/bin/python ]; then
    if ! uv python find 3.12 >/dev/null 2>&1; then
        uv python install 3.12
    fi
    uv venv --python 3.12 .venv
fi

uv pip install --python .venv/bin/python -r pyproject.toml --extra dev

echo "$(pwd)/.venv/bin/python"
