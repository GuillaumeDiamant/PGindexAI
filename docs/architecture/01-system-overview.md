# 01 — System overview

> **New features (architectural rework)**:
> 1. Explicit degraded state when `pg_stat_statements` is absent
> 2. **"No fallback"** policy: Laya unreachable → no DDL applied
> 3. SARGable detection via a **real SQL parser** (sqlparser-rs, AST)
> 4. **Online** DDL execution (`CONCURRENTLY`) + post-DDL validation and
>    cleanup of INVALID indexes
> 5. **Target density per column type** (index size estimation)
> 6. **Explicit naming convention** + length validation (63 bytes)
> 7. **Sized connection pool** (configurable size + timeout)
> 8. Laya **deep health check** (real test payload, validated response)
> 9. **Multi-schema support** (configurable analysis scope)
> 10. **Time threshold** on "unused" indexes (observation window)
>
> **Security hardening (audit)**:
> 11. **Validated TLS** (rustls) on the PostgreSQL connection + **dedicated
>     non-superuser PG role** (`pgindexai`) with **peer** authentication
>     (no password, `pg_ident` map)
> 12. **Hardened** installer (`install.sh`: no `eval`, targeted pg_hba (peer), config
>     0600 with no secret by default, `shared_preload_libraries` merge) + `--dry-run` mode +
>     idempotent `uninstall.sh` (`--purge`, `--clean-legacy`)
> 13. **Proposal cap** per cycle, log rotation, **CI**
>     (fmt / clippy / test / shellcheck), config validation with
>     unknown-key warnings
> 14. **Authenticated decision channel** (CWE-306, v0.3.3) — bearer token
>     (`LAYA_API_KEY`) on every `/v1/systemone` call; `401` **fails closed**
>     (proposal rejected, no DDL)
> 15. **Pinned TLS channel in front of Laya** (CWE-306, v0.4.0) —
>     `laya-tls-proxy` (TLS on `127.0.0.1:8443` → plaintext `:8080`); the
>     daemon accepts **only the SPKI SHA-256** of the proxy certificate
>     (`laya.tls_pinned_spki_sha256`) and fails closed on any other;
>     `https://` + pin are mandatory at config load

## 1. Objective

PGindexAI is a **standalone daemon** that continuously monitors a PostgreSQL database, detects index anomalies (unused, fragmented, missing) and proposes corrective actions validated **exclusively** by the Laya (AI) decision engine — **no decision is made on its behalf** (no heuristic fallback).

## 2. Global architecture

```
┌───────────────────────────────────────────────────────────────────────────┐
│                             pgindexai daemon                              │
│                                                                           │
│  ┌────────────────┐     ┌─────────────────────┐     ┌──────────────────┐ │
│  │    Analyzer    │────▶│     LayaClient      │────▶│   index_log      │ │
│  │                │     │  build_payload()    │     │   Writer         │ │
│  │  3 detectors   │     │  deep_health()      │     │  (JSON file)     │ │
│  │ + DaemonState  │     │  decision()         │     │                  │ │
│  └───────┬────────┘     │  /v1/systemone      │     └──────────────────┘ │
│          │              └──────────┬──────────┘                          │
│          │                         │                                      │
│          │              deep health check before each batch               │
│          │              Laya unreachable → NO DDL (no fallback)           │
│  ┌───────▼─────────────────────────────────────────────────────────────┐ │
│  │   DDL Engine (online: CONCURRENTLY + post-DDL validation)           │ │
│  │   CREATE / DROP / REINDEX ─────────────────────────▶  PostgreSQL    │ │
│  └─────────────────────────────────────────────────────────────────────┘ │
│                                                                           │
│  Cross-cutting: state.rs (Healthy/Degraded) · naming.rs (idx_<t>_<c>,    │
│  63 bytes) · config (multi-schema, pool, densities by type)              │
└───────────────────────────────────────────────────────────────────────────┘
                                  │
                        HTTPS POST ▼
                  ┌───────────────────────────────┐
                  │  laya-tls-proxy (v0.4.0)       │
                  │  TLS 127.0.0.1:8443            │
                  │  SPKI SHA-256 pinned           │
                  │  (fail-closed) + Bearer        │
                  │  (defense-in-depth)            │
                  └───────────────┬───────────────┘
                                  │ plaintext HTTP (localhost)
                  ┌───────────────▼───────────────┐
                  │      Laya Server (AI)          │
                  │    http://127.0.0.1:8080       │
                  │    /v1/systemone               │
                  └───────────────────────────────┘
```

