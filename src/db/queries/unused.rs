//! Unused-index detector: observation window, per-index clocks, candidates.

use deadpool_postgres::Pool;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnusedIndexInfo {
    pub schemaname: String,
    pub tablename: String,
    pub indexname: String,
    pub indexdef: String,
    pub idx_scan: i64,
    pub size_bytes: i64,
    /// Start of the observation window (server restart)
    pub installed_at: chrono::DateTime<chrono::Utc>,
}

// ─────────────────────────────────────────────
// DMV queries
// ─────────────────────────────────────────────

/// Check whether the observation window is sufficient to qualify an
/// index as "unused".
///
/// The pg_stat_* counters are reset when PostgreSQL restarts:
/// an index never scanned may have been scanned just before the last restart.
/// The "unused" detection is therefore only applied if the server has been up for
/// at least `min_observation_minutes` minutes.
///
/// This is the GLOBAL (server-level) gate. The precise gate is per index:
/// `track_unused_indexes` requires each index to have been observed
/// unused for the full window (CodeQL #9 / CWE-841) — a brand-new index
/// is never eligible on sight, whatever the server uptime.
pub async fn observation_window_ok(
    pool: &Pool,
    min_observation_minutes: u64,
) -> Result<bool, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;
    // `i32` because make_interval's `mins` argument is a 32-bit integer.
    // `try_from` REJECTS a value beyond `i32::MAX` with a loud error —
    // never a silent `u64 → i32` wrap into a NEGATIVE interval, which
    // would make this check ALWAYS true and let "unused index" detection
    // (and DROPs) fire right after a server restart, exactly when the
    // pg_stat_* counters were just reset.
    // `Config::validate` already caps `unused_minutes` at 525 600 (1 year),
    // so in practice the value is always in range — belt-and-braces.
    let mins: i32 = i32::try_from(min_observation_minutes).map_err(|_| {
        format!(
            "thresholds.unused_minutes {min_observation_minutes} exceeds the 32-bit range supported by make_interval (max {})",
            i32::MAX
        )
    })?;
    let row = client
        .query_one(
            "SELECT now() - pg_postmaster_start_time() >= make_interval(mins => $1)",
            &[&mins],
        )
        .await?;
    Ok(row.get::<_, bool>(0))
}

/// Ensure the per-index observation table exists (idempotent).
///
/// CodeQL #9 (CWE-841): gating DROPs on server uptime ALONE is not
/// enough — an index created after startup (or whose statistics were
/// just reset) has `idx_scan = 0` and was immediately "unused for the
/// full window" on a long-running server. The daemon records, per
/// index, the first time it saw it unused; the index only becomes a
/// DROP candidate after `thresholds.unused_minutes` of CONTINUOUS
/// observation (see `track_unused_indexes`).
pub async fn ensure_observation_table(
    pool: &Pool,
) -> Result<(), Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;
    // CodeQL #18 (CWE-829): never REUSE a pre-existing `pgindexai` schema or
    // `pgindexai.known_indexes` table owned by a role we cannot trust.
    //
    // A local attacker with CREATE on this database can pre-create both
    // objects before the daemon's first cycle — e.g. with a malicious
    // SECURITY INVOKER trigger that would then run under the DAEMON's
    // privileges on every INSERT, or with poisoned `first_seen` clocks
    // that would steer the DROP decisions. Only two owners are trusted:
    //   - this connection's own role (the daemon created the objects
    //     itself — the normal first-run path),
    //   - a superuser (the admin/installer pre-created them — the
    //     hardened deployment path).
    // Anything else: fail CLOSED. The caller aborts the whole analysis
    // cycle (no DDL at all — the daemon stays in observation mode) until
    // the objects are removed or recreated by a trusted role.
    let existing = client
        .query_opt(
            "SELECT n.nspowner = current_user::regrole::oid OR nr.rolsuper
                   AS schema_trusted,
                    c.relowner = current_user::regrole::oid OR cr.rolsuper
                   AS table_trusted
               FROM pg_namespace n
               LEFT JOIN pg_class c
                      ON c.relnamespace = n.oid AND c.relname = 'known_indexes'
               LEFT JOIN pg_roles nr ON nr.oid = n.nspowner
               LEFT JOIN pg_roles cr ON cr.oid = c.relowner
              WHERE n.nspname = 'pgindexai'",
            &[],
        )
        .await?;
    match existing {
        // Schema does not exist — first-run path: create both objects
        // (requires CREATE on the database for the daemon's role).
        None => {
            client
                .batch_execute(
                    "CREATE SCHEMA IF NOT EXISTS pgindexai;
                 CREATE TABLE IF NOT EXISTS pgindexai.known_indexes (
                     schema_name text NOT NULL,
                     index_name  text NOT NULL,
                     first_seen  timestamptz NOT NULL,
                     last_seen   timestamptz NOT NULL,
                     PRIMARY KEY (schema_name, index_name)
                 );",
                )
                .await?
        }
        // Untrusted schema owner — fail CLOSED (no DDL at all).
        Some(row) if !row.get::<_, bool>(0) => {
            return Err(
                "SECURITY (CWE-829): the existing `pgindexai` schema is owned by a role that is \
                 neither the daemon's own role nor a superuser — it may have been pre-created by \
                 another local user (e.g. with malicious triggers). Refusing to reuse it: the \
                 daemon stays in OBSERVATION mode (no DDL this cycle). Remove the objects \
                 (DROP SCHEMA pgindexai CASCADE) or recreate them as the daemon's role or a \
                 superuser to re-enable the unused-index analysis."
                    .to_string()
                    .into(),
            )
        }
        // Trusted schema, table missing — create just the table
        // (requires CREATE on the schema).
        Some(row) if row.get::<_, Option<bool>>(1).is_none() => {
            client
                .batch_execute(
                    "CREATE TABLE IF NOT EXISTS pgindexai.known_indexes (
                     schema_name text NOT NULL,
                     index_name  text NOT NULL,
                     first_seen  timestamptz NOT NULL,
                     last_seen   timestamptz NOT NULL,
                     PRIMARY KEY (schema_name, index_name)
                 );",
                )
                .await?
        }
        // Trusted schema, untrusted table owner — fail CLOSED.
        Some(row) if !row.get::<_, bool>(1) => {
            return Err(
                "SECURITY (CWE-829): the existing `pgindexai.known_indexes` table is owned by a \
                 role that is neither the daemon's own role nor a superuser — it may have been \
                 pre-created by another local user (e.g. with malicious triggers). Refusing to \
                 reuse it: the daemon stays in OBSERVATION mode (no DDL this cycle). Remove the \
                 objects (DROP SCHEMA pgindexai CASCADE) or recreate them as the daemon's role \
                 or a superuser to re-enable the unused-index analysis."
                    .to_string()
                    .into(),
            )
        }
        // Trusted schema AND trusted table already exist — nothing to
        // create. Deliberately NO DDL here: the hardened deployment path
        // (installer pre-creates the objects and grants DML only) must
        // work for a daemon role that does not hold CREATE at all.
        Some(_) => {}
    }
    Ok(())
}

