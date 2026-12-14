# PGindexAI

**Standalone PostgreSQL index management daemon, driven by the Laya AI.**

PGindexAI continuously monitors your PostgreSQL databases, detects unused and fragmented indexes and unindexed SARGable queries — then proposes corrective actions (DROP, CREATE, REINDEX) validated **exclusively** by the Laya decision engine.

## 🆕 New features (architectural rework)

1. **"No fallback" policy** — Laya unreachable or invalid response ⇒ **no DDL applied** (the daemon never decides on behalf of Laya)
2. **Deep health check** of Laya (real test payload sent to `/v1/systemone`, structurally validated response) before each batch
3. **SARGable detection via a real SQL parser** (sqlparser-rs, AST analysis — no more regex false positives)
4. **Online DDL** — `CREATE/REINDEX … CONCURRENTLY` (auto-commit) ; `DROP INDEX` in a transaction; post-DDL validation + cleanup of INVALID indexes
5. **Per-column-type target density** (`density_by_type`) — size estimation for created indexes
6. **Explicit naming convention** (`idx_<table>_<col>`) + length validation (63 bytes, short hash)
7. **Sized connection pool** (`pg_pool`) — configurable max size and wait timeout
8. **Explicit degraded state** — `pg_stat_statements` absent ⇒ missing-index detection disabled, daemon reported `DEGRADED`
9. **Multi-schema support** — configurable analysis scope (`analysis.schemas`)
10. **Observation window** — "unused" indexes are only proposed after sufficient server uptime (counters reset on restart)

**Security hardening (audit)**:

11. **Validated TLS** (rustls) on the PostgreSQL connection — chain + hostname **always** validated, optional `ssl_root_cert` (PEM), dedicated non-superuser role (`pgindexai`) with **peer** authentication (no password), **least-privilege grants** (no `SUPERUSER` — the physical bloat criterion uses the narrow `pg_stat_scan_tables` role and full `pg_stat_statements` query-text visibility the read-only `pg_read_all_stats` role, see 06-deployment)
12. **Hardened installer** `install.sh` (no `eval`, targeted pg_hba (peer), `shared_preload_libraries` merge, 0600 config with no secret by default, hardened systemd unit) + **`--dry-run`** mode + idempotent **`uninstall.sh`** (`--purge`, `--clean-legacy`)
13. **Proposal cap** per cycle (`max_proposals_per_cycle`), audit log rotation (0640, loud failures), config validation with unknown-key warnings, **CI** (fmt / clippy `-D warnings` / test / shellcheck)
14. **Authenticated decision channel** (CWE-306, v0.3.3) — a bearer token (`LAYA_API_KEY`) is sent on every `/v1/systemone` call; a `401` **fails closed** (proposal rejected, no DDL); `api_key: null` = explicit opt-out (unauthenticated channel, loud startup warning). The key is generated once at install (`openssl rand -hex 32`) into `/etc/laya/laya.env` (0640 `root:<user>`)
15. **Pinned TLS channel in front of Laya** (CWE-306, v0.4.0) — `laya-tls-proxy` terminates TLS on `127.0.0.1:8443` (self-signed P-256, keypair under `/etc/laya/tls/`) and tunnels plaintext to `127.0.0.1:8080`; the daemon accepts **only the SPKI SHA-256** of that certificate (`laya.tls_pinned_spki_sha256`) and **fails closed** on any other; `https://` + pin are mandatory at config load (no plaintext fallback); at startup the probe-rejects-an-invalid-bearer check **aborts the proxy (exit 2) if a fake responder occupies the backend port**, and the backend **owner check** (UID of the LISTEN socket, CWE-287) **aborts it (exit 5) if another local user holds the port**; relayed connections are capped (`--max-concurrent-relays`, default 64) and stalled TLS handshakes are dropped (`--handshake-timeout-secs`, default 15 s, CWE-770)

---

## 🎯 Objective

Automate the full PostgreSQL index optimization cycle:

1. **Monitor** performance via `pg_stat_statements` and the system catalogs
2. **Detect** anomalies (unused indexes, fragmentation, missing indexes)
3. **Propose** fixes (DROP INDEX, CREATE INDEX, REINDEX)
4. **Validate** each action via the Laya decision engine (AI)
5. **Execute** the validated DDL with full traceability

## 🏗️ Architecture

```
┌──────────────┐     ┌───────────────┐     ┌───────────────┐
│  PostgreSQL   │────▶│   Analyzer    │────▶│  Laya Server  │
│               │     │               │     │               │
│ pg_stat_      │     │ ┌───────────┐ │     │ typed-        │
│ statements    │     │ │ Unused    │ │     │ decisions     │
│ pg_class      │     │ └───────────┘ │     │ model         │
│ pg_index      │     │ ┌───────────┐ │     │               │
│ pg_stats      │     │ │ Frag-     │ │     │ Decision      │
│ information_  │     │ └───────────┘ │     │ engine        │
│ schema        │     │ ┌───────────┐ │     └───────────────┘
│               │     │ │ SARG-     │ │           │
└──────────────┘     │ │ able (AST)│ │           ▼
                     │ └───────────┘ │     ┌───────────────┐
                     │ DaemonState   │     │ DDL Engine    │
                     │ (Healthy/     │     │ (online:      │
                     │  Degraded)    │     │  CONCURRENTLY│
                     └───────────────┘     │  + DROP tx)   │
                              │            └───────────────┘
                              ▼
                     ┌──────────────────┐
                     │ IndexLog Writer  │
                     │ (JSONL, rotation)│
                     └──────────────────┘
```

### Components

