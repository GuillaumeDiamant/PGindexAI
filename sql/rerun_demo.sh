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
#      25 indexes, pg_stat_statements + pgstattuple);
#   4. replay the 9-phase workload — demo_workload.sql (a few minutes).
#
# Screen/log split, mirroring demo_psql in install.sh:
#   * log    → the FULL raw psql output (every command tag and all server
#              messages) is teed to rerun_demo.log, next to this script;
#   * screen → only the curated NOTICE/WARNING/ERROR lines (per-step
#              explanations + digests), the server prefix stripped; while
#              psql is silent (e.g. the long [8/9] phase) an ASCII activity
#              spinner (|/-\ + a braced {mm:ss / ≈eta} badge on its own
#              tabstop) keeps ticking so the run visibly works — it never
#              reaches the log, and only shows when stdout is a terminal
#              (else: plain streaming, so piped output is never corrupted).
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
DEMO_LOG="$SCRIPT_DIR/rerun_demo.log"  # full raw psql output — next to the script (like demo_install.log)
# Bookend state for rerun_demo.log (see run_sql_file / _demo_run_summary):
DEMO_SECTION_STATS=()  # "label|mm:ss|exit" per demo section — feeds the run summary
DEMO_RUN_T0=""         # epoch of the first section (set by run_sql_file)
DEMO_RUN_T0_STR=""     # same, human-readable, captured once at the start
# ETA reference table for the TTY spinner's badge (screen-only, shown as ≈):
# "section|marker=cumulative reference seconds". marker is the [N/M] line
# that opens a phase (the spinner sees it, prefix stripped) or `done` for
# the section total; the value is when that line is expected to arrive,
# measured on the reference machine (Xeon Gold 6138, local PG16, 2026-11-25:
# schema 12.5s, workload 230.9s — same SQL files as the install demo). The
# spinner re-anchors the prediction on this machine's measured pace every
# time a marker actually arrives.
# RE-MEASURE whenever the demo SQL changes: run each file through
#   psql ... 2>&1 | while IFS= read -r l; do printf '%s\t%s\n' "$(date +%s.%N)" "$l"; done
# and read off the cumulative seconds at each [N/M] line + the total.
DEMO_ETA_REF=(
    "schema|[1/3]=0"
    "schema|[2/3]=0"
    "schema|[3/3]=0"
    "schema|done=13"
    "workload|[1/9]=0"
    "workload|[2/9]=20"
    "workload|[3/9]=20"
    "workload|[4/9]=20"
    "workload|[5/9]=22"
    "workload|[6/9]=22"
    "workload|[7/9]=22"
    "workload|[8/9]=26"
    "workload|[9/9]=203"
    "workload|done=231"
)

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

