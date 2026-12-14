#!/usr/bin/env bash
# ============================================================================
# install.sh — Secure installation of PGindexAI
#
# Prerequisites:
#   - PostgreSQL 16+ (psql binary + working cluster)
#   - Rust toolchain (cargo)
#   - OpenSSL (TLS keypair, SPKI pin and the Laya channel key are all
#     generated with it — preinstalled on Ubuntu; the installer offers
#     'apt-get install openssl' when missing)
#   - sudo access (default admin connection: 'sudo -u postgres psql' peer auth
#     — or --pg-password PASS / PG_PASSWORD env var when the 'postgres' role
#     has a password and pg_hba.conf allows it; the sudo password is asked
#     at most once per run — the credential ticket is kept alive)
#   - Laya decision engine (REQUIRED — configured BEFORE the target
#     database; when missing, install.sh offers to download the official
#     laya.cpp binary + Hugging Face model and deploys the hardened 'laya'
#     systemd service in the same run — and ABORTS if Laya is still
#     unavailable, so no database is created or attached without it)
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/GuillaumeDiamant/PGindexAI/main/install.sh | bash
#   # or
#   ./install.sh [OPTIONS]
#
# Options:
#   --demo           Install the demo database 'pgindexai_demo' (schema + workload
#                    data) and point the daemon at it. This is the DEFAULT.
#   --no-demo        Skip the demo; the daemon manages an EXISTING database of
#                    yours instead (the installer grants it the needed rights).
#   --db NAME        Target database for the daemon (implies --no-demo). NAME must
#                    already exist and be a valid PostgreSQL identifier.
#   --pg-password PASS
#                   Connect to the instance as the 'postgres' role with a
#                   PASSWORD (scram-sha-256 / md5) instead of the default
#                   'sudo -u postgres' (peer). Prefer the PG_PASSWORD env var
#                   (not visible in ps / shell history). PGHOST / PGPORT select
#                   a TCP endpoint.
#   --rebuild-demo   Reset the demo database AFTER a full install: drop
#                   'pgindexai_demo' (terminating its sessions first), rebuild
#                   it (schema + workload) and re-apply the daemon's full
#                   permissions (GRANTs + ownership → 'pgindexai'). Short
#                   path: no Laya, no TLS, no systemd, no build — the daemon
#                   is already installed and reconnects on its own.
#   --test           Run the full test suite (cargo test --all-targets) BEFORE
#                    installing; a failing test aborts the installation.
#   --dry-run        Show the actions without applying them.
#   -h, --help       Show this help and exit.
#
# Guarantees:
#   - Dedicated NON-superuser PostgreSQL role (pgindexai) with PEER auth —
#     no password: a pg_ident map (daemon OS user → pgindexai)
#   - pg_hba: TARGETED line (local all pgindexai peer map=pgindexai_map),
#     never a 'local all all trust'
#   - shared_preload_libraries is MERGED, never overwritten
#   - 0600 config with no secret by default (password only for remote TCP)
#   - No eval, no command interpreted as a string
#   - Hardened systemd unit (MemoryMax, CPUQuota, NoNewPrivileges, …)
# ============================================================================
set -euo pipefail

# ─────────────────────────────────────────────
# Colors & logging
# ─────────────────────────────────────────────
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
NC='\033[0m'

info()  { echo -e "${GREEN}[✓]${NC} $*"; }
warn()  { echo -e "${YELLOW}[!]${NC} $*" >&2; }
error() { echo -e "${RED}[✗]${NC} $*" >&2; }
step()  { echo -e "${CYAN}→${NC} $*"; }

# sudo_note "reason" — explains WHY a step needs sudo, in plain language
# (which system file is written, which service is touched, why the admin
# connection goes through 'sudo -u postgres'). Printed BEFORE the sudo
# call, so the user sees the reason — not just a password prompt.
# Goes to stdout like step()/info(): it is part of the install narrative.
# Only print it when sudo is actually involved — in PG_PASSWORD mode the
# psql calls do NOT go through sudo, so peer-mode notes are conditional.
sudo_note() { echo -e "  ${YELLOW}[sudo]${NC} $*"; }

# sudo_warmer — keeps sudo's credential ticket alive for the whole run.
# sudo's ticket expires after 'timestamp_timeout' (default 5 min); the long
# cargo build/test step used to let it expire mid-install, so the user was
# prompted a SECOND time. Refreshing every 15 s ('sudo -n -v': silent while
# the ticket is valid, fails silently when it is not) keeps it alive.
# If the admin set timestamp_timeout=0 no ticket survives — the behavior
# degrades to the previous one (an extra prompt), never to a broken install.
# Bounded to 240 iterations (~1 h) so a stray loop can never outlive the
# install even if the stop trap were skipped.
sudo_warmer() {
    local n=0
    while [ "$n" -lt 240 ]; do
        sleep 15
        command sudo -n -v >/dev/null 2>&1 || true
        n=$((n + 1))
    done
}

# _sudo_warmer_stop — kill the refresher on EVERY exit path (normal exit,
# error, Ctrl+C, kill) so no background loop is ever left behind.
_sudo_warmer_stop() {
    if [[ -n "${SUDO_WARMER_PID:-}" ]]; then
        kill "$SUDO_WARMER_PID" 2>/dev/null || true
        SUDO_WARMER_PID=""
    fi
}
trap _sudo_warmer_stop EXIT
trap '_sudo_warmer_stop; exit 130' INT
trap '_sudo_warmer_stop; exit 143' TERM

# ─────────────────────────────────────────────
# Global variables
# ─────────────────────────────────────────────
DRY_RUN=false
RUN_TESTS=false       # --test: run the full test suite before installing
INSTALL_DEMO=true     # --demo (default) / --no-demo: demo DB or a pre-existing one
REBUILD_DEMO=false    # --rebuild-demo: short path — reset + rebuild the demo DB (post-install)
TARGET_DB="pgindexai_demo"  # database the daemon manages (validated identifier)
DB_CHOSEN=false       # true once the user explicitly fixed the target DB
POSTGRES_USER="${POSTGRES_USER:-postgres}"
PG_PASSWORD="${PG_PASSWORD:-}"   # optional — password for the postgres role
                                 # (used instead of 'sudo -u postgres' peer
                                 # connections; prefer the PG_PASSWORD env var)
SUDO_WARMER_PID=""               # PID of the sudo ticket refresher (check_sudo)
LAYA_API_KEY=""                  # Laya channel bearer token (CWE-306, v0.3.3):
                                 # loaded or generated in setup_laya_service,
                                 # consumed by setup_config (laya.api_key).
                                 # Empty = no key → 'api_key: null' in the
                                 # daemon config (unauthenticated channel,
                                 # the daemon warns at startup).

# Target user: the one owning the daemon, the config and the repo.
# - script as non-root → the current user
# - script via sudo    → $SUDO_USER (otherwise: owner of the current directory)
# NB: under sudo, $HOME/$USER point to root — they must be re-derived.
if [[ "$(id -u)" -ne 0 ]]; then
    TARGET_USER="${USER:-$(whoami)}"
elif [[ -n "${SUDO_USER:-}" ]]; then
    TARGET_USER="$SUDO_USER"
else
    TARGET_USER="$(stat -c %U . 2>/dev/null || true)"
fi
if [[ -z "${TARGET_USER:-}" ]]; then
    error "Cannot determine the target user (USER / SUDO_USER missing)."
    exit 1
fi
TARGET_HOME="$(getent passwd "$TARGET_USER" 2>/dev/null | cut -d: -f6 || true)"

PGINDEXAI_DIR="${TARGET_HOME}/.local/share/pgindexai"
CONFIG_DIR="${TARGET_HOME}/.config/PGindexAI"
CONFIG_FILE="$CONFIG_DIR/PGindexAI.yaml"
BIN_PATH="/usr/local/bin/pgindexai"
SERVICE_NAME="pgindexai"
DEMO_LOG="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/demo_install.log"  # full raw psql output of the demo install — in the directory containing install.sh
# Bookend state for demo_install.log (see demo_psql / _demo_run_summary):
DEMO_SECTION_STATS=()  # "label|mm:ss|exit" per demo section — feeds the run summary
DEMO_RUN_T0=""         # epoch of the first demo section (set by demo_psql)
DEMO_RUN_T0_STR=""     # same, human-readable, captured once at the start
# ETA reference table for the TTY spinner's badge (screen-only, shown as ≈):
# "section|marker=cumulative reference seconds". marker is the [N/M] line
# that opens a phase (the spinner sees it, prefix stripped) or `done` for
# the section total; the value is when that line is expected to arrive,
# measured on the reference machine (Xeon Gold 6138, local PG16, 2026-11-25:
# schema 12.5s, workload 230.9s). The spinner re-anchors the prediction on
# this machine's measured pace every time a marker actually arrives.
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
LAYA_SERVICE_NAME="laya"   # Laya decision engine (REQUIRED — must be up before the database steps)
LAYA_PORT=8080
# v0.4.0 — TLS channel in front of Laya (fake-responder hardening):
# laya-tls-proxy terminates TLS on 127.0.0.1:8443 and tunnels plaintext to
# Laya on 127.0.0.1:8080. The daemon accepts ONLY the SPKI SHA-256 of the
# proxy certificate (laya.tls_pinned_spki_sha256) — fail-closed.
LAYA_PROXY_SERVICE_NAME="laya-tls-proxy"
LAYA_PROXY_PORT=8443
LAYA_TLS_DIR="/etc/laya/tls"           # self-signed P-256 keypair (cert 0644, key 0640 root:$TARGET_USER)
LAYA_PROXY_BIN="/usr/local/bin/laya-tls-proxy"
LAYA_SPKI_PIN=""                       # 64-hex SPKI SHA-256 of the proxy cert — computed in
                                       # setup_tls_proxy, consumed by setup_config (laya section)
LAYA_BACKEND="${LAYA_BACKEND:-}"   # optional override: 'cuda12' | 'vulkan' (default: auto-detect)
PG_IDENT_MAP="pgindexai_map"  # pg_ident.conf map name (daemon OS user → pgindexai)
PG_CONF=""
PG_HBA=""
PG_IDENT=""
PG_SSL="off"

# ─────────────────────────────────────────────
# Official Laya channel (laya.cpp + Hugging Face model)
# ─────────────────────────────────────────────
# Laya is EXTERNAL: it is the official laya.cpp release (native C++ inference
# for Laya typed decisions — ggml, CUDA/Vulkan/CoreML/CPU backends) plus the
# 'typed-decisions' model published on Hugging Face. Both are public,
# checksummed channels. These constants feed the runbook shown when Laya is
# missing and the optional in-place download (laya_install_official).
LAYA_UPSTREAM="lkarlslund/laya.cpp"
LAYA_RELEASE="r0004"
LAYA_MODEL_REPO="convaiinnovations/laya-typed-decisions"
# Official SHA-256 of the r0004 linux-amd64 assets (from the release
# sidecar JSONs — the 'laya-r0004-linux-amd64-<backend>.json' files):
LAYA_SHA256_CUDA12="ac747f10b86060eae948e51305a75f49619d288876d500e1113a779997c3169d"
LAYA_SHA256_VULKAN="c12aa6abd3d93b27670825157f9676b4f0038cf1326842d28c575a1a415b6b9c"
# Files of the 'typed-decisions' model, paths relative to the model dir.
# Single source of truth: the runbook (Option B), the in-place installer,
# the subdirectory creation and the "model complete" check all derive from
# this list, so they can no longer drift apart.
LAYA_MODEL_FILES=(
    config.json
    rl_agent_config.json
    model.safetensors
    encoder/config.json
    tokenizer/tokenizer.json
    tokenizer/tokenizer_config.json
)

# ─────────────────────────────────────────────
# Demo / target-database choice
# ─────────────────────────────────────────────
# validate_db_name "NAME" — accepts only a valid, UNQUOTED PostgreSQL
# identifier. The name is interpolated into SQL (CREATE DATABASE, GRANT …),
# so quotes, spaces and injection are ruled out by construction.
validate_db_name() {
    [[ "${1:-}" =~ ^[a-zA-Z_][a-zA-Z0-9_]*$ ]]
}

# prompt_target_db — reads an existing-database name from /dev/tty and
# re-asks until it is a valid identifier (EOF aborts the install).
prompt_target_db() {
    local name=""
    while true; do
        if ! IFS= read -r -p "Target database (must already exist): " name </dev/tty; then
            error "No database name given — custom mode cannot continue without one."
            error "Re-run with --db NAME (existing database) or --demo (demo database)."
            exit 1
        fi
        name="$(xargs <<<"$name" 2>/dev/null || true)"
        if validate_db_name "$name"; then
            echo "$name"
            return 0
        fi
        warn "'${name:-<empty>}' is not a valid PostgreSQL identifier (letters, digits, '_'; must not start with a digit)"
    done
}

# resolve_demo_choice — settles demo/custom mode.
# Flags (--demo / --no-demo / --db NAME) win; with no flag and a terminal,
# the installer asks (demo = default, i.e. the previous behavior).
resolve_demo_choice() {
    local has_tty=false
    if ( : </dev/tty ) 2>/dev/null; then
        has_tty=true
    fi
    if ! $DB_CHOSEN && $has_tty; then
        if ask "Install the demo database (schema + workload data) and attach the daemon to it? [Y/n]" Y; then
            INSTALL_DEMO=true
        else
            INSTALL_DEMO=false
            local db
            db="$(prompt_target_db)"
            TARGET_DB="$db"
            DB_CHOSEN=true
        fi
    fi
    if ! $INSTALL_DEMO && ! $DB_CHOSEN; then
        error "Custom mode (--no-demo) needs a target database."
        error "Re-run with --db NAME (an existing database) or --demo (demo database)."
        exit 1
    fi
    if $INSTALL_DEMO; then
        info "Mode: demo — the daemon will manage '$TARGET_DB'"
    else
        info "Mode: custom — the daemon will manage the existing database '$TARGET_DB'"
    fi
}

# ─────────────────────────────────────────────
# Argument parsing
# ─────────────────────────────────────────────
while [[ $# -gt 0 ]]; do
    case "$1" in
        --demo) INSTALL_DEMO=true ;;
        --no-demo) INSTALL_DEMO=false ;;
        --db)
            if [[ $# -lt 2 || -z "${2:-}" || "${2:0:1}" == "-" ]]; then
                error "--db requires a database name (e.g. --db mydb)"
                exit 1
            fi
            if ! validate_db_name "$2"; then
                error "'$2' is not a valid PostgreSQL identifier (letters, digits, '_'; must not start with a digit)"
                exit 1
            fi
            TARGET_DB="$2"
            DB_CHOSEN=true
            INSTALL_DEMO=false
            shift
            ;;
        --db=*)
            if ! validate_db_name "${1#--db=}"; then
                error "'${1#--db=}' is not a valid PostgreSQL identifier (letters, digits, '_'; must not start with a digit)"
                exit 1
            fi
            TARGET_DB="${1#--db=}"
            DB_CHOSEN=true
            INSTALL_DEMO=false
            ;;
        --pg-password)
            if [[ $# -lt 2 || -z "${2:-}" || "${2:0:1}" == "-" ]]; then
                error "--pg-password requires a password"
                exit 1
            fi
            PG_PASSWORD="$2"
            shift
            ;;
        --pg-password=*)
            if [[ -z "${1#--pg-password=}" ]]; then
                error "--pg-password requires a password"
                exit 1
            fi
            PG_PASSWORD="${1#--pg-password=}"
            ;;
        --rebuild-demo) REBUILD_DEMO=true ;;
        --test) RUN_TESTS=true ;;
        --dry-run) DRY_RUN=true ;;
        -h|--help)
            sed -n '2,/^#   -h, --help/p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) warn "Unknown argument: $1 (ignored)" ;;
    esac
    shift
done

# --rebuild-demo resets the DEMO database: pin the target to pgindexai_demo
# and force demo mode (the database is recreated, not pre-existing). --db NAME
# is a conflict — the reset path must never be able to drop a user database.
if $REBUILD_DEMO; then
    if $DB_CHOSEN; then
        error "--rebuild-demo resets the demo database — it cannot be combined with --db NAME."
        exit 1
    fi
    TARGET_DB="pgindexai_demo"
    INSTALL_DEMO=true
fi

# run CMD [ARGS...] — no eval: each argument is passed as-is
run() {
    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} $*"
    else
        "$@"
    fi
}

# pg_psql [psql options...] — runs psql as role $POSTGRES_USER, choosing
# the connection mode:
#   PG_PASSWORD set → PGPASSWORD=… psql -U postgres (scram-sha-256/md5 —
#                     local socket by default; PGHOST/PGPORT for TCP)
#   otherwise       → sudo -u postgres psql (peer auth, no password)
# Every installer call goes through this one helper, so the connection
# mode switches everywhere at once.
pg_psql() {
    if [[ -n "$PG_PASSWORD" ]]; then
        PGPASSWORD="$PG_PASSWORD" psql -U "$POSTGRES_USER" "$@"
    else
        sudo -u "$POSTGRES_USER" psql "$@"
    fi
}