| Module | Role |
|--------|------|
| **Analyzer** (`src/analyzer.rs`) | Central analysis engine — orchestrates the 3 detectors, holds the `DaemonState`, enforces the no-fallback policy |
| **DaemonState** (`src/state.rs`) | `Healthy` / `Degraded` state — degrades missing-index detection if `pg_stat_statements` is absent |
| **Naming** (`src/naming.rs`) | `idx_<table>_<col>` convention, identifier validation, 63-byte limit (short hash) |
| **Detector : Unused Indexes** | Identifies indexes never scanned **since the last restart** + observation-window gate (server uptime) |
| **Detector : Fragmentation** | **B-tree indexes only**; `score = max(legacy catalog statistics, pgstattuple physical leaf fill)` — the physical criterion is the only one that survives VACUUM/ANALYZE |
| **Detector : Missing SARGable** | AST parser (sqlparser) over `pg_stat_statements` + real types (`information_schema`) + `null_frac` (`pg_stats`) + target densities |
| **Laya Client** (`src/laya/`) | HTTP communication with the Laya server (`/v1/systemone`) — `deep_health()` (real test payload), `decision()` |
| **DDL Engine** (`src/ddl.rs`) | **Online** execution: `CONCURRENTLY` in auto-commit (CREATE/REINDEX), DROP in BEGIN/COMMIT, post-DDL validation + cleanup of INVALID indexes |
| **IndexLog Writer** (`src/index_log.rs`) | Structured audit logging of operations (timestamp, type, duration, status, DDL, confidence, size, fragmentation) with file rotation |
| **Config** (`src/config.rs`) | YAML loading — multi-schema, pool, per-type densities, thresholds |
| **db Pool** (`src/db/mod.rs`) | deadpool-postgres pool — configurable max size + wait timeout + **rustls TLS** (chain + hostname always validated, web PKI CA + optional PEM) |

## 📊 Detectors

### 1. Unused indexes

Detects indexes that have never been scanned or read **since the last PostgreSQL restart**:

```sql
-- Prerequisite gate (new): server uptime >= thresholds.unused_minutes
SELECT now() - pg_postmaster_start_time() >= make_interval(mins => 10080);

-- Criteria
idx_scan = 0 AND idx_tup_read = 0
AND indisvalid = true
AND indisprimary = false
AND indisunique = false
```

> **Why the gate?** The `pg_stat_*` counters are reset on
> restart: without this check, a freshly started server
> would produce DROP false positives.

**Proposed action:** `DROP INDEX IF EXISTS schema.index`

### 2. Fragmented indexes

PGindexAI scores **B-tree indexes only** (`pg_am.amname = 'btree'` — GiST/GIN/BRIN indexes do not have the same notion of fragmentation). Two criteria are combined and **the final score is the maximum of the two** (the strongest signal wins; the legacy criterion alone is the fallback):

**Criterion A — catalog statistics** (works with no extra extension):

| Criterion | Weight |
|---------|-------------|
| `n_dead_tup / (n_live_tup + n_dead_tup)` | 50 % |
| `n_mod_since_analyze / n_live_tup` (capped at 1.0) | 30 % |
| Bonus: large unscanned index (`idx_scan = 0` AND `relpages > 100`) | 20 % |

> **Known limitation:** these counters are **reset by VACUUM / ANALYZE** — and
> autovacuum does both in production. A physically bloated index (leaf pages
> half full) scores **0** with this criterion right after autovacuum ran.
> Criterion B exists to close that blind spot.

**Criterion B — physical bloat** (optional, requires the `pgstattuple` extension):

The measured B-tree leaf page fill (`pgstatindex().avg_leaf_density`, one full
index scan — only performed on indexes above **100 pages**, as a cost guard),
mapped to a 0–1 score with empirically calibrated anchors:

- healthy index ≈ **90 %** leaf fill → score ≈ 0
- worst case ≈ **45 %** (50 % of the rows churned, then VACUUM — index ≈ 2× the healthy size) → score = 1
- in between: linear

The free space left by VACUUM stays on the leaf pages until a REINDEX — this
criterion is **not reset by VACUUM/ANALYZE/autovacuum**. When `pgstattuple` is
missing, `use_index_bloat: false`, or the probe fails, the detector degrades
gracefully to criterion A alone (previous behavior; the daemon warns at startup
but does not degrade).

> **Permission (least privilege):** since `pgstattuple` ≥ 1.5, calling
> `pgstatindex()` requires the connection user to be a `SUPERUSER` or a member
> of the predefined role `pg_stat_scan_tables`. The daemon deliberately stays
> non-superuser — the minimal grant is
> `sudo -u postgres psql -d pgindexai_demo -c "GRANT pg_stat_scan_tables TO pgindexai;"`
> (see 06-deployment). Without it, the probe fails per cycle (`WARN` +
> fallback to criterion A) — detection and DDL keep working.
>
> **Permission (workload visibility):** `pg_stat_statements` itself HIDES the
> query text (and queryid) of statements executed by ANOTHER role unless the
> viewer is a superuser or a member of the read-only predefined role
> `pg_read_all_stats` — those rows then show the literal
> `<insufficient privilege>` placeholder. Without that grant, a workload run
> by any other role (e.g. `postgres`) is invisible to the daemon → **0 index
> proposals**. The installer grants it; manually:
> `sudo -u postgres psql -d pgindexai_demo -c "GRANT pg_read_all_stats TO pgindexai;"`

**Trigger threshold:** `score ≥ thresholds.fragmentation_pct` (default 70 %)

**Proposed action:** `REINDEX INDEX CONCURRENTLY schema.index`

### 3. Unindexed SARGable queries

Analyzes `pg_stat_statements` to identify columns usable in an index, using a **real SQL parser** (sqlparser-rs, AST analysis):