# run_sql_file LABEL DB SQL_FILE — runs a demo SQL file with the same
# screen/log split as demo_psql in install.sh:
#   * log    → the FULL raw psql output (every command tag — CREATE
#              TABLE, INSERT 0 N, DO, … — and all server messages) is
#              teed to $DEMO_LOG — strictly more detailed than the screen;
#   * screen → only the curated NOTICE/WARNING/ERROR lines (per-step
#              explanations + digests), the server prefix stripped; while
#              psql is silent (e.g. the long [8/9] phase) an ASCII activity
#              spinner (|/-\ + a braced {mm:ss / ≈eta} badge on its own
#              tabstop) keeps ticking so the run visibly works — it never
#              reaches the log, and only shows when stdout is a terminal.
# `stdbuf -oL` (coreutils, optional) keeps psql's stdout line-buffered so
# the raw log interleaves with the server messages in execution order.
# On failure, the tail of the raw output is shown for diagnosis.
run_sql_file() {
    local label="$1" db="$2" file="$3" log_dir
    local -a cmd
    # NOTE (CWE-214): the array holds the COMMAND ONLY — never `env
    # PGPASSWORD=…`. The password is applied at run time by `psql_env` as a
    # shell prefix assignment, so it stays in envp and out of argv.
    cmd=("${PSQL[@]}")
    # `stdbuf -oL` must wrap the psql executable itself: in peer mode that
    # is after the `sudo -n -u …` prefix (i.e. before the last element),
    # otherwise at the front of the command.
    if command -v stdbuf >/dev/null 2>&1; then
        if [[ "${cmd[0]}" == "sudo" ]]; then
            local n=${#cmd[@]}
            cmd=("${cmd[@]:0:n-1}" stdbuf -oL "${cmd[n-1]}")
        else
            cmd=(stdbuf -oL "${cmd[@]}")
        fi
    fi
    # Section clock (for the log trailer) — and, on the first section, the
    # run clock for the final summary.
    local t_start
    t_start="$(date +%s)"
    if [[ -z "${DEMO_RUN_T0:-}" ]]; then
        DEMO_RUN_T0="$t_start"
        DEMO_RUN_T0_STR="$(date '+%Y-%m-%d %H:%M:%S')"
    fi
    # Screen filter: server messages only (the curated NOTICEs, warnings,
    # errors), prefix stripped — see _demo_filter. It always exits 0, so
    # the pipeline status under `set -o pipefail` is psql's.
    local -a filt=(_demo_filter)
    # If the log file's directory is missing or not writable (e.g. a
    # read-only checkout), fall back to a screen-only run without capture.
    local use_tee=1
    log_dir="$(dirname "$DEMO_LOG")"
    if [[ ! -d "$log_dir" || ! -w "$log_dir" ]]; then
        warn "demo log directory not writable — skipping rerun_demo.log capture"
        use_tee=0
    fi
    if [[ $use_tee -eq 1 ]]; then
        printf '\n=== %s - %s ===\n' "$label" "$(date '+%Y-%m-%d %H:%M:%S')" >> "$DEMO_LOG"
    fi

    # ── No terminal: plain streaming (a spinner would corrupt piped output) ──
    if [[ ! -t 1 ]]; then
        local rc=0
        if [[ $use_tee -eq 1 ]]; then
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$db" < "$file" 2>&1 | tee -a "$DEMO_LOG" | "${filt[@]}" || rc=$?
        else
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$db" < "$file" 2>&1 | "${filt[@]}" || rc=$?
        fi
        _demo_section_close "$label" "$(_demo_mmss $(( $(date +%s) - t_start )))" "$rc" "$use_tee"
        if [[ "$rc" -eq 0 ]]; then
            return 0
        fi
        warn "psql failed ($label) — last 20 lines of the raw output:"
        if [[ $use_tee -eq 1 ]]; then
            tail -n 20 "$DEMO_LOG"
        fi
        return 1
    fi

    # ── Terminal: the pipeline runs in the background; its filtered output
    # flows through a FIFO that this foreground process consumes line by
    # line, drawing the activity spinner (|/-\ + a braced {mm:ss / ≈eta} badge)
    # in the gaps. One process owns the screen, so the spinner never
    # interleaves with the output lines — and it never reaches
    # rerun_demo.log.
    local tmpd fifo rcfile pipe_pid
    tmpd="$(mktemp -d "${TMPDIR:-/tmp}/pgindexai.XXXXXX")"
    fifo="$tmpd/screen"
    rcfile="$tmpd/rc"
    mkfifo "$fifo"
    # $tmpd is function-local and gone by the time the trap fires, so the
    # path MUST be expanded now, not at signal time.
    # shellcheck disable=SC2064
    trap "rm -rf '$tmpd' 2>/dev/null || true" EXIT
    if [[ $use_tee -eq 1 ]]; then
        (
            rc=0
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$db" < "$file" 2>&1 | tee -a "$DEMO_LOG" | "${filt[@]}" > "$fifo" || rc=$?
            printf '%s\n' "$rc" > "$rcfile"
        ) &
    else
        (
            rc=0
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$db" < "$file" 2>&1 | "${filt[@]}" > "$fifo" || rc=$?
            printf '%s\n' "$rc" > "$rcfile"
        ) &
    fi
    pipe_pid=$!
    # Blocks until the background pipeline opens the FIFO for writing.
    exec 3< "$fifo"

    local frames='|/-\' idx=0 printed=0 line
    # One clock for the badge and the section trailer: the spinner's
    # elapsed time IS the section's elapsed time.
    local t0
    t0="$t_start"
    # ETA (screen-only; shown as ≈ because it is an estimate, not a
    # promise): start from the section's reference total; every time a
    # [N/M] marker line actually arrives, re-anchor the prediction on
    # THIS machine's measured pace — observed/reference scales the
    # remaining reference work. The badge then reads { elapsed / ≈total }.
    local eta_total=0
    for ref in "${DEMO_ETA_REF[@]}"; do
        if [[ "${ref%%=*}" == "$label|done" ]]; then
            eta_total="${ref#*=}"
            break
        fi
    done
    local eta_ref_total="$eta_total"
    # The capture group must include the brackets: the reference table is
    # keyed on the full marker ([N/M], e.g. "workload|[5/9]=22").
    local marker_re='^[[:space:]]*(\[[0-9]+/[0-9]+\])'
    while :; do
        if IFS= read -r -t 0.5 line <&3; then
            if (( printed )); then
                printf '\r\033[K'
                printed=0
            fi
            printf '%s\n' "$line"
            # A phase marker arrived — re-anchor the ETA on this machine's
            # measured pace (observed / reference at this marker).
            if (( eta_ref_total > 0 )) && [[ "$line" =~ $marker_re ]]; then
                local m="${BASH_REMATCH[1]}" refsec=""
                for ref in "${DEMO_ETA_REF[@]}"; do
                    if [[ "${ref%%=*}" == "$label|$m" ]]; then
                        refsec="${ref#*=}"
                        break
                    fi
                done
                if [[ -n "$refsec" ]]; then
                    local obs
                    obs=$(( $(date +%s) - t0 ))
                    # refsec 0: the marker opened the section, so the pace
                    # is unmeasured — keep the reference prediction.
                    if [[ "$refsec" -ge 1 ]]; then
                        eta_total=$(( obs + (eta_ref_total - refsec) * obs / refsec ))
                    fi
                fi
            fi
            continue
        fi
        # No line in the last 0.5s — pipeline finished, or just silent?
        if [[ -f "$rcfile" ]]; then
            break
        fi
        idx=$(( (idx + 1) % 4 ))
        local elapsed badge
        elapsed=$(( $(date +%s) - t0 ))
        badge="$(_demo_mmss "$elapsed")"
        if (( eta_total > 0 )); then
            # The prediction may lag behind a slow machine — never show a
            # total below the time already spent.
            local eta_disp="$eta_total"
            if (( eta_disp < elapsed )); then
                eta_disp="$elapsed"
            fi
            badge="$badge / ≈$(_demo_mmss "$eta_disp")"
        fi
        # The badge sits on its own tabstop, wrapped in braces, so the
        # in-place re-draw never visually merges the counter with the step
        # label or with the next output line (narrow terminals, incomplete
        # erase-to-end-of-line support).
        printf '\r\033[K  %s %s...\t{ %s }' "${frames:idx:1}" "$label" "$badge"
        printed=1
    done
    # Writer is done: drain whatever is left in the FIFO. Clear the
    # spinner first so a leftover line can never land on top of it.
    if (( printed )); then
        printf '\r\033[K'
        printed=0
    fi
    while IFS= read -r line <&3; do
        printf '%s\n' "$line"
    done
    exec 3<&-
    if (( printed )); then
        printf '\r\033[K'
    fi
    wait "$pipe_pid" 2>/dev/null || true
    local rc
    rc="$(cat "$rcfile" 2>/dev/null || echo 1)"
    rm -rf "$tmpd"
    trap - EXIT
    _demo_section_close "$label" "$(_demo_mmss $(( $(date +%s) - t_start )))" "$rc" "$use_tee"
    if [[ "$rc" == "0" ]]; then
        return 0
    fi
    # `set -o pipefail`: a non-zero pipeline status means psql itself failed.
    warn "psql failed ($label) — last 20 lines of the raw output:"
    if [[ $use_tee -eq 1 ]]; then
        tail -n 20 "$DEMO_LOG"
    fi
    return 1
}

# _demo_filter — pass through only NOTICE/WARNING/ERROR server messages,
# prefix stripped. A bash read/printf loop on purpose: sed/awk buffer a
# non-tty stdout until EOF (every line would arrive at the END of the run,
# killing the live output); bash printf is an unbuffered write(2), so the
# output flows line by line. Always exits 0 → under `set -o pipefail` the
# pipeline status is psql's.
_demo_filter() {
    local line out
    while IFS= read -r line; do
        case "$line" in
            NOTICE:*)   out="${line#NOTICE:}" ;;
            WARNING:*)  out="${line#WARNING:}" ;;
            ERROR:*)    out="${line#ERROR:}" ;;
            *)          continue ;;
        esac
        out="${out#"${out%%[![:space:]]*}"}"
        printf '%s\n' "$out"
    done
}