# psql_env CMD [ARGS...] — run a psql command with the connection password in
# the ENVIRONMENT, never in argv. In password mode PGPASSWORD is applied as a
# shell prefix assignment (`PGPASSWORD=… psql …`): the value reaches psql via
# envp, where it is invisible to `ps` and /proc/*/cmdline. The previous form
# — `env PGPASSWORD=…` as the first element of a command array — put the
# value in the command's ARGV, readable by any local user until the exec
# (CWE-214). Peer mode: the command runs unchanged.
psql_env() {
    if [[ -n "$PG_PASSWORD" ]]; then
        PGPASSWORD="$PG_PASSWORD" "$@"
    else
        "$@"
    fi
}

# psql_stdin "SQL" [psql options...] — runs the SQL via STDIN, not as
# a command argument: a sensitive value (password) never goes
# through the local process list (`ps`) EVER.
# (The old `psql -c "…PASSWORD '…'"` remained visible during execution;
# the dry-run even displayed it on screen/in the log.)
psql_stdin() {
    local sql="$1"
    shift
    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} pg_psql -q -v ON_ERROR_STOP=1 $* [SQL via stdin]"
    else
        printf '%s\n' "$sql" | pg_psql -q -v ON_ERROR_STOP=1 "$@"
    fi
}

# demo_psql "LABEL" SQL_FILE — runs a demo SQL file with a strict
# screen/log split:
#   * log    → the FULL raw psql output (every command tag — CREATE
#              TABLE, INSERT 0 N, DO, … — and all server messages) is
#              teed to $DEMO_LOG — strictly more detailed than the screen;
#   * screen → only the curated NOTICE/WARNING/ERROR lines (per-step
#              explanations + digests), the server prefix stripped; while
#              psql is silent (e.g. the long [8/9] phase) an ASCII activity
#              spinner (|/-\ + a braced {mm:ss / ≈eta} badge on its own tabstop)
#              keeps ticking so the run visibly works — it never reaches
#              the log, and only shows when stdout is a terminal.
# The connection mirrors pg_psql (password vs. peer mode). `stdbuf -oL`
# (coreutils, optional) keeps psql's stdout line-buffered so the raw log
# interleaves with the server messages in execution order.
# On failure, the tail of the raw output is shown for diagnosis.
demo_psql() {
    local label="$1" file="$2" log_dir
    local -a cmd
    # NOTE (CWE-214): the array holds the COMMAND ONLY — never `env
    # PGPASSWORD=…`. The password is applied at run time by `psql_env` as a
    # shell prefix assignment, so it stays in envp and out of argv.
    if [[ -n "$PG_PASSWORD" ]]; then
        if command -v stdbuf >/dev/null 2>&1; then
            cmd=(stdbuf -oL psql -U "$POSTGRES_USER")
        else
            cmd=(psql -U "$POSTGRES_USER")
        fi
    else
        if command -v stdbuf >/dev/null 2>&1; then
            cmd=(sudo -u "$POSTGRES_USER" stdbuf -oL psql)
        else
            cmd=(sudo -u "$POSTGRES_USER" psql)
        fi
    fi
    if $DRY_RUN; then
        # Display only — the password value itself is never echoed.
        if [[ -n "$PG_PASSWORD" ]]; then
            echo -e "${CYAN}[dry-run]${NC} psql -U $POSTGRES_USER -v ON_ERROR_STOP=1 -d $TARGET_DB < $file   (password mode)"
        else
            echo -e "${CYAN}[dry-run]${NC} sudo -u $POSTGRES_USER psql -v ON_ERROR_STOP=1 -d $TARGET_DB < $file   (peer mode)"
        fi
        echo -e "${CYAN}[dry-run]${NC} screen: NOTICE/WARNING/ERROR lines only (explanations + digests)"
        echo -e "${CYAN}[dry-run]${NC} log: full raw psql output + per-section timing + run summary -> $DEMO_LOG"
        return 0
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
        warn "demo log directory not writable — skipping demo_install.log capture"
        use_tee=0
    fi
    if [[ $use_tee -eq 1 ]]; then
        printf '\n=== %s - %s ===\n' "$label" "$(date '+%Y-%m-%d %H:%M:%S')" >> "$DEMO_LOG"
    fi

    # ── No terminal: plain streaming (a spinner would corrupt piped output) ──
    if [[ ! -t 1 ]]; then
        local rc=0
        if [[ $use_tee -eq 1 ]]; then
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$TARGET_DB" < "$file" 2>&1 | tee -a "$DEMO_LOG" | "${filt[@]}" || rc=$?
        else
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$TARGET_DB" < "$file" 2>&1 | "${filt[@]}" || rc=$?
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
    # demo_install.log.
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
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$TARGET_DB" < "$file" 2>&1 | tee -a "$DEMO_LOG" | "${filt[@]}" > "$fifo" || rc=$?
            printf '%s\n' "$rc" > "$rcfile"
        ) &
    else
        (
            rc=0
            psql_env "${cmd[@]}" -v ON_ERROR_STOP=1 -d "$TARGET_DB" < "$file" 2>&1 | "${filt[@]}" > "$fifo" || rc=$?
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
# demo_install.log: one trailer line (finished/FAILED + duration + exit),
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

# _demo_run_summary — append the end-of-run summary block to demo_install.log
# (start/finish, per-section durations, overall status). Log-only, like the
# section trailers. No-op when no section ran (dry-run, or the demo was
# skipped because the schema was already installed) or the log directory is
# not writable.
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
        printf '\n=== PGindexAI demo install — run summary ===\n'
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

# ask "question" [default Y|N] — reads /dev/tty (works even via curl | bash),
# falls back to the default value if no controlling terminal is available.
# NB: NEVER redirect the stderr of `read`: `read -p` writes the prompt to it,
# and 2>/dev/null would make the question invisible to the user.
ask() {
    local prompt="$1" def="${2:-Y}" answer=""
    if ! ( : </dev/tty ) 2>/dev/null; then
        [[ "${def:0:1}" == [yY] ]]
        return
    fi
    IFS= read -r -p "$prompt " answer </dev/tty || answer=""
    [[ "${answer:-$def}" =~ ^[Yy] ]]
}

# pg_show "SQL" — runs a query with -tAc as $POSTGRES_USER (connection
# mode: see pg_psql — sudo peer or password). Returns an empty string on
# failure.
pg_show() {
    pg_psql -tAc "$1" 2>/dev/null || true
}

# ─────────────────────────────────────────────
# Prerequisites
# ─────────────────────────────────────────────
check_sudo() {
    step "Checking sudo access..."
    sudo_note "sudo will be used to write the PostgreSQL config files, manage the 'laya' and 'pgindexai' systemd services, install the binary to /usr/local/bin — and (peer mode) to run admin queries as the 'postgres' role"
    if sudo -n true 2>/dev/null; then
        info "sudo available (without password)"
        return 0
    fi
    # Password required. Ask ONCE, here — then keep the ticket alive for the
    # rest of the run (sudo_warmer), so the long cargo build/test step can't
    # let the default 5-minute ticket expire and prompt the user a second
    # time. sudo itself reads the password from the terminal: it never
    # enters this script's memory.
    if ! ( : </dev/tty ) 2>/dev/null; then
        # No controlling terminal (e.g. 'curl | bash' over tty-less SSH):
        # sudo cannot prompt at all — keep the previous behavior and let the
        # first real sudo call fail with its own clear error.
        warn "sudo required — no terminal available to enter the password"
        return 0
    fi
    if command sudo -v; then
        info "sudo password asked once — it stays valid for the whole run (you will not be asked again)"
        sudo_warmer &
        SUDO_WARMER_PID=$!
        info "background task: sudo ticket refresh (every 15 s, stops with the script)"
    else
        error "sudo is required, and the password was not accepted (or this user is not in sudoers)."
        error "Check: 'sudo -v' works on this machine."
        exit 1
    fi
}

check_postgres() {
    step "Checking PostgreSQL..."
    if [[ -z "$PG_PASSWORD" ]]; then
        sudo_note "admin queries run as 'sudo -u $POSTGRES_USER psql' (peer auth — the 'postgres' OS user is allowed the '$POSTGRES_USER' role, no password)"
    fi
    if ! command -v psql &>/dev/null; then
        error "psql not found — install PostgreSQL 16+"
        exit 1
    fi
    local version
    version="$(psql --version 2>/dev/null | grep -oE '[0-9]+' | head -1 || echo 0)"
    if [[ "${version:-0}" -ge 16 ]]; then
        info "PostgreSQL $version detected"
    else
        warn "PostgreSQL 16+ required (found version ${version:-unknown})"
    fi

    # Fail-fast connection probe: EVERYTHING downstream (role, grants,
    # extensions, demo) needs a working admin connection, so a broken one
    # aborts BEFORE any modification — with a mode-specific diagnosis.
    local probe
    if ! probe="$(pg_psql -tAc "SELECT 1" 2>&1)"; then
        if [[ -n "$PG_PASSWORD" ]]; then
            error "Cannot connect to PostgreSQL as role '$POSTGRES_USER' with the provided password."
            error "Check: the password is correct for role '$POSTGRES_USER';"
            error "pg_hba.conf allows 'scram-sha-256' (or 'md5') for this role"
            error "(local socket by default — set PGHOST / PGPORT to use TCP)."
        else
            error "Cannot connect to PostgreSQL as role '$POSTGRES_USER' ('sudo -u $POSTGRES_USER psql' failed)."
            error "Check: 'sudo -u $POSTGRES_USER psql' works on this machine;"
            error "or re-run with --pg-password PASS / PG_PASSWORD=… if the role"
            error "has a password and pg_hba.conf allows it (scram-sha-256 / md5)."
        fi
        if [[ -n "$probe" ]]; then
            error "Detail: $(head -c 200 <<<"$probe" | tr '\n' ' ')"
        fi
        exit 1
    fi
    if [[ -n "$PG_PASSWORD" ]]; then
        info "Admin connection OK (password — role '$POSTGRES_USER')"
    else
        info "Admin connection OK (sudo peer — 'sudo -u $POSTGRES_USER')"
    fi

    # Detecting config files via the server itself (no hardcoded path)
    PG_CONF="$(pg_show "SHOW config_file" | tr -d '[:space:]')"
    PG_HBA="$(pg_show "SHOW hba_file" | tr -d '[:space:]')"
    PG_SSL="$(pg_show "SHOW ssl" | tr -d '[:space:]')"
    if [[ -n "$PG_CONF" ]]; then
        info "postgresql.conf : $PG_CONF"
        info "pg_hba.conf     : ${PG_HBA:-?}"
        info "ssl             : ${PG_SSL:-?}"
    else
        warn "Cannot read the server state."
        warn "Automatic configuration will be limited."
    fi
}

check_rust() {
    step "Checking Rust..."
    # cargo may live in the target user's home (missing from root's PATH)
    local cargo_bin=""
    if command -v cargo &>/dev/null; then
        cargo_bin="$(command -v cargo)"
    elif [[ -n "${TARGET_HOME:-}" && -x "${TARGET_HOME}/.cargo/bin/cargo" ]]; then
        cargo_bin="${TARGET_HOME}/.cargo/bin/cargo"
        export PATH="${TARGET_HOME}/.cargo/bin:${PATH}"
    fi
    if [[ -n "$cargo_bin" ]]; then
        info "Rust toolchain detected ($cargo_bin)"
        return 0
    fi

    if ask "Rust not found. Install via rustup? [Y/n]" Y; then
        local rustup_script
        rustup_script="$(mktemp)"
        run curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs -o "$rustup_script"
        # Install FOR the target user (not root): the daemon runs under this account.
        # NB: the « -s » flag no longer exists in recent rustup-init → « -y » suffices.
        if [[ "$(id -u)" -eq 0 ]]; then
            sudo_note "running as root — rustup is installed for '$TARGET_USER' via 'sudo -u $TARGET_USER' (the daemon runs under that account)"
            run sudo -u "$TARGET_USER" sh "$rustup_script" -y --default-toolchain stable
        else
            run sh "$rustup_script" -y --default-toolchain stable
        fi
        run rm -f "$rustup_script"
        if [[ -n "${TARGET_HOME:-}" && -x "${TARGET_HOME}/.cargo/bin/cargo" ]]; then
            export PATH="${TARGET_HOME}/.cargo/bin:${PATH}"
        else
            source "$HOME/.cargo/env" 2>/dev/null || true
        fi
        info "rustup installed (for user $TARGET_USER)"
    else
        error "Rust is required to compile pgindexai"
        exit 1
    fi
}

check_openssl() {
    step "Checking OpenSSL..."
    if command -v openssl &>/dev/null; then
        info "OpenSSL detected ($(openssl version 2>/dev/null | awk '{print $2}'))"
        return 0
    fi
    if ask "OpenSSL not found. Install it via apt-get? [Y/n]" Y; then
        if ! run sudo apt-get install -y openssl; then
            # Stale/missing package lists (minimal VM) — refresh and retry once.
            run sudo apt-get update
            run sudo apt-get install -y openssl
        fi
    else
        error "OpenSSL is required — the installer uses it to generate the TLS keypair (genpkey), the SPKI pin (x509/pkey/dgst) and the Laya channel key (rand -hex 32)"
        exit 1
    fi
    if ! command -v openssl &>/dev/null; then
        error "OpenSSL is still missing after the install attempt — install it manually (e.g. 'sudo apt-get install openssl') and re-run"
        exit 1
    fi
    info "OpenSSL installed ($(openssl version 2>/dev/null | awk '{print $2}'))"
}

# ─────────────────────────────────────────────
# Custom-mode pre-check — run BEFORE Laya setup and the compile:
#   in custom mode the target database must already exist, and a
#   missing DB must not cost a 2 GB Laya download or a ten-minute
#   cargo build. Demo mode returns immediately — the installer
#   creates the demo database later (ensure_target_db).
# ─────────────────────────────────────────────
check_custom_db_exists() {
    if $INSTALL_DEMO; then
        return 0
    fi
    step "Checking the target database '$TARGET_DB' exists (custom mode)..."
    local present
    present="$(pg_show "SELECT 1 FROM pg_database WHERE datname = '$TARGET_DB'")"
    if [[ -z "$present" ]]; then
        error "Database '$TARGET_DB' does not exist — custom mode requires a pre-existing database."
        error "Create it first (CREATE DATABASE $TARGET_DB;) or re-run the installer with --demo."
        exit 1
    fi
    info "Database '$TARGET_DB' present — continuing"
}

# ─────────────────────────────────────────────
# Step 1: PostgreSQL (dedicated role, targeted hba, pg_stat_statements)
# ─────────────────────────────────────────────
# ensure_target_db — demo mode: create '$TARGET_DB' if missing (previous
# behavior). Custom mode: '$TARGET_DB' MUST already exist — we attach the
# daemon to the user's database, we never create it implicitly.
ensure_target_db() {
    local present
    present="$(pg_show "SELECT 1 FROM pg_database WHERE datname = '$TARGET_DB'")"
    if [[ -n "$present" ]]; then
        if $INSTALL_DEMO; then
            info "Database '$TARGET_DB' present"
        else
            info "Using existing database '$TARGET_DB'"
        fi
        return
    fi
    if $INSTALL_DEMO; then
        step "Creating demo database '$TARGET_DB'..."
        run pg_psql -qc "CREATE DATABASE $TARGET_DB"
    else
        error "Database '$TARGET_DB' does not exist — custom mode requires a pre-existing database."
        error "Create it first (CREATE DATABASE $TARGET_DB;) or re-run the installer with --demo."
        exit 1
    fi
}

# Ownership transfer of the target-database objects to pgindexai (DEMO MODE):
# CREATE INDEX / DROP INDEX / REINDEX require ownership of the table/index.
# NB: 'pg_toast' is EXCLUDED — TOAST indexes are system catalogs;
# an ALTER ... OWNER on them fails and ABORTs the whole DO block, canceling
# the whole transfer (without this exclusion, the transfer failed as soon as a
# table had a TOAST column: text/varchar/jsonb…).
transfer_ownership() {
    step "Transferring ownership of '$TARGET_DB' objects to 'pgindexai'..."
    if [[ -z "$PG_PASSWORD" ]]; then
        sudo_note "the demo objects are owned by the '$POSTGRES_USER' superuser — re-attributing them to 'pgindexai' needs superuser rights, hence 'sudo -u $POSTGRES_USER psql' (peer auth)"
    fi
    local sql
    sql="
DO \$\$
DECLARE r RECORD;
BEGIN
    FOR r IN
        SELECT c.oid::regclass AS cls
        FROM pg_class c
        JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE c.relkind IN ('r','v','m')
          AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast')
          AND c.relowner <> (SELECT oid FROM pg_authid WHERE rolname = 'pgindexai')
    LOOP
        EXECUTE format('ALTER TABLE %s OWNER TO pgindexai', r.cls);
    END LOOP;
    FOR r IN
        SELECT ic.oid::regclass AS cls
        FROM pg_class ic
        JOIN pg_namespace n ON n.oid = ic.relnamespace
        WHERE ic.relkind = 'i'
          AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast')
          AND ic.relowner <> (SELECT oid FROM pg_authid WHERE rolname = 'pgindexai')
    LOOP
        EXECUTE format('ALTER INDEX %s OWNER TO pgindexai', r.cls);
    END LOOP;
END
\$\$;
"
    if $DRY_RUN; then
        run pg_psql -d "$TARGET_DB" -qc "$sql"
        return 0
    fi
    local err
    if ! err="$(pg_psql -d "$TARGET_DB" -qc "$sql" 2>&1 >/dev/null)"; then
        error "Ownership transfer FAILED — the daemon will NOT be able to create/drop indexes until the '$TARGET_DB' objects are owned by 'pgindexai'."
        if [[ -n "$err" ]]; then
            error "Detail: $(head -c 300 <<<"$err" | tr '\n' ' ')"
        fi
        return 1
    fi
    info "Ownership applied (tables + indexes of '$TARGET_DB' → pgindexai)"
}

setup_role() {
    step "Configuring the dedicated 'pgindexai' role (non-superuser, peer auth)..."
    if [[ -z "$PG_PASSWORD" ]]; then
        sudo_note "the role is created and granted via 'sudo -u $POSTGRES_USER psql' (peer auth — creating roles and granting system roles needs a superuser)"
    fi

    local role_exists
    role_exists="$(pg_show "SELECT 1 FROM pg_roles WHERE rolname = 'pgindexai'")"

    if [[ -n "$role_exists" ]]; then
        info "Role 'pgindexai' already exists"
    else
        # NO PASSWORD: local authentication goes through peer + pg_ident map
        # (ensure_pg_ident / ensure_hba run BEFORE this step in setup_postgresql).
        # A password can still be set manually for remote TCP (scram-sha-256).
        psql_stdin "CREATE ROLE pgindexai LOGIN"
        info "Role 'pgindexai' created (no password — peer auth)"
    fi

    # Migration from the old password (scram-sha-256) setup: the role still
    # holds a password. Clear it — but only AFTER the peer hba line + ident map
    # are in place AND a REAL peer connection as TARGET_USER is verified.
    # (Clearing it first would remove the only working auth method.)
    local has_pw
    has_pw="$(pg_show "SELECT 1 FROM pg_authid WHERE rolname = 'pgindexai' AND rolpassword IS NOT NULL")"
    if [[ -n "$has_pw" ]]; then
        if $DRY_RUN; then
            echo -e "  ${CYAN}(dry-run)${NC} verify peer auth as '$TARGET_USER' + ALTER ROLE pgindexai PASSWORD NULL"
        else
            sudo_note "verifying the daemon's own login first: 'sudo -u $TARGET_USER psql' as role 'pgindexai' — the legacy password is removed only if this peer connection works"
            local peer_check
            peer_check="$(sudo -u "$TARGET_USER" psql -U pgindexai -d "$TARGET_DB" -tAc "SELECT 1" 2>&1 || true)"
            if [[ "$peer_check" == "1" ]]; then
                psql_stdin "ALTER ROLE pgindexai PASSWORD NULL"
                info "Password removed from 'pgindexai' (peer auth verified for '$TARGET_USER')"
            else
                error "Peer connection as '$TARGET_USER' → 'pgindexai' FAILED — the role password is KEPT."
                error "Check pg_ident.conf (map '$PG_IDENT_MAP') and the pg_hba peer line, then re-run."
                if [[ -n "$peer_check" ]]; then
                    error "Detail: $(head -c 200 <<<"$peer_check" | tr '\n' ' ')"
                fi
                return 1
            fi
        fi
    fi

    run pg_psql -qc "GRANT CONNECT ON DATABASE $TARGET_DB TO pgindexai"
    # PostgreSQL 15+: CREATE is no longer granted to everyone on the public schema
    # by default — without this GRANT, CREATE/DROP INDEX fails (permission denied
    # for schema public) even if pgindexai owns the tables.
    # Custom mode: these GRANTs are the daemon's access to the user's database —
    # they are the "additional rights" requested for pre-existing databases.
    run pg_psql -d "$TARGET_DB" -qc "GRANT CREATE ON SCHEMA public TO pgindexai"
    # Least privilege for the physical bloat criterion: since pgstattuple 1.5,
    # pgstatindex() (full index scan) is restricted to SUPERUSER or members of
    # the predefined role pg_stat_scan_tables. Grant the narrow role — NOT
    # superuser. Idempotent; without it the daemon degrades gracefully
    # (legacy bloat heuristic + a WARN per cycle, no DDL impact).
    run pg_psql -d "$TARGET_DB" -qc "GRANT pg_stat_scan_tables TO pgindexai"
    # Full visibility of the workload in pg_stat_statements: the extension
    # itself HIDES the query text (and queryid) of statements executed by
    # ANOTHER role unless the viewer is a superuser or a member of the
    # predefined role pg_read_all_stats (PG16 pg_stat_statements.c:
    # is_allowed_role = has_privs_of_role(userid, ROLE_PG_READ_ALL_STATS)) —
    # those rows then show up as the literal '<insufficient privilege>'
    # placeholder. Without this grant, a workload run by any other role
    # (e.g. postgres) is invisible to the daemon → 0 index proposals.
    # pg_read_all_stats is a read-only predefined role (pg_stat_* views):
    # the least privilege that gives full query-text visibility.
    run pg_psql -d "$TARGET_DB" -qc "GRANT pg_read_all_stats TO pgindexai"

    # Observation clock for the unused-index analysis (CWE-829, CodeQL #18):
    # the daemon keeps its per-index first/last-seen clocks in
    # pgindexai.known_indexes. The daemon role holds CREATE on SCHEMA public
    # only (least privilege) — NOT CREATE on the database — so it cannot
    # create the pgindexai schema itself. The superuser therefore
    # pre-creates the objects and grants DML only; the daemon's
    # ensure_observation_table() then sees the trusted (superuser-owned)
    # schema + table and executes NO DDL — it only SELECT/INSERT/DELETEs.
    # If the objects are ever owned by any other (non-super) role, the
    # daemon fails CLOSED (observation mode, no DDL) — see
    # docs/architecture/06-deployment.md §7. Idempotent on re-runs.
    psql_stdin "
CREATE SCHEMA IF NOT EXISTS pgindexai;
CREATE TABLE IF NOT EXISTS pgindexai.known_indexes (
    schema_name text NOT NULL,
    index_name  text NOT NULL,
    first_seen  timestamptz NOT NULL,
    last_seen   timestamptz NOT NULL,
    PRIMARY KEY (schema_name, index_name)
);
GRANT USAGE ON SCHEMA pgindexai TO pgindexai;
GRANT SELECT, INSERT, DELETE ON pgindexai.known_indexes TO pgindexai;
" -d "$TARGET_DB"

    # Ownership transfer (tables + indexes) to pgindexai — DEMO MODE ONLY:
    # the demo schema is created BY postgres and must be re-attributed so the
    # daemon can execute DDL on it (otherwise: permission denied on CREATE/DROP
    # INDEX). Custom mode: the pre-existing objects stay owned by their owner
    # (we never steal ownership of user data) — the daemon relies on the
    # GRANTs above instead. NB (demo): re-applied after setup_demo in main().
    if $INSTALL_DEMO; then
        transfer_ownership
    fi
}

ensure_hba() {
    step "pg_hba.conf: targeted line for pgindexai (peer)..."
    sudo_note "pg_hba.conf is a root-owned system file — it is read/edited with sudo, then PostgreSQL is reloaded with sudo"
    local hba="${PG_HBA:-/etc/postgresql/16/main/pg_hba.conf}"
    # pg_hba.conf: TYPE  DATABASE  USER  METHOD — the daemon connects to its
    # target database '$TARGET_DB' (not a database « pgindexai ») → DATABASE = « all ».
    # peer + map: ONLY the mapped OS user (TARGET_USER) can log in as pgindexai.
    local line="local   all   pgindexai   peer   map=${PG_IDENT_MAP}"

    if [[ ! -f "$hba" ]]; then
        warn "pg_hba not found at '$hba' — manual addition required: $line"
        return 1
    fi

    local hba_modified=false

    if sudo grep -Eq "^[[:space:]]*local[[:space:]]+all[[:space:]]+pgindexai[[:space:]]+peer[[:space:]]+map=${PG_IDENT_MAP}[[:space:]]*\$" "$hba"; then
        info "Peer line for pgindexai already present"
    elif sudo grep -Eq "^[[:space:]]*local[[:space:]]+(all|pgindexai_demo)[[:space:]]+pgindexai[[:space:]]+(scram-sha-256|md5)[[:space:]]*\$" "$hba"; then
        # Migration from the old scram-sha-256 / md5 line → peer + map.
        warn "Existing password-auth line (scram/md5) detected — replacing with peer..."
        # NB: '#' delimiter — the ERE alternation '|' must not collide with
        # the sed delimiter (a '|' delimiter breaks the s command).
        run sudo sed -i -E "s#^([[:space:]]*)local[[:space:]]+(all|pgindexai_demo)[[:space:]]+pgindexai[[:space:]]+(scram-sha-256|md5)[[:space:]]*\$#\1${line}#" "$hba"
        hba_modified=true
        info "Line replaced: $line"
    elif sudo grep -Eq "^[[:space:]]*local[[:space:]]+pgindexai[[:space:]]+pgindexai[[:space:]]+" "$hba"; then
        # Defective variant: « local pgindexai pgindexai » puts pgindexai in
        # the DATABASE column → the daemon (database pgindexai_demo) never matches
        # → « no pg_hba.conf entry for host [local] ».
        warn "Malformed line (DATABASE=pgindexai) detected — correcting to peer form..."
        run sudo sed -i -E "s|^([[:space:]]*)local[[:space:]]+pgindexai[[:space:]]+pgindexai([[:space:]]+.*)\$|\1${line}|" "$hba"
        hba_modified=true
        info "Line corrected: $line"
    else
        # pg_hba is « first match wins »: the dedicated line is inserted AT THE TOP
        # so it takes precedence over any broad line ('local all all ...').
        local old_content
        if $DRY_RUN; then
            old_content="<current content of pg_hba.conf>"
        else
            old_content="$(sudo cat "$hba")"
        fi
        run sudo tee "$hba" >/dev/null <<EOF
$line

$old_content
EOF
        if $DRY_RUN; then
            echo -e "  ${CYAN}(dry-run: the line would be inserted at the top of pg_hba.conf)${NC}"
        else
            info "Line inserted at the top of pg_hba.conf (first-match priority)"
        fi
        hba_modified=true
    fi

    # pg_hba.conf is reloaded on SIGHUP (reload) — NOT on every connection.
    if $hba_modified; then
        run sudo systemctl reload postgresql
        info "PostgreSQL reloaded (pg_hba.conf applied)"
    fi

    if sudo grep -Eq "^[[:space:]]*local[[:space:]]+all[[:space:]]+all[[:space:]]+trust" "$hba"; then
        warn "Warning: 'local all all trust' is present in pg_hba.conf."
        warn "The line dedicated to pgindexai precedes it (so it is applied), but remove the"
        warn "trust line to harden the cluster (all the other roles are affected)."
    fi
}

ensure_pg_ident() {
    step "pg_ident.conf: peer map for pgindexai (${PG_IDENT_MAP}: ${TARGET_USER} → pgindexai)..."
    sudo_note "pg_ident.conf is a root-owned system file — it is read/edited with sudo, then PostgreSQL is reloaded with sudo"
    local ident="${PG_IDENT:-/etc/postgresql/16/main/pg_ident.conf}"
    # pg_ident.conf: MAPNAME   SYSTEM-USERNAME   PG-USERNAME
    local line="$PG_IDENT_MAP   $TARGET_USER   pgindexai"

    if [[ ! -f "$ident" ]]; then
        warn "pg_ident.conf not found at '$ident' — manual addition required: $line"
        return 1
    fi

    local modified=false

    if sudo grep -Eq "^[[:space:]]*${PG_IDENT_MAP}[[:space:]]+${TARGET_USER}[[:space:]]+pgindexai[[:space:]]*\$" "$ident"; then
        info "Ident map already present"
    elif sudo grep -Eq "^[[:space:]]*${PG_IDENT_MAP}[[:space:]]" "$ident"; then
        # Map name already declared with different content → replace its line.
        warn "Existing map '${PG_IDENT_MAP}' does not map '${TARGET_USER} → pgindexai' — replacing..."
        run sudo sed -i -E "s|^([[:space:]]*)${PG_IDENT_MAP}[[:space:]]+.*|\1${line}|" "$ident"
        modified=true
        info "Map line replaced: $line"
    else
        # pg_ident.conf has NO first-match-wins semantics: map names are
        # unique, so appending is safe (unlike pg_hba.conf).
        run sudo bash -c "printf '\n# Added by pgindexai install.sh (peer auth)\n%s\n' \"$line\" >> \"$ident\""
        modified=true
        info "Ident map added: $line"
    fi

    # pg_ident.conf is applied on reload (same mechanism as pg_hba.conf).
    if $modified; then
        run sudo systemctl reload postgresql
        info "PostgreSQL reloaded (pg_ident.conf applied)"
    fi
}

ensure_pg_stat_statements() {
    step "Enabling pg_stat_statements..."
    sudo_note "if the extension is not loaded yet: shared_preload_libraries is merged into postgresql.conf (sudo) and PostgreSQL is restarted (sudo)"
    local lib="pg_stat_statements"

    # The extension is PER-DATABASE: check (and create) it in the daemon's
    # own database, where it will actually be queried.
    if [[ -n "$(pg_psql -d "$TARGET_DB" -tAc "SELECT 1 FROM pg_extension WHERE extname = '$lib'" 2>/dev/null || true)" ]]; then
        info "pg_stat_statements is active in '$TARGET_DB'"
        return 0
    fi

    # Current effective value
    local current
    current="$(pg_show "SHOW shared_preload_libraries" || echo "")"
    if echo " $current " | tr ',' ' ' | tr -s ' ' | grep -qw "$lib"; then
        info "Already in shared_preload_libraries (a restart may suffice)"
    fi

    local conf="${PG_CONF:-/etc/postgresql/16/main/postgresql.conf}"
    if [[ -z "$PG_CONF" || ! -r "$conf" ]]; then
        warn "Cannot modify '$conf' automatically."
        warn "Manual action: shared_preload_libraries += '$lib', restart PG,"
        warn "then CREATE EXTENSION IF NOT EXISTS pg_stat_statements;"
        return 1
    fi

    local line
    line="$(grep -E "^[[:space:]]*shared_preload_libraries[[:space:]]*=" "$conf" | tail -n1 || true)"

    if grep -qw "$lib" <<<"$line"; then
        info "Already declared in $conf (restart required)"
    elif [[ -n "$line" ]]; then
        # MERGE: we keep the existing libraries, we add ours
        local val newval
        val="$(sed -E "s/^[[:space:]]*shared_preload_libraries[[:space:]]*=[[:space:]]*//" <<<"$line" \
               | sed -E "s/[[:space:]]*\$//" | sed -E "s/^['\"]//; s/['\"]\$//" | xargs)"
        newval="${val:+$val,}$lib"
        run sudo sed -i -E "s|^[[:space:]]*shared_preload_libraries[[:space:]]*=.*|shared_preload_libraries = '${newval}'|" "$conf"
        info "Merge: shared_preload_libraries = '${newval}'"
    else
        run sudo bash -c "printf '\n# Added by pgindexai install.sh\nshared_preload_libraries = '%s'\n' \"$lib\" >> \"$conf\""
        info "Added: shared_preload_libraries = '$lib'"
    fi

    # Restart if needed (pg_hba.conf, for its part, is reloaded by « reload » — handled in ensure_hba)
    if [[ -z "$(pg_psql -d "$TARGET_DB" -tAc "SELECT 1 FROM pg_extension WHERE extname = '$lib'" 2>/dev/null || true)" ]]; then
        warn "Restarting PostgreSQL (shared_preload_libraries modified)..."
        run sudo systemctl restart postgresql
        # Activity polling (30 s)
        for _ in {1..15}; do
            if [[ "$(pg_show "SELECT 1")" == "1" ]]; then
                break
            fi
            sleep 2
        done
        if [[ "$(pg_show "SELECT 1")" != "1" ]]; then
            error "PostgreSQL did not restart — check: sudo journalctl -u postgresql"
            return 1
        fi
        run pg_psql -d "$TARGET_DB" -qc "CREATE EXTENSION IF NOT EXISTS $lib"
        info "pg_stat_statements enabled"
    fi
}

