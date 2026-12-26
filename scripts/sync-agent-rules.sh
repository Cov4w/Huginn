#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
AGENTS_FILE="$ROOT_DIR/AGENTS.md"
CLAUDE_FILE="$ROOT_DIR/CLAUDE.md"

if [[ ! -s "$AGENTS_FILE" ]]; then
  echo "Error: AGENTS.md is missing or empty" >&2
  exit 1
fi

if [[ ! -f "$CLAUDE_FILE" ]]; then
  echo "Error: CLAUDE.md pointer is missing" >&2
  exit 1
fi

CLAUDE_CONTENT="$(<"$CLAUDE_FILE")"
CLAUDE_CONTENT="${CLAUDE_CONTENT%$'\r'}"
if [[ "$CLAUDE_CONTENT" != "@AGENTS.md" ]]; then
  echo "Error: CLAUDE.md must contain exact '@AGENTS.md' pointer (single source of truth policy)" >&2
  exit 1
fi

echo "OK: AGENTS.md single-source-of-truth check passed"
