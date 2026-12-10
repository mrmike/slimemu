#!/usr/bin/env bash
# Configure this repository clone to use the tracked Git hooks in .githooks/.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
chmod +x "$REPO_ROOT/.githooks/pre-commit" "$REPO_ROOT/.githooks/pre-push"
git -C "$REPO_ROOT" config core.hooksPath .githooks
echo "Installed Git hooks (core.hooksPath=.githooks)."