setup_postgresql() {
    ensure_target_db
    # Order matters (scram → peer migration): 1. pg_ident map + 2. pg_hba
    # peer line (+ reload) FIRST, then 3. setup_role — it clears the role
    # password only AFTER a real peer connection as TARGET_USER is verified.
    ensure_pg_ident
    ensure_hba
    setup_role
    # pg_stat_statements is REQUIRED for missing-index (SARGable) detection.
    # If it cannot be enabled, the daemon still works (REINDEX + unused-index
    # analysis) — it announces DEGRADED mode every cycle — so the install is
    # NOT aborted. But the previous `|| true` hid the failure entirely
    # (review note L6): the user got a green install with half the daemon
    # silently disabled. Make the gap impossible to miss:
    if ! ensure_pg_stat_statements; then
        warn "────────────────────────────────────────────────────────────────"
        warn "pg_stat_statements is NOT active in '$TARGET_DB'."
        warn "The daemon will run in DEGRADED mode: missing-index (SARGable)"
        warn "detection is DISABLED — only REINDEX + unused-index analysis work."
        warn "To fix:  shared_preload_libraries += 'pg_stat_statements' in postgresql.conf"
        warn "          sudo systemctl restart postgresql"
        warn "          CREATE EXTENSION IF NOT EXISTS pg_stat_statements;"
        warn "          then re-run ./install.sh (idempotent)"
        warn "────────────────────────────────────────────────────────────────"
    fi

    # pgstattuple — OPTIONAL extension. The installer deliberately does NOT
    # create it: it only prepared the least-privilege grant (setup_role).
    # Demo mode: sql/demo_schema.sql creates it — report the real state.
    # Custom mode: the extension is per-database and its activation is a cost
    # decision the installer will not make on the operator's behalf.
    if pg_psql -d "$TARGET_DB" -tAc "SELECT 1 FROM pg_extension WHERE extname = 'pgstattuple'" 2>/dev/null | grep -q 1; then
        info "pgstattuple is already active in '$TARGET_DB' (physical bloat detection enabled)."
    elif $INSTALL_DEMO; then
        info "pgstattuple will be created by the demo schema (physical bloat detection enabled)."
    else
        info "────────────────────────────────────────────────────────────────"
        # Title line: blink it (ANSI SGR 5 + bold) — the one line the
        # operator must not miss. Terminals without blink support render
        # it plain (never broken); the pause below still gives time to
        # read. Zero wall time, unlike an animated show/hide loop.
        info "\033[5m\033[1mpgstattuple — OPTIONAL extension, NOT installed by this script.\033[0m"
        info "Physical bloat detection stays OFF (legacy heuristic only)."
        info "Why we leave it to you:"
        info "  1. Least privilege — the daemon role (pgindexai) can never create"
        info "     extensions: no CREATE on the database, never a superuser."
        info "  2. Scope — the extension is per-database; creating it inside a"
        info "     pre-existing production database is a decision for the operator."
        info "  3. Cost — pgstatindex() performs a FULL INDEX SCAN; enabling it"
        info "     has a measurable query cost on large indexes."
        info "The prerequisite grant (pg_stat_scan_tables) is already in place,"
        info "so enabling it is one command — no restart, no superuser:"
        info "  sudo -u $POSTGRES_USER psql -d $TARGET_DB -c \"CREATE EXTENSION IF NOT EXISTS pgstattuple;\""
        info "────────────────────────────────────────────────────────────────"

        # Interactive pause: this is the only moment the operator reads the
        # activation command — wait for a keypress when a terminal is
        # available. Piped runs ('curl | bash', CI) have no tty: read would
        # EOF immediately, so skip silently (same convention as ask()).
        if ( : </dev/tty ) 2>/dev/null; then
            # NB: read -p prints the prompt RAW (no escape interpretation) —
            # the color codes must go through echo -e, like every other line.
            echo -ne "  ${YELLOW}[pause]${NC} Press any key to continue... "
            IFS= read -r -n 1 </dev/tty || true
            echo ""
        fi
    fi
}

