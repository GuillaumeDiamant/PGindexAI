#!/usr/bin/env bash
# ============================================================================
# uninstall.sh — Uninstallation of PGindexAI
#
# Usage:
#   sudo ./uninstall.sh [--dry-run] [--purge] [--clean-legacy]
#
# By default: stops and disables the service, removes the systemd unit, the
# binary, the config, the user's data and logs. PRESERVES the
# pgindexai_demo database, the pgindexai role, the pg_hba line and the
# pg_ident map line (reinstallable, data preserved).
#
# Options:
#   --dry-run        full simulation, no modification
#   --purge          ALSO REMOVES the database + the role + the pg_hba line
#                    + the pg_ident map line (irreversible, confirmation requested)
#   --clean-legacy   also removes the remnants of the old name (laya-sql)
#
# Safeguards:
#   - shared_preload_libraries and pg_stat_statements are NEVER modified
#     (shared extension — manual removal if truly desired)
#   - without a controlling terminal, the --purge confirmation falls back to the default (N)
#     : an irreversible operation is NEVER executed without an
#     explicit confirmation
#   - --purge refuses to act if the 'pgindexai' role owns objects in
#     other databases (DROP ROLE would otherwise fail, partially)
#   - before dropping the role, --purge revokes its residual privileges
#     (CONNECT, schema grants, table grants, shared role memberships) in
#     every database, so DROP ROLE cannot fail on those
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

# ─────────────────────────────────────────────
# Global variables
# ─────────────────────────────────────────────
DRY_RUN=false
PURGE=false
CLEAN_LEGACY=false
POSTGRES_USER="${POSTGRES_USER:-postgres}"

# Target user: the one owning the config, the data and the logs.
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
if [[ -z "${TARGET_HOME:-}" ]]; then
    error "Cannot determine the home of '$TARGET_USER'."
    exit 1
fi

BIN_PATH="/usr/local/bin/pgindexai"
SERVICE_NAME="pgindexai"
SERVICE_FILE="/etc/systemd/system/${SERVICE_NAME}.service"
CONFIG_DIR="${TARGET_HOME}/.config/PGindexAI"
PGINDEXAI_DIR="${TARGET_HOME}/.local/share/pgindexai"
LOG_DIR="/var/log/pgindexai"
PG_HBA_DEFAULT="/etc/postgresql/16/main/pg_hba.conf"
PG_IDENT_MAP="pgindexai_map"   # pg_ident.conf map name (created by install.sh)

# ─────────────────────────────────────────────
# Argument parsing
# ─────────────────────────────────────────────
for arg in "$@"; do
    case "$arg" in
        --dry-run) DRY_RUN=true ;;
        --purge) PURGE=true ;;
        --clean-legacy) CLEAN_LEGACY=true ;;
        -h|--help)
            sed -n '2,21p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *) warn "Unknown argument: $arg (ignored)" ;;
    esac
done