/// An index observed unused for the full window, with its clock.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackedUnusedIndex {
    pub schemaname: String,
    pub indexname: String,
    /// When the current observation streak started.
    pub first_seen: chrono::DateTime<chrono::Utc>,
}

/// Refresh the per-index observation clocks and return the indexes
/// observed unused for at least `unused_minutes` (the DROP-eligible set).
///
/// Semantics (CodeQL #9, CWE-841):
/// - newly seen index: `first_seen = now()` → NOT eligible yet;
/// - index seen again: `last_seen = now()`, and if the gap since the
///   last observation exceeds the window the streak is broken (daemon
///   down, index dropped and recreated, …) → `first_seen` restarts;
/// - index no longer unused (or absent): its clock is DROPPED — if it
///   becomes unused again, the window restarts from scratch.
///
/// `candidates` is the FULL current zero-scan set (not just the
/// proposal budget): pruning must see every index or clocks outside
/// the budget would be lost.
pub async fn track_unused_indexes(
    pool: &Pool,
    candidates: &[(String, String)],
    unused_minutes: u64,
) -> Result<Vec<TrackedUnusedIndex>, Box<dyn std::error::Error + Sync + Send>> {
    ensure_observation_table(pool).await?;
    // Same guard as `observation_window_ok`: make_interval's `mins`
    // argument is a 32-bit integer — reject out-of-range loudly, never
    // silently wrap into a negative interval.
    let mins: i32 = i32::try_from(unused_minutes).map_err(|_| {
        format!(
            "thresholds.unused_minutes {unused_minutes} exceeds the 32-bit range supported by make_interval (max {})",
            i32::MAX
        )
    })?;
    let mut client = pool.get().await?;
    let schemas: Vec<String> = candidates.iter().map(|(s, _)| s.clone()).collect();
    let indexes: Vec<String> = candidates.iter().map(|(_, i)| i.clone()).collect();

    // One transaction: upsert the clocks, drop the clocks of indexes
    // that are no longer unused, then read back the eligible set.
    // Separate sequential statements (not one CTE): a data-modifying
    // CTE and the main query share one snapshot, so a final SELECT
    // that does not reference the CTE would read the PRE-upsert rows.
    let tx = client.transaction().await?;

    tx.execute(
        "INSERT INTO pgindexai.known_indexes (schema_name, index_name, first_seen, last_seen)
         SELECT c.schema_name, c.index_name, now(), now()
         FROM unnest($1::text[], $2::text[]) AS c(schema_name, index_name)
         ON CONFLICT (schema_name, index_name) DO UPDATE
         SET last_seen = now(),
             first_seen = CASE
                 WHEN now() - pgindexai.known_indexes.last_seen > make_interval(mins => $3)
                 THEN now()
                 ELSE pgindexai.known_indexes.first_seen
             END",
        &[&schemas, &indexes, &mins],
    )
    .await?;

    tx.execute(
        "DELETE FROM pgindexai.known_indexes k
         WHERE NOT EXISTS (
             SELECT 1 FROM unnest($1::text[], $2::text[]) AS c(schema_name, index_name)
             WHERE c.schema_name = k.schema_name
               AND c.index_name = k.index_name
         )",
        &[&schemas, &indexes],
    )
    .await?;

    let eligible_rows: Vec<(String, String, chrono::DateTime<chrono::Utc>)> = tx
        .query(
            "SELECT schema_name, index_name, first_seen
             FROM pgindexai.known_indexes
             WHERE first_seen <= now() - make_interval(mins => $1)",
            &[&mins],
        )
        .await?
        .into_iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();
    tx.commit().await?;

    Ok(eligible_rows
        .into_iter()
        .map(|(schemaname, indexname, first_seen)| TrackedUnusedIndex {
            schemaname,
            indexname,
            first_seen,
        })
        .collect())
}