# ─────────────────────────────────────────────
# Step 2a: compile pgindexai (fail-fast — BEFORE any database work)
#   The longest, most failure-prone step (cargo network, toolchain) now
#   runs on a machine that is not modified yet: a failure aborts with
#   nothing to roll back (no role, no pg_hba edit, no PG restart). The
#   short binary + directory install keeps its original position, right
#   before the TLS proxy step (Step 2b).
# ─────────────────────────────────────────────
build_daemon() {
    local repo_dir
    repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    # Under root: compile AS the target user (cargo in their home, target/ in their name)
    local cargo_exe="cargo"
    if [[ "$(id -u)" -eq 0 ]]; then
        if command -v cargo &>/dev/null; then
            cargo_exe="$(command -v cargo)"
        elif [[ -n "${TARGET_HOME:-}" && -x "${TARGET_HOME}/.cargo/bin/cargo" ]]; then
            cargo_exe="${TARGET_HOME}/.cargo/bin/cargo"
        fi
    fi

    # --test gate: run the full suite BEFORE anything is installed; a failing
    # test aborts the installation (no database step has run yet, the binary
    # is not copied, the service is not started). Dry-run: the suite is
    # echoed, not run (nothing is verifiable without executing it).
    if $RUN_TESTS; then
        step "Running the test suite (cargo test --all-targets)..."
        echo "  Heads-up: the full suite can take about ten minutes — please wait."
        local tests_ok=true
        if [[ "$(id -u)" -eq 0 ]]; then
            sudo_note "running as root — the test suite runs as '$TARGET_USER' via 'sudo -u $TARGET_USER' (cargo and target/ live under that account)"
            ( cd "$repo_dir" && run sudo -u "$TARGET_USER" "$cargo_exe" test --all-targets ) || tests_ok=false
        else
            ( cd "$repo_dir" && run cargo test --all-targets ) || tests_ok=false
        fi
        if ! $tests_ok; then
            error "Test suite FAILED — aborting the installation."
            error "Fix the failing tests, or re-run without --test to install anyway."
            exit 1
        fi
        info "Test suite OK"
        echo ""
    fi

    step "Compiling pgindexai..."
    if [[ "$(id -u)" -eq 0 ]]; then
        sudo_note "running as root — compiling as '$TARGET_USER' via 'sudo -u $TARGET_USER' (cargo and target/ live under that account)"
        ( cd "$repo_dir" && run sudo -u "$TARGET_USER" "$cargo_exe" build --release )
    else
        ( cd "$repo_dir" && run cargo build --release )
    fi
    info "Compilation finished — the binaries are installed after the database steps"
}

# ─────────────────────────────────────────────
# Step 2b: install binaries + directories
#   Short, local, low-risk — deliberately kept AFTER the database steps
#   (original position, right before the TLS proxy) so the long
#   compilation does not sit in the middle of the database work.
#   Needs Step 2a's target/release/ output.
# ─────────────────────────────────────────────
install_binaries() {
    local repo_dir
    repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

    step "Installing the binary → $BIN_PATH"
    sudo_note "the binary goes to a system path (/usr/local/bin) — copying and chmodding it needs sudo"
    run sudo cp "$repo_dir/target/release/pgindexai" "$BIN_PATH"
    run sudo chmod 755 "$BIN_PATH"

    # v0.4.0: the TLS proxy in front of Laya (same cargo build — second bin).
    step "Installing the TLS proxy → $LAYA_PROXY_BIN"
    run sudo cp "$repo_dir/target/release/laya-tls-proxy" "$LAYA_PROXY_BIN"
    run sudo chmod 755 "$LAYA_PROXY_BIN"

    step "Creating directories..."
    run mkdir -p "$PGINDEXAI_DIR" "$CONFIG_DIR"
    sudo_note "/var/log/pgindexai is a system directory — created with sudo, then chowned to '$TARGET_USER' so the daemon can write its audit log there"
    run sudo mkdir -p /var/log/pgindexai
    # The log directory is created via sudo → it ends up root:root. The
    # daemon runs as $TARGET_USER (systemd User=) and must write its audit
    # log there — so the chown is UNCONDITIONAL. (The previous gate on the
    # installer being root was silently skipped when the installer ran as a
    # regular user with sudo, leaving the directory root-owned and the daemon
    # failing with EACCES: "Permission denied (os error 13)" →
    # "FILE LOGGING DISABLED until fixed".)
    run sudo chown "$TARGET_USER" "$PGINDEXAI_DIR" "$CONFIG_DIR" /var/log/pgindexai
    # Any pre-existing root-owned log file inside (e.g. left by a root run)
    # is re-attributed too, otherwise the daemon cannot open it for writing.
    run sudo find /var/log/pgindexai -maxdepth 1 -user root -exec chown "$TARGET_USER" {} +
    info "Directories ready"
}

# ─────────────────────────────────────────────
# Step 2c (v0.4.0): TLS proxy in front of Laya
#   - P-256 keypair → /etc/laya/tls/ (key 0640 root:$TARGET_USER)
#   - SPKI SHA-256 pin of the certificate (→ laya.tls_pinned_spki_sha256)
#   - laya-tls-proxy.service (127.0.0.1:8443 → 127.0.0.1:8080)
#   - TLS channel check (curl --cacert on the pinned certificate)
# ─────────────────────────────────────────────
# proxy_channel_up — TLS-handshake to the proxy with the VERY certificate
# the daemon will pin, then /health tunneled to Laya. Fails if the proxy
# is down, serves another certificate, or Laya is not answering.
proxy_channel_up() {
    local code
    code="$(curl -s -m 10 --cacert "${LAYA_TLS_DIR}/cert.pem" \
        -o /dev/null -w '%{http_code}' "https://127.0.0.1:${LAYA_PROXY_PORT}/health" 2>/dev/null)" || return 1
    [[ "$code" == "200" ]]
}

setup_tls_proxy() {
    step "Laya TLS proxy (v0.4.0 — SPKI-pinned channel, ${LAYA_PROXY_PORT} → ${LAYA_PORT})..."

    # ── Key pair ──────────────────────────────────────────────────────
    # Reuse the existing material (re-install): the pin in the config and
    # the certificate must keep matching — regenerating would orphan it.
    if [[ -f "${LAYA_TLS_DIR}/key.pem" && -f "${LAYA_TLS_DIR}/cert.pem" ]]; then
        info "TLS material already present → ${LAYA_TLS_DIR} (reused)"
    else
        if $DRY_RUN; then
            echo -e "${CYAN}[dry-run]${NC} generate P-256 keypair → ${LAYA_TLS_DIR}/{key,cert}.pem (SAN: DNS:localhost, IP:127.0.0.1)"
            echo -e "${CYAN}[dry-run]${NC} key 0640 root:${TARGET_USER}, cert 0644 root:root, dir 0750"
        else
            run sudo mkdir -p "$LAYA_TLS_DIR"
            # OpenSSL 3.0 (Ubuntu 24.04) does NOT accept a curve name as a
            # genpkey algorithm — `genpkey -algorithm P-256` fails with
            # "inner_evp_generic_fetch: unsupported: Algorithm (P-256 : 0)".
            # Select P-256 as a keygen parameter of the EC algorithm instead
            # (works on OpenSSL 3.0+ and 3.2+ alike).
            run sudo openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 \
                -out "${LAYA_TLS_DIR}/key.pem"
            # openssl defaults to an X.509 v3 certificate — required:
            # rustls/webpki reject v1/v2 end-entity certificates.
            run sudo openssl req -new -x509 \
                -key "${LAYA_TLS_DIR}/key.pem" -out "${LAYA_TLS_DIR}/cert.pem" \
                -days 3650 -subj "/CN=localhost" \
                -addext "subjectAltName=DNS:localhost,IP:127.0.0.1"
            # Key: readable by the proxy (runs as $TARGET_USER), never world.
            # 0640 — NOT 0600: the proxy runs as $TARGET_USER, not root.
            # With 0600 only the owner (root) can read it and the proxy
            # fails at startup with EACCES (exit 4).
            run sudo chmod 0640 "${LAYA_TLS_DIR}/key.pem"
            run sudo chown "root:${TARGET_USER}" "${LAYA_TLS_DIR}/key.pem"
            run sudo chmod 0644 "${LAYA_TLS_DIR}/cert.pem"
            run sudo chown "root:root" "${LAYA_TLS_DIR}/cert.pem"
            run sudo chmod 0750 "$LAYA_TLS_DIR"
            run sudo chown "root:${TARGET_USER}" "$LAYA_TLS_DIR"
            info "TLS material → ${LAYA_TLS_DIR} (key 0640 root:${TARGET_USER}, cert 0644)"
        fi
    fi

    # ── SPKI pin (64 hex) ─────────────────────────────────────────────
    # Same formula as the daemon (ring sha256 over the SubjectPublicKeyInfo
    # DER, outer SEQUENCE included):
    #   openssl x509 -noout -pubkey | openssl pkey -pubin -outform der | openssl dgst -sha256
    if $DRY_RUN; then
        LAYA_SPKI_PIN=""
        echo -e "${CYAN}[dry-run]${NC} compute SPKI SHA-256 pin of the proxy certificate → config (laya.tls_pinned_spki_sha256)"
    else
        LAYA_SPKI_PIN="$(
            sudo openssl x509 -in "${LAYA_TLS_DIR}/cert.pem" -noout -pubkey \
                | openssl pkey -pubin -outform der \
                | openssl dgst -sha256 \
                | sed -E 's/^.*= //'
        )"
        if [[ ! "${LAYA_SPKI_PIN}" =~ ^[0-9a-f]{64}$ ]]; then
            error "Cannot compute the SPKI pin of ${LAYA_TLS_DIR}/cert.pem — aborting."
            return 1
        fi
        info "SPKI pin: ${LAYA_SPKI_PIN}"
    fi

    # ── CWE-287 (CodeQL #15): expected UID of the backend listener ─────
    # The proxy verifies at startup that the process holding the Laya port
    # runs as this UID (default: its own UID). Laya normally runs as the
    # target user — same as the proxy — but if the operator declares a
    # different user in laya.service, honor that declaration.
    local laya_backend_user="${TARGET_USER}"
    if ! $DRY_RUN && command -v systemctl >/dev/null 2>&1; then
        local declared
        declared="$(systemctl show -p User --value "${LAYA_SERVICE_NAME}" 2>/dev/null || true)"
        if [[ -n "${declared}" ]]; then
            laya_backend_user="${declared}"
        fi
    fi
    local laya_backend_uid
    laya_backend_uid="$(id -u "${laya_backend_user}" 2>/dev/null || true)"
    local expected_uid_arg=""
    if [[ -n "${laya_backend_uid}" ]]; then
        expected_uid_arg="--expected-backend-uid ${laya_backend_uid}"
    fi

    # ── systemd unit ──────────────────────────────────────────────────
    local service_file="/etc/systemd/system/${LAYA_PROXY_SERVICE_NAME}.service"
    local tmp
    tmp="$(mktemp)"
    cat > "$tmp" <<SERVICE
[Unit]
Description=PGindexAI — Laya TLS proxy (127.0.0.1:${LAYA_PROXY_PORT} → 127.0.0.1:${LAYA_PORT})
After=network.target laya.service
Requires=laya.service

[Service]
User=${TARGET_USER}
ExecStart=${LAYA_PROXY_BIN} \\
    --listen 127.0.0.1:${LAYA_PROXY_PORT} \\
    --backend 127.0.0.1:${LAYA_PORT} \\
    --cert ${LAYA_TLS_DIR}/cert.pem \\
    --key ${LAYA_TLS_DIR}/key.pem \\
    ${expected_uid_arg}
# Fail-closed: at startup the proxy REJECTS a backend that accepts an
# invalid bearer (fake responder, exit 2), one whose LISTEN socket is held
# by an unexpected UID (exit 5, CWE-287) and one that is unreachable
# (exit 3) — Restart then keeps retrying until Laya is genuinely up.
Restart=on-failure
RestartSec=2
TimeoutStopSec=5
KillSignal=SIGTERM

# Hardening — the proxy writes nothing at runtime (reads /etc/laya/tls only)
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
PrivateDevices=true
RestrictSUIDSGID=true
LockPersonality=true
SystemCallArchitectures=native

[Install]
WantedBy=multi-user.target
SERVICE

    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} write $service_file (User=${TARGET_USER}, Requires=laya.service${expected_uid_arg:+, ${expected_uid_arg}}) + enable + start"
        rm -f "$tmp"
        return 0
    fi
    run sudo install -m 644 "$tmp" "$service_file"
    run rm -f "$tmp"
    run sudo systemctl daemon-reload
    run sudo systemctl enable "$LAYA_PROXY_SERVICE_NAME"
    run sudo systemctl restart "$LAYA_PROXY_SERVICE_NAME"
    # The proxy does fail-closed startup work (backend owner check, startup
    # probe, TLS material load) BEFORE it binds the listener — systemd's
    # 'active' state (process started) does not mean 'listening' yet.
    # Poll the real TLS channel: it is the readiness signal we need.
    local up=false
    for _ in {1..15}; do
        if proxy_channel_up; then
            up=true
            break
        fi
        sleep 1
    done
    if ! $up; then
        if sudo systemctl is-active --quiet "$LAYA_PROXY_SERVICE_NAME"; then
            error "TLS channel check FAILED — the proxy is up but the pinned channel is not answering."
        else
            error "laya-tls-proxy is not active — check: sudo journalctl -u $LAYA_PROXY_SERVICE_NAME -n 30"
            error "(exit 2 = fake responder on :${LAYA_PORT}, exit 3 = Laya unreachable,"
            error " exit 4 = TLS material, exit 5 = backend port held by an unexpected UID)"
        fi
        error "Check: sudo journalctl -u $LAYA_PROXY_SERVICE_NAME -n 30 && sudo journalctl -u ${LAYA_SERVICE_NAME} -n 30"
        return 1
    fi
    info "TLS channel OK (https://127.0.0.1:${LAYA_PROXY_PORT}/health → 200, pinned certificate served)"
    return 0
}

