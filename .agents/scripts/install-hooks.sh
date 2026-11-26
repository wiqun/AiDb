#!/usr/bin/env bash
# 一键启用 .agents/scripts 作为本地 Git Hooks 目录
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

chmod +x .agents/scripts/check_docs.py .agents/scripts/commit-msg .agents/scripts/pre-commit .agents/scripts/install-hooks.sh
git config core.hooksPath .agents/scripts

echo "Git hooks installed (core.hooksPath=.agents/scripts)."
