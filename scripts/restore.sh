#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "Usage: CONFIRM_OLD_SERVER_FENCED=yes DATABASE_URL=postgres://... $0 <backup_dir>" >&2
  exit 1
fi

BACKUP_DIR="$1"
: "${DATABASE_URL:?DATABASE_URL must be set}"

if [[ "${CONFIRM_OLD_SERVER_FENCED:-}" != "yes" || "${CONFIRM_TARGET_DB_OVERWRITE:-}" != "yes" ]]; then
  echo "Error: Refusing to restore without CONFIRM_OLD_SERVER_FENCED=yes and CONFIRM_TARGET_DB_OVERWRITE=yes." >&2
  exit 1
fi

for cmd in pg_restore tcrs-admin; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "Error: required binary '$cmd' not found in PATH" >&2
    exit 1
  fi
done

if [[ ! -f "$BACKUP_DIR/database.dump" || ! -f "$BACKUP_DIR/manifest.json" || ! -f "$BACKUP_DIR/checksum.sha256" ]]; then
  echo "Error: $BACKUP_DIR must contain database.dump, manifest.json, and checksum.sha256" >&2
  exit 1
fi

if ! grep -qE '^[0-9a-f]{64}  database\.dump$' "$BACKUP_DIR/checksum.sha256" || ! grep -qE '^[0-9a-f]{64}  manifest\.json$' "$BACKUP_DIR/checksum.sha256"; then
  echo "Error: checksum.sha256 must contain valid 64-hex entries for database.dump and manifest.json" >&2
  exit 1
fi

echo "[1/4] Verifying SHA-256 checksums..."
if command -v sha256sum >/dev/null 2>&1; then
  (cd "$BACKUP_DIR" && sha256sum -c checksum.sha256)
elif command -v shasum >/dev/null 2>&1; then
  (cd "$BACKUP_DIR" && shasum -a 256 -c checksum.sha256)
else
  echo "Error: sha256sum or shasum is required" >&2
  exit 1
fi

echo "[2/4] Atomically restoring PostgreSQL database (--single-transaction)..."
pg_restore --single-transaction --clean --if-exists --no-owner --no-privileges -d "$DATABASE_URL" "$BACKUP_DIR/database.dump"

echo "[3/4] Putting all projects into RECONCILING with fresh server_epoch..."
tcrs-admin recovery begin-all

echo "[4/4] Recovery bootstrap complete. Operator checklist:"
echo "  1. Reissue API keys via: tcrs-admin key issue <project_slug> <member_key> <label>"
echo "  2. Start context-server (projects are in RECONCILING; normal start_task is blocked with 503)"
echo "  3. Reconcile active local receipts via: POST /api/v1/projects/<slug>/admin/reconcile-task"
echo "  4. Return each project to NORMAL via: POST /api/v1/projects/<slug>/admin/recovery-state (or tcrs-admin recovery complete <slug>)"