```
Filters:
  - calls ≥ thresholds.min_sargable_rows (100)
  - !~ ^(CREATE|ALTER|DROP|DELETE|INSERT|UPDATE|BEGIN|COMMIT|...)
  - !~ ^(SELECT|WITH)[\s\S]*\y(pg_|information_schema\.)
     (PostgreSQL ARE: `\y` is the word boundary, `\b` a literal backspace)
  - query <> '<insufficient privilege>'
     (pg_stat_statements hides the text of another user's statements from
     viewers without pg_read_all_stats — see 06-deployment)
  - multi-schema scope (analysis.schemas, new)

Detected SARGable patterns (AST) — the operator AND the column's real
type resolve the index method (`resolve_index_method`):

  B-tree (scalar equality / range — any scalar type)
    - col = v, col > v, col < v, col >= v, col <= v   (value is not a column)
    - col IN (...) / col BETWEEN a AND b              (non-negated)
    - col IS NULL / col IS NOT NULL                   (selectivity-gated, see below)
    - col LIKE 'pref…%' / ILIKE                      (prefix pattern)
    - AND / OR / nested parentheses (recursive traversal)

  GIN (containment / key-existence / full-text / overlap)
    - jsonb   : col @> v,  col ? v,  col ?& v,  col ?| v,  col @? v
    - hstore  : col @> v,  col ? v
    - array   : col @> v,  col && v
    - tsvector: col @@ tsquery

  GIST (geometry / ranges)
    - geometry / geography : col @@ v  (spatial predicate),  col && v  (bbox)
    - range types (int4range, tsrange, …) : col @> v  (range containment)

Rejected (non-SARGable):
  - NOT (…), IS DISTINCT FROM, col NOT IN/BETWEEN/LIKE
  - Functions on the column (LOWER(col), UPPER(col), CAST(col AS …))
  - Column-to-column comparison
  - LIKE/ILIKE with a leading wildcard ('%…')
  - col <@ v  (reverse containment) — the indexable side is the RIGHT
    operand, never the left column, so it is intentionally not detected
```

**Enrichment**: for each candidate column, the daemon loads the
**real type** (`format_type(atttypid, atttypmod)` via `pg_attribute` —
`information_schema.data_type` is too lossy for arrays / user types), the
**nullability**, the **NULL fraction** (`pg_stats.null_frac`) and the table
**cardinality** (`pg_class.reltuples`) to resolve the index method and
estimate the size of the future index via the **target density of the type**
(`density_by_type.*`). A GIN/GIST index is typically larger than a B-tree, so
the estimate is multiplied by a configurable size factor
(`density_by_type.gin_size_factor`, `.gist_size_factor`).

**Proposed action:** `CREATE INDEX [CONCURRENTLY] idx_table_column ON
table [USING gin|gist] (column)` — `USING gin` / `USING gist` is emitted
only for GIN/GIST columns (B-tree DDL is unchanged: no `USING`).
If `null_frac > 0.10` → filtered index: `WHERE column IS NOT NULL`
(non-NULL predicates only).
Validated index name: ≤ 63 bytes (truncation + short hash if needed).
Toggle: `thresholds.use_gin_gist_detection` (default `true`) — set to `false`
to restrict detector #3 to B-tree proposals (pre-GIN/GIST behavior).
The chosen method is explicit in every CREATE audit/daemon log entry
(`index_method`: `btree` / `gin` / `gist`).

**NULL-predicate selectivity gate:** for `col IS NULL` / `col IS NOT NULL`,
PostgreSQL's planner picks index-scan vs sequential-scan almost purely on
**selectivity** (verified on PG 16: the B-tree is used only while the
predicate selects less than half the table). An index proposed for a NULL
predicate expected to select ≥ 50 % of the table would be created, never
scanned, dropped as unused, and the same query re-proposed — a
"ping-pong". PGindexAI therefore blocks such proposals
(`null_predicate_plan`), and for the rest steers the variant by polarity:
`IS NULL` → standard B-tree (a `WHERE col IS NOT NULL` partial index
structurally cannot serve it); `IS NOT NULL` → filtered
`WHERE col IS NOT NULL` (the ideal partial index).