# run CMD [ARGS...] — no eval: each argument is passed as-is
run() {
    if $DRY_RUN; then
        echo -e "${CYAN}[dry-run]${NC} $*"
    else
        "$@"
    fi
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

# pg_show "SQL" — query with -tAc as $POSTGRES_USER (empty on failure)
pg_show() {
    sudo -u "$POSTGRES_USER" psql -tAc "$1" 2>/dev/null || true
}

# hba_file — effective path of pg_hba.conf (SHOW hba_file, otherwise default)
hba_file() {
    local hba
    hba="$(pg_show 'SHOW hba_file' | tr -d '[:space:]')"
    printf '%s\n' "${hba:-$PG_HBA_DEFAULT}"
}

# ident_file — effective path of pg_ident.conf (same data directory as pg_hba.conf)
ident_file() {
    printf '%s\n' "$(hba_file | sed -E 's|pg_hba\.conf$|pg_ident.conf|')"
}

# ─────────────────────────────────────────────
# Step 1: systemd service + possible orphan process
# ─────────────────────────────────────────────
stop_service() {
    step "Service systemd..."
    if [[ -f "$SERVICE_FILE" ]]; then
        run sudo systemctl stop "$SERVICE_NAME" || warn "Stop impossible (already inactive?)"
        run sudo systemctl disable "$SERVICE_NAME" 2>/dev/null || true
        run sudo rm -f "$SERVICE_FILE"
        run sudo systemctl daemon-reload
        run sudo systemctl reset-failed "$SERVICE_NAME" 2>/dev/null || true
        info "Service stopped, disabled, unit removed"
    else
        info "No systemd unit found ($SERVICE_FILE)"
    fi

    # Process started manually (outside systemd)?
    if command -v pgrep &>/dev/null && pgrep -x "$SERVICE_NAME" >/dev/null 2>&1; then
        warn "Process $SERVICE_NAME running — stopping..."
        run sudo pkill -x "$SERVICE_NAME" || true
    fi

    # v0.4.0 — Laya TLS proxy: stop it FIRST (it fronts Laya), then remove
    # the unit and its keypair. The proxy binary is removed in remove_binary.
    local proxy_unit="/etc/systemd/system/laya-tls-proxy.service"
    if [[ -f "$proxy_unit" ]]; then
        run sudo systemctl stop laya-tls-proxy 2>/dev/null || true
        run sudo systemctl disable laya-tls-proxy 2>/dev/null || true
        run sudo rm -f "$proxy_unit"
        run sudo systemctl daemon-reload
        run sudo systemctl reset-failed laya-tls-proxy 2>/dev/null || true
        info "laya-tls-proxy service stopped, disabled, unit removed"
    else
        info "No laya-tls-proxy unit found (nothing to remove)"
    fi
    if command -v pgrep &>/dev/null && pgrep -x "laya-tls-proxy" >/dev/null 2>&1; then
        warn "laya-tls-proxy process running — stopping..."
        run sudo pkill -x "laya-tls-proxy" || true
    fi
    # TLS keypair of the proxy (key 0640, cert 0644) — removed with it.
    local laya_tls_dir="/etc/laya/tls"
    if [[ -d "$laya_tls_dir" ]]; then
        run sudo rm -rf "$laya_tls_dir"
        info "TLS material removed ($laya_tls_dir)"
    fi

    # Laya decision engine (served by install.sh as 'laya') — the Laya
    # BINARY AND MODELS are NOT removed: they are external components and
    # may be used by other tools. Only the service is cleaned up.
    local laya_unit="/etc/systemd/system/laya.service"
    if [[ -f "$laya_unit" ]]; then
        run sudo systemctl stop laya 2>/dev/null || true
        run sudo systemctl disable laya 2>/dev/null || true
        run sudo rm -f "$laya_unit"
        run sudo systemctl daemon-reload
        run sudo systemctl reset-failed laya 2>/dev/null || true
        info "Laya service stopped, disabled, unit removed"
    fi
    # CPU ceiling drop-in (v0.4.6): install.sh writes
    # laya.service.d/10-cpuquota.conf to override the unit's CPUQuota=100%.
    # Remove it with the unit — otherwise it is left orphaned (systemd ignores
    # drop-ins of a missing unit, so it is harmless, but it is cruft).
    local laya_dropin_dir="/etc/systemd/system/laya.service.d"
    if [[ -d "$laya_dropin_dir" ]]; then
        run sudo rm -rf "$laya_dropin_dir"
        info "Laya CPU ceiling drop-in removed ($laya_dropin_dir)"
    fi
    # GPU→CPU supervisor wrapper (installed by install.sh, used by the unit)
    local laya_wrapper="/usr/local/bin/laya-gpu-fallback"
    if [[ -f "$laya_wrapper" ]]; then
        run sudo rm -f "$laya_wrapper"
        info "Laya GPU fallback wrapper removed ($laya_wrapper)"
    fi
    if command -v pgrep &>/dev/null && pgrep -x laya >/dev/null 2>&1; then
        warn "Laya process running — stopping..."
        run sudo pkill -x laya || true
    fi

    # Channel key (CWE-306, v0.3.3): the bearer token generated by
    # install.sh — removed with the service it protects (and the
    # now-empty /etc/laya directory, if nothing else lives there).
    local laya_key_file="/etc/laya/laya.env"
    if [[ -f "$laya_key_file" ]]; then
        run sudo rm -f "$laya_key_file"
        run sudo rmdir /etc/laya 2>/dev/null || true
        info "Laya channel key removed ($laya_key_file)"
    fi
}

# ─────────────────────────────────────────────
# Step 2: binary
# ─────────────────────────────────────────────
remove_binary() {
    step "Binary..."
    if [[ -f "$BIN_PATH" ]]; then
        run sudo rm -f "$BIN_PATH"
        info "Binary removed: $BIN_PATH"
    else
        info "No binary found ($BIN_PATH)"
    fi
    # v0.4.0: the TLS proxy in front of Laya (installed alongside the daemon).
    if [[ -f "/usr/local/bin/laya-tls-proxy" ]]; then
        run sudo rm -f "/usr/local/bin/laya-tls-proxy"
        info "TLS proxy removed: /usr/local/bin/laya-tls-proxy"
    else
        info "No laya-tls-proxy binary found (nothing to remove)"
    fi
}

# ─────────────────────────────────────────────
# Step 3: user's config, data, logs
# ─────────────────────────────────────────────
remove_dirs() {
    step "Config, data and logs..."
    run sudo rm -rf "$CONFIG_DIR"
    run sudo rm -rf "$PGINDEXAI_DIR"
    run sudo rm -rf "$LOG_DIR"
    info "Removed: $CONFIG_DIR, $PGINDEXAI_DIR, $LOG_DIR"
}

# ─────────────────────────────────────────────
# Step 4 (option --purge): database, role, pg_hba line
# ─────────────────────────────────────────────
remove_pg_objects() {
    step "PostgreSQL objects (database + role + pg_hba + pg_ident)..."
    # Default confirmation is NO (N): without a tty (curl|bash, cron…) the purge
    # is canceled instead of executing — irreversible operation.
    if ! ask "Permanently REMOVE the 'pgindexai_demo' database (all its data) AND the 'pgindexai' role? (irreversible) [y/N]" N; then
        warn "Removal canceled (no explicit confirmation): database and role preserved."
        return 0
    fi

    # Safeguard: if the role owns objects in OTHER databases, DROP ROLE
    # would fail (and partially on top of that). We refuse BEFORE any removal
    # to keep the operation atomic — we never drop « half-way ».
    local foreign
    foreign="$(
        for db in $(pg_show "SELECT datname FROM pg_database WHERE datallowconn AND datname <> 'pgindexai_demo' ORDER BY 1"); do
            sudo -u "$POSTGRES_USER" psql -d "$db" -tAc "
                SELECT n.nspname || '.' || c.relname
                FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                WHERE c.relowner = (SELECT oid FROM pg_authid WHERE rolname = 'pgindexai')
                  AND n.nspname <> 'information_schema'
                  AND n.nspname !~ '^pg_'
            " 2>/dev/null | sed "s|^|  ${db}: |" || true
        done
    )"
    if [[ -n "$foreign" ]]; then
        error "The 'pgindexai' role owns objects in OTHER databases — purge refused as-is:"
        echo "$foreign" | head -10 >&2
        error "Transfer ownership or remove those objects, then re-run with --purge."
        return 1
    fi

    # Residual privileges: DROP ROLE refuses to run while the role still
    # holds privileges granted to it (CONNECT on a database, USAGE/CREATE
    # on a schema, SELECT/INSERT/... on a table), and the ownership guard
    # above does not catch those. We revoke them all, in every database,
    # BEFORE the drop — each REVOKE is a silent no-op when the privilege
    # is not present, and the whole block is skipped when the role no
    # longer exists (e.g. re-run after a failed purge).
    if [[ -n "$(pg_show "SELECT oid FROM pg_authid WHERE rolname = 'pgindexai'")" ]]; then
        local db
        for db in $(pg_show "SELECT datname FROM pg_database WHERE datallowconn ORDER BY 1"); do
            run sudo -u "$POSTGRES_USER" psql -qc "REVOKE CONNECT ON DATABASE \"${db}\" FROM pgindexai"
            run sudo -u "$POSTGRES_USER" psql -d "$db" -qc "
                DO \$\$
                DECLARE
                    rel record;
                    sch record;
                BEGIN
                    FOR rel IN
                        SELECT n.nspname AS ns, c.relname AS name, c.relkind AS kind
                        FROM pg_class c
                        JOIN pg_namespace n ON n.oid = c.relnamespace
                        WHERE c.relacl IS NOT NULL
                          AND c.relacl::text LIKE '%pgindexai=%'
                          AND c.relkind IN ('r', 'S', 'v', 'm')
                          AND n.nspname !~ '^pg_'
                          AND n.nspname <> 'information_schema'
                    LOOP
                        IF rel.kind = 'S' THEN
                            EXECUTE format('REVOKE ALL ON SEQUENCE %I.%I FROM pgindexai', rel.ns, rel.name);
                        ELSE
                            EXECUTE format('REVOKE ALL ON TABLE %I.%I FROM pgindexai', rel.ns, rel.name);
                        END IF;
                    END LOOP;
                    FOR sch IN
                        SELECT nspname AS ns
                        FROM pg_namespace
                        WHERE nspacl IS NOT NULL
                          AND nspacl::text LIKE '%pgindexai=%'
                          AND nspname !~ '^pg_'
                          AND nspname <> 'information_schema'
                    LOOP
                        EXECUTE format('REVOKE ALL ON SCHEMA %I FROM pgindexai', sch.ns);
                    END LOOP;
                END
                \$\$;"
        done
        # Shared role memberships (pg_read_all_stats / pg_stat_scan_tables):
        # DROP ROLE would clean them up silently, but revoke them explicitly.
        if [[ -n "$(pg_show "SELECT 1 FROM pg_auth_members am JOIN pg_roles r ON r.oid = am.roleid WHERE am.member = (SELECT oid FROM pg_authid WHERE rolname = 'pgindexai') AND r.rolname IN ('pg_read_all_stats', 'pg_stat_scan_tables')")" ]]; then
            run sudo -u "$POSTGRES_USER" psql -qc "REVOKE pg_read_all_stats, pg_stat_scan_tables FROM pgindexai"
            info "Shared role memberships revoked"
        fi
        info "Residual privileges revoked in all databases (if any)"
    fi

    # Order: database first (holds the tables/indexes), then the role.
    # Explicit failure (no silent abort mid-purge: DROP ROLE
    # partially applied would be an inconsistent state).
    if ! run sudo -u "$POSTGRES_USER" psql -qc "DROP DATABASE IF EXISTS pgindexai_demo"; then
        error "DROP DATABASE failed (active connections?) — purge stopped, role preserved."
        return 1
    fi
    if ! run sudo -u "$POSTGRES_USER" psql -qc "DROP ROLE IF EXISTS pgindexai"; then
        error "DROP ROLE failed — see the PostgreSQL error above for the exact objects."
        error "If the role still owns objects: REASSIGN OWNED BY pgindexai TO postgres"
        error "inside the concerned database, then re-run with --purge."
        return 1
    fi
    info "Database and role removed"

    # Dedicated line (corrected form « local all pgindexai » AND
    # defective variant « local pgindexai pgindexai » — DATABASE column).
    local hba
    hba="$(hba_file)"
    if [[ -f "$hba" ]] && sudo grep -Eq "^[[:space:]]*local[[:space:]]+(all|pgindexai_demo|pgindexai)[[:space:]]+pgindexai[[:space:]]+" "$hba"; then
        run sudo sed -i -E "/^[[:space:]]*local[[:space:]]+(all|pgindexai_demo|pgindexai)[[:space:]]+pgindexai[[:space:]]+.*$/d" "$hba"
        run sudo systemctl reload postgresql
        info "pg_hba line removed, PostgreSQL reloaded"
    else
        info "No dedicated pg_hba line found (nothing to remove)"
    fi

    # Peer map line (pg_ident.conf) — only the dedicated map name.
    local ident
    ident="$(ident_file)"
    if [[ -f "$ident" ]] && sudo grep -Eq "^[[:space:]]*${PG_IDENT_MAP}[[:space:]]" "$ident"; then
        run sudo sed -i -E "/^[[:space:]]*${PG_IDENT_MAP}[[:space:]]+.*$/d" "$ident"
        run sudo sed -i -E "/^# Added by pgindexai install.sh \(peer auth\)$/d" "$ident"
        run sudo systemctl reload postgresql
        info "pg_ident map line removed, PostgreSQL reloaded"
    else
        info "No pg_ident map line found (nothing to remove)"
    fi

    warn "pg_stat_statements is PRESERVED (shared extension, shared_preload_libraries)."
    warn "Manual removal (if truly desired): remove 'pg_stat_statements' from"
    warn "shared_preload_libraries in postgresql.conf, then restart PostgreSQL."
}