# _demo_mmss SECONDS — format a duration as M:SS (activity spinner).
_demo_mmss() {
    printf '%d:%02d' $(( $1 / 60 )) $(( $1 % 60 ))
}

# _demo_section_close LABEL DUR MMSS RC USE_TEE — close a demo section in
# rerun_demo.log: one trailer line (finished/FAILED + duration + exit),
# then record the stats for the final run summary. The trailer is LOG-ONLY
# (the screen already has the info/warn lines); when capture is disabled
# (USE_TEE=0), only the stats are recorded.
_demo_section_close() {
    local label="$1" dur="$2" rc="$3" use_tee="$4"
    if [[ "$use_tee" -eq 1 ]]; then
        if [[ "$rc" -eq 0 ]]; then
            printf '\n--- %s — finished in %s (exit 0) ---\n' "$label" "$dur" >> "$DEMO_LOG"
        else
            printf '\n--- %s — FAILED after %s (exit %s) ---\n' "$label" "$dur" "$rc" >> "$DEMO_LOG"
        fi
    fi
    DEMO_SECTION_STATS+=("$label|$dur|$rc")
    return 0
}

# _demo_run_summary — append the end-of-run summary block to rerun_demo.log
# (start/finish, per-section durations, overall status). Log-only, like the
# section trailers. No-op when no section ran or the log directory is not
# writable.
_demo_run_summary() {
    if [[ ${#DEMO_SECTION_STATS[@]} -eq 0 ]]; then
        return 0
    fi
    local log_dir
    log_dir="$(dirname "$DEMO_LOG")"
    if [[ ! -d "$log_dir" || ! -w "$log_dir" ]]; then
        return 0
    fi
    local now now_str dur label rc status="OK"
    now="$(date +%s)"
    now_str="$(date '+%Y-%m-%d %H:%M:%S')"
    for entry in "${DEMO_SECTION_STATS[@]}"; do
        rc="${entry##*|}"
        if [[ "$rc" != "0" ]]; then
            status="FAILED (${entry%%|*}, exit ${rc})"
        fi
    done
    {
        printf '\n=== PGindexAI demo reset — run summary ===\n'
        printf '  started : %s\n' "${DEMO_RUN_T0_STR}"
        printf '  finished: %s   (total %s)\n' "$now_str" "$(_demo_mmss $(( now - DEMO_RUN_T0 )))"
        for entry in "${DEMO_SECTION_STATS[@]}"; do
            label="${entry%%|*}"
            rc="${entry##*|}"
            dur="${entry#*|}"; dur="${dur%%|*}"
            printf '  %-8s: %-5s (exit %s)\n' "$label" "$dur" "$rc"
        done
        printf '  status  : %s\n' "$status"
    } >> "$DEMO_LOG"
    return 0
}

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
info "Rebuilding the demo database — demo_schema.sql (7 tables, ≈ 782k rows, 25 indexes)…"
if run_sql_file schema postgres "$SCHEMA_SQL"; then
    info "Demo schema rebuilt"
else
    warn "Demo schema rebuild FAILED — see the psql output above"
fi

# ── 4. Replay the workload (9 phases — a few minutes) ─────────────────────
info "Replaying the workload — demo_workload.sql (9 phases, a few minutes)…"
if run_sql_file workload "$DEMO_DB" "$WORKLOAD_SQL"; then
    info "Demo workload replayed"
else
    warn "Partial demo workload — the workload SQL failed (see the psql output above)"
fi
# Close the log with the run summary (start/finish, per-section
# durations, overall status) — log-only, like the section trailers.
_demo_run_summary
info "Full raw psql output + per-section timing + run summary (more detail than the screen): $DEMO_LOG"

# ── 5. Sanity check + summary ─────────────────────────────────────────────
summary="$(run_sql "$DEMO_DB" "SELECT
    (SELECT count(*) FROM pg_tables    WHERE schemaname = 'public') || ' tables, ' ||
    (SELECT coalesce(sum(n_live_tup), 0) FROM pg_stat_user_tables) || ' rows, ' ||
    (SELECT count(*) FROM pg_indexes   WHERE schemaname = 'public') || ' indexes';")"
elapsed=$(( $(date +%s) - t0 ))
info "Demo reset: $summary (elapsed: ${elapsed}s)"
info "Next: pgindexai run --dry-run -c sql/pgindexai.test.yaml"