> **Known limitations (honest):**
>
> - **Detection is operator + type driven, not function driven.** Only the
>   native operators above are recognized. A workload that calls a *function*
>   (e.g. PostGIS `ST_DWithin(geom, …)`, `ST_Contains(…)`) is **not**
>   detected — only the `@@` / `&&` / `@>` operators are. Express the
>   predicate in operator form, or index such columns manually.
> - **Unknown column type + GIN/GIST operator → best-effort GIN.** If the
>   column type cannot be resolved (a domain / composite type) but the
>   operator is a GIN/GIST one, PGindexAI defaults to **GIN**. Review the
>   proposal before applying it.
> - **GIN/GIST bloat is not covered by detector #2.** Detector #2 scores
>   physical bloat with `pgstatindex()`, a **B-tree-only** function, so a
>   bloated GIN/GIST index is not flagged for REINDEX there (it can still be
>   dropped by detector #1 when unused).

## ⚙️ Configuration

File: `~/.config/PGindexAI/PGindexAI.yaml`

```yaml
postgresql:
  host: "/var/run/postgresql"   # Unix socket, or IP (a socket implies ssl_mode: disable)
  port: 5432
  user: "pgindexai"              # Dedicated non-superuser role (see 06)
  database: "pgindexai_demo"
  password: null                # peer auth (local socket) — set a value only for remote TCP with scram-sha-256 / md5
  ssl_mode: "disable"           # disable | require | verify-ca | verify-full
  # ssl_root_cert: ""           # PEM of a self-signed CA (verify-ca / verify-full)

laya:
  url: "https://127.0.0.1:8443"   # v0.4.0: through the pinned TLS proxy — http:// is rejected
  timeout_seconds: 30
  tls_pinned_spki_sha256: "…"     # SPKI SHA-256 (64 hex) of the proxy certificate — the daemon
                                  # rejects any other certificate (fail-closed). install.sh
                                  # computes it from /etc/laya/tls/cert.pem
  api_key: null                   # Bearer token for the decision channel (CWE-306, defense-
                                  # in-depth) — must equal LAYA_API_KEY of the Laya service
                                  # (/etc/laya/laya.env). null = unauthenticated channel
                                  # (the daemon warns at startup)

# DDL action control
actions:
  create_index: true            # Allow CREATE INDEX
  drop_unused: true             # Allow DROP INDEX
  rebuild_fragmented: true      # Allow REINDEX

# Decision thresholds
thresholds:
  cycle_seconds: 60             # Analysis cycle frequency
  unused_minutes: 10080         # Observation window before a DROP proposal (7 days)
  fragmentation_pct: 70         # Fragmentation % that triggers a REBUILD
  use_index_bloat: true         # Physical bloat detection via pgstattuple (leaf fill);
                                # false = legacy catalog-statistics heuristic only
  min_sargable_rows: 100        # Minimum executions (pg_stat_statements.calls)
  min_confidence: 0.1           # Minimum Laya confidence to apply (calibrated: model scale ~0.10-0.38)
  max_proposals_per_cycle: 20   # Proposal budget per cycle

# Analysis scope (new)
analysis:
  schemas: []                   # [] = all non-system schemas

# Connection pool (new)
pg_pool:
  max_size: 16                  # Max pool size
  wait_timeout_ms: 30000        # Wait timeout for a connection

# Target density per column type (new)
density_by_type:
  int4: 200                     # tuples/page (integer, smallint)
  int8: 200                     # bigint
  float8: 150                   # double precision, real, numeric
  varchar: 30                   # character varying
  text: 20
  date: 150
  timestamptz: 150              # timestamp (± time zone)
  uuid: 100
  bool: 300
  default_density: 50           # any other type

# Logging
logging:
  level: "info"
  format: "json"

# Index operation logging
index_logging:
  enabled: true
  verbosity: "minimal"          # minimal | standard | verbose
  log_file: "/var/log/pgindexai/index_operations.log"
  max_file_size_bytes: 10485760 # 10 MB
  max_files: 5
```

> The `analysis`, `pg_pool` and `density_by_type` sections are **optional**
> — robust defaults apply when they are absent.
> See [05-configuration.md](docs/architecture/05-configuration.md) for details.

## 🚀 Installation

### Prerequisites

- **PostgreSQL 16+** (ideally with the `pg_stat_statements` extension enabled — without it, the daemon enters degraded mode: missing-index detection disabled). **Admin connection** for the installer: by default `sudo -u postgres psql` (peer auth, no password); if the `postgres` role has a password, pass `--pg-password PASS` or `PG_PASSWORD` (pg_hba must allow `scram-sha-256`/`md5`; `PGHOST`/`PGPORT` select a TCP endpoint)
- **Laya server** (`laya`) in server mode on a local port — **required**: `install.sh` sets it up **before** creating or attaching the target database and aborts if it is missing or unhealthy; at runtime, without it the daemon stays in observation mode (no database modification). It is the official **laya.cpp** binary ([`lkarlslund/laya.cpp`](https://github.com/lkarlslund/laya.cpp), MIT) running the [`convaiinnovations/laya-typed-decisions`](https://huggingface.co/convaiinnovations/laya-typed-decisions) Hugging Face model — `install.sh` can fetch both for you (SHA-256 verified)
- **Rust toolchain** (to build from source)
- **OpenSSL** (the installer generates the TLS keypair, the SPKI pin and the Laya channel key with it — preinstalled on Ubuntu; when missing, the installer offers `apt-get install openssl`)

### 🔧 Automatic installation script

An `install.sh` script is provided to automate the full installation:

```bash
# Direct execution
curl -fsSL https://raw.githubusercontent.com/GuillaumeDiamant/PGindexAI/main/install.sh | bash

# Or locally (after cloning)
./install.sh

# Simulation mode (no modification)
./install.sh --dry-run

# If the 'postgres' role has a password (instead of the default
# 'sudo -u postgres' peer auth) — prefer the env var (not visible
# in `ps` / shell history):
PG_PASSWORD='…' ./install.sh
# or:  ./install.sh --pg-password '…'

# TCP endpoint instead of the local socket:
PGHOST=127.0.0.1 PGPORT=5432 PG_PASSWORD='…' ./install.sh
```

### ♻️ Uninstallation

```bash
# By default: service + binary + config + data + logs
# (KEEPS the pgindexai_demo database, the pgindexai role and the pg_hba line)
# The Laya 'laya.service' unit AND the channel key (/etc/laya/laya.env) are
# removed — but the Laya binary and models are PRESERVED (external
# component, possibly used by other tools)
sudo ./uninstall.sh

# Full simulation (no modification)
sudo ./uninstall.sh --dry-run

# Full removal: + database, role and pg_hba line (irreversible, confirmation)
sudo ./uninstall.sh --purge

# + cleanup of leftovers from the old name (laya-sql)
sudo ./uninstall.sh --clean-legacy
```

`shared_preload_libraries` and the `pg_stat_statements` extension are **never**
modified (shared extension — remove manually if truly desired).

The script does the following automatically:

| Step | Action |
|-------|--------|
| 1. Prerequisites | Checks PostgreSQL (with a **fail-fast admin-connection probe** — aborts **before any modification** with mode-specific diagnostics: peer `sudo -u postgres` or password `--pg-password`/`PG_PASSWORD`), Rust, sudo access |
| 2. Laya service (**required**) | If the Laya binary + model are found on the machine, deploys the hardened `laya.service` unit — with a **hardware-adapted CPU ceiling**: a drop-in (`laya.service.d/10-cpuquota.conf`) sets `CPUQuota = clamp(nproc/2, 2, 8) × 100 %` (unit fallback: `100 %`) — and verifies `http://127.0.0.1:8080/health`; if missing, prints the **official install runbook** (laya.cpp release + Hugging Face model, SHA-256 verified) and offers to install in place (interactive prompt — a successful in-place install deploys the service in the **same run**); **aborts the install, before any database work, if Laya is still unavailable** |
| 3. PostgreSQL | Detection via `SHOW config_file/hba_file/ssl`; **merges** `pg_stat_statements` into `shared_preload_libraries` (never overwrites); restarts if needed |
| 4. Dedicated role | Creates `pgindexai` (non-superuser, **no password**); **adds** the `pg_ident` map `pgindexai_map: <your user> → pgindexai` and **prepends** the targeted line `local all pgindexai peer map=pgindexai_map` in `pg_hba.conf`; least-privilege grants **plus the observation table** `pgindexai.known_indexes` pre-created by the superuser (DML only for the daemon — CWE-829, see 06-deployment §1) |
| 5. Compilation | `cargo test --all-targets` (only with `--test`) + `cargo build --release` |
| 6. Installation | Binary → `/usr/local/bin/pgindexai` (+ `laya-tls-proxy` → `/usr/local/bin/laya-tls-proxy`, v0.4.0) |
| 7. TLS proxy (v0.4.0) | Generates the P-256 keypair → `/etc/laya/tls/` (key 0640 `root:<user>`), computes the **SPKI SHA-256 pin** of the certificate, deploys the **hardened** `laya-tls-proxy.service` (127.0.0.1:8443 → 127.0.0.1:8080, `Requires=laya.service`, `--expected-backend-uid <laya UID>`) and verifies the TLS channel end-to-end |
| 8. Configuration | Generates `~/.config/PGindexAI/PGindexAI.yaml` as **0600** with `password: null` (no secret), `laya.url: https://127.0.0.1:8443` + the SPKI pin (existing configs are **migrated in place**: url → https, pin + `api_key` inserted) |
| 9. systemd service | Deploys the **hardened** unit (MemoryMax, NoNewPrivileges, …) and enables it |
| 10. Demo | Loads the demo schema and workload, transfers ownership to `pgindexai` |

### 1. PostgreSQL (manual)

```bash
# Add pg_stat_statements to shared_preload_libraries (MERGE — do not
# overwrite libraries already listed, see install.sh)
sudo sed -i "s/^shared_preload_libraries *= *'.*'/shared_preload_libraries = 'pg_stat_statements'/" \
  /etc/postgresql/16/main/postgresql.conf
# (or: shared_preload_libraries = 'other_lib, pg_stat_statements')

# Restart PostgreSQL
sudo systemctl restart postgresql

# Create the extension
sudo -u postgres psql -c "CREATE EXTENSION IF NOT EXISTS pg_stat_statements;"

# Dedicated role (recommended — the daemon should not run as the superuser),
# without a password: peer auth via a pg_ident map
sudo -u postgres psql -c "CREATE ROLE pgindexai LOGIN;"
# Per-database access (issue AFTER the demo database exists — see the
# 🧪 Demo quickstart). Required on PostgreSQL 15+, where the public schema
# no longer grants CREATE to everyone — without it the daemon cannot
# CREATE/DROP INDEX ('permission denied for schema public', SQLSTATE 42501).
sudo -u postgres psql -c "GRANT CONNECT ON DATABASE pgindexai_demo TO pgindexai;"
sudo -u postgres psql -d pgindexai_demo -c "GRANT CREATE ON SCHEMA public TO pgindexai;"
# Least privilege for the physical bloat criterion (pgstattuple >= 1.5):
# pgstatindex() needs the predefined pg_stat_scan_tables role — NOT superuser
sudo -u postgres psql -d pgindexai_demo -c "GRANT pg_stat_scan_tables TO pgindexai;"
# Full visibility of the workload in pg_stat_statements: the extension hides
# the query TEXT of statements executed by another role unless the viewer is
# a superuser or a member of pg_read_all_stats (they show up as the literal
# '<insufficient privilege>' placeholder). Without it, a workload run by
# another role is invisible to the daemon → 0 index proposals. Read-only role.
sudo -u postgres psql -d pgindexai_demo -c "GRANT pg_read_all_stats TO pgindexai;"
# pg_ident.conf — map the daemon OS user to the PG role:
#   pgindexai_map  <your-user>  pgindexai
# pg_hba.conf — TARGETED line (prepend): local  all  pgindexai  peer  map=pgindexai_map
# (Remote TCP instead: CREATE ROLE pgindexai LOGIN PASSWORD '<strong-password>';
#  a scram-sha-256 pg_hba line; and set the password in the config)
```

### 2. Laya server (external component)

Laya is **not** part of PGindexAI: it is the official **laya.cpp** binary
([`lkarlslund/laya.cpp`](https://github.com/lkarlslund/laya.cpp), MIT —
native C++ inference, ggml) running the
[`convaiinnovations/laya-typed-decisions`](https://huggingface.co/convaiinnovations/laya-typed-decisions)
model from Hugging Face.

**Easiest path — let `install.sh` do it:** run `install.sh` while Laya is
missing; it prints a complete, copy-pasteable runbook (official release URL,
SHA-256 checksum, sanity check) and, interactively, offers to download the
binary + model in place. Re-run `./install.sh` afterwards and it deploys the
hardened `laya.service` unit.

**Manual path:**

```bash
# 1. Binary — official laya.cpp release. The cuda12 build needs the NVIDIA
#    driver (libcuda.so.1); the ~78 MB vulkan build needs only libvulkan1.
#    Take the exact URL + SHA-256 from the runbook printed by install.sh.
mkdir -p ~/.local/share/laya
curl -fSL -o ~/.local/share/laya/laya \
  https://github.com/lkarlslund/laya.cpp/releases/download/r0004/laya-r0004-linux-amd64-cuda12

# 2. Model — Hugging Face (canonical nested layout)
hf download convaiinnovations/laya-typed-decisions \
  --local-dir ~/.local/share/laya/models/typed-decisions/typed-decisions

# 3. Start in server mode (CPU inference)
~/.local/share/laya/laya \
  --model ~/.local/share/laya/models/typed-decisions/typed-decisions \
  --cpu --server --port 8080
```

> **Automatic service (recommended)**: `install.sh` detects the Laya binary
> and model (neutral `~/.local/share/laya/` layout first, then the legacy
> `~/.local/share/pgindexai/` and `~/.local/share/laya-sql/` layouts) and
> deploys a hardened `laya.service` unit (see `config/laya.service` for the
> reference template). The service's `ExecStart` points at
> `/usr/local/bin/laya-gpu-fallback` (reference: `config/laya-gpu-fallback.sh`):
> it starts the binary with the GPU backend it links (CUDA or Vulkan) and
> falls back to `--cpu` if the GPU health check fails — Laya has no
> automatic CPU fallback upstream. The CPU ceiling adapts to the hardware: a drop-in
> (`laya.service.d/10-cpuquota.conf`) sets `CPUQuota = clamp(nproc/2, 2, 8)
> × 100 %` (max 800 %, 100 % when `nproc ≤ 2`), overriding the `100 %`
> fallback in the unit — deleting the drop-in reverts it. The neutral `laya/`
> name keeps the component reusable by other tools.
> Laya is a **required** prerequisite: the installer configures it
> **before** creating or attaching the target database and **aborts** if it
> is missing or unhealthy — no database work without the decision engine.
> At runtime the "no fallback" policy still applies: until Laya is active
> and valid, the daemon stays in **observation mode** (proposals only, no
> DDL), so it never decides on its own.

#### Channel security (v0.3.3 bearer token → v0.4.0 TLS + SPKI pinning)

The decision channel (`127.0.0.1:8080`) is a **plaintext HTTP endpoint on
localhost** — laya.cpp has no TLS and no Unix socket, and it is 100 %
external (laya.cpp MIT + Hugging Face model), so the hardening lives on
**our** side of the channel. Two distinct threats were closed in turn:

**v0.3.3 (CWE-306) — the unauthenticated channel.** Any local process
could call the engine. Closed with the **native laya.cpp bearer token**
(`LAYA_API_KEY`, verified by laya.cpp on `/v1/systemone`, `/predict`,
`/v1/models`; `/health` stays open by design):

- **One 256-bit key** (`openssl rand -hex 32`) generated at install,
  stored in `/etc/laya/laya.env` — `0640 root:<service user>` (the
  service user must read it; other local users must not) — and loaded by
  the Laya unit via `EnvironmentFile=-/etc/laya/laya.env`.
- **Same key in the daemon config** (`laya.api_key`); every decision call
  carries `Authorization: Bearer <key>`.
- **401 ⇒ fail-closed**: the proposal is rejected (no DDL) and the daemon
  logs a loud warning — the channel degrades to *observation only*, never
  to "execute anyway".
- **Explicit opt-out**: `api_key: null` (or absent) keeps the
  unauthenticated channel for pre-v0.3.3 deployments — the daemon warns at
  startup. An **empty string** is rejected by config validation.

**v0.4.0 (CWE-306) — the fake responder on port 8080.** The token
authenticated the *channel*, not the *process*: a local user who could
bind 8080 before Laya starts could still run a fake responder that
accepts any token — the daemon could not tell a fake 200 from a real one.
v0.4.0 closes this with a **local TLS terminator + SPKI pinning**:

- **`laya-tls-proxy`** (second binary of the same crate) terminates TLS
  on `127.0.0.1:8443` with a self-signed **P-256** certificate
  (SAN `DNS:localhost, IP:127.0.0.1`; keypair under `/etc/laya/tls/` —
  key `0640 root:<target user>`) and tunnels plaintext to Laya on
  `127.0.0.1:8080`.
- **The daemon pins the SPKI SHA-256** of that certificate
  (`laya.tls_pinned_spki_sha256`, 64 hex chars) via a rustls
  `ServerCertVerifier` — the *key* is the trust anchor (CA/name checks
  are not). Any other certificate ⇒ handshake failure ⇒ fail-closed.
- **Fail-fast configuration**: `laya.url` must be `https://` **and** the
  pin is mandatory — a plaintext fallback is rejected at config load.
- **Fake-responder probe at proxy startup**: the proxy POSTs an *invalid*
  bearer to the backend's `/v1/systemone`. A real Laya rejects it (4xx)
  ⇒ the proxy starts. A responder that *accepts* an invalid token (2xx)
  ⇒ **exit 2** (fake responder detected). Unreachable/3xx/5xx backend ⇒
  **exit 3**. The bearer token stays as defense-in-depth on top of the
  pinned key.
- **Backend owner check (CWE-287)**: before the probe, the proxy
  verifies that the process holding the backend port runs as the expected
  UID (`--expected-backend-uid`, default: the proxy's own UID — Laya and
  the proxy run as the same user; `install.sh` reads it from the `User=`
  of `laya.service`). The socket owner's UID comes from
  `/proc/net/tcp{,6}` (no privilege needed). A different UID ⇒ **exit 5**
  — a local user who captured the port while Laya was stopped would
  otherwise receive the real bearer. `install.sh` also sets
  `Requires=laya.service` on the proxy unit.
- **Resource bounds (CWE-770)**: at most `--max-concurrent-relays`
  (default 64) relayed connections at once (excess is dropped), and a
  TLS handshake stalling beyond `--handshake-timeout-secs` (default 15 s)
  is dropped.
- **`install.sh`** generates the keypair, computes the pin
  (`openssl x509 -noout -pubkey | openssl pkey -pubin -outform der |
  openssl dgst -sha256`), installs `laya-tls-proxy.service`
  (`Requires=laya.service`, `--expected-backend-uid <laya UID>`) and
  writes both the `https://` URL and the pin
  into the daemon config (existing configs are migrated in place).
  `uninstall.sh` removes the unit, the keypair and the binary.

> **Attack model (now addressed).** Any local user can bind 8080 before
> Laya starts. Pinning rejects impersonation of the *channel* (a proxy
> serving any other key fails the daemon's handshake); the startup probe
> detects impersonation of the *backend* (a fake responder that accepts
> the invalid probe token aborts the proxy); the owner check (CWE-287)
> detects a fake responder that *holds the port* across a Laya
> restart — the LISTEN socket is owned by the attacker's UID, not
> Laya's (exit 5). A process that races the
> proxy for 8443 with a *different* key is rejected by the pin by
> construction — the daemon never connects to it.

### 3. PGindexAI

```bash
# From source
git clone https://github.com/GuillaumeDiamant/PGindexAI.git
cd pgindexai
cargo build --release

# Install the binary
sudo cp target/release/pgindexai /usr/local/bin/pgindexai

# Configuration
mkdir -p ~/.config/PGindexAI
cp config/PGindexAI.yaml ~/.config/PGindexAI/PGindexAI.yaml
# Edit ~/.config/PGindexAI/PGindexAI.yaml
```

### 4. systemd service (production)

```bash
# Template: config/pgindexai.service (reference — replace the
# $USER / $HOME markers with your values before copying)
sudo cp config/pgindexai.service /etc/systemd/system/pgindexai.service
sudo systemctl daemon-reload
sudo systemctl enable --now pgindexai
```

The unit includes the following hardening: `MemoryMax=512M`, `CPUQuota=100%`,
`NoNewPrivileges=true`, `ProtectSystem=strict`, `PrivateTmp=true`,
`Restart=always`.

## 💻 Usage

```bash
# Daemon mode (continuous loop)
pgindexai daemon

# Single cycle (one-shot)
pgindexai run

# Custom configuration
pgindexai --config /path/to/PGindexAI.yaml daemon

# Safe: analysis + display of proposals WITHOUT any Laya call or DDL
pgindexai run --dry-run
```

### Subcommands

| Command | Description |
|----------|-------------|
| `daemon` | Continuous analysis loop (default, 60s cycle) |
| `run` | Runs a single cycle and exits |
| `run --dry-run` | Analysis and display **only** (no side effects) |
| `run --profile` | Emits one JSON line per cycle with the per-layer timings, Laya calls and DDLs — aggregated by `sql/bench_profile.sh` |

### Environment variables

| Variable | Role |
|----------|------|
| `RUST_LOG` | Log level (`debug`, `info`, `warn`, `error`) — takes precedence over `logging.level` |


## 📝 Logging

### Daemon logs

By default via `journalctl`:

```bash
journalctl --unit=pgindexai -f
```

JSON format by default, configurable in `logging.format` (`json` or `plain`).

### Index operation history

Structured file, by default at `/var/log/pgindexai/index_operations.log`:

```json
{
  "timestamp": "2026-10-19T12:07:51.229853Z",
  "operation": "DROP INDEX",
  "schema": "public",
  "object": "idx_products_sku",
  "size_bytes": 176160,
  "duration_ms": 12,
  "status": "success",
  "confidence": 0.0006,
  "reason": "Index never scanned"
}
```

Verbosity levels:

| Level | Content |
|--------|---------|
| `minimal` | Operation type, schema, object, duration, status |
| `standard` | + DDL executed |
| `verbose` | + confidence, index size, fragmentation, proposal reason |

## 🧪 Demo

A self-contained demo schema + workload is provided in [`sql/`](sql/README.md) —
**see `sql/README.md` for the full testing guide** (dry-run, real run, DDL
verification, triggering the fragmentation detector, reset, per-cycle
performance bench).

Quick start (analysis only, no DDL):

```bash
# Load the demo schema (creates pgindexai_demo, data, pg_stat_statements)
sudo -u postgres psql -v ON_ERROR_STOP=1 -f sql/demo_schema.sql

# Run the workload (9 phases — a few minutes)
sudo -u postgres psql -d pgindexai_demo -v ON_ERROR_STOP=1 -f sql/demo_workload.sql

# Analyze and PRINT proposals only (no Laya call, no DDL)
pgindexai run --dry-run -c sql/pgindexai.test.yaml
```

The demo creates:
- **7 tables**: `customers` (10k), `products` (5k), `orders` (200k), `order_items` (500k), `users` (2k), `events` (30k), `bookings` (20k)
- **25 indexes** (26 after the workload), some intentionally unused
- **9 phases** of workload, including repeated SARGable patterns and realistic fragmentation

## 🔍 Analysis cycle

Each cycle (default 60s):

```
1. [Unused Indexes]  → server uptime gate (≥ unused_minutes)
                      → pg_stat_user_indexes → indexes never scanned

2. [Fragmentation]   → pg_class + pg_am (btree) → max(legacy stats, pgstattuple leaf fill)

3. [SARGable]        → pg_stat_statements → parse AST (sqlparser)
                      → real types + null_frac + density → missing index
                      (disabled if pg_stat_statements absent: DEGRADED mode)
                          │
                          ▼
4. [Laya Health]     → deep_health(): real test payload to /v1/systemone
                      → FAILED ⇒ ALL proposals SKIPPED (no fallback)
                          │
                          ▼
5. [Laya Decision]   → HTTP POST /v1/systemone (per proposal)
                      → choice applied (per type) + confidence ≥ min_confidence
                          │
                          ▼
6. [DDL Execution]   → ONLINE: CREATE/REINDEX CONCURRENTLY (auto-commit),
                      → DROP INDEX in BEGIN/COMMIT
                      → post-DDL validation (index_valid) + cleanup
                        of INVALID indexes → structured logging
```

> **"No fallback" guarantee**: until Laya is active and valid,
> the daemon stays in *observation* mode — it detects, generates and logs
> proposals but applies **no** DDL at all.

## 📁 Project structure

```
pgindexai/
├── Cargo.toml              # Rust dependencies (sqlparser 0.52, rustls, …)
├── Cargo.lock              # Locked (binary project)
├── install.sh              # Hardened installer (dedicated role, targeted pg_hba,
│                           # 0600 config, systemd unit, --dry-run, official
│                           # Laya runbook + in-place install — required
│                           # prerequisite, set up before the DB steps)
├── uninstall.sh            # Uninstallation (service, binary, config,
│                           # --purge, --clean-legacy, --dry-run)
├── config/
│   ├── PGindexAI.yaml        # Configuration template
│   ├── pgindexai.service    # systemd unit (reference)
│   └── laya.service         # Laya server unit (reference; deployed by install.sh)
├── sql/
│   ├── demo_schema.sql     # Demo schema (7 tables, 25 indexes)
│   ├── demo_workload.sql   # Test workload (9 phases)
│   ├── rerun_demo.sh       # Demo reset + replay (--bench[=N]: then the bench)
│   └── bench_profile.sh    # Per-cycle performance bench (--profile aggregation)
├── .github/
│   └── workflows/
│       └── ci.yml          # CI: fmt, clippy, test, shellcheck
├── docs/
│   └── architecture/       # Technical documentation (7 files)
├── src/
│   ├── main.rs             # Entry point, CLI, daemon loop, --dry-run
│   ├── analyzer.rs         # Analysis engine (3 detectors + Laya + no-fallback)
│   ├── state.rs            # DaemonState (Healthy/Degraded)
│   ├── naming.rs           # Index naming convention (63 bytes)
│   ├── config.rs           # YAML loading + validation + warnings
│   ├── ddl.rs              # Online DDL execution (CONCURRENTLY)
│   ├── index_log.rs        # JSONL audit logging + rotation (0640)
│   ├── db/
│   │   ├── mod.rs          # Connection pool + TLS (rustls)
│   │   └── queries.rs      # DMV queries + AST parser (sqlparser)
│   └── laya/
│       ├── mod.rs          # Laya HTTP client (deep_health + decision)
│       └── types.rs        # Laya protocol types
├── LICENSE                 # MIT license
└── README.md
```

## 🛠️ Dependencies

| Crate | Role |
|-------|------|
| `tokio` | Async runtime |
| `tokio-postgres` | PostgreSQL driver |
| `deadpool-postgres` | Connection pool (sized) |
| `reqwest` | HTTP client for Laya |
| `serde` / `serde_yaml` / `serde_json` | Config + log serialization |
| `clap` | CLI parsing |
| `tracing` / `tracing-subscriber` | Structured logging |
| `chrono` | Timestamp handling |
| `thiserror` | Error handling |
| `dirs` | Default config path |
| `tokio-postgres-rustls` | TLS connector for PostgreSQL |
| `rustls` | TLS implementation (ring provider) — chain + hostname always validated |
| `rustls-pemfile` | Reading the `ssl_root_cert` CA (PEM) |
| `webpki-roots` | Default web PKI roots (Mozilla) |
| `sqlparser` | **Real SQL parser (AST) — SARGable detection** |

## 🔑 Key points

- **No fallback** — the daemon never decides on behalf of Laya: Laya absent ⇒ no DDL
- **Deep health check** of Laya (real test payload, validated response) before each batch
- **Online DDL** (`CONCURRENTLY`) with post-DDL validation + cleanup of INVALID indexes
- **Validated TLS** (rustls) on PostgreSQL — chain + hostname always validated, optional `ssl_root_cert` CA, dedicated non-superuser role
- **Hardened installer** (`install.sh`: no `eval`, targeted pg_hba (peer), 0600 config with no secret) + side-effect-free **`--dry-run`** + idempotent **`uninstall.sh`** (`--purge` for database/role/pg_hba/pg_ident, `--clean-legacy`)
- **SARGable detection via a real SQL parser** (AST, sqlparser-rs) — no more regex false positives
- **Per-column-type target density** — size estimation for created indexes
- **Naming convention** `idx_<table>_<col>` validated (63 bytes, short hash)
- **Multi-schema** — configurable analysis scope
- **Explicit degraded mode** when `pg_stat_statements` is absent
- **Zero external dependencies** other than PostgreSQL and the Laya server (Laya = official laya.cpp binary + Hugging Face model, installable by `install.sh`)
- **YAML configuration** with robust defaults
- **Structured logging** (JSON or text) with file rotation
- **Complete audit trail** of all index operations
- **Production-ready systemd service**
- **MIT License**

## 📄 License

MIT — See the [LICENSE](LICENSE) file
