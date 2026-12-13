# 06 — Deployment and operations

## 1. Installation

### Prerequisites

- **PostgreSQL 16+** (ideally with `pg_stat_statements` enabled — without it, the daemon runs in **degraded** mode)
- **Rust toolchain** (to compile from source)
- **OpenSSL** (TLS keypair, SPKI pin and Laya channel key are generated with it — preinstalled on Ubuntu; the installer offers `apt-get install openssl` when missing)
- **Systemd** (for the service)
- **Laya server** (AI engine — required **to apply DDL**; without it the daemon stays in observation mode)

### Option A — Hardened installer (recommended)

```bash
./install.sh                 # or: ./install.sh --dry-run (full simulation)
```

`install.sh` (shellcheck-clean, no `eval`, prompts via `/dev/tty`):
- sets up the **Laya decision engine first (required prerequisite)** — if the
  binary + model are missing it prints the official runbook, offers the
  in-place install (interactive), and **aborts before any database work** if
  Laya is still unavailable or unhealthy; once `/health` answers, it runs the
  same **deep check** as the daemon (a real decision payload to
  `/v1/systemone`, answer validated) and reports loudly if the decision
  pipeline is broken — so a green install never hides a model that would
  cause every proposal to be skipped;
- detects the PostgreSQL cluster via `SHOW config_file/hba_file/ssl`;
- creates the **dedicated non-superuser role `pgindexai`** **without a password**;
- adds a **`pg_ident` map** (`pgindexai_map: <daemon OS user> → pgindexai`) in
  `pg_ident.conf` and **prepends** the targeted line
  `local all pgindexai peer map=pgindexai_map` in `pg_hba.conf`
  (never touches the other lines);
- **merges** `pg_stat_statements` into `shared_preload_libraries` (never
  overrides it) then restarts PostgreSQL if needed; if it cannot be enabled,
  the install continues (the daemon runs in **degraded** mode — REINDEX +
  unused-index analysis only) but prints a loud banner with the exact fix,
  instead of failing silently;
- installs the binary to `/usr/local/bin/pgindexai`;
- **(v0.4.0) Laya TLS proxy**: generates (or **reuses** on re-run, so the
  pin stays valid) a P-256 self-signed keypair under `/etc/laya/tls/`
  (`key.pem` 0640 `root:<user>` — not 0600: the proxy runs as `<user>`,
  `cert.pem` 0644, SAN
  `DNS:localhost, IP:127.0.0.1`, X.509 v3), computes the **SPKI SHA-256
  pin** of the certificate, installs `laya-tls-proxy` to
  `/usr/local/bin/` and deploys + enables `laya-tls-proxy.service`
  (TLS `127.0.0.1:8443` → plaintext `127.0.0.1:8080`, hardened,
  `Restart=on-failure`);
- generates `~/.config/PGindexAI/PGindexAI.yaml` with **0600** permissions and `password: null` (no secret by default) — the `laya` section receives `url: "https://127.0.0.1:8443"` and the computed `tls_pinned_spki_sha256` pin (v0.4.0);
- runs the **end-to-end TLS channel check**: `curl --cacert /etc/laya/tls/cert.pem https://127.0.0.1:8443/health` must return 200 (pinned certificate served + tunnel to Laya working) — the install fails otherwise;
- moves ownership of the demo objects to `pgindexai` (if the database exists);
- deploys the **hardened** systemd unit and enables the service.

### Option B — Manual

```bash
cargo build --release
sudo cp target/release/pgindexai /usr/local/bin/pgindexai

# systemd unit: copy the template `config/pgindexai.service` then replace
# the $USER / $HOME markers with your values (User=, Group=, ExecStart, HOME)
sudo cp config/pgindexai.service /etc/systemd/system/pgindexai.service
sudo systemctl daemon-reload
sudo systemctl enable --now pgindexai

mkdir -p ~/.config/PGindexAI
cp config/PGindexAI.yaml ~/.config/PGindexAI/PGindexAI.yaml
chmod 0600 ~/.config/PGindexAI/PGindexAI.yaml
# Edit ~/.config/PGindexAI/PGindexAI.yaml
```