> **Simplified view** (Mermaid, one-glance): the four actors, the protected
> decision channel — numbered edges follow one analysis cycle — and the
> configuration artifacts. Full system-level detail:
> [02 — Diagrams](02-component-diagrams.md).

![Simplified architecture — daemon, TLS proxy, Laya, PostgreSQL](diagrams/architecture-simplified.svg)

## 3. Components

| Component | Module | Role |
|-----------|--------|------|
| **Analyzer** | `src/analyzer.rs` | Central engine — orchestrates the 3 detectors, holds the `DaemonState`, applies the no-fallback policy |
| **DaemonState** | `src/state.rs` | `Healthy` / `Degraded` state (pg_stat_statements) — when degraded, missing-index detection is disabled |
| **Naming** | `src/naming.rs` | `idx_<table>_<col>` convention, identifier validation, 63-byte limit, short hash (FNV-1a base 36) |
| **Detector : Unused Indexes** | `src/db/queries.rs::get_unused_indexes` | Indexes never scanned **since the last restart** (`idx_scan = 0`, `idx_tup_read = 0`) + observation-window gate |
| **Detector : Fragmentation** | `src/db/queries.rs::get_fragmented_indexes` | **B-tree indexes only**; heuristic score (dead 50 %, mod 30 %, unscanned bonus 20 %) |
| **Detector : SARGable** | `src/db/queries.rs::get_missing_sargable_indexes` | Real AST parser (sqlparser) + real types (`format_type`) + `null_frac` (`pg_stats`) + target densities; resolves **B-tree / GIN / GIST** from (operator, type) |
| **LayaClient** | `src/laya/mod.rs` | HTTPS client (reqwest + rustls) — **`deep_health()`** (real test payload, validated response), `decision()`, `build_payload()`; sends `Authorization: Bearer <api_key>` (v0.3.3) |
| **SPKI Pin Verifier** | `src/laya/pin.rs` | rustls `ServerCertVerifier` — accepts **only** the configured SPKI SHA-256 (`laya.tls_pinned_spki_sha256`); any other key ⇒ handshake failure ⇒ fail-closed (v0.4.0) |
| **Laya TLS Proxy** | `src/bin/laya-tls-proxy.rs` | TLS terminator `127.0.0.1:8443` → plaintext `:8080`; serves `/etc/laya/tls/cert.pem` (P-256); **startup**: backend **LISTEN-socket UID check** (`--expected-backend-uid`, mismatch ⇒ exit 5, CWE-287) **then** invalid-bearer probe (2xx ⇒ exit 2 fake responder, 3xx/5xx/unreachable ⇒ exit 3), TLS material ⇒ exit 4; relayed connections capped (`--max-concurrent-relays`, 64) + 15 s handshake timeout (CWE-770) (v0.4.0) |
| **DDL Engine** | `src/ddl.rs` | **Online** execution: `CONCURRENTLY` in auto-commit (CREATE/REINDEX), DROP in BEGIN/COMMIT, post-DDL validation + cleanup of INVALID indexes; emits `USING gin\|gist` when the method is not B-tree |
| **IndexLog Writer** | `src/index_log.rs` | Structured history of operations (JSON, file rotation) |
| **Config** | `src/config.rs` | YAML loading — multi-schema, pool, densities by type, thresholds |
| **db Pool** | `src/db/mod.rs` | deadpool-postgres pool — **configurable max size + wait timeout** + **rustls TLS** (chain + hostname always validated, web PKI roots + optional PEM) |

## 4. Lifecycle

### Startup