# ─────────────────────────────────────────────
# Step 5 (option --clean-legacy): remnants of the old name
# ─────────────────────────────────────────────
clean_legacy() {
    step "Remnants of the old name (laya-sql)..."
    local legacy_unit="/etc/systemd/system/laya-sql.service"
    if [[ -f "$legacy_unit" ]]; then
        run sudo systemctl stop laya-sql 2>/dev/null || true
        run sudo systemctl disable laya-sql 2>/dev/null || true
        run sudo rm -f "$legacy_unit"
        run sudo systemctl daemon-reload
        info "laya-sql unit removed"
    fi
    run sudo rm -f /usr/local/bin/laya-sql
    run sudo rm -rf "${TARGET_HOME}/.config/layaSQL"
    run sudo rm -rf /var/log/laya-sql
    # Legacy PG objects (already renamed to pgindexai* during the migration) — no-op if absent
    run sudo -u "$POSTGRES_USER" psql -qc "DROP DATABASE IF EXISTS laya_demo" 2>/dev/null || true
    run sudo -u "$POSTGRES_USER" psql -qc "DROP ROLE IF EXISTS laya_sql" 2>/dev/null || true
    info "Remnants cleaned: binary, config, logs, possible PG objects"
}

# ─────────────────────────────────────────────
# Summary
# ─────────────────────────────────────────────
verify() {
    echo ""
    echo "============================================"
    echo "  PGindexAI uninstallation finished"
    echo "============================================"
    echo ""
    echo "  Service    : $SERVICE_NAME — stopped, unit removed"
    echo "  TLS proxy  : laya-tls-proxy — unit + /etc/laya/tls keypair + binary removed (v0.4.0)"
    echo "  Laya       : unit + CPU ceiling drop-in removed (binary + models PRESERVED — external component)"
    echo "  Binary    : $BIN_PATH — removed"
    echo "  Files   : config, data, logs removed"
    if $PURGE; then
        echo "  PostgreSQL : pgindexai_demo database + pgindexai role + pg_hba line + pg_ident map removed"
    else
        echo "  PostgreSQL : PRESERVED (pgindexai_demo database, pgindexai role, pg_hba line, pg_ident map)"
        echo "               → full removal: sudo ./uninstall.sh --purge"
    fi
    echo "  pg_stat_statements : preserved (shared extension)"
    if $DRY_RUN; then
        echo ""
        echo "  📋 Dry-run mode — no modification has been applied"
    fi
    echo ""
    echo "  Reinstallation: sudo ./install.sh"
    echo ""
}

# ─────────────────────────────────────────────
# Main
# ─────────────────────────────────────────────
main() {
    echo ""
    echo "============================================"
    echo "  PGindexAI — Uninstallation"
    echo "============================================"
    echo ""
    echo "  Target user: $TARGET_USER"
    if $PURGE; then
        warn "--purge mode: the pgindexai_demo database and the pgindexai role will be removed."
    fi
    echo ""
    stop_service
    echo ""
    remove_binary
    echo ""
    remove_dirs
    if $PURGE; then
        echo ""
        remove_pg_objects
    fi
    if $CLEAN_LEGACY; then
        echo ""
        clean_legacy
    fi
    verify
}

main "$@"