The deployed unit contains the hardening: `MemoryMax=512M`,
`CPUQuota=100%`, `NoNewPrivileges=true`, `ProtectSystem=strict`,
`PrivateTmp=true`, `Restart=always`.

### Required privileges (least privilege)

The daemon runs as the dedicated role `pgindexai` — **never** as a
superuser. The complete privilege set is minimal, and every privilege has
one explicit purpose:

| Privilege | Purpose | Needed for |
|-----------|---------|------------|
| `LOGIN`, no password (peer + `pg_ident` map) | local connection from the daemon's OS user | everything |
| `CONNECT ON DATABASE pgindexai_demo` | access to the target database | everything |
| `CREATE ON SCHEMA public` | `CREATE/DROP INDEX` (no longer granted by default on PG 15+) | everything |
| ownership of the target tables/indexes | DDL on those objects | everything |
| membership in the predefined role **`pg_stat_scan_tables`** | right to call `pgstatindex()` — since **pgstattuple 1.5** this (full index scan) is restricted to superusers or members of this role | the physical bloat criterion only (`use_index_bloat: true`) |
| membership in the predefined role **`pg_read_all_stats`** | right to READ the query text (and queryid) of statements executed by **another role** — `pg_stat_statements` hides them otherwise (literal `<insufficient privilege>` placeholder; PG16 `pg_stat_statements.c`: `is_allowed_role = has_privs_of_role(userid, ROLE_PG_READ_ALL_STATS)`) | the SARGable detector only — without it, a workload run by any other role is invisible to the daemon → **0 index proposals** |
| `USAGE` on schema `pgindexai` + `SELECT, INSERT, DELETE` on `pgindexai.known_indexes` | the per-index **observation clock** of the unused-index analysis (first/last sight, so a brand-new index is never instantly DROP-eligible — CWE-841) | the unused-index analysis only |

These are **least-privilege** choices: instead of promoting `pgindexai` to
`SUPERUSER`, the daemon is granted the narrowest predefined roles that unlock
each criterion. Without `pg_stat_scan_tables`, the daemon degrades gracefully
— the legacy catalog heuristic still applies, one `WARN` per cycle, no
failure. Without `pg_read_all_stats`, the daemon stays up but **blind to
workloads it does not own** (placeholder rows are filtered as noise) — which
is why the installer grants it.

```sql
-- One-time, as superuser (idempotent). Role membership is cluster-wide;
-- it grants EXECUTE on pgstatindex() in every database where the
-- pgstattuple extension is installed, and read access to the pg_stat_*
-- views (query text of every role) in every database.
sudo -u postgres psql -d pgindexai_demo -c "GRANT pg_stat_scan_tables TO pgindexai;"
sudo -u postgres psql -d pgindexai_demo -c "GRANT pg_read_all_stats TO pgindexai;"

-- Per-database access (NOT cluster-wide — a `DROP DATABASE` destroys them;
-- re-apply afterwards, or just run ./install.sh --rebuild-demo). The
-- schema-CREATE grant is required on PostgreSQL 15+, where the public
-- schema no longer grants CREATE to everyone (without it: `permission
-- denied for schema public`, SQLSTATE 42501 — the daemon cannot DDL).
sudo -u postgres psql -c "GRANT CONNECT ON DATABASE pgindexai_demo TO pgindexai;"
sudo -u postgres psql -d pgindexai_demo -c "GRANT CREATE ON SCHEMA public TO pgindexai;"

-- Verify (expect: t)
psql -U pgindexai -d pgindexai_demo -tAc \
  "SELECT has_function_privilege('pgindexai', 'pgstatindex(regclass)', 'EXECUTE');"

-- Verify the grant (expect: pgindexai listed as member)
psql -U postgres -tAc \
  "SELECT r.rolname FROM pg_auth_members m JOIN pg_roles r ON r.oid = m.roleid
   JOIN pg_roles g ON g.oid = m.member
   WHERE r.rolname IN ('pg_read_all_stats', 'pg_stat_scan_tables')
     AND g.rolname = 'pgindexai';"
```