# ─────────────────────────────────────────────
# Step 3: Configuration (0600)
# ─────────────────────────────────────────────
setup_config() {
    step "Generating the configuration..."

    if [[ -f "$CONFIG_FILE" ]]; then
        if ask "Existing configuration → $CONFIG_FILE. Keep it? [Y/n]" Y; then
            info "Configuration kept"
            # Ensure 0600, the target ownership — and migrate away from the
            # old password-based setup (peer auth replaces it; the key stays,
            # set to null, so remote TCP with scram remains possible).
            run chmod 600 "$CONFIG_FILE"
            if [[ "$(id -u)" -eq 0 ]]; then
                run chown "$TARGET_USER" "$CONFIG_FILE"
            fi
            if grep -Eq "^[[:space:]]*password:" "$CONFIG_FILE"; then
                run sed -i -E "s|^([[:space:]]*)password:.*|\1password: null   # peer auth (local socket) — set a value only for remote TCP with scram|" "$CONFIG_FILE"
                info "Configuration migrated: 'password' → null (peer auth)"
            fi
            # v0.4.0 — TLS channel migration (+ v0.3.3 api_key carry-over):
            # the daemon now talks to Laya through the SPKI-pinned TLS
            # proxy. Three possible fixes, applied in ONE awk pass after
            # the 'url:' line of the laya: section:
            #   1. url http://… → https://127.0.0.1:8443
            #   2. insert tls_pinned_spki_sha256 (when absent)
            #   3. insert api_key (when absent — 'null' = explicit
            #      opt-out, never an empty string: the daemon rejects it)
            local needs_url=0 needs_pin=0 needs_key=0
            if grep -Eq "^[[:space:]]*url:[[:space:]]*\"?http://" "$CONFIG_FILE"; then needs_url=1; fi
            if ! grep -Eq "^[[:space:]]*tls_pinned_spki_sha256:" "$CONFIG_FILE"; then needs_pin=1; fi
            if ! grep -Eq "^[[:space:]]*api_key:" "$CONFIG_FILE"; then needs_key=1; fi
            if [[ $needs_url -eq 0 && $needs_pin -eq 0 && $needs_key -eq 0 ]]; then
                info "Configuration kept (laya channel already migrated)"
            elif ! grep -Eq "^[[:space:]]*url:" "$CONFIG_FILE"; then
                warn "laya channel not migrated: no 'url:' line in $CONFIG_FILE —"
                warn "set 'url: \"https://127.0.0.1:8443\"' + 'tls_pinned_spki_sha256: <64-hex>' under laya: manually."
            elif $DRY_RUN; then
                echo -e "${CYAN}[dry-run]${NC} migrate the laya: section of $CONFIG_FILE (url → https://127.0.0.1:${LAYA_PROXY_PORT}, + tls_pinned_spki_sha256, + api_key)"
            else
                local cfg_tmp
                cfg_tmp="$(mktemp)"
                # CWE-214 (CodeQL #20): the bearer token must NOT ride in awk's
                # ARGV — any local user could read it from `ps` / /proc/*/cmdline
                # while awk runs and reuse it to authenticate to Laya. Pass it
                # through the environment instead (prefix assignment, the same
                # pattern as the psql_env helper); awk reads it via ENVIRON.
                # The SPKI pin is public (a fingerprint of the public key), so
                # -v is fine for it.
                LAYA_API_KEY="${LAYA_API_KEY:-}" awk -v pin="${LAYA_SPKI_PIN}" \
                    -v addpin="$needs_pin" -v addkey="$needs_key" \
                    -v fixurl="$needs_url" -v proxyport="${LAYA_PROXY_PORT}" '
                    /^[[:space:]]*laya:[[:space:]]*$/ { in_laya = 1 }
                    in_laya && /^[[:space:]]+url:/ {
                        if (fixurl == "1")
                            sub(/http:\/\/[A-Za-z0-9.]+:[0-9]+/, "https://127.0.0.1:" proxyport)
                        print
                        if (addpin == "1" && pin != "")
                            print "  tls_pinned_spki_sha256: \"" pin "\"   # SPKI SHA-256 of the proxy certificate (/etc/laya/tls/cert.pem) — the daemon rejects any other certificate"
                        if (addkey == "1") {
                            key = ENVIRON["LAYA_API_KEY"]
                            if (key != "")
                                print "  api_key: \"" key "\"   # must equal LAYA_API_KEY of the Laya service (/etc/laya/laya.env)"
                            else
                                print "  api_key: null   # UNAUTHENTICATED channel — set LAYA_API_KEY on the Laya service, then the same value here"
                        }
                        in_laya = 0
                        next
                    }
                    { print }
                ' "$CONFIG_FILE" > "$cfg_tmp"
                # Overwrite in place (NOT a rename): the file is 0600 and
                # owned by the target user — the inode must survive.
                cat "$cfg_tmp" > "$CONFIG_FILE"
                rm -f "$cfg_tmp"
                # A pin line may predate the current certificate (key lost
                # and regenerated) — normalize it to the pin actually
                # served now. No-op when the value already matches.
                run sed -i -E "s|^([[:space:]]*)tls_pinned_spki_sha256:.*|\1tls_pinned_spki_sha256: \"${LAYA_SPKI_PIN}\"   # SPKI SHA-256 of the proxy certificate (/etc/laya/tls/cert.pem) — the daemon rejects any other certificate|" "$CONFIG_FILE"
                info "Configuration migrated: laya channel → https://127.0.0.1:${LAYA_PROXY_PORT} + SPKI pin + api_key"
            fi
            return
        fi
        cp "$CONFIG_FILE" "${CONFIG_FILE}.bak"
        if [[ "$(id -u)" -eq 0 ]]; then
            run chown "$TARGET_USER" "${CONFIG_FILE}.bak"
        fi
        warn "Backup → ${CONFIG_FILE}.bak"
    fi

    # TLS: the generated config points to the local Unix socket — the daemon
    # enforces ssl_mode=disable on socket (src/db/mod.rs: TLS is negotiated
    # over TCP with a hostname, not over local IPC). Server-side ssl=on
    # (snakeoil by default) changes nothing for a local IPC connection.
    # For a remote TCP deployment: host = DNS HOSTNAME + ssl_mode
    # require (or verify-ca/verify-full) — rustls verifies chain + name
    # at the handshake and REJECTS IP literals (ServerName is
    # DNS-only): « 127.0.0.1 » would NOT work (src/db/mod.rs).
    local ssl_mode="disable"

    # REINDEX requires table ownership. Custom mode: the daemon manages a
    # pre-existing database whose objects it does NOT own (we never transfer
    # ownership of user data) → rebuild_fragmented is disabled; the daemon
    # still creates/drops indexes (CREATE on schema public is granted).
    local rebuild_fragmented="true"
    if ! $INSTALL_DEMO; then
        rebuild_fragmented="false"
        warn "Custom mode: 'rebuild_fragmented' will be set to false (REINDEX requires table ownership)."
    fi

    # v0.4.0 — SPKI pin: setup_tls_proxy computed it from the proxy
    # certificate (/etc/laya/tls/cert.pem). The daemon accepts ONLY that
    # certificate on the laya channel (fail-closed); a missing or malformed
    # pin makes the config load fail — so 'null' is never written on a real
    # run (it can only happen in --dry-run, where nothing is started).
    local laya_spki_line
    if [[ -n "${LAYA_SPKI_PIN}" ]]; then
        laya_spki_line="\"${LAYA_SPKI_PIN}\"   # SPKI SHA-256 of the proxy certificate (/etc/laya/tls/cert.pem) — the daemon rejects any other certificate"
    else
        laya_spki_line="null   # REQUIRED by v0.4.0 — re-run the installer (setup_tls_proxy) to generate the proxy keypair and this pin"
    fi

    # Laya channel auth (CWE-306, v0.3.3): setup_laya_service generated or
    # reused LAYA_API_KEY (persisted in /etc/laya/laya.env, loaded by the
    # Laya unit via EnvironmentFile). The SAME value goes here, so every
    # decision call carries 'Authorization: Bearer <key>'. No key
    # (pre-existing Laya service without LAYA_API_KEY, or --dry-run):
    # 'api_key: null' — an explicit opt-out, never an empty string (the
    # daemon validation rejects that).
    local laya_api_key_line
    if [[ -n "${LAYA_API_KEY:-}" ]]; then
        laya_api_key_line="api_key: \"${LAYA_API_KEY}\"   # must equal LAYA_API_KEY of the Laya service (/etc/laya/laya.env)"
    else
        laya_api_key_line="api_key: null   # UNAUTHENTICATED channel — set LAYA_API_KEY on the Laya service, then the same value here"
    fi

    run mkdir -p "$CONFIG_DIR"

    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} write $CONFIG_FILE (password: null — peer auth, ssl_mode: $ssl_mode, laya.url: https://127.0.0.1:${LAYA_PROXY_PORT}, laya.tls_pinned_spki_sha256: ${LAYA_SPKI_PIN:+set}${LAYA_SPKI_PIN:-<computed at a real run>}, laya.api_key: ${LAYA_API_KEY:+set}${LAYA_API_KEY:-null})"
    else
        cat > "$CONFIG_FILE" <<EOF
# Configuration of the PGindexAI daemon
# Generated by install.sh at $(date '+%F %T')
# Permissions: 0600 (no secret by default: peer auth on the local socket)

postgresql:
  host: "/var/run/postgresql"   # Local Unix socket (TLS not applicable on socket → disable)
  port: 5432
  user: "pgindexai"
  database: "$TARGET_DB"
  password: null               # peer auth (pg_ident map) — set a value only for remote TCP with scram
  ssl_mode: "${ssl_mode}"
  # ssl_root_cert: "/etc/ssl/certs/your-ca.pem"   # Self-signed CA (TCP only: verify-ca/verify-full)
laya:
  # v0.4.0: HTTPS through the local TLS proxy (laya-tls-proxy on
  # 127.0.0.1:8443, see install.sh) — a plain http:// URL is rejected
  # at config load (no plaintext fallback).
  url: "https://127.0.0.1:8443"
  timeout_seconds: 30
  tls_pinned_spki_sha256: ${laya_spki_line}
  ${laya_api_key_line}

# Control of DDL actions — set to false to disable an action
actions:
  create_index: true
  drop_unused: true
  rebuild_fragmented: ${rebuild_fragmented}

# Decision thresholds
thresholds:
  cycle_seconds: 60        # Analysis cycle frequency
  unused_minutes: 10080    # Observation window (7 days) before DROP of an unused index
  fragmentation_pct: 70    # % of fragmentation triggering a REINDEX CONCURRENTLY
  min_sargable_rows: 100   # Min. executions (pg_stat_statements.calls) for a SARGable index
  min_confidence: 0.1      # Minimum Laya confidence to apply a decision
                          # (calibrated on laya-typed-decisions: the model's
                          #  confidence head reports ~0.10-0.38 and never
                          #  reaches 0.7 — a 0.7 floor silently rejects
                          #  EVERY decision, leaving "Applied: 0" forever)
  max_proposals_per_cycle: 20  # Proposal budget per cycle

# Analysis scope (multi-schema)
analysis:
  # List of schemas to analyze.
  # - empty list = all non-system schemas (default)
  # - example: ["public", "billing"]
  schemas: []

# PostgreSQL connection pool
pg_pool:
  max_size: 8
  wait_timeout_ms: 30000

# Target density per column type (tuples/page targeted, index size estimation)
density_by_type:
  int4: 200
  int8: 200
  float8: 150
  varchar: 30
  text: 20
  date: 150
  timestamptz: 150
  uuid: 100
  bool: 300
  default_density: 50

# Logging
logging:
  level: "info"
  format: "json"

# History of index operations
index_logging:
  enabled: true
  verbosity: "minimal"   # minimal | standard | verbose
  log_file: "/var/log/pgindexai/index_operations.log"
  max_file_size_bytes: 10485760  # rotation at 10 MB
  max_files: 5
EOF
        chmod 600 "$CONFIG_FILE"
        # Under root: the file written is root:root — give it back to the
        # target user, otherwise the daemon (which runs under that account) → EACCES (os error 13).
        if [[ "$(id -u)" -eq 0 ]]; then
            run chown "$TARGET_USER" "$CONFIG_FILE"
        fi
        info "Configuration → $CONFIG_FILE (0600)"
    fi
    warn "Check the file before starting the daemon (Laya URL, schemas, thresholds)"
}

# ─────────────────────────────────────────────
# Step 4: Hardened systemd service
# ─────────────────────────────────────────────
setup_systemd() {
    step "Installing the systemd service..."
    local service_file="/etc/systemd/system/${SERVICE_NAME}.service"

    if [[ -f "$service_file" ]]; then
        if ! ask "Existing service → $service_file. Replace it? [Y/n]" Y; then
            return
        fi
    fi

    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} write $service_file (User=$TARGET_USER, MemoryMax=512M, CPUQuota=100%)"
        return
    fi

    sudo_note "the unit file goes to /etc/systemd/system (root-owned) — written, reloaded and enabled with sudo"

    local tmp
    tmp="$(mktemp)"
    cat > "$tmp" <<SERVICE
[Unit]
Description=PGindexAI - PostgreSQL Index Management Daemon
Documentation=https://github.com/GuillaumeDiamant/PGindexAI
After=network.target postgresql.service
Wants=postgresql.service

[Service]
Type=simple
User=$TARGET_USER
Group=$TARGET_USER
ExecStart="$BIN_PATH" daemon --config "$CONFIG_FILE"
Restart=always
RestartSec=10
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
Environment=HOME=$TARGET_HOME
# Environment=RUST_LOG=info,pgindexai::laya=debug

# Resources
MemoryMax=512M
CPUQuota=100%

# Hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths=/var/log/pgindexai
PrivateTmp=true
PrivateDevices=true
RestrictSUIDSGID=true
LockPersonality=true
SystemCallArchitectures=native

# Journal
StandardOutput=journal
StandardError=journal
SyslogIdentifier=pgindexai

[Install]
WantedBy=multi-user.target
SERVICE

    run sudo install -m 644 "$tmp" "$service_file"
    run rm -f "$tmp"
    run sudo systemctl daemon-reload
    run sudo systemctl enable "$SERVICE_NAME"
    info "Service installed and enabled"
}

# ─────────────────────────────────────────────
# Laya decision engine (REQUIRED — configured before the database steps)
# ─────────────────────────────────────────────
# Laya is an EXTERNAL binary (not built by this script). When it is found
# on the machine (neutral 'laya/' layout first, then the legacy 'pgindexai/'
# and 'laya-sql/' layouts), install.sh services it as '$LAYA_SERVICE_NAME'
# (systemd, hardened). The neutral name keeps Laya reusable by other tools.
# Laya is a PREREQUISITE: this step runs BEFORE the target database is
# created or attached, and a missing or unhealthy Laya ABORTS the install —
# no database work without the decision engine. The daemon's own
# "no-fallback" policy (observation mode until Laya is reachable) still
# guards runtime; the installer simply guarantees Laya comes first.
#
# laya_cpu_quota — per-hardware CPU ceiling for the 'laya' service.
# Laya is a bursty CPU inference server: ~0 % between decisions, and one
# forward pass of the ~421 M-parameter model per decision. Such a pass
# parallelizes well up to ~8 threads, then hits diminishing returns
# (Amdahl: attention is sequential within each layer). The quota is a
# ceiling, not a reservation, so raising it cannot starve the rest of the
# system:
#   nproc ≤ 2  → 100 %  (a second core would not help)
#   nproc ≥ 3  → clamp(nproc / 2, 2, 8) × 100 %   (max: 800 %)
# The unit body keeps CPUQuota=100% as the conservative FALLBACK; the
# drop-in written by setup_laya_service overrides it with this value.
laya_cpu_quota() {
    local n
    n="$(nproc 2>/dev/null || true)"
    case "$n" in
        ''|*[!0-9]*) n=2 ;;
    esac
    if (( n <= 2 )); then
        echo 100
        return 0
    fi
    local cores=$(( n / 2 ))
    if (( cores < 2 )); then
        cores=2
    fi
    if (( cores > 8 )); then
        cores=8
    fi
    echo $(( cores * 100 ))
}