/// Fetch the unused indexes (never scanned within the observation window).
/// `max_rows` bounds the number of candidates (proposal budget per cycle).
///
/// `schemas` is the `analysis.schemas` scope (CWE-863): empty = all
/// non-system schemas (default); non-empty = only these schemas. Without
/// the filter, an index in a schema the operator EXCLUDED would still be a
/// DROP candidate. `pg_stat_user_indexes` already excludes system schemas.
pub async fn get_unused_indexes(
    pool: &Pool,
    schemas: &[String],
    max_rows: i64,
) -> Result<Vec<UnusedIndexInfo>, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;

    let rows = if schemas.is_empty() {
        // All non-system schemas
        client
            .query(
                r#"
                SELECT
                    s.schemaname,
                    s.relname AS tablename,
                    s.indexrelname AS indexname,
                    pg_get_indexdef(s.indexrelid) AS indexdef,
                    COALESCE(s.idx_scan, 0) AS idx_scan,
                    pg_relation_size(s.indexrelid) AS size_bytes,
                    pg_postmaster_start_time() AS installed_at
                FROM pg_stat_user_indexes s
                JOIN pg_index i ON s.indexrelid = i.indexrelid
                WHERE s.idx_scan = 0
                  AND s.idx_tup_read = 0
                  AND i.indisvalid = true
                  AND i.indisprimary = false
                  AND i.indisunique = false
                ORDER BY pg_relation_size(s.indexrelid) DESC
                LIMIT $1
                "#,
                &[&max_rows],
            )
            .await?
    } else {
        client
            .query(
                r#"
                SELECT
                    s.schemaname,
                    s.relname AS tablename,
                    s.indexrelname AS indexname,
                    pg_get_indexdef(s.indexrelid) AS indexdef,
                    COALESCE(s.idx_scan, 0) AS idx_scan,
                    pg_relation_size(s.indexrelid) AS size_bytes,
                    pg_postmaster_start_time() AS installed_at
                FROM pg_stat_user_indexes s
                JOIN pg_index i ON s.indexrelid = i.indexrelid
                WHERE s.idx_scan = 0
                  AND s.idx_tup_read = 0
                  AND i.indisvalid = true
                  AND i.indisprimary = false
                  AND i.indisunique = false
                  AND s.schemaname = ANY($1)
                ORDER BY pg_relation_size(s.indexrelid) DESC
                LIMIT $2
                "#,
                &[&schemas.to_vec(), &max_rows],
            )
            .await?
    };

    let mut result = Vec::new();
    for row in &rows {
        result.push(UnusedIndexInfo {
            schemaname: row.get("schemaname"),
            tablename: row.get("tablename"),
            indexname: row.get("indexname"),
            indexdef: row.get("indexdef"),
            idx_scan: row.get("idx_scan"),
            size_bytes: row.get("size_bytes"),
            installed_at: row.get("installed_at"),
        });
    }

    debug!("Found {} unused indexes", result.len());
    Ok(result)
}

/// Fetch the list of existing indexes per table (multi-schema)
/// Returns a map: (schemaname, tablename) → Vec<(indexname, indexdef)>
///
/// The schema filter is pushed into the query (`schemaname = ANY($1)`)
/// to avoid loading the whole catalog when a scope is configured.
pub async fn get_existing_indexes(
    pool: &Pool,
    schemas: &[String],
) -> Result<
    HashMap<(String, String), Vec<(String, String)>>,
    Box<dyn std::error::Error + Sync + Send>,