```
main()
  ├── parse CLI args (--config)
  ├── load config (YAML)
  ├── init tracing (JSON or plain)
  ├── create PostgreSQL pool (configurable size + timeout)
  ├── check pg_stat_statements  →  DaemonState (Healthy | Degraded)
  │     └── if absent: WARN "DEGRADED mode" (missing-index detection OFF)
  ├── create LayaClient
  ├── deep_health()  (real test payload sent to /v1/systemone)
  │     └── if FAILED: WARN "Decisions will be SKIPPED (no fallback)"
  └── match command:
        ├── daemon → loop { analyze_cycle() → apply_proposals() → sleep(cycle_seconds) }
        └── run   → analyze_cycle() → apply_proposals() → exit
```

### Analysis cycle (iterative in daemon)

```
1. analyze_unused()                     [if actions.drop_unused]
    ├── observation_window_ok()         ← NEW (fix #10)
    │     └── server uptime < unused_minutes → SKIP (the counters are
    │         reset on restart; no false detection)
    ├── get_unused_indexes()  → pg_stat_user_indexes WHERE idx_scan = 0 AND idx_tup_read = 0
    └── for each unused index:
         └── Proposal { action: DropIndex,
                        ddl: "DROP INDEX IF EXISTS schema.idx",
                        reason: "… never scanned since <restart>. Size: N bytes." }

2. analyze_fragmentation()              [if actions.rebuild_fragmented]
    ├── get_fragmented_indexes()  → pg_stat_user_indexes + pg_class + pg_am (btree) + pg_stat_user_tables
    └── for each index (score ≥ fragmentation_pct, default 70%):
         └── Proposal { action: RebuildIndex, ddl: "REINDEX INDEX CONCURRENTLY schema.idx",
                        reason: "fragmentation at X% (threshold: Y%)" }

3. analyze_missing_sargable()           [DISABLED if DaemonState::Degraded]
    ├── get_missing_sargable_indexes(schemas)
    │     ├── pg_stat_statements top 50 (calls > 10, DDL and pg_* excluded)
    │     ├── parse_query_for_sargable()  ← NEW: sqlparser AST (fix #3)
    │     ├── multi-schema scope (fix #9) + exclusion of pg_* tables
    │     ├── filter columns already covered (pg_indexes)
    │     └── fetch_column_metadata(): real type, nullability, null_frac (fix #5)
    └── for each uncovered column (calls ≥ min_sargable_rows):
         ├── naming::generate_index_name()  ← NEW (fix #6)
         ├── density per type bucket → estimated size (fix #5)
         ├── null_frac > 0.10 → "WHERE col IS NOT NULL" (filtered index)
         └── Proposal { action: CreateIndex | CreateFilteredIndex,
                        ddl: "CREATE INDEX CONCURRENTLY IF NOT EXISTS schema.idx ON …",
                        reason: "SARGable query … type: …, density …, est. size …" }

4. apply_proposals()
    ├── deep_health()  ← NEW (fix #8): 1 call per batch
    │     └── FAILED → ALL proposals SKIPPED (fix #2: no fallback)
    ├── for each proposal:
    │   ├── build_payload(reason, criteria)  (criteria depend on the type)
    │   ├── laya.decision(payload) → { choice, confidence }
    │   ├── confidence ≥ min_confidence (0.1)?  else skip
    │   ├── choice applied?  else skip (debug)
    │   ├── action flag enabled (actions.*)?  else skip (warn)
    │   └── match proposal.action:
    │         ├── DropIndex            → ddl::execute_drop_index()
    │         ├── RebuildIndex         → ddl::execute_reindex()
    │         └── CreateIndex*         → ddl::execute_create_index()
    │              (online execution: CONCURRENTLY, fix #4)
    └── return applied proposals
```

## 5. Anomaly detection

### 5.1 Unused indexes

**Source** : `pg_stat_user_indexes` + `pg_index`

**Prerequisite gate (new)**: the server uptime must be ≥ `thresholds.unused_minutes`,
otherwise the analysis is skipped (the `pg_stat_*` counters are reset on restart).

**Criteria**:
- `idx_scan = 0` AND `idx_tup_read = 0` (never scanned **since the last restart**)
- `indisvalid = true` (valid index)
- `indisprimary = false` (not a primary key)
- `indisunique = false` (not a unique index)