# laya_write_gpu_fallback — install the GPU→CPU supervisor wrapper.
# Laya itself has no automatic CPU fallback (an unavailable GPU backend is a
# hard error), so the 'laya' service's ExecStart points at this wrapper
# instead of the binary: it starts the GPU backend the binary links (CUDA or
# Vulkan — ldd detection, so the cuda12 asset never tries Vulkan), verifies
# /health reports that GPU backend within LAYA_GPU_TIMEOUT (default 90 s),
# and falls back to --cpu on any failure. The reference copy lives in the
# repo at config/laya-gpu-fallback.sh (same pattern as config/laya.service).
# Static content — no per-machine substitution — so re-running simply
# rewrites the same file (idempotent).
laya_write_gpu_fallback() {
    local wrapper="/usr/local/bin/laya-gpu-fallback"
    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} write $wrapper (GPU→CPU supervisor, 0755 root:root)"
        return 0
    fi
    local tmp
    tmp="$(mktemp)"
    # Quoted delimiter ('WRAPPER'): the body is a SELF-CONTAINED script whose
    # $vars ($1/$2/$3, $BIN, $MODEL, $PORT, $*, command substitutions…) are
    # meant to be evaluated at RUNTIME by the wrapper, not at install time.
    # Quoting keeps them literal in the installed file. (Contrast the
    # <<SERVICE / <<EOF heredocs above, which are templates and DO need
    # per-machine expansion.) An unquoted <<WRAPPER made the outer shell
    # expand ${1:?…} while writing the file → install aborted with
    # "usage: laya-gpu-fallback …" on every run without positional args.
    cat > "$tmp" <<'WRAPPER'
#!/usr/bin/env bash
# laya-gpu-fallback — GPU→CPU supervisor for the Laya inference server.
#
# Laya (laya.cpp) has NO automatic CPU fallback: an unavailable GPU backend
# is a hard error ("An unavailable backend produces an error; there is no
# automatic CPU fallback" — docs/vulkan.md). This wrapper restores the
# guarantee the daemon relies on:
#
#   1. start Laya with the GPU backend the binary links (CUDA or Vulkan —
#      detected via ldd, so a cuda12 asset never tries Vulkan and vice versa)
#   2. wait for /health to report that GPU backend, bounded (default 90 s)
#   3. on failure → kill the attempt and restart in plain --cpu (foreground)
#   4. if the GPU path succeeded → stay as supervisor, so systemd's
#      Type=simple / Restart=always / stop semantics all apply to ONE pid
#
# The health check requires the backend in the /health JSON to actually be
# a GPU one ("CUDA0", "Vulkan1"…): a binary that silently degraded to CPU
# would report "CPU" and is treated as a GPU failure (the CPU path below
# gives the same result, but explicitly, with a log line).
#
# Args : <laya-binary> <model-dir> <port>
# Env  : LAYA_GPU_TIMEOUT        health timeout in seconds (default 90)
#        LAYA_BACKEND_OVERRIDE   force cpu|cuda|vulkan (testing/diagnostics)
#
# Reference copy: config/laya-gpu-fallback.sh in the PGindexAI repo.

set -u

BIN="${1:?usage: laya-gpu-fallback <laya-binary> <model-dir> <port>}"
MODEL="${2:?model directory missing}"
PORT="${3:?port missing}"
TIMEOUT="${LAYA_GPU_TIMEOUT:-90}"
OVERRIDE="${LAYA_BACKEND_OVERRIDE:-}"

log() { echo "laya-gpu-fallback: $*" >&2; }

# health_ok — /health answers AND reports a GPU backend (not a silent CPU).
health_ok() {
    local h
    h="$(curl -sf -m 2 "http://127.0.0.1:${PORT}/health" 2>/dev/null)" || return 1
    grep -qE '"backend":"(CUDA[0-9]+|Vulkan[0-9]+)"' <<<"$h"
}

# child_alive PID — true while the process is running. A zombie (the child
# crashed but is not reaped yet) still answers `kill -0`, so the state is
# checked explicitly — otherwise a dead GPU attempt would burn the whole
# timeout before the fallback kicks in.
child_alive() {
    local st
    st="$(ps -o state= -p "$1" 2>/dev/null | tr -d '[:space:]')"
    [[ -n "$st" && "$st" != "Z" ]]
}

# wait_health PID — poll until healthy, the child dies, or TIMEOUT elapses.
wait_health() {
    local deadline
    deadline=$(( $(date +%s) + TIMEOUT ))
    while (( $(date +%s) < deadline )); do
        health_ok && return 0
        child_alive "$1" || return 1
        sleep 1
    done
    health_ok
}

# pick_backend — the GPU backend THIS binary links (ldd is authoritative:
# the cuda12 asset links libcuda, the vulkan asset links libvulkan).
pick_backend() {
    if [[ -n "$OVERRIDE" ]]; then
        echo "$OVERRIDE"
        return 0
    fi
    local libs
    libs="$(ldd "$BIN" 2>/dev/null || true)"
    if grep -q 'libcuda\.so' <<<"$libs"; then
        echo cuda
    elif grep -q 'libvulkan' <<<"$libs"; then
        echo vulkan
    else
        echo cpu
    fi
}

start_cpu() {
    # exec: the CPU server BECOMES this pid — systemd sees the real server
    # as the main process (stop, Restart=always, logs all apply directly).
    exec "$BIN" --model "$MODEL" --cpu --server --port "$PORT"
}

BACKEND="$(pick_backend)"

if ! command -v curl >/dev/null 2>&1; then
    # Without curl we cannot verify the GPU health check — fail SAFE to the
    # known-good CPU path instead of guessing.
    log "curl unavailable — cannot verify GPU health → starting CPU"
    start_cpu
fi

if [[ "$BACKEND" == "cpu" ]]; then
    log "no GPU backend linked to this binary → starting CPU"
    start_cpu
fi

log "trying GPU backend '$BACKEND' (health timeout ${TIMEOUT}s)…"
"$BIN" --model "$MODEL" "--${BACKEND}" --server --port "$PORT" &
CHILD=$!

if wait_health "$CHILD"; then
    log "GPU backend OK — supervising (pid ${CHILD})"
    # systemd stop → SIGTERM to this supervisor: forward it to the child
    # and wait for it to go (clean shutdown, no orphaned server on the port).
    # (With the default KillMode=control-group the child also receives the
    # signal; the kill here is belt-and-braces for KillMode=main.)
    trap 'kill "$CHILD" 2>/dev/null; wait "$CHILD" 2>/dev/null; exit 0' TERM INT
    wait "$CHILD"
    RC=$?
    log "GPU instance exited (rc=${RC}) — falling back to CPU"
else
    log "GPU backend FAILED the health check → falling back to CPU"
    kill "$CHILD" 2>/dev/null
    wait "$CHILD" 2>/dev/null
fi

start_cpu
WRAPPER
    run sudo install -m 0755 -o root -g root "$tmp" "$wrapper"
    run rm -f "$tmp"
    info "Laya GPU→CPU supervisor → $wrapper"
}

setup_laya_service() {
    step "Laya decision engine (REQUIRED — before the database steps)..."

    # ── Locate the binary ────────────────────────────────────────────
    local laya_bin="" cand
    for cand in \
        "${TARGET_HOME}/.local/share/laya/laya" \
        "${TARGET_HOME}/.local/share/pgindexai/laya" \
        "${TARGET_HOME}/.local/share/laya-sql/laya"
    do
        [[ -x "$cand" ]] && { laya_bin="$cand"; break; }
    done

    # ── Locate the model (root dir containing rl_agent_config.json) ──
    local laya_model=""
    for cand in \
        "${TARGET_HOME}/.local/share/laya/models/typed-decisions/typed-decisions" \
        "${TARGET_HOME}/.local/share/laya/models/typed-decisions" \
        "${TARGET_HOME}/.local/share/pgindexai/models/typed-decisions/typed-decisions" \
        "${TARGET_HOME}/.local/share/pgindexai/models/typed-decisions" \
        "${TARGET_HOME}/.local/share/laya-sql/models/typed-decisions/typed-decisions" \
        "${TARGET_HOME}/.local/share/laya-sql/models/typed-decisions"
    do
        [[ -f "$cand/rl_agent_config.json" ]] && { laya_model="$cand"; break; }
    done

    if [[ -z "$laya_bin" || -z "$laya_model" ]]; then
        warn "Laya not found (binary: ${laya_bin:-missing} — model: ${laya_model:-missing})."
        warn "Laya is a PREREQUISITE: the installer aborts BEFORE creating or"
        warn "attaching the target database if the decision engine is unavailable."
        if $DRY_RUN; then
            warn "[dry-run] a real run would stop here unless Laya is installed first."
            echo ""
            laya_print_runbook
            return 0
        fi
        echo ""
        laya_print_runbook
        # NB: default is N — under `curl | bash` (no tty) `ask` returns the
        # default silently, and an unrequested ~2 GB download in a piped
        # install would be a surprise. The runbook above is always printed,
        # so nothing is lost; answer 'y' interactively to install in place.
        if ! ask "Install Laya now from the official channel (laya.cpp ${LAYA_RELEASE} + ${LAYA_MODEL_REPO})? [y/N]" N; then
            error "Laya is required before the database steps — install it (runbook above), then re-run the installer."
            return 1
        fi
        if ! laya_install_official; then
            error "Automatic Laya install failed — follow the manual procedure above, then re-run the installer."
            return 1
        fi
        # laya_install_official places the pieces at the canonical paths (the
        # first candidates of the two detection loops above) — verify and
        # adopt them, then continue to the service deployment below: the
        # hardened 'laya' unit is deployed in THIS same run, no re-run of
        # the installer needed.
        if [[ -x "${TARGET_HOME}/.local/share/laya/laya" \
              && -f "${TARGET_HOME}/.local/share/laya/models/typed-decisions/typed-decisions/rl_agent_config.json" ]]; then
            laya_bin="${TARGET_HOME}/.local/share/laya/laya"
            laya_model="${TARGET_HOME}/.local/share/laya/models/typed-decisions/typed-decisions"
        else
            error "In-place Laya install reported success but the files are missing —"
            error "follow the manual procedure above, then re-run the installer."
            return 1
        fi
    fi

    info "Laya found — binary: $laya_bin"
    info "             model : $laya_model"

    # ── Channel auth key (CWE-306, v0.3.3) ───────────────────────────
    # One 256-bit random value shared by the Laya service (LAYA_API_KEY,
    # loaded from /etc/laya/laya.env by its unit) and the daemon config
    # (laya.api_key, written by setup_config). Generated once, persisted,
    # REUSED on re-runs. Without a key the channel is unauthenticated —
    # setup_config then emits 'api_key: null' and the daemon warns at
    # startup (pre-v0.3.3 deployments keep working).
    local key_file="/etc/laya/laya.env"
    LAYA_API_KEY=""
    if ! $DRY_RUN && [[ -f "$key_file" ]]; then
        # '|| true': a file without the expected line must not abort the
        # install under 'set -o pipefail' — it is regenerated below.
        LAYA_API_KEY="$(sudo grep -m1 '^LAYA_API_KEY=' "$key_file" | cut -d= -f2- || true)"
        if [[ -n "$LAYA_API_KEY" ]]; then
            info "Laya channel key found → $key_file (reused)"
        else
            warn "$key_file has no LAYA_API_KEY line — a new key will be generated"
        fi
    fi

    local service_file="/etc/systemd/system/${LAYA_SERVICE_NAME}.service"
    if [[ -f "$service_file" ]]; then
        if ! ask "Existing Laya service → $service_file. Replace it? [Y/n]" Y; then
            # Keep the existing deployment — but do not claim « Laya OK »
            # without checking it (review note M2): if it answers, run the
            # same deep check the daemon gates on; if it does not answer,
            # say so (the daemon stays in observation mode until it is up).
            if laya_health_up; then
                laya_report_deep_check || true
            else
                warn "Laya is not answering on 127.0.0.1:${LAYA_PORT} — the daemon will run in"
                warn "OBSERVATION mode (no DDL) until the service is up."
            fi
            # Channel auth state of the deployment we keep (CWE-306): the
            # daemon config must match what this service enforces.
            if [[ -n "$LAYA_API_KEY" ]] && grep -q "EnvironmentFile=$key_file" "$service_file"; then
                info "Laya channel key loaded and enforced by this unit — the daemon channel will be AUTHENTICATED."
            else
                warn "This Laya deployment does not enforce LAYA_API_KEY — the decision channel is"
                warn "UNAUTHENTICATED (the daemon config will be set accordingly; the daemon"
                warn "warns at startup). To enable auth: LAYA_API_KEY=<token> in a 0640"
                warn "$key_file + 'EnvironmentFile=$key_file' in this unit, then the same"
                warn "token in laya.api_key of $CONFIG_FILE."
            fi
            return 0
        fi
    fi

    if ! $DRY_RUN && [[ -z "$LAYA_API_KEY" ]]; then
        LAYA_API_KEY="$(openssl rand -hex 32)"
        # CWE-732: the key file must never be observable with loose perms.
        # 'sudo tee' created it with umask-derived mode (typically 644) and
        # chown/chmod ran afterwards — a local user had a window to read it.
        # Now: directory gets its final perms in one step; content is staged
        # in a 0600 mktemp file; 'install' puts it at the final path with
        # final ownership/permissions from the first moment it exists.
        local key_tmp
        key_tmp="$(mktemp)"
        printf 'LAYA_API_KEY=%s\n' "$LAYA_API_KEY" >"$key_tmp"
        run sudo install -d -m 0750 -o root -g "$TARGET_USER" /etc/laya
        run sudo install -m 0640 -o root -g "$TARGET_USER" "$key_tmp" "$key_file"
        rm -f "$key_tmp"
        info "Laya channel key generated → $key_file (0640 root:$TARGET_USER)"
    fi

    # Per-hardware CPU ceiling (laya_cpu_quota) + the drop-in that carries
    # it — computed BEFORE the dry-run branch so both paths print it.
    local cpu_quota
    cpu_quota="$(laya_cpu_quota)"
    local dropin_dir="/etc/systemd/system/${LAYA_SERVICE_NAME}.service.d"
    local dropin_file="${dropin_dir}/10-cpuquota.conf"

    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} write /usr/local/bin/laya-gpu-fallback (GPU→CPU supervisor, 0755 root:root)"
        echo -e "${CYAN}[dry-run]${NC} write $service_file (ExecStart=laya-gpu-fallback, User=$TARGET_USER, MemoryMax=4G, CPUQuota=100% fallback)"
        echo -e "${CYAN}[dry-run]${NC} write $dropin_file (CPUQuota=${cpu_quota}% — computed from $(nproc 2>/dev/null || echo '?') cores)"
        if [[ -f "$key_file" ]]; then
            echo -e "${CYAN}[dry-run]${NC} reuse the Laya channel key from $key_file"
        else
            echo -e "${CYAN}[dry-run]${NC} generate the Laya channel key → $key_file (openssl rand -hex 32, 0640 root:$TARGET_USER)"
        fi
        echo -e "${CYAN}[dry-run]${NC} sudo systemctl enable --now $LAYA_SERVICE_NAME"
        return 0
    fi

    sudo_note "the 'laya' systemd unit is written to /etc/systemd/system and managed with sudo (systemd units are root-owned)"

    # Orphan instance (manual start, nohup...): if it holds the port,
    # the systemd unit would crash-loop. Stop it first.
    if command -v pgrep &>/dev/null && pgrep -x "${LAYA_SERVICE_NAME}" >/dev/null 2>&1; then
        warn "A Laya process is already running (manual start) — stopping it..."
        run sudo pkill -x "${LAYA_SERVICE_NAME}" || true
        sleep 1
    fi

    # GPU→CPU supervisor wrapper (laya_write_gpu_fallback) — the unit's
    # ExecStart points at it: the binary it supervises already links the
    # GPU backend (cuda12/vulkan asset), but Laya has no automatic CPU
    # fallback, so the wrapper provides it (GPU attempt → bounded health
    # check → --cpu). On machines without a GPU-linked binary it simply
    # starts --cpu directly — one unit, both worlds.
    laya_write_gpu_fallback

    local tmp
    tmp="$(mktemp)"
    cat > "$tmp" <<SERVICE
[Unit]
Description=PGindexAI Laya decision engine (HTTP server, /v1/systemone)
Documentation=https://github.com/GuillaumeDiamant/PGindexAI
After=network.target

[Service]
Type=simple
User=$TARGET_USER
Group=$TARGET_USER
# laya-gpu-fallback: starts the GPU backend the binary links (CUDA/Vulkan),
# verifies /health reports it within 90 s, falls back to --cpu otherwise.
# With a CPU-only binary it is a thin --cpu launcher (see ExecStart args).
ExecStart=/usr/local/bin/laya-gpu-fallback "$laya_bin" "$laya_model" $LAYA_PORT
Restart=always
RestartSec=5
Environment=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
Environment=HOME=$TARGET_HOME
# Channel auth (CWE-306, v0.3.3): LAYA_API_KEY enables bearer-token
# authentication on /v1/systemone (401 without a matching token; /health
# stays open). The file is 0640 root:$TARGET_USER — readable by the
# service user, not by other local users. '-' prefix: if the file is
# missing the service still starts (unauthenticated) and the daemon's
# 401 handling / startup warning surfaces the state.
EnvironmentFile=-$key_file

