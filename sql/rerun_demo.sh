#!/usr/bin/env bash
# ============================================================================
# rerun_demo.sh — reset and replay the PGindexAI demo
# ----------------------------------------------------------------------------
# After a previous install, the demo database (pgindexai_demo) is stale:
# the daemon may have applied proposals (indexes dropped / created) and
# pg_stat_statements has accumulated counters across runs. This script
# restores the initial state:
#
#   1. disconnect the sessions attached to pgindexai_demo (else DROP is blocked);
#   2. drop the database;
#   3. rebuild it from scratch — demo_schema.sql (7 tables, ≈ 782k rows,
#      23 indexes, pg_stat_statements + pgstattuple);
#   4. replay the 9-phase workload — demo_workload.sql (a few minutes).
#
# Afterwards the counters start from zero and
#   pgindexai run --dry-run -c sql/pgindexai.test.yaml
# reproduces the fresh-install proposals (see sql/README.md).
#
# Usage — from anywhere; the script finds the SQL files next to itself:
#   sql/rerun_demo.sh
#
# Talks to PostgreSQL as the superuser, with the same modes as install.sh;
# the first candidate that answers SELECT 1 wins:
#   - PGPASSWORD set  → password mode (psql -U postgres)
#   - running as the  → plain psql
#     postgres OS user
#   - sudo available  → peer mode (sudo -n -u postgres psql)
#   - otherwise       → direct (psql -U postgres, e.g. trust auth)
# The SQL files are fed to psql on STDIN (not -f): in peer mode the
# postgres OS user may not read files under your private home — the same
# reason as demo_psql in install.sh.
# ============================================================================
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCHEMA_SQL="$SCRIPT_DIR/demo_schema.sql"
WORKLOAD_SQL="$SCRIPT_DIR/demo_workload.sql"
DEMO_DB="pgindexai_demo"
POSTGRES_USER="${PGADMIN_USER:-postgres}"

if [[ -t 2 ]]; then
    C_INFO=$'\033[1;32m'; C_WARN=$'\033[1;33m'; C_FAIL=$'\033[1;31m'; C_OFF=$'\033[0m'
else
    C_INFO=""; C_WARN=""; C_FAIL=""; C_OFF=""
fi
info() { printf '%s[info]%s %s\n' "$C_INFO" "$C_OFF" "$*"; }
warn() { printf '%s[warn]%s %s\n' "$C_WARN" "$C_OFF" "$*" >&2; }
fail() { printf '%s[fail]%s %s\n' "$C_FAIL" "$C_OFF" "$*" >&2; exit 1; }

command -v psql >/dev/null 2>&1 \
    || fail "psql not found in PATH — install the PostgreSQL client tools first."
[[ -f "$SCHEMA_SQL" ]]   || fail "$SCHEMA_SQL not found next to this script."
[[ -f "$WORKLOAD_SQL" ]] || fail "$WORKLOAD_SQL not found next to this script."

# ── Connection ──────────────────────────────────────────────────────────
# Probe each candidate (timeout + stdin from /dev/null so a password prompt
# can never hang the script) and keep the first one that answers.
PSQL=()
try_psql() { timeout 10 "$@" -tAc "SELECT 1" </dev/null >/dev/null 2>&1; }

# psql_env CMD [ARGS...] — run a command with PGPASSWORD in the ENVIRONMENT,
# never in argv (CWE-214): the shell prefix assignment puts the value in
# envp, where `ps` / /proc/*/cmdline cannot see it. The previous form —
# `env PGPASSWORD=…` as the first element of the command array — left it in
# the argv, readable by any local user until the exec.
psql_env() {
    if [[ -n "${PGPASSWORD:-}" ]]; then
        PGPASSWORD="$PGPASSWORD" "$@"
    else
        "$@"
    fi
}