**Proposed action**: `DROP INDEX IF EXISTS schema.index`

The context sent to Laya includes the restart date (`installed_at`) and the
minimum observation duration — the decision engine can weight its confidence
on the strength of the evidence.

### 5.2 Fragmented indexes

**Source** : `pg_stat_user_indexes` + `pg_index` + `pg_class` + `pg_am` + `pg_stat_user_tables` (+ optionally `pgstattuple`)

**Scope (new)**: **B-tree indexes only** (`amname = 'btree'`) —
GiST/GIN/SP-GiST/BRIN indexes do not have the same notion of fragmentation.

**Score** = `max(legacy, physical)` — the strongest signal wins:

*Legacy heuristic* (catalog statistics — **reset by VACUUM/ANALYZE**):

| Criterion | Weight |
|---------|-------------|
| `n_dead_tup / (n_live_tup + n_dead_tup)` | 50 % |
| `n_mod_since_analyze / n_live_tup` (capped at 1.0) | 30 % |
| Bonus: large unscanned index (`idx_scan = 0` AND `relpages > 100`) | 20 % |

*Physical bloat* (optional, `pgstattuple`, `use_index_bloat`): measured leaf
fill via `pgstatindex()` (indexes > 100 pages — cost guard), mapped linearly —
healthy ≈ 90 % → 0, worst case ≈ 45 % → 1. **Not reset by VACUUM/ANALYZE** —
the only criterion that sees bloat left by autovacuum.

**Decision threshold**: `fragmentation_pct ≥ thresholds.fragmentation_pct` (default 70 %)

**leaf_density**: measured leaf fill (0..1 fraction), `None` when the probe
is unavailable (no extension / index < 100 pages / probe failure)

**Proposed action**: `REINDEX INDEX CONCURRENTLY schema.index`

### 5.3 SARGable queries without index

**Source** : `pg_stat_statements` + **sqlparser-rs** parser (new) + real types (`format_type` via `pg_attribute`) + `pg_stats` + `pg_class`

**Filters**:
- `calls > 10` (minimum observed)
- `calls ≥ min_sargable_rows` (default 100)
- Exclusion of DDL, system queries, `pg_*` catalogs
- **Multi-schema scope**: non-empty `analysis.schemas` → only these tables

**SARGable detected (AST)** — the operator **and** the column's real type
resolve the index method (`resolve_index_method`):

*B-tree* (scalar equality / range — any scalar type):
- `col = v`, `col > v`, `col < v`, `col >= v`, `col <= v` (value not a column)
- `col IN (v1, …)` (non-negated), `col BETWEEN a AND b` (non-negated)
- `col IS [NOT] NULL`
- `col LIKE 'pref…%'` / `ILIKE` (**prefix** pattern only)
- `AND` / `OR` / nested parentheses (recursive traversal)

*GIN* (containment / key-existence / full-text / overlap):
- `jsonb`: `col @> v`, `col ? v`, `col ?& v`, `col ?| v`, `col @? v`
- `hstore`: `col @> v`, `col ? v`
- array: `col @> v`, `col && v`
- `tsvector`: `col @@ tsquery`

*GIST* (geometry / ranges):
- geometry / geography: `col @@ v` (spatial), `col && v` (bbox)
- range types (`int4range`, `tsrange`, …): `col @> v` (containment)

**Rejected (non-SARGable)**:
- `NOT ( … )`, `IS [NOT] DISTINCT FROM`
- `col NOT IN (…)`, `col NOT BETWEEN …`, `col NOT LIKE …`
- Functions on the column (`LOWER(col)`, `UPPER(col)`, `CAST(col …)`)
- Column-to-column comparison
- `LIKE`/`ILIKE` with a leading wildcard or non-literal pattern
- `col <@ v` (reverse containment) — the indexable side is the RIGHT operand,
  never the left column, so it is intentionally not detected