# Resources — inference server (~850 MB of weights, VRAM or RAM depending
# on the backend the wrapper selects)
# CPUQuota=100% is the FALLBACK — setup_laya_service writes a per-hardware
# drop-in (laya.service.d/10-cpuquota.conf: clamp(nproc/2, 2, 8) × 100 %)
# that overrides it. See laya_cpu_quota(). Still relevant on the GPU path:
# it caps the CPU side (tokenizer, pre/post-processing) and the CPU fallback.
MemoryMax=4G
CPUQuota=100%

# Hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=read-only
ReadWritePaths="$laya_model"
PrivateTmp=true
# PrivateDevices is intentionally NOT set: it would hide the GPU device
# nodes (/dev/nvidia*, /dev/dri) from the service and make the GPU backend
# unreachable. The wrapper still degrades to --cpu when no GPU backend is
# usable, so the service never depends on the devices existing.
RestrictSUIDSGID=true
LockPersonality=true
SystemCallArchitectures=native

# Journal
StandardOutput=journal
StandardError=journal
SyslogIdentifier=$LAYA_SERVICE_NAME

[Install]
WantedBy=multi-user.target
SERVICE

    run sudo install -m 644 "$tmp" "$service_file"
    run rm -f "$tmp"

    # Per-hardware CPU ceiling: the unit above keeps CPUQuota=100% as the
    # conservative fallback; this drop-in overrides it with the value
    # computed for THIS machine (laya_cpu_quota: clamp(nproc/2, 2, 8) ×
    # 100 %, max 800 %). Kept in a separate drop-in — not in the unit
    # body — so the machine-derived value lives in its own file, and
    # removing that file is a safe one-step revert to 100 %.
    local quota_tmp
    quota_tmp="$(mktemp)"
    printf '[Service]\nCPUQuota=%s%%\n' "$cpu_quota" >"$quota_tmp"
    run sudo install -d -m 0755 -o root -g root "$dropin_dir"
    run sudo install -m 0644 "$quota_tmp" "$dropin_file"
    run rm -f "$quota_tmp"
    info "Laya CPU ceiling → $dropin_file (CPUQuota=${cpu_quota}%, from $(nproc 2>/dev/null || echo '?') cores)"

    run sudo systemctl daemon-reload
    run sudo systemctl enable "$LAYA_SERVICE_NAME"
    run sudo systemctl restart "$LAYA_SERVICE_NAME"

    # Activity polling (30 s) — the model is loaded at startup
    for _ in {1..15}; do
        if laya_health_up; then
            break
        fi
        sleep 2
    done
    if ! laya_health_up; then
        error "Laya is not answering after 30 s — check: sudo journalctl -u $LAYA_SERVICE_NAME -n 30"
        return 1
    fi
    info "Laya service is active (http://127.0.0.1:${LAYA_PORT}/health OK)"

    # Deep check (review note M2): /health alone can answer OK while the
    # decision pipeline is broken — the daemon would then skip EVERY
    # proposal (its deep_health gate has no fallback). The installer must
    # not claim « Laya OK » on /health alone: mirror the daemon's check.
    if ! laya_report_deep_check; then
        warn "Install continues — after fixing the model:"
        warn "    sudo systemctl restart ${LAYA_SERVICE_NAME}"
    fi
    return 0
}

# laya_health_up — probe the Laya HTTP endpoint (curl when available,
# /dev/tcp fallback otherwise).
laya_health_up() {
    if command -v curl &>/dev/null; then
        curl -sf -m 2 "http://127.0.0.1:${LAYA_PORT}/health" >/dev/null 2>&1
    else
        (exec 3<>"/dev/tcp/127.0.0.1/${LAYA_PORT}") 2>/dev/null
    fi
}

# laya_deep_health_up — the SAME structural check the daemon's
# LayaClient::deep_health runs before applying any proposal: POST a real
# decision payload to /v1/systemone and require a structured answer
# (choice ∈ {0,1}, confidence ∈ [0,1]). /health alone can answer OK while
# the decision pipeline (model load, response format) is broken — the daemon
# would then skip EVERY proposal (its deep_health gate has no fallback).
# Requires curl (a POST with a body; the /dev/tcp fallback of
# laya_health_up cannot cover it).
# CWE-306 (v0.3.3): when the deployment enforces LAYA_API_KEY the probe
# carries the bearer token, and a 401 (token mismatch) is reported as
# return code 2 — distinct from a broken decision pipeline (return code 1),
# so the user is told to fix the keys instead of the model.
laya_deep_health_up() {
    local -a auth_args=()
    if [[ -n "${LAYA_API_KEY:-}" ]]; then
        auth_args+=(-H "Authorization: Bearer ${LAYA_API_KEY}")
    fi
    local body http_code
    body="$(curl -s -m 60 -X POST "http://127.0.0.1:${LAYA_PORT}/v1/systemone" \
        -H 'Content-Type: application/json' "${auth_args[@]}" \
        -d '{"state":"install-deep-health-check","questions":{"action":{"type":"choice","instructions":"Choose the single best action for this PostgreSQL index situation.","criteria":{"0":"Option A: no action needed","1":"Option B: perform a maintenance action"}}}}' \
        -w $'\n%{http_code}' 2>/dev/null)" \
        || return 1
    http_code="${body##*$'\n'}"
    body="${body%$'\n'*}"
    if [[ "$http_code" == "401" ]]; then
        return 2
    fi
    [[ "$http_code" == "200" ]] || return 1
    grep -qE '"choice"[[:space:]]*:[[:space:]]*"(0|1)"' <<<"$body" || return 1
    # Terminator ([^0-9.]|$) after the value: rejects 12 (read as "1"+"2")
    # and 1.5 (read as "1"+".").
    grep -qE '"confidence"[[:space:]]*:[[:space:]]*(0(\.[0-9]+)?|1(\.0+)?)([^0-9.]|$)' <<<"$body"
}

# laya_report_deep_check — run laya_deep_health_up with user-visible reporting.
# Returns 1 only when the decision pipeline is broken; 0 when OK, or when the
# probe cannot run at all (no curl — the daemon runs its own deep_health on
# the first proposal in that case).
laya_report_deep_check() {
    if ! command -v curl &>/dev/null; then
        warn "curl unavailable — Laya deep check skipped (the daemon runs its own"
        warn "deep_health probe on the first proposal)."
        return 0
    fi
    local rc=0
    laya_deep_health_up || rc=$?
    if [[ "$rc" -eq 0 ]]; then
        info "Laya deep check OK — the decision pipeline answers a real payload (choice + confidence valid)"
        return 0
    fi
    if [[ "$rc" -eq 2 ]]; then
        # CWE-306: the engine answered 401 — a TOKEN mismatch, not a broken
        # model. Pointing at the model here would misdirect the user.
        warn "Laya answered 401 to the deep check — the bearer token does not match."
        warn "Fix: LAYA_API_KEY (Laya service, /etc/laya/laya.env) and the token"
        warn "sent by the probe/daemon must be the same value."
        return 1
    fi
    warn "Laya /health is OK but the DECISION pipeline failed the deep check:"
    warn "a real /v1/systemone payload got no valid answer (choice ∈ {0,1},"
    warn "confidence ∈ [0,1] — the same validation the daemon's deep_health runs)."
    warn "Consequence: the daemon will SKIP every proposal (deep_health gate, no fallback)."
    warn "Fix the model (file, --model flag, variant), then restart the service."
    return 1
}

# ─────────────────────────────────────────────
# Step 4b (cont.): official Laya channel
#   binary — laya.cpp releases (https://github.com/lkarlslund/laya.cpp, MIT)
#   model  — Hugging Face (https://huggingface.co/convaiinnovations/laya-typed-decisions)
# ─────────────────────────────────────────────
# laya_pick_backend — pick the official linux-amd64 binary variant:
#   cuda12 : needs the NVIDIA driver (libcuda.so.1) — ~1.1 GB
#   vulkan : needs libvulkan.so.1 (e.g. 'sudo apt install libvulkan1') — ~78 MB
# Override with LAYA_BACKEND=cuda12|vulkan.
laya_pick_backend() {
    if [[ "${LAYA_BACKEND:-}" == "cuda12" || "${LAYA_BACKEND:-}" == "vulkan" ]]; then
        echo "$LAYA_BACKEND"
        return 0
    fi
    if [[ -n "${LAYA_BACKEND:-}" ]]; then
        # warn() writes to stderr — it cannot pollute the value captured
        # through command substitution by the caller.
        warn "Invalid LAYA_BACKEND='${LAYA_BACKEND}' (expected: cuda12|vulkan) — falling back to auto-detect"
    fi
    if ldconfig -p 2>/dev/null | grep -q 'libcuda\.so\.1'; then
        echo "cuda12"
    else
        echo "vulkan"
    fi
}

# laya_backend_spec — echoes: url <TAB> sha256 <TAB> human_size
laya_backend_spec() {
    local backend
    backend="$(laya_pick_backend)"
    if [[ "$backend" == "cuda12" ]]; then
        printf '%s\t%s\t%s\n' \
            "https://github.com/${LAYA_UPSTREAM}/releases/download/${LAYA_RELEASE}/laya-${LAYA_RELEASE}-linux-amd64-cuda12" \
            "${LAYA_SHA256_CUDA12}" "~1.1 GB"
    else
        printf '%s\t%s\t%s\n' \
            "https://github.com/${LAYA_UPSTREAM}/releases/download/${LAYA_RELEASE}/laya-${LAYA_RELEASE}-linux-amd64-vulkan" \
            "${LAYA_SHA256_VULKAN}" "~78 MB"
    fi
}

# sha256_of FILE — SHA-256 with the first available tool (empty if none)
sha256_of() {
    local f="$1" out=""
    if command -v sha256sum &>/dev/null; then
        out="$(sha256sum "$f" 2>/dev/null | awk '{print $1}')" || out=""
    elif command -v shasum &>/dev/null; then
        out="$(shasum -a 256 "$f" 2>/dev/null | awk '{print $1}')" || out=""
    elif command -v openssl &>/dev/null; then
        out="$(openssl dgst -sha256 -r "$f" 2>/dev/null | awk '{print $1}')" || out=""
    fi
    echo "${out:-}"
}

# laya_print_runbook — self-contained, copy-pasteable procedure to install
# the official Laya (binary + model + sanity check + service re-run).
# Always printed when Laya is missing — even under `curl | bash`.
laya_print_runbook() {
    local url sha size backend
    IFS=$'\t' read -r url sha size <<<"$(laya_backend_spec)"
    backend="$(laya_pick_backend)"

    cat <<EOF
============================================================================
  Laya decision engine — official install procedure (laya.cpp ${LAYA_RELEASE})
============================================================================
  Binary (laya.cpp, MIT) : https://github.com/${LAYA_UPSTREAM}
  Model  (Hugging Face)  : ${LAYA_MODEL_REPO}
  Backend                : ${backend}   (override: LAYA_BACKEND=cuda12|vulkan)
    cuda12 : needs the NVIDIA driver (libcuda.so.1) — ~1.1 GB
    vulkan : needs libvulkan1 (e.g. sudo apt install libvulkan1) — ~78 MB

  # 1. Binary (laya.cpp ${LAYA_RELEASE}, backend: ${backend})
  mkdir -p ~/.local/share/laya
  curl -fSL -o ~/.local/share/laya/laya '${url}'
  echo '${sha}  ~/.local/share/laya/laya' | sha256sum -c -

  # 2. Model (~807 MB)
  #    Option A — HF CLI: pip install -U huggingface_hub
  hf download ${LAYA_MODEL_REPO} --local-dir ~/.local/share/laya/models/typed-decisions/typed-decisions
  #    Option B — direct download (curl only)
  M=~/.local/share/laya/models/typed-decisions/typed-decisions
  for f in ${LAYA_MODEL_FILES[@]}; do
      mkdir -p "\${M}/\$(dirname "\${f}")"   # subdirs: curl cannot write into a missing directory
      curl -fSL -o "\${M}/\${f}" "https://huggingface.co/${LAYA_MODEL_REPO}/resolve/main/\${f}"
  done

  # 3. Sanity check (CPU inference — the model takes ~20 s to load)
  ~/.local/share/laya/laya --model ~/.local/share/laya/models/typed-decisions/typed-decisions --cpu --server --port ${LAYA_PORT} &
  sleep 20 && curl -sf http://127.0.0.1:${LAYA_PORT}/health && echo "  → Laya OK"
  pkill -x laya || true

  # 4. Deploy the hardened 'laya' systemd service (re-run the installer)
  #    - with a local clone of the PGindexAI repo:  sudo ./install.sh (from the repo dir)
  #    - or re-run the 'curl | bash' command that started this install
  #    The PGindexAI daemon auto-detects Laya on its next decision batch
  #    (deep health check) — NO daemon restart required.
============================================================================
EOF
}

