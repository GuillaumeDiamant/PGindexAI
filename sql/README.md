# Testing PGindexAI with the demo schema & workload

This directory contains a **self-contained demo** to exercise all three
detectors of PGindexAI against a realistic dataset — no production database
required. Everything here is safe to run repeatedly: it creates its own
`pgindexai_demo` database and never touches other data.

## Files in this directory

| File               | What it does |
|--------------------|--------------|
| `demo_schema.sql`  | Creates the `pgindexai_demo` database, **7 tables** (≈ 782k rows — including the GIN/GIST candidates `events` and `bookings`) and **25 indexes** (26 after the workload adds one), and enables `pg_stat_statements` + `pgstattuple`. |
| `demo_workload.sql`| **9 phases** of realistic queries + heavy DML that put the 3 detectors in a position to find something, including a **GIN/GIST workload** (jsonb containment, array overlap, range containment). |
| `rerun_demo.sh`    | **Reset + replay** after a previous install: drops `pgindexai_demo`, rebuilds it and replays the workload in one command — a thin wrapper for `install.sh --rebuild-demo`; `--bench[=N]` also runs the performance bench right after the reset (see [Resetting the demo](#resetting-the-demo-start-over), [Benching a cycle](#benching-a-cycle-performance-breakdown)). |
| `bench_profile.sh` | **Performance bench**: runs N `pgindexai run --profile` cycles (default 7) and prints a **per-step breakdown of a cycle** — the 3 detectors, the Laya liveness check, the Laya decisions and the DDLs, each as a per-cycle average with a proportional bar (see [Benching a cycle](#benching-a-cycle-performance-breakdown)). |
| `pgindexai.test.yaml` | Ready-to-use test config (peer-auth `postgres` user, lowered thresholds, no log file). |

## What the demo lets you verify

| # | Detector | What the demo makes it find | Action the daemon proposes |
|---|----------|------------------------------|----------------------------|
| 1 | **Unused indexes** | Indexes never scanned since the counters' reset (`idx_scan = 0`), e.g. `idx_products_stock`, `idx_customers_city` | `DROP INDEX IF EXISTS …` |
| 2 | **Fragmented indexes** | Physically bloated B-trees on `order_items` after churn — leaf fill measured via `pgstattuple`, so it fires **even after VACUUM/ANALYZE** | `REINDEX INDEX CONCURRENTLY …` |
| 3 | **Unindexed SARGable queries** | High-frequency filterable columns with no covering index: B-tree scalar columns (`orders.shipping_method`, `users.is_active`) **and GIN/GIST columns** (`events.payload` jsonb, `events.tags` text[], `bookings.period` int4range) | `CREATE INDEX … [USING gin\|gist] …` |

> **No-fallback guarantee:** the daemon *detects, generates and logs* proposals
> even with no Laya server available — but it only **applies** DDL when Laya is
> reachable and returns a valid decision. Without Laya you are in **observation
> mode** (nothing is modified). That makes the whole flow safe to run anywhere.

---

## Prerequisites

- **PostgreSQL 16+** running and reachable.
- **`pg_stat_statements` enabled**: `shared_preload_libraries` must include it and
  PostgreSQL must have been restarted since. `install.sh` does this
  automatically; otherwise do it manually (see
  [Manual setup: pg_stat_statements](#pg_stat_statements) at the end of this
  file).
  - Required for detector **#3**. Without it the daemon runs in **degraded**
    mode (detectors #1 and #2 still work).
- **`pgstattuple`** (optional, recommended): powers the **physical bloat
  criterion** of detector **#2** (measured B-tree leaf fill — the only
  criterion that survives VACUUM/ANALYZE/autovacuum).
  - `demo_schema.sql` creates it in the demo database automatically (no-op if
    already present). No `shared_preload_libraries` entry needed — it is a
    regular contrib extension.
  - Since pgstattuple 1.5, the calling role must be a **superuser** or a
    member of **`pg_stat_scan_tables`** (the test config connects as
    `postgres`, so it works out of the box).
  - Without it, detector #2 degrades gracefully to the legacy heuristic alone
    — see [Triggering the fragmentation detector](#triggering-the-fragmentation-detector).
- **The binary**: build it (`cargo build --release`) or use the installed
  `pgindexai` (`install.sh` places it at `/usr/local/bin/pgindexai`).
- **(Optional) Laya server** on a local port — **required only to apply DDL**.
  Without it the daemon stays in observation mode (proposals are still printed).

---

## Quick start (safe: analysis only, no Laya, no DDL)

```bash
# 1. Load the demo schema (creates pgindexai_demo + data + pg_stat_statements)
psql -U postgres -v ON_ERROR_STOP=1 -f sql/demo_schema.sql

# 2. Run the workload (9 phases — a few minutes)
psql -U postgres -d pgindexai_demo -v ON_ERROR_STOP=1 -f sql/demo_workload.sql

# 3. Analyze and PRINT proposals only (no side effects)
pgindexai run --dry-run -c sql/pgindexai.test.yaml
```

If step 3 prints `DROP INDEX` and `CREATE INDEX` proposals, detectors **#1 and #3
are working** — the test is a success. (Detector #2, fragmentation, is
timing-dependent and may legitimately not fire right after a fresh load — see
[Triggering the fragmentation detector](#triggering-the-fragmentation-detector).)
In all cases you have **not** modified the database.

> Already installed? `./install.sh --rebuild-demo` (or its wrapper
> `sql/rerun_demo.sh`) drops the demo database, rebuilds it and replays the
> workload in one go —
> [Resetting the demo](#resetting-the-demo-start-over).

---

## Step 1 — Load the demo schema

```bash
psql -U postgres -v ON_ERROR_STOP=1 -f sql/demo_schema.sql
```

This:
- creates the `pgindexai_demo` database (skips creation if it already exists),
- enables `pg_stat_statements` and `pgstattuple` (no-ops if already present),
- creates **7 tables** and loads **≈ 782k rows** — the 5 classic tables
  (customers, products, orders, order_items, users) **plus the GIN/GIST
  candidates** `events` (jsonb `payload` + `text[]` `tags`) and `bookings`
  (int4range `period`), the latter two **without any index** on those columns,
- creates **25 indexes** (15 explicit, plus the 7 primary keys and
  3 unique constraints that PostgreSQL also tracks as indexes) —
  several intentionally left unused,
- runs `ANALYZE` and prints a summary.

Expected summary (tail of the output):

```
NOTICE:  === pgindexai_demo demo schema ===
NOTICE:    customers: 10000 rows
NOTICE:    order_items: 500000 rows
NOTICE:    orders: 200000 rows
NOTICE:    products: 5000 rows
NOTICE:    users: 2000 rows
NOTICE:    events: 30000 rows
NOTICE:    bookings: 20000 rows
NOTICE:  === Index ===
NOTICE:    customers_email_key: 680 kB
NOTICE:    idx_products_stock: 88 kB
…  (25 indexes total)
```

## Step 2 — Run the workload

```bash
psql -U postgres -d pgindexai_demo -v ON_ERROR_STOP=1 -f sql/demo_workload.sql
```

Takes a few minutes (≈ 22,000 query iterations + `VACUUM FULL`). The phases:

| Phase | What it does | Feeds detector |
|-------|--------------|----------------|
| 1 | Baseline queries across all tables (some on unindexed columns) | #3 (SARGable) |
| 2–6 | Realistic search / report / join workloads (use existing indexes) | keeps some indexes "used" |
| 7 | **Heavy DML**: mass DELETE + INSERT + UPDATE, then `VACUUM FULL`, plus a partial index on `orders(status)` (a *candidate* unused index — the phase 8 `status` filters may still use it) | #1 (unused) + #2 (fragmentation) |
| 8 | **Repetitive B-tree SARGable queries** (`EXECUTE … USING`) to build up `pg_stat_statements.calls` above the threshold | #3 (SARGable) |
| 9 | **Repetitive GIN/GIST queries** (`EXECUTE … USING`): `events.payload @> {…}` ×2000 (jsonb containment → **GIN**), `events.tags && ARRAY[…]` ×1500 (array overlap → **GIN**), `bookings.period @> int4range(…)` ×1500 (range containment → **GIST**) | #3 (SARGable — GIN/GIST) |

> **`pg_stat_statements.track = 'all'` is required for phases 8–9.** The
> repetitive queries run inside PL/pgSQL `DO` blocks via
> `EXECUTE … USING`; with the default `track = 'top'`, pg_stat_statements only
> records top-level statements — the `DO` block as a whole, **not** the
> individual `EXECUTE`d queries — so detector #3 would see nothing. The file
> therefore starts with `SET pg_stat_statements.track = 'all';` (a per-session
> GUC — no server restart, but it requires the **superuser** role, which is why
> the demo runs as `postgres`). If you build your own workload, add the same
> `SET` before the loops.

The file ends with a final `ANALYZE` and four diagnostic reports (index usage /
scans = 0, fragmentation density, top queries by exec time, unused indexes) so
you can see the raw state before running the daemon.

## Step 3 — Run the daemon

### 3a. Dry-run (recommended first — no Laya, no DDL)

```bash
pgindexai run --dry-run -c sql/pgindexai.test.yaml
```

Prints every proposal and then stops: `DRY-RUN: skipping Laya + DDL — N
proposal(s) NOT applied`. **Nothing is modified.** This is the fastest way to
confirm the detectors fire.

### 3b. Real run (requires Laya to apply DDL)

Start Laya first (see `docs/architecture/06-deployment.md` § 2), then:

```bash
pgindexai run -c sql/pgindexai.test.yaml
```

The daemon now: generates proposals → asks Laya for each one → applies the
approved DDL (online `CONCURRENTLY` builds / transactional `DROP INDEX`) → logs
each operation. If Laya is unreachable, every proposal is **skipped** (no
fallback) and the database is left untouched.

### 3c. Daemon mode (continuous)

```bash
pgindexai daemon -c sql/pgindexai.test.yaml
```

Runs a cycle every `thresholds.cycle_seconds`, until `Ctrl-C` / `SIGTERM`
(graceful shutdown). The test config uses `logging.format: "text"`, so the
output is plain log lines you can read directly; if you switch to
`format: "json"`, you can then filter with e.g.
`jq -r 'select(.level=="INFO" or .level=="WARN") | .message'`.

---

## What to expect (verified output)

On a freshly loaded demo, `pgindexai run --dry-run` produces **11 or 12
proposals** (7 `CREATE` + 4 or 5 `DROP`). Both variants are verified; the
difference is `idx_items_date`, see below. Example of the 11-proposal run:

```
INFO  Analysis complete: 11 proposals generated
INFO  Proposal: [DROP INDEX]   idx_customers_email on public.customers   ( 696320 bytes)
INFO  Proposal: [DROP INDEX]   idx_products_sku    on public.products    ( 180224 bytes)
INFO  Proposal: [DROP INDEX]   idx_customers_city  on public.customers   (  98304 bytes)
INFO  Proposal: [DROP INDEX]   idx_products_stock  on public.products    (  90112 bytes)
INFO  Proposal: [CREATE INDEX] SARGable public.orders.shipping_method (5000 calls, character varying(50)). Proposed B-tree index.
INFO  Proposal: [CREATE INDEX] SARGable public.orders.total_amount    (3000 calls, numeric(14,2)). Proposed B-tree index.
INFO  Proposal: [CREATE INDEX] SARGable public.products.is_active     (3000 calls, boolean). Proposed B-tree index.
INFO  Proposal: [CREATE INDEX] SARGable public.users.is_active        (2000 calls, boolean). Proposed B-tree index.
INFO  Proposal: [CREATE INDEX] SARGable public.events.payload         (2000 calls, jsonb). Proposed GIN index (×3 GIN size factor).
INFO  Proposal: [CREATE INDEX] SARGable public.events.tags            (1500 calls, text[]). Proposed GIN index (×3 GIN size factor).
INFO  Proposal: [CREATE INDEX] SARGable public.bookings.period        (1500 calls, int4range). Proposed GIST index (×2 GIST size factor).
INFO  DRY-RUN: skipping Laya + DDL — 11 proposal(s) NOT applied
```

(The lines above are abbreviated — the daemon also prints the null fraction,
the target density per type bucket and the estimated index size for each
proposal.)

Reading it:
- **4–5 × `DROP INDEX`** → detector #1 found the indexes never scanned. The
  five DROP candidates are `idx_items_date`, `idx_customers_email`,
  `idx_products_sku`, `idx_customers_city`, `idx_products_stock` — but the
  phase 7 mass DML (`DELETE FROM order_items WHERE order_id < 100000`, 40 % of
  the rows) is a candidate for a **full index scan** on any `order_items`
  index. When the planner picks `idx_items_date` for it, that index is *used*
  and drops out of the list (verified: 3 scans / 250 004 tuples in one run →
  4 `DROP`s total; 0 scans in another run → 5 `DROP`s). Both outcomes are
  correct daemon behavior.
- **4 × `CREATE INDEX` (B-tree)** → detector #3 found four high-frequency
  scalar filterable columns with no covering index. `orders.shipping_method`
  and `orders.total_amount` (phase 8e) are the intended "missing index"
  targets; `users.is_active` / `products.is_active` are legitimate
  low-selectivity booleans the detector also surfaces. (The other SARGable
  columns of the workload — `orders.status`, `products.category`, `users.role`,
  `customers.country` — already have covering indexes in the demo schema and
  are correctly *not* proposed.)
- **2 × `CREATE INDEX` (GIN)** + **1 × `CREATE INDEX` (GIST)** → detector #3
  found the GIN/GIST workload (phase 9) and resolved the access method from
  the **(operator, column type)** pair: `events.payload @> {…}` on **jsonb**
  → `USING gin`; `events.tags && ARRAY[…]` on **text[]** → `USING gin`;
  `bookings.period @> int4range(…)` on **int4range** → `USING gist`. The GIN
  size factor (×3) and GIST size factor (×2) are applied to the estimated
  index size — see the "×N size factor" note in each proposal line.
- **`REINDEX`** (detector #2) is **absent** right after a fresh load — the
  indexes are healthy (~90 % leaf fill, score ≈ 0) and the legacy counters are
  ~0 after the final `ANALYZE`. Churn + `VACUUM` to trigger it — see
  [Triggering the fragmentation detector](#triggering-the-fragmentation-detector).

## Verifying the DDL was actually applied (after a non-dry run)

```bash
psql -U postgres -d pgindexai_demo <<'SQL'
-- 1. The unused indexes should be GONE (if Laya approved the DROPs):
SELECT indexname FROM pg_indexes WHERE schemaname='public'
  AND indexname IN ('idx_products_stock','idx_customers_city','idx_customers_email',
                    'idx_products_sku','idx_items_date')
ORDER BY 1;
-- (empty result = they were dropped)

-- 2. The new SARGable indexes should EXIST (if Laya approved the CREATEs):
SELECT indexname, indexdef FROM pg_indexes WHERE schemaname='public'
  AND indexname LIKE 'idx_orders_shipping_method%'
  OR  indexname LIKE 'idx_%is_active%'
ORDER BY 1;

-- 3. The daemon's own audit trail (JSONL), if index_logging is enabled:
--    tail -n 20 /var/log/pgindexai/index_operations.log
SQL
```

---

## Triggering the fragmentation detector

Detector #2 combines two criteria; the **final score is the maximum of the two**
(the strongest signal wins, and the legacy criterion alone is the fallback):

| Criterion | Source | Reset by VACUUM / ANALYZE? |
|-----------|--------|----------------------------|
| **A — catalog statistics** (legacy): dead-tuple ratio (50 %) + modifications-since-analyze (30 %) + large never-scanned bonus (20 %) | `pg_stat_user_tables` | **Yes** — the counters return to ~0, so the score drops to ~0 |
| **B — physical bloat** (optional, `pgstattuple`): measured B-tree leaf page fill | `pgstatindex()` — one full index scan per call, only on indexes > 100 pages (cost guard) | **No** — the free space stays on the leaf pages until a REINDEX |

Criterion B is mapped to a 0–1 score with empirically calibrated anchors
(PostgreSQL 16 / pgstattuple 1.5, measured on real data, 100k–250k-row tables):

- **healthy index ≈ 90 % leaf fill** (measured 89.8 – 90.1 %) → score ≈ 0
- **worst case ≈ 45 %** (50 % of the rows churned, then VACUUM — the index is
  ≈ 2× the size of the healthy one; REINDEX reclaims about half) → score = 1
- in between: linear (e.g. 67.5 % fill → 0.5)

> **Honest limitation of criterion A:** PostgreSQL resets `n_dead_tup` and
> `n_mod_since_analyze` on VACUUM/ANALYZE — and **autovacuum does both in
> production**. A physically bloated index (leaf pages half full) therefore
> scores **0** with the legacy heuristic right after autovacuum ran. Criterion B
> exists precisely to close that blind spot. When `pgstattuple` is missing — or
> `use_index_bloat: false`, or the probe fails — the detector degrades
> gracefully to criterion A alone (the pre-v0.2 behavior; the daemon does not
> degrade, it only warns at startup).

### Recommended recipe (vacuum-proof)

The workload ends with `VACUUM FULL` + `ANALYZE`, so a freshly loaded demo does
**not** cross the fragmentation threshold (expected, not a bug). To make the
daemon propose `REINDEX`es, churn a big table **and let maintenance run** — the
dead tuples are reclaimed (criterion A goes blind) but the leaf pages stay half
empty (criterion B catches them). Verified — produces exactly 4 `REINDEX`
proposals:

```bash
# 1. Churn: delete ~half of order_items
psql -U postgres -d pgindexai_demo -c "DELETE FROM order_items WHERE id % 2 = 0;"

# 2. Let maintenance run — this is the point of the test:
#    criterion A's counters reset, criterion B still sees the bloat
psql -U postgres -d pgindexai_demo -c "VACUUM ANALYZE order_items;"

# 3. Analyze
pgindexai run --dry-run -c sql/pgindexai.test.yaml | grep -i 'REINDEX'
```

Verified output (leaf fill measured by the daemon via pgstattuple):

```
INFO  Proposal: [REINDEX] Index public.order_items_pkey  fragmentation at 99.7% (threshold: 50%). Pages: 689, leaf fill: 45.1% (healthy ~90%).
INFO  Proposal: [REINDEX] Index public.idx_items_order   fragmentation at 84.5% (threshold: 50%). Pages: 550, leaf fill: 52.0% (healthy ~90%).
INFO  Proposal: [REINDEX] Index public.idx_items_product fragmentation at 98.1% (threshold: 50%). Pages: 220, leaf fill: 45.9% (healthy ~90%).
INFO  Proposal: [REINDEX] Index public.idx_items_date    fragmentation at 96.4% (threshold: 50%). Pages: 215, leaf fill: 46.6% (healthy ~90%).
```

> **Autovacuum caveat:** on a real (non-demo) database autovacuum may run
> between your churn and the analysis cycle — that is fine, that is exactly the
> scenario the physical criterion is built for. If you specifically want to test
> the *legacy-only* path (criterion A), stop autovacuum interfering for the
> test: `ALTER TABLE order_items SET (autovacuum_enabled = false);`

### Legacy-only recipe (no `pgstattuple` installed)

Without the extension, criterion A must do the scoring, so its counters must
**not** be reset — churn, and do **not** VACUUM/ANALYZE (and disable autovacuum
for the test, see above):

```bash
psql -U postgres -d pgindexai_demo -c "DELETE FROM order_items WHERE id % 2 = 0;"
# do NOT VACUUM/ANALYZE — the counters must stay high
pgindexai run --dry-run -c sql/pgindexai.test.yaml | grep -i 'REINDEX'
```

Verified output (legacy score = 50 % dead-tuple ratio + 30 %
modifications-since-analyze + the 20 % never-scanned bonus for the pkey and
`idx_items_date`):

```
INFO  Proposal: [REINDEX] Index public.order_items_pkey fragmentation at 75.0% (threshold: 50%).
INFO  Proposal: [REINDEX] Index public.idx_items_order  fragmentation at 55.0% (threshold: 50%).
INFO  Proposal: [REINDEX] Index public.idx_items_product fragmentation at 55.0% (threshold: 50%).
INFO  Proposal: [REINDEX] Index public.idx_items_date    fragmentation at 75.0% (threshold: 50%).
```

---

## Triggering the GIN/GIST detector

Detector #3 resolves the **index access method** from the pair
**(matched operator, real column type)** — `resolve_index_method` — so the same
predicate can yield B-tree, GIN or GIST depending on the column it filters:

| Operator | jsonb / hstore / array / tsvector | geometry / geography / `*range` | scalar |
|----------|-----------------------------------|---------------------------------|--------|
| `@>`     | **GIN**                           | **GIST**                        | B-tree |
| `@@`     | **GIN** (tsvector only)           | **GIST**                        | —      |
| `&&`     | **GIN** (array only)              | **GIST** (geometry only)        | —      |
| `?`, `?&`, `?|`, `@?` | **GIN** | — | —      |
| `=`, `<`, `>`, `IN`, `BETWEEN`, `LIKE` (prefix) | — | — | **B-tree** |

The demo feeds this with **phase 9** of the workload (see
[Step 2](#step-2-run-the-workload)): `events.payload @> {…}` (jsonb, 2000
calls), `events.tags && ARRAY[…]` (text[], 1500 calls) and
`bookings.period @> int4range(…)` (1500 calls) — the three columns have **no
index**, so all three are proposed.

### Recipe

The GIN/GIST workload is part of the standard workload (phase 9 runs
immediately after phase 8), so the quick start already covers it:

```bash
psql -U postgres -v ON_ERROR_STOP=1 -f sql/demo_schema.sql
psql -U postgres -d pgindexai_demo -v ON_ERROR_STOP=1 -f sql/demo_workload.sql
pgindexai run --dry-run -c sql/pgindexai.test.yaml | grep -iE 'GIN|GIST'
```

> **If you wrote your own workload**, the `EXECUTE … USING` loops must run
> with `SET pg_stat_statements.track = 'all';` first (see the note in
> [Step 2](#step-2-run-the-workload)) — otherwise pg_stat_statements only
> records the `DO` block and the per-query rows detector #3 needs never exist.
>
> **`track = 'all'` requires the superuser role** (the test config connects as
> `postgres`, so it works out of the box). It is a **per-session** GUC: the
> `SET` at the top of `demo_workload.sql` only affects that session and is not
> persisted — no server restart, no config file change.

### Verified output

(Captured on a local PG 16.15 demo — the exact call counts depend on how many
times the workload was run, since `pg_stat_statements` aggregates across runs;
the fresh-load values are 2000 / 1500 / 1500 for the three queries.)

```
INFO  Proposal: [CREATE INDEX] SARGable query on public.events: payload (type: jsonb, 2000 calls, 7.3ms avg, null_frac: 0.00). No covering index. Proposed GIN index (×3 GIN size factor). Target density for default: 50 tuples/page, estimated index size: 14745600 bytes.
INFO  Proposal: [CREATE INDEX] SARGable query on public.events: tags (type: text[], 2000 calls, 7.3ms avg, null_frac: 0.00). No covering index. Proposed GIN index (×3 GIN size factor). Target density for default: 50 tuples/page, estimated index size: 14745600 bytes.
INFO  Proposal: [CREATE INDEX] SARGable query on public.bookings: period (type: int4range, 1500 calls, 2.4ms avg, null_frac: 0.00). No covering index. Proposed GIST index (×2 GIST size factor). Target density for default: 50 tuples/page, estimated index size: 6553600 bytes.
```

The generated DDL (visible in the proposal and in the audit log) is
`CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_events_payload ON public.events
USING gin (payload)` etc. — `USING gin` / `USING gist` is emitted only for the
GIN/GIST proposals; B-tree proposals carry no `USING` clause.

> **Honest limits of the GIN/GIST detection** (also in the main
> [`README.md`](../README.md)): detection is **operator-driven**, not
> function-driven — `ST_DWithin(geom, …)` (PostGIS) is *not* detected, only
> the `@@` / `&&` / `@>` operators are; a GIN/GIST operator on a column type
> the daemon does not recognize defaults to **GIN** (best-effort); and detector
> #2 (bloat) remains **B-tree-only** — a bloated GIN/GIST index is not scored
> for REINDEX there (it can still be dropped by detector #1 when unused).

### Turning it off

Set `thresholds.use_gin_gist_detection: false` to restrict detector #3 to
classic B-tree SARGable patterns (the pre-GIN/GIST behavior — GIN/GIST
workloads receive no proposal).

---

## Resetting the demo (start over)

The demo is idempotent for the tables it drops, but `customers` is **not** in
that list — so the clean way to reset is to drop the database and reload.
One command does the whole job (works from anywhere in the repo):

```bash
./install.sh --rebuild-demo
```

(`sql/rerun_demo.sh` is a thin wrapper around it; `sql/rerun_demo.sh --bench[=N]`
chains the performance bench right after the reset — see
[Benching a cycle](#benching-a-cycle-performance-breakdown).)

It disconnects the sessions attached to `pgindexai_demo` (else the DROP is
blocked), drops the database, rebuilds it (`demo_schema.sql`) and replays the
workload (`demo_workload.sql`) — the same demo path as the install, and then
re-applies the daemon's full permissions (`setup_role`: `GRANT CREATE ON
SCHEMA public`, `CONNECT`, `pg_stat_scan_tables`, `pg_read_all_stats`, the
`pgindexai.known_indexes` table, and table/index ownership). This last step
matters: a `DROP DATABASE` destroys the per-database GRANTs, and since
PostgreSQL 15 the `public` schema no longer grants `CREATE` to everyone —
without it the daemon can no longer CREATE/DROP/REINDEX (`permission denied
for schema public`, SQLSTATE 42501). Because
`pg_stat_statements` starts from zero again, a
`pgindexai run --dry-run -c sql/pgindexai.test.yaml` right after reproduces
the fresh-install proposals. It talks to PostgreSQL as the superuser with the
same modes as `install.sh` — `PGPASSWORD`, `sudo -u postgres`, or direct
`psql -U postgres` — and picks the first one that works. Like the install,
it splits screen and log: the screen shows only the per-step NOTICE lines
(plus a `{ elapsed / ≈ETA }` spinner while psql is silent — in a terminal
only), and the full raw psql output, per-section timings and a run summary
land in `demo_install.log` next to `install.sh`.

The manual equivalent, if you prefer:

```bash
# 1. Disconnect any session holding the database (required, else DROP is blocked)
psql -U postgres -tAc "SELECT pg_terminate_backend(pid)
  FROM pg_stat_activity WHERE datname='pgindexai_demo' AND pid<>pg_backend_pid();"

# 2. Drop and reload from scratch
psql -U postgres -c "DROP DATABASE pgindexai_demo;"
psql -U postgres -v ON_ERROR_STOP=1 -f sql/demo_schema.sql
psql -U postgres -d pgindexai_demo -v ON_ERROR_STOP=1 -f sql/demo_workload.sql

# 3. Re-apply the daemon's permissions (the DROP destroyed the per-DB GRANTs)
psql -U postgres -d pgindexai_demo -c "GRANT CREATE ON SCHEMA public TO pgindexai;
     GRANT CONNECT ON DATABASE pgindexai_demo TO pgindexai;
     GRANT pg_stat_scan_tables TO pgindexai; GRANT pg_read_all_stats TO pgindexai;"
# …and re-transfer ownership of the tables/indexes to pgindexai (the flag
# does this via a DO block; the short form for the demo schema is):
psql -U postgres -d pgindexai_demo -c "
DO \$\$
DECLARE r RECORD;
BEGIN
  FOR r IN SELECT c.oid::regclass AS cls FROM pg_class c
    JOIN pg_namespace n ON n.oid = c.relnamespace
    WHERE c.relkind IN ('r','v','m')
      AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast') LOOP
    EXECUTE format('ALTER TABLE %s OWNER TO pgindexai', r.cls);
  END LOOP;
  FOR r IN SELECT ic.oid::regclass AS cls FROM pg_class ic
    JOIN pg_namespace n ON n.oid = ic.relnamespace
    WHERE ic.relkind = 'i'
      AND n.nspname NOT IN ('pg_catalog','information_schema','pg_toast') LOOP
    EXECUTE format('ALTER INDEX %s OWNER TO pgindexai', r.cls);
  END LOOP;
END
\$\$;
"
```

> Note: `DROP DATABASE` fails with `database … is being accessed by other
> users` while any session is connected — step 1 clears that.
> Step 3 is the easy one to forget: without `GRANT CREATE ON SCHEMA public`
> AND table/index ownership, the daemon cannot CREATE/DROP INDEX (SQLSTATE
> 42501). `--rebuild-demo` does all three steps for you — prefer it.

---

## Benching a cycle (performance breakdown)

`bench_profile.sh` measures a full cycle step by step. It runs N cycles of
`pgindexai run --profile` (default **7**, the reference bench), aggregates
the one-line JSON profiles (tracing target `pgindexai.profile`) and prints
a single table in pipeline order — the 3 detectors, the Laya liveness
check, the Laya decisions (one `decision` per proposal), and the DDLs —
each as a **per-cycle average** (sum over the bench ÷ N) with a
proportional bar:

```text
cycles analysés : 7

DÉCOUPAGE D'UN CYCLE — moyennes par cycle sur 7 cycle(s)
----------------------------------------------------------------------
 1. détection des index inutiles                      PostgreSQL         0.5 ms/cycle   █
 2. détection de la fragmentation                     PostgreSQL        20.2 ms/cycle   ███████
 3. détection de colonnes à indexer                   PostgreSQL        26.8 ms/cycle   █████████
 4. signal de vie Laya (1 cycle(s) sur 7)             Laya               2.6 ms/cycle   █
 5. décisions Laya (7 appel(s) sur 7 cycles)          Laya              21.8 ms/cycle   ████████
 6. application des DDL (7 appliqué(s))               PostgreSQL        69.7 ms/cycle   ████████████████████████
----------------------------------------------------------------------
 MOYENNE PAR CYCLE                                                     141.8 ms/cycle
```

The **engine column** marks which activity pays for the time: pure
PostgreSQL (analysis queries and the DDLs executed server-side) or Laya
inference (liveness check + decisions) — the Laya rows are the only ones where a
GPU changes the result. The detection steps run on every cycle; the
Laya/DDL rows only on the cycles that produced proposals, and their label
says over how many cycles the calls happened (a fresh demo converges on
cycle 1, so its Laya/DDL time is spread over all N cycles).

The raw JSON profiles keep the full detail for programmatic use, including
the per-layer Laya/DDL rows (`unused_cost` / `fragmentation_cost` /
`sargable_cost` — a proposal's action identifies its source layer).

The report starts with an **environment block** (also written at the top of
`sql/bench_profile.log`): the Laya inference method queried on Laya's
`/health` — `GPU — CUDA (backend : CUDA0)`, `GPU — Vulkan …`, or `CPU`,
`inconnue` if Laya is unreachable — and the machine characteristics (CPU
model and core count, RAM, and the GPU in use: the specific CUDA device when
Laya reports one, otherwise the first `nvidia-smi` GPU, or the VGA/3D card
via `lspci`).

```bash
# ONE command: reset the demo, then bench 7 cycles
./rerun_demo.sh --bench            # or: ./rerun_demo.sh --bench=10

# bench only (the demo must have been reset just before)
./bench_profile.sh 7
```

- The N cycles run **silently** (no per-cycle output on the screen): a
  failed cycle is only reported as `attention : N cycle(s) en échec
  (continuation)` right before the report — continuing is the policy either
  way.
- **Reset first.** The bench is only meaningful right after a demo reset:
  the analysis layers need fresh proposals to work on. On a converged demo
  (proposals already applied) the layers find nothing, so the Laya/DDL rows
  stay at 0.0 ms/cycle (labelled `0 cycle(s) sur N`) and the report measures
  the SQL analysis part only.
- `--dry-run` isolates the 3 analysis layers (no Laya, no DDL — the
  corresponding report rows stay at 0.0 ms/cycle).
- `--verbose` tees each cycle's raw output to the screen in real time.
- Raw cycle logs are kept in **`sql/bench_profile.log`** (gitignored,
  overwritten each run) for re-examination; the report goes to stdout.
- The config is auto-detected when not passed as an argument:
  `/etc/PGindexAI/PGindexAI.yaml`, `~/.config/PGindexAI/PGindexAI.yaml`,
  then the repo's `config/PGindexAI.yaml`. Arguments (N, config path,
  `--dry-run`, `--verbose`) are accepted in any order.

---

## Test configuration

A ready-to-use config is provided at **`sql/pgindexai.test.yaml`**. It is tuned
for a fast, local, no-secret test:

- connects as **`postgres`** (peer auth, **no password** needed) — simplest for
  a local test; the daemon and the demo objects are then both owned by the same
  role, so DDL permissions always work (and `postgres` can call
  `pgstatindex()` — superuser);
- lowers the thresholds so the detectors fire quickly
  (`unused_minutes: 1`, `fragmentation_pct: 50`);
- enables the physical bloat criterion (`use_index_bloat: true`) —
  `demo_schema.sql` installs `pgstattuple` in the demo database;
- enables GIN/GIST detection (`use_gin_gist_detection: true`) — phase 9 of the
  workload feeds it (jsonb / array → GIN, range → GIST);
- disables the index-operation log file (no `/var/log` write needed).

To test with the **dedicated `pgindexai` role** instead (closer to production),
point `postgresql.user` at `pgindexai` (peer auth when local — no password;
a password only for remote TCP) and give it the same least-privilege access
`install.sh` does: `GRANT CREATE ON SCHEMA public` (required on PostgreSQL
15+) **plus** ownership of the demo objects — without both, CREATE/DROP
INDEX fails with `permission denied for schema public` (SQLSTATE 42501):

```sql
GRANT CONNECT ON DATABASE pgindexai_demo TO pgindexai;
GRANT CREATE ON SCHEMA public TO pgindexai;
-- …plus the ownership transfer of the demo tables/indexes (the DO block in
-- install.sh) — the shortest way to apply the whole set is:
--   ./install.sh --rebuild-demo
```

<details>
<summary>Reference: the test config (`sql/pgindexai.test.yaml`)</summary>

```yaml
postgresql:
  host: "/var/run/postgresql"   # Unix socket (or 127.0.0.1 for TCP)
  port: 5432
  user: "postgres"              # peer auth, no password — easiest for a local test
  database: "pgindexai_demo"
  password: ""
  ssl_mode: "disable"           # socket ⇒ disable

laya:
  url: "http://127.0.0.1:8080"
  timeout_seconds: 5

actions:
  create_index: true
  drop_unused: true
  rebuild_fragmented: true

thresholds:
  cycle_seconds: 30
  unused_minutes: 1             # LOW for the test (default 10080 = 7 days)
  fragmentation_pct: 50         # LOWER for the test (default 70)
  use_index_bloat: true         # physical bloat via pgstattuple (installed by demo_schema.sql)
  use_gin_gist_detection: true  # GIN/GIST detection ON (jsonb/hstore/arrays → GIN, ranges → GIST)
  min_sargable_rows: 100
  min_confidence: 0.1
  max_proposals_per_cycle: 20
  ddl_timeout_seconds: 60

analysis:
  schemas: []                   # all non-system schemas

pg_pool:
  max_size: 8
  wait_timeout_ms: 5000

logging:
  level: "info"
  format: "text"                # text for easy reading (json in production)

index_logging:
  enabled: false                # no /var/log write needed for a test
  verbosity: "verbose"
  log_file: ""
  max_file_size_bytes: 0
  max_files: 1
```
</details>

---

## Troubleshooting / gotchas

### `password authentication failed for user "pgindexai"`
The shipped config uses the dedicated `pgindexai` role, which authenticates
locally via **peer** (pg_ident map — no password). For a quick local test,
use the `postgres` role (peer auth, no password) via the test config — or,
when the role is behind scram-sha-256 (remote TCP), set a password for
`pgindexai` and put it in `postgresql.password`.

### No `DROP INDEX` proposals (detector #1 silent)
Detector #1 has an **observation-window gate**: it only runs when the server
has been up for at least `thresholds.unused_minutes` (default **7 days**),
because `pg_stat_*` counters reset on restart. If your server was just
restarted, the gate suppresses it (to avoid false-positive DROPs). For testing,
set `unused_minutes: 1` (as the test config does).

### No `REINDEX` proposals (detector #2 silent)
Two possible causes — see
[Triggering the fragmentation detector](#triggering-the-fragmentation-detector)
for the recipes:
- **`pgstattuple` missing** (or `use_index_bloat: false`) → only the legacy
  heuristic runs, and it is blind right after VACUUM/ANALYZE (counters reset).
  Install the extension: `CREATE EXTENSION IF NOT EXISTS pgstattuple;` (or
  `psql -f sql/demo_schema.sql` again on the demo database).
- **The index is below the 100-page cost guard** — `pgstatindex()` performs a
  full index scan per call, so small indexes are not physically measured (the
  legacy criterion can still score them).

### No `CREATE INDEX` proposals (detector #3 silent)
- **`pg_stat_statements` missing** → the daemon is in **degraded** mode and
  detector #3 is disabled. Confirm: `SELECT extname FROM pg_extension WHERE
  extname='pg_stat_statements';` and `SHOW shared_preload_libraries;`.
- **Not enough calls** → raise the workload repetitions or lower
  `thresholds.min_sargable_rows`.
- The daemon reads `pg_stat_statements` **across databases** (it does not filter
  by `dbid`), so entries recorded in a previous `pgindexai_demo` still count —
  this is why the demo works even right after a reload.
- **`EXECUTE … USING` workloads invisible** → with the default
  `pg_stat_statements.track = top`, queries executed inside PL/pgSQL `DO`
  blocks are recorded as the *block*, not per query. Start the session with
  `SET pg_stat_statements.track = 'all';` (superuser required, per-session —
  see [Triggering the GIN/GIST detector](#triggering-the-gin-gist-detector)).
  The shipped `demo_workload.sql` already does this at the top.
- **No GIN/GIST proposals on jsonb / array / range columns** → either
  `thresholds.use_gin_gist_detection: false` (detection restricted to B-tree),
  or the workload uses an operator outside the recognized set (e.g.
  `ST_DWithin(…)` instead of `@@` / `&&`) — detection is operator-driven, see
  the limits note in [Triggering the GIN/GIST detector](#triggering-the-gin-gist-detector).

### `Laya deep health FAILED … Decisions will be SKIPPED (no fallback)`
Expected when Laya is not running. The daemon still **prints** all proposals
(especially in `--dry-run`); it just won't **apply** them. Start Laya to apply.

### `relation "pg_stat_statements" does not exist`
The extension isn't enabled: add `pg_stat_statements` to
`shared_preload_libraries`, restart PostgreSQL, then
`CREATE EXTENSION IF NOT EXISTS pg_stat_statements;` in the target database.
(`demo_schema.sql` already runs the `CREATE EXTENSION`; the prerequisite is the
`shared_preload_libraries` entry + restart.)

### `DROP DATABASE` → `is being accessed by other users`
Terminate the sessions first (see [Resetting the demo](#resetting-the-demo-start-over)).

---

<a id="pg_stat_statements"></a>
## Manual setup: pg_stat_statements (if not using `install.sh`)

```bash
# 1. Check what is already loaded — you must MERGE, not overwrite:
sudo -u postgres psql -c "SHOW shared_preload_libraries;"

# 2. Add pg_stat_statements to the FULL list (existing entries + the new one):
#    edit postgresql.conf:
#        shared_preload_libraries = 'existing_lib1, existing_lib2, pg_stat_statements'
#    (or, with the complete list:
#     sudo -u postgres psql -c "ALTER SYSTEM SET shared_preload_libraries='existing_libs, pg_stat_statements';")

# 3. Restart PostgreSQL (required — shared_preload_libraries is read at startup)
sudo systemctl restart postgresql

# 4. Create the extension in the demo database
sudo -u postgres psql -d pgindexai_demo -c "CREATE EXTENSION IF NOT EXISTS pg_stat_statements;"
```

---

## Related

- [`docs/architecture/06-deployment.md`](../docs/architecture/06-deployment.md) — full deployment, monitoring & troubleshooting
- [`README.md`](../README.md) — overview, detectors, configuration
- [`CHANGELOG.md`](../CHANGELOG.md) — version history