**Enrichment**: for each candidate column, the daemon loads the **real type**
(`format_type(atttypid, atttypmod)` via `pg_attribute` — `information_schema.data_type`
is too lossy for arrays / user types), the **nullability**, the **NULL fraction**
(`pg_stats.null_frac`), and the table **cardinality** (`pg_class.reltuples`) to
resolve the index method and estimate the size of the future index via the
**target density of the type bucket** (`density_by_type.*`). A GIN/GIST index is
typically larger than a B-tree, so the estimate is multiplied by a configurable
size factor (`density_by_type.gin_size_factor`, `.gist_size_factor`).

**Existing index**: check via `pg_indexes` — columns already covered
(1st position) are filtered.

**Proposed action**:
- Standard: `CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_table_col ON schema.table(col)`
- GIN/GIST: `… ON schema.table USING gin (col)` / `… USING gist (col)` (emitted
  only for GIN/GIST columns — B-tree DDL has no `USING`)
- Filtered (if `null_frac > 0.10`): `… WHERE col IS NOT NULL`
- Index name: `idx_<table>_<col>` validated (≤ 63 bytes, short hash if needed);
  **not** schema-qualified (PostgreSQL forbids it — the index is created in the
  table's schema)
- Toggle: `thresholds.use_gin_gist_detection` (default `true`) — `false`
  restricts detector #3 to B-tree proposals

## 6. Laya decision

Before each batch: **deep health check** (a real test payload sent to
`/v1/systemone`, structurally validated response). If it fails, **all**
proposals in the batch are skipped — the daemon never decides on behalf
of Laya ("no fallback" policy).

For each proposal, the daemon sends a **specialized** payload (the daemon
already knows the action it proposes; Laya arbitrates apply / ignore):

```json
{
  "state": "Index idx_products_stock on public.products never scanned since 2026-10-30T09:32:16Z. Size: 90112 bytes. Observed unused for at least 10080min.",
  "questions": {
    "action": {
      "type": "choice",
      "instructions": "Choose the single best action for this PostgreSQL index situation.",
      "criteria": {
        "0": "Keep: index might be needed later",
        "1": "Drop: index is unused — …"
      }
    }
  }
}
```

| Proposal | `"0"` | `"1"` | `"2"` |
|-------------|-------|-------|-------|
| `DROP INDEX` | Keep (ignored) | **APPLY** | — |
| `REINDEX` | Keep (ignored) | **APPLY** | — |
| `CREATE INDEX` | Ignore | **APPLY** (standard) | **APPLY** (filtered) |

Laya response:

```json
{
  "model": "typed-decisions",
  "answers": {
    "action": {
      "type": "choice",
      "choice": "1",
      "confidence": 0.85,
      "probabilities": { "0": 0.15, "1": 0.85 }
    }
  },
  "usage": { "input_tokens": 256, "output_tokens": 12 }
}
```

**Conditional application**:
- `confidence < min_confidence` (default 0.1, calibrated) → skip (no heuristic)
- `choice` = APPLY for this proposal type → online DDL execution (CONCURRENTLY)
- `choice` = Keep/Ignore → log only
- Unexpected `choice` for this proposal type → `Ignore` (skip, log)

**Security**: each DDL action is coupled to an `actions.*` flag in the
config. Example: `drop_unused: false` blocks any DROP, `create_index: true`
allows CREATEs.

## 7. Logging

### 7.1 Daemon logs (tracing)

JSON format by default, level configurable via `RUST_LOG` or `logging.level`.

### 7.2 Index operation logs (file)

Structured JSONL file, by default at `/var/log/pgindexai/index_operations.log`:

```json
{
  "timestamp": "2026-10-29T15:09:16.830445Z",
  "operation": "CREATE",
  "schema": "public",
  "object": "idx_orders_status",
  "duration_ms": 12.34,
  "status": "success",
  "ddl_statement": "CREATE INDEX CONCURRENTLY IF NOT EXISTS public.idx_orders_status ON public.orders (status)",
  "confidence": 0.85,
  "index_size_bytes": 0,
  "fragmentation_pct": 0.0,
  "reason": "SARGable query on public.orders: status (type: character varying, 5000 calls, 0.1ms avg, null_frac: 0.00). Target density for varchar: 30 tuples/page, estimated index size: 129536 bytes."
}
```

**Verbosity levels**:

| Level | Content |
|--------|---------|
| `minimal` | timestamp, CRUD type, duration, schema, object name |
| `standard` | + DDL of the modified index, confidence, reason |
| `verbose` | + size, fragmentation, technical details |

**Rotation**: 10 MB per file, 5 files max (configurable).

## 8. Dependencies

| Crate | Role | Version |
|-------|------|---------|
| `tokio` | Async runtime | 1.x |
| `tokio-postgres` | PostgreSQL driver | 0.7 |
| `deadpool-postgres` | Connection pool | 0.14 |
| `reqwest` | HTTP client for Laya | 0.12 |
| `serde` / `serde_yaml` | Config serialization | 1.x / 0.9 |
| `serde_json` | Log serialization | 1.x |
| `clap` | CLI parsing | 4.x |
| `tracing` / `tracing-subscriber` | Structured logging | 0.1 / 0.3 |
| `chrono` | Timestamp handling | 0.4 |
| `thiserror` | Error handling | 2.x |
| `dirs` | Default config path | 6.x |
| `tokio-postgres-rustls` | TLS connector for PostgreSQL | 0.14 |
| `rustls` | TLS implementation (ring provider) | 0.23 |
| `tokio-rustls` | TLS server for `laya-tls-proxy` (`default-features=false` — ring only) | 0.26 |
| `ring` | Single crypto provider for the whole graph (pin verifier + proxy) | 0.17 |
| `rustls-pemfile` | Reading the `ssl_root_cert` certificates (PEM) | 2.x |
| `webpki-roots` | Default web PKI roots (Mozilla) | 0.26 |
| `sqlparser` | **Real SQL parser (AST) for SARGable detection** | 0.52 |

## 9. Behavioral guarantees (new)

| Situation | Guaranteed behavior |
|-----------|----------------------|
| `pg_stat_statements` absent | Daemon `DEGRADED`: unused + fragmentation active, missing-index detection **disabled** (no data source) |
| Laya unreachable / invalid response | **No DDL applied** — proposals generated and logged, application deferred to the next cycle (no fallback) |
| PostgreSQL server restarted less than `unused_minutes` ago | "Unused indexes" analysis **skipped** for the cycle (no false detection) |
| Non-B-tree index (GIN/GIST/SP-GiST/BRIN) | **Detector #2 (bloat): B-tree only** — `pgstatindex()` is a B-tree-only function, so physical bloat scoring covers B-tree indexes exclusively (a bloated GIN/GIST index is not flagged for REINDEX there; it can still be dropped by detector #1 when unused). **Detector #3 (SARGable): B-tree + GIN + GIST** — resolves the access method from the (operator, real column type) pair and emits `USING gin` / `USING gist` (toggle `use_gin_gist_detection`). Detection is operator- not function-driven (e.g. PostGIS `ST_DWithin` is not detected — only the `@@`/`&&`/`@>` operators); an unknown column type with a GIN/GIST operator defaults to GIN (best-effort) |
| Laya offline at startup | `deep_health()` FAILED → explicit warning; the daemon continues (observation mode) |
| Index name > 63 bytes | Truncated + short hash suffix (FNV-1a base 36) — identifier always valid |
| `ssl_mode ≠ disable` + unvalidatable certificate (chain or hostname) | **Connection refused** (rustls always validates chain + hostname) — no "accept-insecure" mode |
| Unix socket host (`/…`) + `ssl_mode ≠ disable` | Explicit error at startup (TLS not possible on socket with this driver) |
| Identifiers outside the PG catalog (schema/table/index) | Proposal **rejected** before being sent to Laya (no DDL injection) |
| Certificate on `:8443` not matching the SPKI pin | **TLS handshake failure** (custom `ServerCertVerifier`) — all Laya calls fail, proposals **skipped** (fail-closed, v0.4.0) |
| `laya.url` is `http://`, or `tls_pinned_spki_sha256` missing / not 64-hex | **Config load fails** with an explicit error — no plaintext fallback (v0.4.0) |
| Unknown key in the YAML config | Loading OK + **warning** naming the ignored key |
| Number of proposals > `max_proposals_per_cycle` | Only the first N (detector order) are sent to Laya |
