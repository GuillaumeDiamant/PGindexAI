#!/usr/bin/env bash
# ============================================================================
# rerun_demo.sh — reset and replay the PGindexAI demo (compatibility wrapper)
# ----------------------------------------------------------------------------
# The implementation now lives in install.sh — the flag is --rebuild-demo:
# ONE code path for the demo reset (the same spinner / screen-log split /
# ownership transfer as the install demo). A second copy of the psql plumbing
# in this file had drifted: it never re-transferred ownership, so after every
# reset the demo objects were owned by 'postgres' again and the daemon could
# not CREATE/DROP/REINDEX them (error 42501).
#
# Usage (unchanged for existing callers and docs):
#
#   sql/rerun_demo.sh
#
# which runs:
#
#   install.sh --rebuild-demo
#
# The log now lands in demo_install.log next to install.sh (the shared demo
# log) instead of rerun_demo.log next to this script.
# ============================================================================
set -euo pipefail

INSTALL_SH="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/install.sh"
if [[ ! -f "$INSTALL_SH" ]]; then
    echo "[✗] install.sh not found — run this from a full PGindexAI checkout." >&2
    exit 1
fi
exec bash "$INSTALL_SH" --rebuild-demo "$@"