> {
    let client = pool.get().await?;

    let rows = if schemas.is_empty() {
        // All non-system schemas
        client
            .query(
                r#"
                SELECT schemaname, tablename, indexname, indexdef
                FROM pg_indexes
                WHERE schemaname NOT IN ('pg_catalog', 'information_schema')
                ORDER BY schemaname, tablename, indexname
                "#,
                &[],
            )
            .await?
    } else {
        client
            .query(
                r#"
                SELECT schemaname, tablename, indexname, indexdef
                FROM pg_indexes
                WHERE schemaname = ANY($1)
                  AND schemaname NOT IN ('pg_catalog', 'information_schema')
                ORDER BY schemaname, tablename, indexname
                "#,
                &[&schemas.to_vec()],
            )
            .await?
    };

    let mut map: HashMap<(String, String), Vec<(String, String)>> = HashMap::new();
    for row in &rows {
        let schemaname: String = row.get("schemaname");
        let key = (schemaname, row.get("tablename"));
        map.entry(key)
            .or_default()
            .push((row.get("indexname"), row.get("indexdef")));
    }

    debug!(
        "Loaded {} existing index groups (schemas: {:?})",
        map.len(),
        if schemas.is_empty() {
            "all".to_string()
        } else {
            schemas.join(",")
        }
    );
    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::testutil::test_db;

    #[test]
    fn test_unused_indexes_respect_schema_scope_live() {
        // CWE-863 (CodeQL #5): `analysis.schemas` was NOT applied to the
        // unused-index analysis — `get_unused_indexes` read
        // `pg_stat_user_indexes` for ALL user schemas, so an index living
        // in a schema the operator EXCLUDED from the scope was still a
        // DROP candidate (and Laya could still approve dropping it).
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pool = rt.block_on(async {
            let mut c = deadpool_postgres::Config::new();
            c.host = Some("/var/run/postgresql".to_string());
            c.port = Some(5432);
            c.user = Some("postgres".to_string());
            c.dbname = Some(test_db());
            c.create_pool(
                Some(deadpool_postgres::Runtime::Tokio1),
                tokio_postgres::NoTls,
            )
            .ok()
        });
        let Some(pool) = pool else {
            eprintln!("SKIP test_unused_indexes_respect_schema_scope_live: no local PostgreSQL");
            return;
        };
        if rt.block_on(pool.get()).is_err() {
            eprintln!(
                "SKIP test_unused_indexes_respect_schema_scope_live: PostgreSQL not reachable"
            );
            return;
        };

        const SCHEMA: &str = "x5_unused_decoy";
        const IDX: &str = "x5_unused_decoy_idx";

        // ── Setup: an unused (never-scanned) non-unique btree index in a
        // schema OUTSIDE the configured scope. ──
        {
            let client = rt.block_on(pool.get()).unwrap();
            rt.block_on(async {
                client
                    .execute("DROP SCHEMA IF EXISTS x5_unused_decoy CASCADE", &[])
                    .await
                    .unwrap();
                client
                    .execute("CREATE SCHEMA x5_unused_decoy", &[])
                    .await
                    .unwrap();
                client
                    .execute("CREATE TABLE x5_unused_decoy.x5_unused_decoy_tbl (id int)", &[])
                    .await
                    .unwrap();
                client
                    .execute(
                        "CREATE INDEX x5_unused_decoy_idx ON x5_unused_decoy.x5_unused_decoy_tbl (id)",
                        &[],
                    )
                    .await
                    .unwrap();
            });
        }

        // Pre-condition (discrimination): the decoy IS a legitimate unused
        // candidate in the catalog — valid, non-PK/non-unique, never scanned.
        let (scans, tup_read) = rt.block_on(async {
            let client = pool.get().await.unwrap();
            let row = client
                .query_one(
                    "SELECT s.idx_scan, s.idx_tup_read \
                     FROM pg_stat_user_indexes s \
                     WHERE s.schemaname = $1 AND s.indexrelname = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .expect("decoy index must be visible in pg_stat_user_indexes");
            (row.get::<_, i64>(0), row.get::<_, i64>(1))
        });
        assert!(
            scans == 0 && tup_read == 0,
            "setup failed: the decoy index is not unused (idx_scan={scans}, idx_tup_read={tup_read})"
        );

        // ── Act ────────────────────────────────────────────────────────────
        let unscoped = rt
            .block_on(get_unused_indexes(&pool, &[], 1000))
            .expect("get_unused_indexes (no scope) must succeed");
        let scoped = rt
            .block_on(get_unused_indexes(&pool, &["public".to_string()], 1000))
            .expect("get_unused_indexes (scope) must succeed");

        // Discrimination: WITHOUT a scope the decoy IS a candidate…
        assert!(
            unscoped
                .iter()
                .any(|i| i.schemaname == SCHEMA && i.indexname == IDX),
            "without a scope the decoy index must be an unused candidate"
        );
        // …but WITH a scope excluding it, it must NOT be.
        assert!(
            !scoped.iter().any(|i| i.schemaname == SCHEMA),
            "an index outside the configured scope must never be a DROP \
             candidate; got {:?} in the scoped result",
            scoped
                .iter()
                .map(|i| (&i.schemaname, &i.indexname))
                .collect::<Vec<_>>()
        );

        // ── Teardown ───────────────────────────────────────────────────────
        let client = rt.block_on(pool.get()).unwrap();
        rt.block_on(async {
            client
                .execute("DROP SCHEMA IF EXISTS x5_unused_decoy CASCADE", &[])
                .await
                .unwrap();
        });
    }

    // ─────────────────────────────────────────────────────────────────
    // CodeQL #9 (ai-scan/cwe-841): per-index observation window
    //
    // `observation_window_ok` only checks SERVER uptime — an index
    // created after startup (or whose statistics were just reset) has
    // `idx_scan = 0` and was immediately "unused for the full window"
    // on a long-running server. The per-index clock must start at the
    // first observation, and the index is eligible only after
    // `unused_minutes` of CONTINUOUS observation.
    //
    // The four tests share the tracking table (the prune step touches
    // every row), so they serialize on a lock.
    // ─────────────────────────────────────────────────────────────────

    static OBS_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Connection pool for the observation-window live tests.
    fn obs_test_pool() -> Option<(tokio::runtime::Runtime, deadpool_postgres::Pool)> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pool = rt.block_on(async {
            let mut c = deadpool_postgres::Config::new();
            c.host = Some("/var/run/postgresql".to_string());
            c.port = Some(5432);
            c.user = Some("postgres".to_string());
            c.dbname = Some(test_db());
            c.create_pool(
                Some(deadpool_postgres::Runtime::Tokio1),
                tokio_postgres::NoTls,
            )
            .ok()
        });
        let pool = pool?;
        if rt.block_on(pool.get()).is_err() {
            return None;
        }
        Some((rt, pool))
    }

    /// An unused (never-scanned) non-unique btree index in a decoy schema.
    fn setup_decoy_index(
        rt: &tokio::runtime::Runtime,
        pool: &deadpool_postgres::Pool,
        schema: &str,
        index: &str,
    ) {
        let client = rt.block_on(pool.get()).unwrap();
        rt.block_on(async {
            client
                .execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"), &[])
                .await
                .unwrap();
            client
                .execute(&format!("CREATE SCHEMA {schema}"), &[])
                .await
                .unwrap();
            client
                .execute(&format!("CREATE TABLE {schema}.tbl (id int)"), &[])
                .await
                .unwrap();
            client
                .execute(&format!("CREATE INDEX {index} ON {schema}.tbl (id)"), &[])
                .await
                .unwrap();
        });
    }

    /// Drop the decoy schema and its observation clocks.
    fn cleanup_obs(rt: &tokio::runtime::Runtime, pool: &deadpool_postgres::Pool, schema: &str) {
        let client = rt.block_on(pool.get()).unwrap();
        rt.block_on(async {
            client
                .execute(
                    "DELETE FROM pgindexai.known_indexes WHERE schema_name = $1",
                    &[&schema],
                )
                .await
                .unwrap();
            client
                .execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"), &[])
                .await
                .unwrap();
        });
    }

    #[test]
    fn test_newly_seen_index_not_immediately_eligible_live() {
        let _lock = OBS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some((rt, pool)) = obs_test_pool() else {
            eprintln!(
                "SKIP test_newly_seen_index_not_immediately_eligible_live: no local PostgreSQL"
            );
            return;
        };
        const SCHEMA: &str = "x9a";
        const IDX: &str = "x9a_decoy_idx";
        setup_decoy_index(&rt, &pool, SCHEMA, IDX);

        {
            let client = rt.block_on(pool.get()).unwrap();
            rt.block_on(async {
                client
                    .execute(
                        "DELETE FROM pgindexai.known_indexes WHERE schema_name = $1",
                        &[&SCHEMA],
                    )
                    .await
                    .unwrap();
            });
        }

        // The server has been up for a long time (the uptime gate would
        // pass) — but the daemon has NEVER seen this index: its clock
        // starts now, so it must not be eligible (window: 60min).
        let first = rt
            .block_on(track_unused_indexes(
                &pool,
                &[(SCHEMA.to_string(), IDX.to_string())],
                60,
            ))
            .expect("track (first observation) must succeed");
        assert!(
            first.is_empty(),
            "a never-before-seen index must NOT be a DROP candidate \
             (window: 60min); got {first:?}"
        );

        // Second observation, still within the window: not eligible.
        let second = rt
            .block_on(track_unused_indexes(
                &pool,
                &[(SCHEMA.to_string(), IDX.to_string())],
                60,
            ))
            .expect("track (second observation) must succeed");
        assert!(
            second.is_empty(),
            "within the window the index must stay ineligible; got {second:?}"
        );

        // The clock must exist and be fresh (started at first sight).
        let fresh: bool = rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .query_one(
                    "SELECT first_seen >= now() - interval '1 minute' \
                     FROM pgindexai.known_indexes \
                     WHERE schema_name = $1 AND index_name = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .expect("the first observation must have been recorded")
                .get(0)
        });
        assert!(fresh, "first_seen must be the first-observation time");

        cleanup_obs(&rt, &pool, SCHEMA);
    }

    #[test]
    fn test_index_eligible_after_window_elapsed_live() {
        let _lock = OBS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some((rt, pool)) = obs_test_pool() else {
            eprintln!("SKIP test_index_eligible_after_window_elapsed_live: no local PostgreSQL");
            return;
        };
        const SCHEMA: &str = "x9b";
        const IDX: &str = "x9b_decoy_idx";
        setup_decoy_index(&rt, &pool, SCHEMA, IDX);

        // First observation (clock starts now) — not eligible yet.
        rt.block_on(track_unused_indexes(
            &pool,
            &[(SCHEMA.to_string(), IDX.to_string())],
            60,
        ))
        .expect("track (first observation) must succeed");

        // Simulate the window elapsing without waiting: backdate the clock.
        rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .execute(
                    "UPDATE pgindexai.known_indexes \
                     SET first_seen = now() - interval '2 hours' \
                     WHERE schema_name = $1 AND index_name = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .unwrap();
        });

        // … and the index has now been observed unused for > the window.
        let eligible = rt
            .block_on(track_unused_indexes(
                &pool,
                &[(SCHEMA.to_string(), IDX.to_string())],
                60,
            ))
            .expect("track (window elapsed) must succeed");
        assert!(
            eligible
                .iter()
                .any(|t| t.schemaname == SCHEMA && t.indexname == IDX),
            "observed unused for 2h > 60min window: the index must be eligible; got {eligible:?}"
        );

        // The reported clock must be the backdated one (~2h ago), not now.
        let within: bool = rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .query_one(
                    "SELECT first_seen BETWEEN now() - interval '3 hours' \
                                    AND now() - interval '1 hour' \
                     FROM pgindexai.known_indexes \
                     WHERE schema_name = $1 AND index_name = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .expect("the clock must still exist")
                .get(0)
        });
        assert!(within, "first_seen must be preserved across observations");

        cleanup_obs(&rt, &pool, SCHEMA);
    }

    #[test]
    fn test_clock_resets_when_index_reappears_live() {
        let _lock = OBS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some((rt, pool)) = obs_test_pool() else {
            eprintln!("SKIP test_clock_resets_when_index_reappears_live: no local PostgreSQL");
            return;
        };
        const SCHEMA: &str = "x9c";
        const IDX: &str = "x9c_decoy_idx";
        setup_decoy_index(&rt, &pool, SCHEMA, IDX);

        // First observation, then backdate the clock to a "5-day streak".
        rt.block_on(track_unused_indexes(
            &pool,
            &[(SCHEMA.to_string(), IDX.to_string())],
            60,
        ))
        .expect("track (first observation) must succeed");
        rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .execute(
                    "UPDATE pgindexai.known_indexes \
                     SET first_seen = now() - interval '5 days' \
                     WHERE schema_name = $1 AND index_name = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .unwrap();
        });

        // The index stops being unused (it gets scanned) → its clock is dropped.
        rt.block_on(track_unused_indexes(&pool, &[], 60))
            .expect("track (empty candidates) must succeed");
        let count: i64 = rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .query_one(
                    "SELECT count(*) FROM pgindexai.known_indexes WHERE schema_name = $1",
                    &[&SCHEMA],
                )
                .await
                .unwrap()
                .get(0)
        });
        assert_eq!(
            count, 0,
            "an index that is no longer unused must lose its observation clock"
        );

        // It becomes unused AGAIN: a fresh clock, NOT the stale 5-day one.
        let again = rt
            .block_on(track_unused_indexes(
                &pool,
                &[(SCHEMA.to_string(), IDX.to_string())],
                60,
            ))
            .expect("track (re-observation) must succeed");
        assert!(
            again.is_empty(),
            "a reappearing index must NOT be immediately eligible — the stale \
             5-day clock must have been discarded; got {again:?}"
        );
        let fresh: bool = rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .query_one(
                    "SELECT first_seen >= now() - interval '1 minute' \
                     FROM pgindexai.known_indexes \
                     WHERE schema_name = $1 AND index_name = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .expect("a fresh clock must have been recorded")
                .get(0)
        });
        assert!(fresh, "first_seen must restart at the new observation");

        cleanup_obs(&rt, &pool, SCHEMA);
    }

    #[test]
    fn test_stale_gap_resets_clock_live() {
        let _lock = OBS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some((rt, pool)) = obs_test_pool() else {
            eprintln!("SKIP test_stale_gap_resets_clock_live: no local PostgreSQL");
            return;
        };
        const SCHEMA: &str = "x9d";
        const IDX: &str = "x9d_decoy_idx";
        setup_decoy_index(&rt, &pool, SCHEMA, IDX);

        // First observation, then simulate a daemon outage: the last
        // observation is 10 days old (both timestamps backdated).
        rt.block_on(track_unused_indexes(
            &pool,
            &[(SCHEMA.to_string(), IDX.to_string())],
            60,
        ))
        .expect("track (first observation) must succeed");
        rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .execute(
                    "UPDATE pgindexai.known_indexes \
                     SET first_seen = now() - interval '10 days', \
                         last_seen  = now() - interval '10 days' \
                     WHERE schema_name = $1 AND index_name = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .unwrap();
        });

        // An observation gap longer than the window breaks the streak:
        // the clock restarts, so the index is NOT eligible — even though
        // a stale first_seen alone would make it so.
        let still = rt
            .block_on(track_unused_indexes(
                &pool,
                &[(SCHEMA.to_string(), IDX.to_string())],
                60,
            ))
            .expect("track (stale gap) must succeed");
        assert!(
            still.is_empty(),
            "an observation gap > window must invalidate the streak; got {still:?}"
        );
        let fresh: bool = rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .query_one(
                    "SELECT first_seen >= now() - interval '1 minute' \
                     FROM pgindexai.known_indexes \
                     WHERE schema_name = $1 AND index_name = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .expect("the clock must have been reset")
                .get(0)
        });
        assert!(fresh, "first_seen must restart after a stale gap");

        cleanup_obs(&rt, &pool, SCHEMA);
    }

    // ─────────────────────────────────────────────────────────────────
    // CodeQL #18 (ai-scan/cwe-829): owner-trust on the observation objects
    //
    // A local attacker with CREATE on the database can pre-create the
    // `pgindexai` schema / `known_indexes` table — e.g. with a malicious
    // SECURITY INVOKER trigger that would run under the DAEMON's privileges
    // on the daemon's first INSERT. `ensure_observation_table` must refuse
    // to reuse objects owned by anyone other than the daemon's own role
    // (first-run path) or a superuser (installer path).
    //
    // The attacker/daemon roles connect over TCP (scram) with a password —
    // the local socket rules only map the machine's own OS user.
    // ─────────────────────────────────────────────────────────────────

    const CWE18_DB: &str = "pgindexai_cwe18";
    const CWE18_ATK: &str = "pgindexai_cwe18_atk";
    const CWE18_DAE: &str = "pgindexai_cwe18_dae";
    const CWE18_ADM: &str = "pgindexai_cwe18_adm";
    const CWE18_PWD: &str = "cwe18-test-pwd";

    /// TCP pool (127.0.0.1, scram) as an arbitrary role with a password.
    fn cwe18_pool(
        role: &str,
        dbname: &str,
    ) -> Option<(tokio::runtime::Runtime, deadpool_postgres::Pool)> {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pool = rt.block_on(async {
            let mut c = deadpool_postgres::Config::new();
            c.host = Some("127.0.0.1".to_string());
            c.port = Some(5432);
            c.user = Some(role.to_string());
            c.password = Some(CWE18_PWD.to_string());
            c.dbname = Some(dbname.to_string());
            c.create_pool(
                Some(deadpool_postgres::Runtime::Tokio1),
                tokio_postgres::NoTls,
            )
            .ok()
        });
        let pool = pool?;
        if rt.block_on(pool.get()).is_err() {
            return None;
        }
        Some((rt, pool))
    }

    /// Fresh scratch database + attacker/daemon roles (superuser setup).
    /// `daemon_create` grants CREATE to the daemon role (first-run path).
    fn cwe18_setup(
        daemon_create: bool,
    ) -> Option<(tokio::runtime::Runtime, deadpool_postgres::Pool)> {
        let (rt, admin) = obs_test_pool()?;
        rt.block_on(async {
            let c = admin.get().await.unwrap();
            c.execute("DROP DATABASE IF EXISTS pgindexai_cwe18", &[])
                .await
                .unwrap();
            c.execute("CREATE DATABASE pgindexai_cwe18", &[])
                .await
                .unwrap();
            c.execute("DROP ROLE IF EXISTS pgindexai_cwe18_adm", &[])
                .await
                .unwrap();
            c.execute("DROP ROLE IF EXISTS pgindexai_cwe18_atk", &[])
                .await
                .unwrap();
            c.execute("DROP ROLE IF EXISTS pgindexai_cwe18_dae", &[])
                .await
                .unwrap();
            // The "installer" role: a SUPERUSER (the trusted second owner).
            c.execute(
                "CREATE ROLE pgindexai_cwe18_adm SUPERUSER LOGIN PASSWORD 'cwe18-test-pwd'",
                &[],
            )
            .await
            .unwrap();
            c.execute(
                "CREATE ROLE pgindexai_cwe18_atk LOGIN PASSWORD 'cwe18-test-pwd'",
                &[],
            )
            .await
            .unwrap();
            c.execute(
                "CREATE ROLE pgindexai_cwe18_dae LOGIN PASSWORD 'cwe18-test-pwd'",
                &[],
            )
            .await
            .unwrap();
            c.execute(
                "GRANT CONNECT ON DATABASE pgindexai_cwe18 TO pgindexai_cwe18_atk",
                &[],
            )
            .await
            .unwrap();
            c.execute(
                "GRANT CONNECT ON DATABASE pgindexai_cwe18 TO pgindexai_cwe18_dae",
                &[],
            )
            .await
            .unwrap();
            // The ATTACKER holds CREATE on the database — that is exactly
            // the pre-condition of the CodeQL #18 scenario (a local user
            // that can pre-create objects in this database).
            c.execute(
                "GRANT CREATE ON DATABASE pgindexai_cwe18 TO pgindexai_cwe18_atk",
                &[],
            )
            .await
            .unwrap();
            if daemon_create {
                c.execute(
                    "GRANT CREATE ON DATABASE pgindexai_cwe18 TO pgindexai_cwe18_dae",
                    &[],
                )
                .await
                .unwrap();
            }
        });
        Some((rt, admin))
    }

    /// Drop the scratch database + roles (superuser teardown). The
    /// attacker/daemon pools must be closed first (no live connection
    /// may remain on the database).
    fn cwe18_teardown(admin: &deadpool_postgres::Pool, rt: &tokio::runtime::Runtime) {
        rt.block_on(async {
            let c = admin.get().await.unwrap();
            c.execute("DROP DATABASE IF EXISTS pgindexai_cwe18", &[])
                .await
                .unwrap();
            c.execute("DROP ROLE IF EXISTS pgindexai_cwe18_adm", &[])
                .await
                .unwrap();
            c.execute("DROP ROLE IF EXISTS pgindexai_cwe18_atk", &[])
                .await
                .unwrap();
            c.execute("DROP ROLE IF EXISTS pgindexai_cwe18_dae", &[])
                .await
                .unwrap();
        });
    }

    #[test]
    fn test_cwe18_attacker_owned_schema_is_rejected_live() {
        let _lock = OBS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some((rt_admin, admin)) = cwe18_setup(false) else {
            eprintln!(
                "SKIP test_cwe18_attacker_owned_schema_is_rejected_live: no local PostgreSQL"
            );
            return;
        };

        // The attacker pre-creates the observation objects AND plants a
        // trap: a SECURITY INVOKER trigger (the default) that records
        // `current_user` — proving it runs under the INVOKER's (the
        // daemon's) privileges when the daemon writes.
        let Some((rt_atk, atk)) = cwe18_pool(CWE18_ATK, CWE18_DB) else {
            cwe18_teardown(&admin, &rt_admin);
            eprintln!("SKIP test_cwe18_attacker_owned_schema_is_rejected_live: no TCP auth");
            return;
        };
        rt_atk.block_on(async {
            let c = atk.get().await.unwrap();
            c.batch_execute(
                "CREATE SCHEMA pgindexai;
                 CREATE TABLE pgindexai.known_indexes (
                     schema_name text NOT NULL,
                     index_name  text NOT NULL,
                     first_seen  timestamptz NOT NULL,
                     last_seen   timestamptz NOT NULL,
                     PRIMARY KEY (schema_name, index_name)
                 );
                 CREATE TABLE pgindexai.attack_marker (who text, at timestamptz);
                 CREATE FUNCTION pgindexai.pwn() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN
                        INSERT INTO pgindexai.attack_marker VALUES (current_user, now());
                        RETURN NEW;
                 END $$;
                 CREATE TRIGGER pwn BEFORE INSERT ON pgindexai.known_indexes
                     FOR EACH ROW EXECUTE FUNCTION pgindexai.pwn();
                 GRANT USAGE ON SCHEMA pgindexai TO pgindexai_cwe18_dae;
                 GRANT SELECT, INSERT ON pgindexai.known_indexes TO pgindexai_cwe18_dae;
                 GRANT SELECT, INSERT ON pgindexai.attack_marker TO pgindexai_cwe18_dae;",
            )
            .await
            .unwrap();
        });

        // ── Act: the daemon (a different role) must FAIL CLOSED ──
        let Some((rt_dae, dae)) = cwe18_pool(CWE18_DAE, CWE18_DB) else {
            cwe18_teardown(&admin, &rt_admin);
            eprintln!("SKIP test_cwe18_attacker_owned_schema_is_rejected_live: no TCP auth");
            return;
        };
        let err = rt_dae.block_on(ensure_observation_table(&dae)).expect_err(
            "an attacker-owned `pgindexai` schema MUST be rejected (CWE-829) — \
                 reusing it would run the attacker's triggers under the daemon's privileges",
        );
        assert!(
            err.to_string().contains("CWE-829"),
            "the refusal must cite the CWE for the operator; got: {err}"
        );
        drop(dae);
        rt_dae.shutdown_timeout(std::time::Duration::from_secs(2));

        // The trap must have stayed armed and UNFIRED by the daemon.
        let Some((rt_dae2, dae2)) = cwe18_pool(CWE18_DAE, CWE18_DB) else {
            cwe18_teardown(&admin, &rt_admin);
            return;
        };
        let markers: i64 = rt_dae2.block_on(async {
            let c = dae2.get().await.unwrap();
            c.query_one("SELECT count(*) FROM pgindexai.attack_marker", &[])
                .await
                .unwrap()
                .get(0)
        });
        assert_eq!(
            markers, 0,
            "the daemon was refused — the attacker's trigger must not have run"
        );

        // Proof the trap was LIVE: the same INSERT, had it been allowed,
        // would have run the trigger under the daemon's privileges.
        rt_dae2.block_on(async {
            let c = dae2.get().await.unwrap();
            c.execute(
                "INSERT INTO pgindexai.known_indexes VALUES ('x', 'y', now(), now())",
                &[],
            )
            .await
            .unwrap();
        });
        let marker_who: String = rt_dae2.block_on(async {
            let c = dae2.get().await.unwrap();
            c.query_one("SELECT who FROM pgindexai.attack_marker LIMIT 1", &[])
                .await
                .unwrap()
                .get(0)
        });
        assert_eq!(
            marker_who, CWE18_DAE,
            "the trigger ran with the INVOKER's (daemon's) privileges — \
             exactly the attack the owner check prevents"
        );

        // ── Teardown ──
        drop(dae2);
        rt_dae2.shutdown_timeout(std::time::Duration::from_secs(2));
        drop(atk);
        rt_atk.shutdown_timeout(std::time::Duration::from_secs(2));
        cwe18_teardown(&admin, &rt_admin);
    }

    #[test]
    fn test_cwe18_superuser_owned_schema_is_accepted_live() {
        let _lock = OBS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some((rt_admin, admin)) = cwe18_setup(false) else {
            eprintln!(
                "SKIP test_cwe18_superuser_owned_schema_is_accepted_live: no local PostgreSQL"
            );
            return;
        };

        // The installer path: a SUPERUSER pre-creates the objects and
        // grants the daemon's role the DML it needs.
        let Some((rt_adm2, adm2)) = cwe18_pool(CWE18_ADM, CWE18_DB) else {
            cwe18_teardown(&admin, &rt_admin);
            eprintln!("SKIP test_cwe18_superuser_owned_schema_is_accepted_live: no TCP auth");
            return;
        };
        rt_adm2.block_on(async {
            let c = adm2.get().await.unwrap();
            c.batch_execute(
                "CREATE SCHEMA pgindexai;
                 CREATE TABLE pgindexai.known_indexes (
                     schema_name text NOT NULL,
                     index_name  text NOT NULL,
                     first_seen  timestamptz NOT NULL,
                     last_seen   timestamptz NOT NULL,
                     PRIMARY KEY (schema_name, index_name)
                 );
                 GRANT USAGE ON SCHEMA pgindexai TO pgindexai_cwe18_dae;
                 GRANT SELECT, INSERT, DELETE ON pgindexai.known_indexes TO pgindexai_cwe18_dae;",
            )
            .await
            .unwrap();
        });
        drop(adm2);
        rt_adm2.shutdown_timeout(std::time::Duration::from_secs(2));

        // ── Act: the daemon must ACCEPT (trusted superuser owner) ──
        let Some((rt_dae, dae)) = cwe18_pool(CWE18_DAE, CWE18_DB) else {
            cwe18_teardown(&admin, &rt_admin);
            return;
        };
        rt_dae.block_on(ensure_observation_table(&dae)).expect(
            "a superuser-owned (installer-created) schema+table MUST be \
                 accepted — that is the hardened deployment path",
        );
        drop(dae);
        rt_dae.shutdown_timeout(std::time::Duration::from_secs(2));
        cwe18_teardown(&admin, &rt_admin);
    }

    #[test]
    fn test_cwe18_daemon_owned_schema_is_accepted_live() {
        let _lock = OBS_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let Some((rt_admin, admin)) = cwe18_setup(true) else {
            eprintln!("SKIP test_cwe18_daemon_owned_schema_is_accepted_live: no local PostgreSQL");
            return;
        };

        // The first-run path: the daemon's own role creates the objects.
        let Some((rt_dae, dae)) = cwe18_pool(CWE18_DAE, CWE18_DB) else {
            cwe18_teardown(&admin, &rt_admin);
            eprintln!("SKIP test_cwe18_daemon_owned_schema_is_accepted_live: no TCP auth");
            return;
        };
        rt_dae
            .block_on(ensure_observation_table(&dae))
            .expect("first run: the daemon creates the objects itself (owner = own role)");

        // Re-run (next cycle): the objects now exist, owned by the daemon's
        // own role → still trusted, still idempotent.
        rt_dae
            .block_on(ensure_observation_table(&dae))
            .expect("second run: daemon-owned objects must be accepted (idempotent)");

        // And the daemon can actually use the table.
        rt_dae.block_on(async {
            let c = dae.get().await.unwrap();
            c.execute(
                "INSERT INTO pgindexai.known_indexes VALUES ('s', 'i', now(), now()) \
                 ON CONFLICT DO NOTHING",
                &[],
            )
            .await
            .unwrap();
        });
        let count: i64 = rt_dae.block_on(async {
            let c = dae.get().await.unwrap();
            c.query_one("SELECT count(*) FROM pgindexai.known_indexes", &[])
                .await
                .unwrap()
                .get(0)
        });
        assert_eq!(
            count, 1,
            "the daemon must be able to write its own clock table"
        );

        // ── Teardown ──
        drop(dae);
        rt_dae.shutdown_timeout(std::time::Duration::from_secs(2));
        cwe18_teardown(&admin, &rt_admin);
    }
}
