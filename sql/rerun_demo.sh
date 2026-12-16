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
# Usage:
#
#   sql/rerun_demo.sh                 # reset the demo (unchanged behavior)
#   sql/rerun_demo.sh --bench         # reset the demo, then run the
#                                     # performance bench (7 cycles)
#   sql/rerun_demo.sh --bench=10      # same, with 10 bench cycles
#
# Bare `sql/rerun_demo.sh` runs:
#
#   install.sh --rebuild-demo
#
# `--bench` runs the reset first (the bench only exercises the Laya + DDL
# steps when the analysis layers have fresh proposals to work on), then:
#
#   sql/bench_profile.sh [N]
#
# The log of the reset lands in demo_install.log next to install.sh (the
# shared demo log); the bench report goes to stdout.
# ============================================================================
set -euo pipefail

BENCH=0
BENCH_N=""
ARGS=()
for arg in "$@"; do
  case "$arg" in
    --bench)
      BENCH=1
      ;;
    --bench=*)
      BENCH=1
      BENCH_N="${arg#--bench=}"
      ;;
    --*)
      echo "[✗] unknown option: $arg" >&2
      echo "    usage: sql/rerun_demo.sh [--bench[=N]]" >&2
      exit 1
      ;;
    *)
      ARGS+=("$arg")
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
INSTALL_SH="$REPO_ROOT/install.sh"
if [[ ! -f "$INSTALL_SH" ]]; then
    echo "[✗] install.sh not found — run this from a full PGindexAI checkout." >&2
    exit 1
fi

if [[ $BENCH -eq 0 ]]; then
  # No bench: keep the historical one-shot exec.
  exec bash "$INSTALL_SH" --rebuild-demo "${ARGS[@]+"${ARGS[@]}"}"
fi

# Bench requested: run the reset (same code path), then the bench.
bash "$INSTALL_SH" --rebuild-demo "${ARGS[@]+"${ARGS[@]}"}"
if [[ -n "$BENCH_N" ]]; then
  bash "$REPO_ROOT/sql/bench_profile.sh" "$BENCH_N"
else
  bash "$REPO_ROOT/sql/bench_profile.sh"
fi
