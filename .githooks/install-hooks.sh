#!/usr/bin/env bash
# 一键启用 .githooks 作为本地 Git Hooks 目录
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
cd "$repo_root"

chmod +x .githooks/commit-msg .githooks/pre-commit .githooks/install-hooks.sh .agents/scripts/check_docs.py
git config core.hooksPath .githooks

echo "Git hooks installed (core.hooksPath=.githooks)."