### Observation table (`pgindexai.known_indexes`) — trust model (CWE-829)

The unused-index analysis keeps its per-index observation clock in
`pgindexai.known_indexes`. The daemon role does **not** hold `CREATE` on
the database (only `CREATE ON SCHEMA public`), so it cannot create the
schema itself. `install.sh` therefore pre-creates both objects as the
superuser and grants DML only (`USAGE` on the schema, `SELECT, INSERT,
DELETE` on the table). At start of each cycle the daemon's
`ensure_observation_table()` (`src/db/queries.rs`) applies a trust check
and acts accordingly:

| Pre-existing state | Daemon behavior |
|--------------------|-----------------|
| schema absent | creates schema + table (requires `CREATE ON DATABASE` — the non-hardened path) |
| schema owned by a non-superuser other role | **fail CLOSED** — no DDL this cycle (a local user may have planted malicious `SECURITY INVOKER` triggers or poisoned clocks) |
| trusted schema (daemon or superuser), table absent | creates the table only |
| trusted schema, table owned by a non-superuser other role | **fail CLOSED** — no DDL this cycle |
| schema **and** table owned by the daemon or a superuser | **no DDL at all** — the hardened path above: DML only |

A "fail CLOSED" cycle means the whole analysis is aborted with an error
that cites CWE-829: the cycle produces **0 proposals** — no Laya call,
no DDL of any kind (the daemon stays up and retries on the next cycle).
To recover:
`DROP SCHEMA pgindexai CASCADE` as superuser, then re-run `install.sh`
(or recreate the objects as the daemon's role). Verified live on
PostgreSQL 16: an attacker-owned schema with a planted `SECURITY INVOKER`
trigger is refused (the trigger never fires), a superuser-owned one is
accepted with zero DDL, and a daemon-owned one is accepted.

## 2. Starting the Laya server

```bash
# manual, CPU (diagnostics / testing)
laya \
  --model ~/.local/share/laya/models/typed-decisions/ \
  --cpu \
  --server \
  --port 8080
```

**Service (installed by `install.sh`)**: the `laya` unit does **not** start
the binary directly. Its `ExecStart` points at
`/usr/local/bin/laya-gpu-fallback` (reference: `config/laya-gpu-fallback.sh`)
— a small supervisor that Laya itself lacks upstream:

- starts the binary with the **GPU backend it links** (CUDA or Vulkan,
  detected via `ldd`, so a `cuda12` asset never attempts Vulkan),
- verifies `/health` reports that GPU backend within 90 s,
- falls back to plain `--cpu` on any failure — Laya has **no automatic
  CPU fallback** ("An unavailable backend produces an error" —
  lkarlslund/laya.cpp `docs/vulkan.md`), the wrapper provides it.

With a CPU-only binary the wrapper is a thin `--cpu` launcher: one unit,
both worlds. Measured on a GV100 (FP32-strict CUDA path): decisions are
**~10–40× faster** than CPU and **bit-identical in confidence** (0.1575 /
0.1517 / 0.1154 / 0.1398, same internal probabilities), so the daemon's
`min_confidence` threshold is unaffected.

The Laya server **must** be active for the daemon to apply decisions:
**"no-fallback"** policy — if `deep_health()` fails (Laya unreachable,
invalid response), **all** proposals of the cycle are skipped. Without Laya,
the daemon stays in **observation mode**: it detects, generates and logs
proposals, but never modifies the database.

**Channel (v0.4.0)**: the daemon talks to Laya **only** through the
`laya-tls-proxy` — TLS on `https://127.0.0.1:8443`, certificate pinned by
SPKI SHA-256 (`laya.tls_pinned_spki_sha256`), bearer token as
defense-in-depth. The plaintext `:8080` port is never used by the daemon.

At startup, a **deep health check** is performed (real test payload
sent to `/v1/systemone`, response validated):

```
INFO  Laya deep health OK at https://127.0.0.1:8443 (choice=0, confidence=0.98)
```
or

```
WARN  Laya deep health FAILED at https://127.0.0.1:8443: Laya not reachable …
WARN  Decisions will be SKIPPED (no fallback) until Laya is available.
```

## 3. Initializing the demo database

```bash
# Schema
psql -U postgres -f sql/demo_schema.sql

# Test workload
sudo -u postgres psql -d pgindexai_demo -f sql/demo_workload.sql
```

## 4. Monitoring

### Service status

```bash
systemctl is-active pgindexai
systemctl is-active laya-tls-proxy      # v0.4.0 — TLS channel in front of Laya
systemctl status pgindexai

# Pinned TLS channel end-to-end (v0.4.0): must answer 200 with the pinned cert
curl -sS --cacert /etc/laya/tls/cert.pem https://127.0.0.1:8443/health
```

### Logs

```bash
# systemd journal
journalctl -u pgindexai -f

# Recent logs
journalctl -u pgindexai --since "1 hour ago"

# Operations log file (if configured)
tail -f /var/log/pgindexai/index_operations.log
```

### PostgreSQL checks

```bash
# pg_stat_statements extension
psql -U postgres -d pgindexai_demo -c "SELECT extname, extversion FROM pg_extension WHERE extname = 'pg_stat_statements';"

# Tables and indexes
psql -U postgres -d pgindexai_demo -c "\dt"
psql -U postgres -d pgindexai_demo -c "\di"

# Index statistics
psql -U postgres -d pgindexai_demo -c "
SELECT schemaname, relname AS table_name, indexrelname AS index_name,
       idx_scan, idx_tup_read, pg_size_pretty(pg_relation_size(indexrelid))
FROM pg_stat_user_indexes
ORDER BY pg_relation_size(indexrelid) DESC;"

# Table statistics
psql -U postgres -d pgindexai_demo -c "
SELECT relname AS table_name, n_live_tup, n_dead_tup, n_mod_since_analyze
FROM pg_stat_user_tables
ORDER BY relname;"
```

## 5. Troubleshooting

### Laya unreachable

```
WARN  Laya deep health FAILED at https://127.0.0.1:8443: Laya not reachable …
WARN  Decisions will be SKIPPED (no fallback) until Laya is available.
WARN  Laya unavailable (…): 5 proposals SKIPPED (no fallback policy).
INFO  Applied: 0 proposal(s), skipped (no-op): 0
```

**Behavior**: the daemon **never** decides on behalf of Laya —
all proposals are generated and logged, but **no DDL
is applied** ("no-fallback" policy). As soon as Laya responds, the
daemon automatically resumes decisions on the next cycle (no
restart required).

**Cause**: The Laya server is not running, the **TLS proxy** is down,
the port is different, the **SPKI pin no longer matches** the served
certificate, or Laya responds with an invalid structure (`choice` not a
string, `confidence` outside `[0, 1]`).

**Solution**:
1. Check that `laya --server --port 8080` **and** `laya-tls-proxy` are
   active (`systemctl is-active laya laya-tls-proxy`)
2. Check the proxy logs for its exit code
   (`sudo journalctl -u laya-tls-proxy -n 30`) — `2` = a fake responder
   answered on `:8080`, `3` = Laya unreachable, `4` = TLS material
3. Check `laya.url` (must be `https://127.0.0.1:8443`) and
   `laya.tls_pinned_spki_sha256` in the config
4. Check the local firewall
5. Test the pinned channel: `curl --cacert /etc/laya/tls/cert.pem https://127.0.0.1:8443/health`

### TLS channel failure (v0.4.0)

```
WARN  Laya deep health FAILED at https://127.0.0.1:8443: Laya not reachable
      at https://127.0.0.1:8443: … pinned-verifier: SPKI SHA-256 of the
      presented certificate does not match `laya.tls_pinned_spki_sha256` —
      a different key is presenting the certificate …
WARN  Decisions will be SKIPPED (no fallback) until Laya is available.
```

**Behavior**: the custom rustls `ServerCertVerifier` accepts **only** the
certificate whose SPKI SHA-256 equals `laya.tls_pinned_spki_sha256`. Any
other certificate (a regenerated keypair, a MITM, a different service) ⇒
handshake failure ⇒ **all** Laya calls fail ⇒ batch skipped (fail-closed).
There is no "accept" mode.

**Typical causes**:
- the keypair under `/etc/laya/tls/` was **regenerated** (e.g. a manual
  `rm` + re-create) but the pin in the config was not updated
- the config was copied from another machine (different pin)
- `laya.url` points at a host/port that serves a different certificate

**Solution**:
```bash
# 1. Recompute the pin of the certificate the proxy actually serves:
sudo openssl x509 -in /etc/laya/tls/cert.pem -noout -pubkey \
  | openssl pkey -pubin -outform der | openssl dgst -sha256
# 2. Set it in ~/.config/PGindexAI/PGindexAI.yaml:
#    laya.tls_pinned_spki_sha256: "<the 64-hex value>"
# 3. Restart the daemon:
sudo systemctl restart pgindexai
```
Or simply re-run `./install.sh` — it reuses the existing keypair,
recomputes the pin and rewrites the config (idempotent).

### pg_stat_statements missing

```
WARN  pg_stat_statements extension not found.
WARN  Daemon running in DEGRADED mode: pg_stat_statements missing.
WARN  Missing-index detection is DISABLED until the extension is installed.
```

**Behavior**: the daemon switches to state **`Degraded`** (see
`03-module-reference.md` § 2) — **missing**-index detection is
disabled (no data source), but the **unused** and **fragmented**
index detectors remain active.

**Cause**: The extension is not installed on the target database.

**Solution**:
```sql
CREATE EXTENSION IF NOT EXISTS pg_stat_statements;
```
then restart the daemon (`systemctl restart pgindexai`) to go back to
`Healthy`.

### Configuration error

```
Config error: Cannot parse config at /path/to/PGindexAI.yaml: ...
```

**Cause**: Invalid YAML (indentation, syntax) or value out of range
(`Config::validate()` rejects dangerous configs) — or unknown keys
(this is **not** blocking: warning, e.g. `config: key 'laya.variant'
unknown (ignored — typo or removed feature?)`).

**Solution**: Validate the YAML with `yamllint` or `python -c "import yaml; yaml.safe_load(open('PGindexAI.yaml'))"`;
remove the unknown keys that were reported.

### TLS failure (PostgreSQL connection)

```
ERROR ssl_mode=verify-full but certificate not verifiable: InvalidCertificate(UnknownIssuer)
```

**Behavior**: the connection is **refused** (rustls always validates the
chain + hostname — there is no "accept-insecure" mode).

**Common causes**:
- Self-signed CA not provided → add `postgresql.ssl_root_cert: /path/ca.pem`
- Certificate CN/SAN ≠ `postgresql.host` (e.g. `host: localhost` but
  certificate issued for `db.internal`) → align the two
- `ssl_mode` ≠ `disable` with a **Unix socket** host (`/var/run/postgresql`)
  → TLS is impossible on a socket: set `ssl_mode: disable` for a local socket

**Verification**: `psql "sslmode=verify-full sslrootcert=/path/ca.pem" -c "SELECT ssl, version FROM pg_stat_ssl WHERE pid = pg_backend_pid();"`

### Indexes not detected

**Cause**: The statistics are not up to date.

**Solution**:
```sql
ANALYZE;
-- or for a specific table
ANALYZE orders;
```

### Service does not start

```bash
# Check the logs
journalctl -u pgindexai -n 50

# Check the config (one full cycle, without applying DDL)
pgindexai --config ~/.config/PGindexAI/PGindexAI.yaml run --dry-run

# Check the permissions (the file must be 0600)
ls -la ~/.config/PGindexAI/PGindexAI.yaml
```

## 6. Maintenance

### Restart

```bash
sudo systemctl restart pgindexai
```

> **After a PostgreSQL restart**: the
> `pg_stat_user_indexes` counters are reset to zero. The daemon **will
> automatically skip** the "unused indexes" analysis as long as the
> server uptime is < `thresholds.unused_minutes` (default 7 days = 10080 min) —
> no intervention needed, which avoids false-positive DROPs.

### Update

```bash
cargo build --release
sudo cp target/release/pgindexai /usr/local/bin/pgindexai
sudo systemctl restart pgindexai
```

### Uninstall

```bash
# Default: service + binary + config + data + logs
# (KEEPS the pgindexai_demo database, the pgindexai role and the pg_hba line)
sudo ./uninstall.sh

# Full simulation (no change)
sudo ./uninstall.sh --dry-run

# Complete removal: + database, role and pg_hba line (irreversible)
sudo ./uninstall.sh --purge

# + leftovers from the old name (laya-sql: binary, config, logs, PG objects)
sudo ./uninstall.sh --clean-legacy
```

`uninstall.sh` (shellcheck-clean, no `eval`, prompts via `/dev/tty`):
- stops and disables the service, removes the unit (and `reset-failed`);
- **(v0.4.0)** stops and disables `laya-tls-proxy` **before** Laya,
  removes its unit, its binary (`/usr/local/bin/laya-tls-proxy`) and the
  TLS material (`/etc/laya/tls/`);
- stops any orphan process (started by hand);
- removes the binary, the config (0600), the data and the logs;
- with `--purge`: `DROP DATABASE pgindexai_demo`, `DROP ROLE pgindexai`,
  removal of the dedicated line from `pg_hba.conf` + PostgreSQL reload;
- **never modifies** `shared_preload_libraries` nor the
  `pg_stat_statements` extension (shared extension — manual removal if truly
  wanted: remove it from `shared_preload_libraries` in `postgresql.conf`,
  then `sudo systemctl restart postgresql`).

## 7. Security

### Action control

Each DDL action type is controlled by a flag in the config:

| Flag | Action | Risk |
|------|--------|--------|
| `create_index: true` | CREATE INDEX (CONCURRENTLY) | Low (extra index, online build) |
| `drop_unused: true` | DROP INDEX | Medium (loss of query capability) |
| `rebuild_fragmented: true` | REINDEX (CONCURRENTLY) | Low (online rebuild, no blocking) |

### Security recommendations

1. **No fallback**: without an active Laya, **no** DDL is applied —
   the config cannot bypass this guarantee (no "heuristic" mode)
2. **Production**: `drop_unused: false` during the burn-in phase (DROPs remain
   subject to Laya's decision even with the flag active)
3. **min_confidence**: the default `0.1` is calibrated on the
   laya-typed-decisions model (measured confidence scale ~0.10-0.38 — it
   never reaches 0.7). Raise it to `~0.2-0.3` in production to apply only
   unambiguous cases
4. **TLS**: for a remote TCP connection, `ssl_mode: verify-full` (or
   `verify-ca`) — rustls **always validates** the chain and the hostname, there
   is no "accept all" mode; add `ssl_root_cert` (PEM)
   if your CA is self-signed. Unix socket ⇒ `ssl_mode: disable`.
5. **Dedicated role**: the daemon connects as `pgindexai` (non-superuser,
   **peer** auth locally via the `pg_ident` map; no password) — do not run it
   as the superuser `postgres`
6. **Config**: file at **0600** (`password: null` by default — a secret only
   exists in remote TCP deployments); unknown
   keys trigger an explicit warning at load time
7. **Logs**: set `index_logging.log_file` for audit (built-in
   rotation, mode 0640, loud failures)
8. **Side-effect-free check**: `pgindexai run --dry-run` analyzes and prints
   proposals without calling Laya or running DDL
9. **Laya**: the deep health check (`deep_health()`) validates the decision
   pipeline before each batch — a "dead" Laya server that still answers
   simple HTTP probes will be detected

### Accepted risks

- **Induced index creation on a protected table** (CWE-441 "confused
  deputy", CodeQL #19 — **risk accepted by the operator on 2026-12-04**):
  a database user who can already query a protected table can induce the
  daemon to `CREATE INDEX` on it. Attack: create a TEMP table with the
  same name and columns, query it until it accumulates
  `pg_stat_statements.calls`, then drop it (or end the session). The
  statistics row outlives the temp table; the unqualified-name resolver
  (`get_missing_sargable_indexes`, `src/db/queries.rs`) then attributes
  the name to the unique remaining table. Impact: bounded disk + I/O
  consumption during the index build, on a table the user can already
  read — no data exposure, no destructive DDL, no privilege gain.
  `pg_stat_statements` retains the query text, not the catalog state of
  each past execution, so no signal can distinguish the two cases. The
  induced index still passes the Laya decision gate
  (`min_confidence`), the per-cycle proposal budget, and the daemon's
  own later unused-index DROP analysis (it is dropped again if it ends
  up unused).

## 8. Deployment architecture

```
┌─────────────────────────────────────────────────────────────────────────┐
│                          PostgreSQL Server                              │
│                                                                         │
│  ┌──────────────┐  ┌──────────────────┐  ┌──────────────────────────┐  │
│  │  pgindexai_demo   │  │  pg_stat_        │  │  information_schema       │  │
│  │  (7 tables)  │→ │  statements      │  │  + pg_stats + pg_am       │  │
│  │  (25 indexes)│  │  (queries)       │  │  (column metadata)        │  │
│  └──────────────┘  └──────────────────┘  └──────────────────────────┘  │
│                                                                         │
│  ┌─────────────────────────────────────────────────────────────────┐   │
│  │  pgindexai daemon (systemd)                                      │   │
│  │  ┌──────────┐  ┌──────────────────────────┐  ┌───────────────┐  │   │
│  │  │ Analyzer │→ │ DDL Engine (online)         │→ │ IndexLogWriter│  │   │
│  │  │ 3 detect.│  │ CONCURRENTLY / DROP tx      │  │ (JSONL)      │  │   │
│  │  │ + state  │  └──────────────────────────┘  └───────────────┘  │   │
│  │  │ (Healthy/│                                                      │   │
│  │  │ Degraded)│                                                      │   │
│  │  └──────────┘                                                      │   │
│  └─────────────────────────────────────────────────────────────────┘   │
│                                                                         │
│  ┌─────────────────────────────────────────────────────────────────┐   │
│  │ laya-tls-proxy (v0.4.0) — TLS 127.0.0.1:8443 → :8080           │   │
│  │ cert /etc/laya/tls/cert.pem (P-256, SAN localhost/127.0.0.1)   │   │
│  │ SPKI SHA-256 pinned (laya.tls_pinned_spki_sha256) · fail-      │   │
│  │ closed · Bearer LAYA_API_KEY (defense-in-depth, v0.3.3)        │   │
│  └─────────────────────────────────────────────────────────────────┘   │
│                                                                         │
│  ┌─────────────────────────────────────────────────────────────────┐   │
│  │  laya --server (required to apply DDL) — plaintext :8080 only  │   │
│  │  /v1/systemone (AI decision) + deep health check per batch      │   │
│  │  Laya unreachable → NO DDL (no fallback)                        │   │
│  └─────────────────────────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────────────────────────┘
```