# laya_install_official — download the official Laya (binary + model) into
# the canonical layout, verify the checksums, sanity-check the HTTP server.
# Idempotent: existing pieces are kept. DRY_RUN-safe. The systemd service
# itself is NOT deployed here — setup_laya_service adopts the freshly
# installed files (canonical paths) and deploys it in the same run.
laya_install_official() {
    local url sha size backend
    IFS=$'\t' read -r url sha size <<<"$(laya_backend_spec)"
    backend="$(laya_pick_backend)"

    local laya_home="${TARGET_HOME}/.local/share/laya"
    local model_dir="${laya_home}/models/typed-decisions/typed-decisions"

    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} mkdir -p ${model_dir} (incl. encoder/ and tokenizer/ subdirectories)"
        echo -e "${CYAN}[dry-run]${NC} download laya.cpp ${LAYA_RELEASE} '${backend}' binary (${size}) → ${laya_home}/laya  [sha256 ${sha}]"
        echo -e "${CYAN}[dry-run]${NC} download model ${LAYA_MODEL_REPO} (~807 MB) → ${model_dir}"
        echo -e "${CYAN}[dry-run]${NC} sanity check: laya --model <dir> --cpu --server --port ${LAYA_PORT} + GET /health + deep check (POST /v1/systemone)"
        return 0
    fi

    if ! command -v curl &>/dev/null; then
        error "curl is required for the download — follow the manual procedure above"
        return 1
    fi

    # ── Pre-flight TLS probe ───────────────────────────────────────────────
    # A system clock that is BEHIND (restored/reset VM, NTP off) makes every
    # TLS verification fail with "certificate is not yet valid" — the 78 MB
    # download would only reveal it after a partial transfer, and the ~807 MB
    # model download would fail the same way. Probe once, hint precisely.
    local probe_err
    if ! probe_err="$(curl -fsS -o /dev/null --max-time 10 https://github.com/ 2>&1)"; then
        if grep -qi "not yet valid" <<<"$probe_err"; then
            error "The system clock appears to be BEHIND (now: $(date -u '+%Y-%m-%d %H:%M:%S UTC'))."
            error "Enable NTP or set the time, then re-run the installer:"
            error "    sudo timedatectl set-ntp true    # or: sudo timedatectl set-time \"YYYY-MM-DD HH:MM:SS\""
        else
            error "Cannot reach https://github.com/ — check the network connection:"
            error "    ${probe_err}"
        fi
        return 1
    fi

    # Create the model dir AND every subdirectory the files need (encoder/,
    # tokenizer/): curl refuses to write a file whose parent directory does
    # not exist (curl error 23 — "Failure writing output to destination").
    # A plain `mkdir -p "$model_dir"` alone is not enough.
    for f in "${LAYA_MODEL_FILES[@]}"; do
        run mkdir -p "$(dirname "${model_dir}/${f}")"
    done
    if [[ "$(id -u)" -eq 0 ]]; then
        run chown -R "$TARGET_USER" "${TARGET_HOME}/.local/share/laya"
    fi

    # ── 1) Binary (official release — SHA-256 verified) ───────────────
    if [[ -x "${laya_home}/laya" ]]; then
        info "Binary already present — skipping download: ${laya_home}/laya"
    else
        step "Downloading the Laya binary (laya.cpp ${LAYA_RELEASE}, '${backend}', ${size})..."
        local tmp
        # Stage the download inside laya_home (created above) instead of /tmp:
        # /tmp is often a small tmpfs that cannot hold a 1.1 GB cuda12 binary,
        # and a cross-filesystem `mv` would re-copy the whole file. A hidden
        # dotfile in the target dir stays on the same filesystem, so the `mv`
        # below is an atomic rename.
        tmp="$(mktemp "${laya_home}/.laya.XXXXXX")"
        if ! run curl -fSL --retry 3 -o "$tmp" "$url"; then
            rm -f "$tmp"
            error "Binary download failed: $url"
            return 1
        fi
        local got
        got="$(sha256_of "$tmp")"
        if [[ -z "$got" || "$got" != "$sha" ]]; then
            rm -f "$tmp"
            error "SHA-256 MISMATCH — expected ${sha}"
            error "               got      ${got:-unavailable (no sha256 tool?)}"
            error "Refusing to install a binary whose checksum cannot be verified."
            return 1
        fi
        run mv "$tmp" "${laya_home}/laya"
        run chmod 755 "${laya_home}/laya"
        info "Binary installed: ${laya_home}/laya (sha256 verified)"
    fi

    # ── 2) Model (Hugging Face, direct files — no extra tooling) ──────
    # The model is "complete" only if EVERY expected file is present and
    # non-empty AND model.safetensors is at least 100 MB. A partial or
    # truncated download from an earlier failed run must never be accepted
    # on a re-run — the missing pieces are re-fetched below.
    local base="https://huggingface.co/${LAYA_MODEL_REPO}/resolve/main"
    local f p ms
    local model_complete=true
    for f in "${LAYA_MODEL_FILES[@]}"; do
        [[ -s "${model_dir}/${f}" ]] || model_complete=false
    done
    ms="$(stat -c %s "${model_dir}/model.safetensors" 2>/dev/null || echo 0)"
    [[ "$ms" -ge 100000000 ]] || model_complete=false
    if $model_complete; then
        info "Model already present — skipping download: ${model_dir}"
    else
        step "Downloading the Laya model (${LAYA_MODEL_REPO}, ~807 MB)..."
        local dl_ok=true
        for f in "${LAYA_MODEL_FILES[@]}"; do
            p="${model_dir}/${f}"
            if [[ "$f" == "model.safetensors" ]]; then
                ms="$(stat -c %s "$p" 2>/dev/null || echo 0)"
                [[ "$ms" -ge 100000000 ]] && continue   # large file already valid — keep it
            elif [[ -s "$p" ]]; then
                continue   # idempotent: keep valid files, fetch only what is missing
            fi
            if ! run curl -fSL --retry 3 -o "$p" "${base}/${f}"; then
                warn "Model file download failed: ${f}"
                dl_ok=false
            fi
        done
        if [[ "$dl_ok" != "true" ]]; then
            error "Model download incomplete — re-run, or use the HF CLI (Option A above)"
            return 1
        fi
        ms="$(stat -c %s "${model_dir}/model.safetensors" 2>/dev/null || echo 0)"
        if [[ "$ms" -lt 100000000 ]]; then
            error "model.safetensors looks incomplete (${ms} bytes) — re-run the download"
            return 1
        fi
        info "Model installed: ${model_dir}"
    fi

    if [[ "$(id -u)" -eq 0 ]]; then
        run chown -R "$TARGET_USER" "${laya_home}"
    fi

    # ── 3) Sanity check (CPU server + /health + deep decision), then stop it ──
    local sanity_ok=true
    if laya_health_up; then
        info "Laya already answers on http://127.0.0.1:${LAYA_PORT}/health (existing instance kept)"
        # Review note M2: /health OK is not enough — the daemon gates every
        # proposal on a real decision answer (deep_health, no fallback).
        laya_report_deep_check || sanity_ok=false
    else
        step "Sanity check: starting Laya (--cpu --server --port ${LAYA_PORT})..."
        local server_log
        server_log="$(mktemp)"
        if [[ "$(id -u)" -eq 0 ]]; then
            sudo_note "running as root — the sanity-check server runs as '$TARGET_USER' via 'sudo -u $TARGET_USER', its log written with 'sudo tee'"
            # Root branch: redirect through `sudo tee` so the log is written
            # in the target user's context (a bare `>file` after `sudo` would
            # create a root-owned file — SC2024).
            sudo -u "$TARGET_USER" "${laya_home}/laya" --model "$model_dir" --cpu --server --port "$LAYA_PORT" 2>&1 \
                | sudo tee "$server_log" >/dev/null &
        else
            "${laya_home}/laya" --model "$model_dir" --cpu --server --port "$LAYA_PORT" >"$server_log" 2>&1 &
        fi
        local up=false
        for _ in {1..30}; do
            if laya_health_up; then
                up=true
                break
            fi
            sleep 2
        done
        if $up; then
            info "Sanity check OK — Laya answers on http://127.0.0.1:${LAYA_PORT}/health"
            # Review note M2: /health OK is not enough — the daemon gates every
            # proposal on a real decision answer (deep_health, no fallback).
            # Probe it now, while this instance owns the port (it is stopped
            # right below).
            laya_report_deep_check || sanity_ok=false
        else
            sanity_ok=false
            warn "Sanity check FAILED — Laya did not answer within 60 s. Last log lines:"
            tail -n 20 "$server_log" 2>/dev/null | sed 's/^/    /' || true
        fi
        # Stop the probe instance: the systemd service (deployed on the
        # re-run) is the canonical owner of the port.
        if command -v pkill &>/dev/null; then
            run pkill -x "${LAYA_SERVICE_NAME}" || true
            sleep 1
        fi
        rm -f "$server_log"
    fi

    # ── 4) Result ─────────────────────────────────────────────────────
    echo ""
    if ! $sanity_ok; then
        warn "Laya is installed but NOT verified: the sanity check failed (see above)."
        warn "Fix the cause, then re-run:  sudo ./install.sh"
        return 1
    fi
    info "Laya is installed and verified."
    info "Re-run the installer to deploy the hardened 'laya' systemd service:"
    info "    sudo ./install.sh"
    info "The PGindexAI daemon auto-detects Laya on its next decision batch"
    info "(deep health check) — NO daemon restart required."
    return 0
}

# ─────────────────────────────────────────────
# Step 5: Startup
# ─────────────────────────────────────────────
start_daemon() {
    step "Starting the daemon..."
    sudo_note "systemd services are root-owned — the daemon is (re)started and polled with 'sudo systemctl'"
    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} sudo systemctl restart $SERVICE_NAME"
        return
    fi
    sudo systemctl restart "$SERVICE_NAME"

    # Activity polling (30 s)
    for _ in {1..15}; do
        if sudo systemctl is-active --quiet "$SERVICE_NAME"; then
            info "PGindexAI daemon is active"
            return 0
        fi
        sleep 2
    done

    error "The daemon is not active after 30 s — check: sudo journalctl -u $SERVICE_NAME -n 30"
    return 1
}

# ─────────────────────────────────────────────
# Step 6: Demo (schema + workload)
# ─────────────────────────────────────────────
setup_demo() {
    step "Installing the demo (schema + workload)..."
    if [[ -z "$PG_PASSWORD" ]]; then
        sudo_note "the demo SQL is run as 'sudo -u $POSTGRES_USER psql' (peer auth — no password)"
    fi
    local repo_dir
    repo_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

    if ! pg_psql -d "$TARGET_DB" -tAc \
        "SELECT 1 FROM information_schema.tables WHERE table_name = 'customers' LIMIT 1" 2>/dev/null | grep -q 1; then
        # The SQL goes through STDIN, not `psql -f`: the postgres user cannot
        # read files under a private (drwxr-x---) home directory, so `psql -f`
        # fails with "Permission denied" even though the SQL itself is valid.
        # Feeding it on stdin lets OUR shell (which owns the file) do the read.
        if [[ -f "$repo_dir/sql/demo_schema.sql" ]]; then
            if demo_psql "schema" "$repo_dir/sql/demo_schema.sql"; then
                info "Demo schema installed"
            else
                warn "Demo schema installation FAILED — see the psql output above"
            fi
        fi
        if [[ -f "$repo_dir/sql/demo_workload.sql" ]]; then
            if demo_psql "workload" "$repo_dir/sql/demo_workload.sql"; then
                info "Demo workload installed"
            else
                warn "Partial demo workload — the workload SQL failed (see psql output above)"
            fi
        fi
        # Close the log with the run summary (start/finish, per-section
        # durations, overall status) — log-only, like the section trailers.
        _demo_run_summary
        info "Full raw psql output + per-section timing + run summary (more detail than the screen): $DEMO_LOG"
    else
        info "Demo schema already installed"
    fi
}

# ─────────────────────────────────────────────
# --rebuild-demo: reset + rebuild the demo database (short path)
# ─────────────────────────────────────────────
# Runs AFTER a full install: it reuses the install demo code path (demo_psql
# spinner + screen/log split, ensure_target_db) and ends by re-applying the
# daemon's FULL permissions via setup_role (idempotent) — the piece the
# standalone rerun_demo.sh used to miss. A DROP/CREATE destroys the
# per-database GRANTs, so the daemon lost (a) CREATE on SCHEMA public — its
# DDL right, the one PG15 no longer gives to everyone, and (b) table/index
# ownership — leaving it unable to CREATE/DROP/REINDEX (SQLSTATE 42501,
# 'permission denied for schema public').
rebuild_demo() {
    # Hard gate: the daemon role must exist (created by the full install —
    # setup_role). Without it the ownership transfer below has nowhere to
    # point — fail fast with a clear message instead of a half-done reset.
    if [[ -z "$(pg_show "SELECT 1 FROM pg_roles WHERE rolname = 'pgindexai'")" ]]; then
        error "The 'pgindexai' role does not exist — --rebuild-demo expects a previous full install."
        error "Run './install.sh' first, then './install.sh --rebuild-demo'."
        exit 1
    fi
    step "Resetting the demo database '$TARGET_DB'..."
    if [[ -z "$PG_PASSWORD" ]]; then
        sudo_note "dropping the database needs superuser rights — 'sudo -u $POSTGRES_USER psql' (peer auth)"
    fi
    if [[ -n "$(pg_show "SELECT 1 FROM pg_database WHERE datname = '$TARGET_DB'")" ]]; then
        # Terminate the sessions attached to the database (else the DROP is
        # blocked) — the daemon loses its connection here and reconnects on
        # its own once the database is back (it retries every cycle).
        pg_psql -qc "SELECT pg_terminate_backend(pid)
            FROM pg_stat_activity
            WHERE datname = '$TARGET_DB' AND pid <> pg_backend_pid();" \
            >/dev/null 2>&1 || true
        run pg_psql -qc "DROP DATABASE $TARGET_DB"
    else
        info "Database '$TARGET_DB' absent — nothing to drop"
    fi
    ensure_target_db   # demo mode: (re)creates '$TARGET_DB'
    setup_demo         # schema + workload (spinner, screen/log split, digests)
    # Strict gate: a reset that did not load the schema is a broken state —
    # setup_demo only WARNS on failure, so verify the result here. Query
    # '$TARGET_DB' explicitly (pg_show connects to the default database,
    # where 'customers' does not exist) — and keep the SQL LAST: psql's -c
    # takes its next argument as the command, so '-tAc -d DB "SQL"' would
    # feed '-d' to the query engine.
    if [[ -z "$(pg_psql -d "$TARGET_DB" -tA -c "SELECT 1 FROM information_schema.tables WHERE table_name = 'customers'" 2>/dev/null || true)" ]]; then
        error "Demo schema did not load (the 'customers' table is missing) — see $DEMO_LOG"
        exit 1
    fi
    # Re-apply the daemon's FULL permissions to the (re)created database.
    # setup_role is idempotent and covers everything the DROP destroyed —
    # per-database GRANTs do not survive a DROP/CREATE:
    #   - GRANT CREATE ON SCHEMA public  → the daemon's DDL right. This is the
    #     piece a bare ownership transfer MISSES: since PG15, 'public' no
    #     longer grants CREATE to everyone, so even owning every table is not
    #     enough to CREATE/DROP INDEX (→ 'permission denied for schema public',
    #     SQLSTATE 42501) until this grant is re-applied.
    #   - GRANT CONNECT, pg_stat_scan_tables, pg_read_all_stats
    #   - the pgindexai.known_indexes observation table (+ its DML grants)
    #   - table + index ownership transfer (demo mode — INSTALL_DEMO is true)
    setup_role
    echo ""
    echo "============================================"
    echo "  Demo rebuilt: $TARGET_DB (permissions + ownership → pgindexai)"
    echo "============================================"
    echo ""
    info "The daemon can CREATE/DROP/REINDEX again — check: journalctl -u $SERVICE_NAME -n 30"
    echo "  Demo log : $DEMO_LOG"
}

# ─────────────────────────────────────────────
# Final verification
# ─────────────────────────────────────────────
verify() {
    echo ""
    echo "============================================"
    echo "  PGindexAI installation finished"
    echo "============================================"
    echo ""
    local mode="existing database"
    if $INSTALL_DEMO; then
        mode="demo database"
    fi
    local pg_admin
    if [[ -n "$PG_PASSWORD" ]]; then
        pg_admin="password (PGPASSWORD → role '$POSTGRES_USER')"
    else
        pg_admin="sudo -u $POSTGRES_USER (peer)"
    fi
    echo "  Binary     : $BIN_PATH"
    echo "  Target DB  : $TARGET_DB  ($mode)"
    echo "  Config     : $CONFIG_FILE  (0600, password: null)"
    echo "  Auth       : peer — pg_ident map '$PG_IDENT_MAP: $TARGET_USER → pgindexai' (no password)"
    echo "  PG admin   : $pg_admin  (installer admin connection)"
    echo "  Logs       : /var/log/pgindexai/"
    if $INSTALL_DEMO; then
        echo "  Demo log   : $DEMO_LOG  (full raw psql output — strictly more detailed than the screen)"
    fi
    echo "  Service    : systemctl status $SERVICE_NAME"
    echo "  Laya       : systemctl status $LAYA_SERVICE_NAME  (decision engine — prerequisite, up before the DB steps)"
    echo "  TLS proxy  : systemctl status $LAYA_PROXY_SERVICE_NAME  (v0.4.0 — pinned channel :${LAYA_PROXY_PORT} → :${LAYA_PORT})"
    echo "  SPKI pin   : ${LAYA_SPKI_PIN:-<dry-run — computed at a real run>}"
    echo "  Daemon     : journalctl -u $SERVICE_NAME -f"
    echo ""
    echo "  Useful commands:"
    echo "    pgindexai run --dry-run   → single cycle, NO DDL"
    echo "    pgindexai daemon          → continuous mode"
    echo "    journalctl -u $SERVICE_NAME -n 50"
    echo "    tail -f /var/log/pgindexai/index_operations.log"
    echo ""
    if $DRY_RUN; then
        echo "  📋 Dry-run mode — no modification has been applied"
        echo ""
    fi
    echo "  Hardening reminder: remove 'local all all trust' from pg_hba.conf"
    echo "  (if present) so that ONLY the pgindexai role remains accessible locally."
    echo ""
}

# ─────────────────────────────────────────────
# Main
# ─────────────────────────────────────────────
main() {
    # --rebuild-demo: short path AFTER a full install — reset the demo
    # database (drop + rebuild + ownership) and stop. No Laya, no TLS, no
    # systemd, no build: the daemon is already installed and reconnects on
    # its own once the database is back.
    if $REBUILD_DEMO; then
        echo ""
        echo "============================================"
        echo "  PGindexAI demo reset (rebuild)"
        echo "============================================"
        echo ""
        check_sudo
        check_postgres
        echo ""
        rebuild_demo
        echo ""
        return 0
    fi
    echo ""
    echo "============================================"
    echo "  PGindexAI Installer (secure)"
    echo "============================================"
    echo ""
    echo "  Prerequisites: PostgreSQL 16+, cargo (Rust), OpenSSL, sudo — and"
    echo "  Laya, the decision engine: a REQUIRED prerequisite of"
    echo "  PGindexAI (the daemon's index decisions come from Laya)."
    echo "  It is checked BEFORE any database step; if missing, the"
    echo "  installer offers to install it in place."
    echo ""

    check_sudo
    check_postgres
    check_rust
    check_openssl
    echo ""
    resolve_demo_choice
    echo ""
    # Fail-fast: in custom mode the target database must already exist —
    # check it BEFORE the expensive steps (Laya download, compile).
    # ensure_target_db remains the gate at the database step itself.
    check_custom_db_exists
    echo ""
    # Hard prerequisite: Laya must be available BEFORE the target database
    # is created or attached — no database work without the decision
    # engine. A missing or unhealthy Laya aborts the install here (under
    # `set -e`, a non-zero return stops the script before setup_postgresql).
    setup_laya_service
    echo ""
    # Fail-fast: the long, failure-prone compilation runs BEFORE any
    # database work — a cargo/toolchain failure aborts on an unmodified
    # machine (nothing to roll back).
    build_daemon
    echo ""
    setup_postgresql
    echo ""
    install_binaries
    echo ""
    # v0.4.0: the pinned TLS channel must exist BEFORE the config is
    # written (the pin computed here is the one the config will carry).
    setup_tls_proxy
    echo ""
    setup_config
    echo ""
    setup_systemd
    echo ""
    local daemon_ok=true
    start_daemon || daemon_ok=false
    echo ""
    # Demo mode only: load the demo schema + workload, then re-apply the
    # ownership transfer (the schema is created BY postgres — the daemon
    # needs DDL rights on it). Custom mode: nothing to load, and the
    # pre-existing objects are NOT re-attributed (no ownership stealing).
    if $INSTALL_DEMO; then
        setup_demo || true
        transfer_ownership
    fi
    echo ""
    verify
    # If the daemon is not active, the installation cannot declare itself
    # finished (previously: masked failure — the script exited « success »
    # while the service was in a crash loop).
    $daemon_ok
}

main "$@"