if [[ -n "${PGPASSWORD:-}" ]]; then
    if psql_env timeout 10 psql -U "$POSTGRES_USER" -tAc "SELECT 1" </dev/null >/dev/null 2>&1; then
        PSQL=(psql -U "$POSTGRES_USER")
    fi
fi
if [[ ${#PSQL[@]} -eq 0 ]] && [[ "$(id -un)" == "$POSTGRES_USER" ]]; then
    if try_psql psql; then PSQL=(psql); fi
fi
if [[ ${#PSQL[@]} -eq 0 ]] && command -v sudo >/dev/null 2>&1; then
    if try_psql sudo -n -u "$POSTGRES_USER" psql; then
        PSQL=(sudo -n -u "$POSTGRES_USER" psql)
    fi
fi
if [[ ${#PSQL[@]} -eq 0 ]]; then
    if try_psql psql -U "$POSTGRES_USER"; then PSQL=(psql -U "$POSTGRES_USER"); fi
fi
[[ ${#PSQL[@]} -gt 0 ]] \
    || fail "cannot reach PostgreSQL as '$POSTGRES_USER' (tried: password, sudo peer, direct). Fix pg_hba.conf or set PGPASSWORD, then re-run."

# run_sql DB SQL_TEXT — one statement, ON_ERROR_STOP, unadorned output (-tA)
run_sql() { psql_env "${PSQL[@]}" -v ON_ERROR_STOP=1 -d "$1" -tAc "$2"; }
# run_sql_file DB SQL_FILE — whole file on stdin, ON_ERROR_STOP
run_sql_file() { psql_env "${PSQL[@]}" -v ON_ERROR_STOP=1 -d "$1" < "$2"; }

on_abort() {
    trap - INT TERM
    printf '\n'
    warn "interrupted — the demo database may be half-loaded."
    warn "Re-run sql/rerun_demo.sh: it starts by dropping the database, so a re-run is always clean."
    exit 130
}
trap on_abort INT TERM

t0="$(date +%s)"
info "PGindexAI demo — reset and replay (database: $DEMO_DB)"

if command -v systemctl >/dev/null 2>&1 && systemctl is-active --quiet pgindexai 2>/dev/null; then
    warn "systemd service 'pgindexai' is running — if its config points at $DEMO_DB,"
    warn "its connections are terminated below and it will reconnect once the database is back."
fi

# ── 1. Disconnect the sessions holding the database (required for DROP) ──
info "Disconnecting sessions attached to $DEMO_DB (if any)…"
run_sql postgres \
    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname='$DEMO_DB' AND pid <> pg_backend_pid();" \
    >/dev/null

# ── 2. Drop the database ─────────────────────────────────────────────────
info "Dropping $DEMO_DB…"
run_sql postgres "DROP DATABASE IF EXISTS $DEMO_DB;"

# ── 3. Rebuild: schema + data (creates the database, extensions, tables) ──
info "Rebuilding the demo database — demo_schema.sql (7 tables, ≈ 782k rows, 23 indexes)…"
run_sql_file postgres "$SCHEMA_SQL"

# ── 4. Replay the workload (9 phases — a few minutes) ─────────────────────
info "Replaying the workload — demo_workload.sql (9 phases, a few minutes)…"
run_sql_file "$DEMO_DB" "$WORKLOAD_SQL"

# ── 5. Sanity check + summary ─────────────────────────────────────────────
summary="$(run_sql "$DEMO_DB" "SELECT
    (SELECT count(*) FROM pg_tables    WHERE schemaname = 'public') || ' tables, ' ||
    (SELECT coalesce(sum(n_live_tup), 0) FROM pg_stat_user_tables) || ' rows, ' ||
    (SELECT count(*) FROM pg_indexes   WHERE schemaname = 'public') || ' indexes';")"
elapsed=$(( $(date +%s) - t0 ))
info "Demo reset: $summary (elapsed: ${elapsed}s)"
info "Next: pgindexai run --dry-run -c sql/pgindexai.test.yaml"
