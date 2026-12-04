use deadpool_postgres::Pool;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use tokio_postgres::types::{ToSql, Type};
use tracing::{debug, warn};

// ─────────────────────────────────────────────
// Analysis result types
// ─────────────────────────────────────────────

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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FragmentationInfo {
    pub schemaname: String,
    pub tablename: String,
    pub indexname: String,
    pub relpages: i64,
    /// Measured B-tree leaf page fill (0..1), from pgstattuple's
    /// `pgstatindex().avg_leaf_density` (leaf byte-fill, source-verified;
    /// returned by the extension as a percent 0..100 — normalized here).
    /// `None` when pgstattuple is unavailable, the index is below the
    /// measurement cost threshold, or the probe failed — in that case
    /// the score rests on the legacy heuristic alone.
    pub leaf_density: Option<f64>,
    pub fragmentation_pct: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MissingSargableIndex {
    pub schemaname: String,
    pub tablename: String,
    pub query_text: String,
    pub call_count: i64,
    pub mean_exec_time_ms: f64,
    pub min_exec_time_ms: f64,
    pub max_exec_time_ms: f64,
    pub sargable_columns: Vec<SargableColumn>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SargableColumn {
    pub column_name: String,
    /// Actual PostgreSQL type (e.g. "integer", "jsonb", "text[]", "int4range") —
    /// the real type name from `format_type(atttypid, atttypmod)` (not the
    /// lossy `information_schema.data_type`, which reports "ARRAY" /
    /// "USER-DEFINED" for arrays and extension types).
    pub column_type: String,
    pub is_nullable: bool,
    pub null_frac: f64,
    /// Density bucket (e.g. "int4", "varchar", "timestamptz", "default")
    pub density_bucket: String,
    /// The predicate operator that matched this column. Comparison
    /// operators (`=`, `>`, `<`, `>=`, `<=`) are bucketed as `"btree"`;
    /// the rest keep a distinct token: `"IN"`, `"BETWEEN"`, `"LIKE"`,
    /// `"IS NULL"`, `"IS NOT NULL"` (classic B-tree SARGable), or one of
    /// the GIN/GIST-family tokens (see `gin_gist_op_token`): `"@"`,
    /// `"@@"`, `"&&"`, `"?"`, `"?&"`, `"?|"` or `"@?"`.
    /// The NULL predicates keep their polarity (`"IS NULL"` ≠
    /// `"IS NOT NULL"`): the planner's choice and the ideal index variant
    /// depend on it — see `null_predicate_plan`.
    pub matched_operator: String,
    /// Resolved index access method: "btree" | "gin" | "gist".
    /// Computed from (matched_operator, column_type) after type enrichment;
    /// stays "btree" while the type is unknown (conservative).
    pub index_method: String,
}

/// Cardinality of a table (to estimate the size of a future index)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableCardinality {
    pub reltuples: f64,
    pub relpages: i64,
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

/// Maps a measured B-tree leaf fill (0..1) to a fragmentation score (0..1).
///
/// Empirically calibrated anchors (PostgreSQL 16 / pgstattuple 1.5,
/// measured on real databases, fresh builds of 100k–250k rows):
///   * healthy index: ~90 % leaf fill (measured 89.80, 89.83, 89.92, 90.05);
///   * worst case (50 % of the rows churned, then VACUUM): ~45 % leaf fill —
///     the index is roughly TWICE the size of the healthy one, and REINDEX
///     reclaims about half the space (measured 45.06 % on a clean table).
///
/// `score = clamp((0.90 − d) / 0.45, 0, 1)`: a healthy index (~90 %) scores
/// ≈ 0, an index at the 45 % anchor scores 1.0, and in between the score
/// is linear (e.g. 67.5 % fill → 0.5).
pub fn bloat_score_from_leaf_density(d: f64) -> f64 {
    const HEALTHY_FILL: f64 = 0.90;
    const WORST_FILL: f64 = 0.45;
    if !d.is_finite() {
        return 0.0;
    }
    let d = d.clamp(0.0, 1.0);
    ((HEALTHY_FILL - d) / (HEALTHY_FILL - WORST_FILL)).clamp(0.0, 1.0)
}

/// Legacy (catalog-based) fragmentation score (0..1):
/// dead-tuples ratio × 0.5 + unanalyzed-modifications ratio × 0.3
/// + a 0.2 bonus when the index is large (> 100 pages) and never scanned.
///
/// **Single source of truth** for this weighting: used by BOTH the initial
/// analysis (`get_fragmented_indexes`) and the post-REINDEX re-validation
/// (`Analyzer::get_index_fragmentation`). Keeping the weights in one place
/// guarantees the two stay in sync — if one drifts, the re-validation
/// would contradict the original decision.
pub fn legacy_frag_score(dead_ratio: f64, mod_ratio: f64, idx_scan: i64, relpages: i64) -> f64 {
    let mut score = dead_ratio * 0.5 + mod_ratio * 0.3;
    if idx_scan == 0 && relpages > 100 {
        score += 0.2;
    }
    score
}

/// CWE-426 (Untrusted Search Path) guard — resolve the schema an extension
/// is ACTUALLY installed in, from `pg_extension` + `pg_namespace`.
///
/// Both are `pg_catalog` tables: `pg_catalog` is always searched first,
/// regardless of the session `search_path`, so this lookup cannot itself be
/// shadowed. The returned name is validated with `naming::is_simple_identifier`
/// before it may be interpolated into SQL (a catalog name is normally
/// simple, but an exotic quoted name must never be inlined).
///
/// Used to fully qualify references to extension objects (functions and
/// views). An UNQUALIFIED reference (e.g. `pgstatindex(...)` or
/// `FROM pg_stat_statements`) is resolved via the session `search_path` —
/// `"$user", public` for the daemon role — so a role with CREATE privilege
/// on the database could shadow it with its own object in a schema placed
/// BEFORE `public` (the default vector: a schema named after the daemon
/// role), and that object would then be executed / trusted with the daemon's
/// own privileges. Qualifying against the actual installation schema removes
/// the shadowing vector entirely, whatever the session `search_path` is.
///
/// Returns `None` when the extension is not installed in this database.
pub async fn extension_schema(
    client: &deadpool_postgres::Object,
    extname: &str,
) -> Result<Option<String>, Box<dyn std::error::Error + Sync + Send>> {
    let row = client
        .query_opt(
            "SELECT n.nspname \
             FROM pg_catalog.pg_extension e \
             JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = $1",
            &[&extname],
        )
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let nspname: String = row.get("nspname");
    if !crate::naming::is_simple_identifier(&nspname) {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "extension '{extname}': schema name '{nspname}' is not a simple \
                 identifier — refusing to qualify a reference with it"
            ),
        )));
    }
    Ok(Some(nspname))
}

/// Fetch the fragmented B-tree indexes
///
/// Two criteria are combined, final score = `max` of the two:
///
///   1. LEGACY heuristic (works with no extra extension): dead tuples
///      ratio (50 %) + unanalyzed modifications (30 %) + large index never
///      scanned (20 %).
///   2. PHYSICAL bloat (requires `pgstattuple`): the measured leaf page
///      fill from `pgstatindex()` (a full index scan), mapped to a score by
///      `bloat_score_from_leaf_density`.
///
/// Known limitation of the legacy criterion: those statistics are reset by
/// VACUUM / ANALYZE, so the score drops to zero right after autovacuum — a
/// physically bloated index becomes invisible to it. The physical criterion
/// is robust against autovacuum: the free space left behind by VACUUM stays
/// on the leaf pages until a REINDEX.
///
/// `use_index_bloat = false` (or extension missing / probe failure) degrades
/// gracefully to criterion 1 alone — the previous behavior.
///
/// `schemas` is the `analysis.schemas` scope (CWE-863): empty = all
/// non-system schemas (default); non-empty = only these schemas. Without
/// the filter, a bloated index in a schema the operator EXCLUDED would
/// still be a REINDEX candidate. `pg_stat_user_indexes` already excludes
/// system schemas.
pub async fn get_fragmented_indexes(
    pool: &Pool,
    schemas: &[String],
    max_rows: i64,
    use_index_bloat: bool,
) -> Result<Vec<FragmentationInfo>, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;

    let rows = if schemas.is_empty() {
        // All non-system schemas
        client
            .query(
                r#"
                WITH index_info AS (
                    SELECT
                        s.schemaname,
                        pi.indrelid AS table_oid,
                        s.relname AS tablename,
                        s.indexrelname AS indexname,
                        s.indexrelid AS index_oid,
                        pg_relation_size(s.indexrelid) / 8192 AS relpages,
                        COALESCE(s.idx_scan, 0) AS idx_scan
                    FROM pg_stat_user_indexes s
                    JOIN pg_index pi ON s.indexrelid = pi.indexrelid
                    JOIN pg_class pc ON s.indexrelid = pc.oid
                    JOIN pg_am am ON pc.relam = am.oid
                    WHERE am.amname = 'btree'
                      AND pg_relation_size(s.indexrelid) > 0
                ),
                table_stats AS (
                    SELECT
                        c.oid,
                        COALESCE(t.n_live_tup, 0) AS n_live_tup,
                        COALESCE(t.n_dead_tup, 0) AS n_dead_tup,
                        COALESCE(t.n_mod_since_analyze, 0) AS n_mod_since_analyze
                    FROM pg_class c
                    LEFT JOIN pg_stat_user_tables t ON c.oid = t.relid
                )
                SELECT
                    ii.schemaname,
                    ii.tablename,
                    ii.indexname,
                    ii.index_oid,
                    ii.relpages,
                    ii.idx_scan,
                    ts.n_live_tup,
                    ts.n_dead_tup,
                    ts.n_mod_since_analyze
                FROM index_info ii
                LEFT JOIN table_stats ts ON ts.oid = ii.table_oid
                ORDER BY ii.relpages DESC
                LIMIT $1
                "#,
                &[&max_rows],
            )
            .await?
    } else {
        client
            .query(
                r#"
                WITH index_info AS (
                    SELECT
                        s.schemaname,
                        pi.indrelid AS table_oid,
                        s.relname AS tablename,
                        s.indexrelname AS indexname,
                        s.indexrelid AS index_oid,
                        pg_relation_size(s.indexrelid) / 8192 AS relpages,
                        COALESCE(s.idx_scan, 0) AS idx_scan
                    FROM pg_stat_user_indexes s
                    JOIN pg_index pi ON s.indexrelid = pi.indexrelid
                    JOIN pg_class pc ON s.indexrelid = pc.oid
                    JOIN pg_am am ON pc.relam = am.oid
                    WHERE am.amname = 'btree'
                      AND pg_relation_size(s.indexrelid) > 0
                      AND s.schemaname = ANY($1)
                ),
                table_stats AS (
                    SELECT
                        c.oid,
                        COALESCE(t.n_live_tup, 0) AS n_live_tup,
                        COALESCE(t.n_dead_tup, 0) AS n_dead_tup,
                        COALESCE(t.n_mod_since_analyze, 0) AS n_mod_since_analyze
                    FROM pg_class c
                    LEFT JOIN pg_stat_user_tables t ON c.oid = t.relid
                )
                SELECT
                    ii.schemaname,
                    ii.tablename,
                    ii.indexname,
                    ii.index_oid,
                    ii.relpages,
                    ii.idx_scan,
                    ts.n_live_tup,
                    ts.n_dead_tup,
                    ts.n_mod_since_analyze
                FROM index_info ii
                LEFT JOIN table_stats ts ON ts.oid = ii.table_oid
                ORDER BY ii.relpages DESC
                LIMIT $2
                "#,
                &[&schemas.to_vec(), &max_rows],
            )
            .await?
    };

    let mut result = Vec::new();
    // Once a pgstatindex probe fails (extension missing, permissions, ...),
    // stop probing for the rest of the cycle: warn once, do not spam.
    let mut bloat_probe_disabled = false;

    // CWE-426: `pgstatindex` is an EXTENSION function (pgstattuple), not a
    // pg_catalog builtin. Called unqualified, it would be resolved via the
    // session search_path ("$user", public), where an attacker with CREATE
    // privilege could shadow it — its code would then execute with the
    // daemon's privileges. Resolve the extension's actual schema from the
    // catalog and fully qualify the call. Extension absent → the physical
    // criterion is simply skipped (same graceful degradation as a failed
    // probe; the startup check in main.rs reports the absence).
    let pgstattuple_schema = extension_schema(&client, "pgstattuple").await?;

    for row in &rows {
        let relpages: i64 = row.get("relpages");
        let index_oid: u32 = row.get("index_oid"); // pg_stat_user_indexes.indexrelid (oid)
        let n_live_tup: i64 = row.get("n_live_tup");
        let n_dead_tup: i64 = row.get("n_dead_tup");
        let n_mod_since_analyze: i64 = row.get("n_mod_since_analyze");
        let idx_scan: i64 = row.get("idx_scan");

        // ── Criterion A (legacy): catalog statistics ────────────────────
        // Weighting (50/30/20) lives in `legacy_frag_score` — the single
        // source of truth shared with the post-REINDEX re-validation.
        //
        // 1. dead tuples ratio (50%)
        let total_tuples = (n_live_tup + n_dead_tup) as f64;
        let dead_ratio = if total_tuples > 0.0 {
            n_dead_tup as f64 / total_tuples
        } else {
            0.0
        };

        // 2. unanalyzed modifications (30%)
        let mod_ratio = if n_live_tup > 0 {
            (n_mod_since_analyze as f64 / n_live_tup as f64).min(1.0)
        } else {
            0.0
        };

        // 3. large index never scanned (20%) — folded into legacy_frag_score
        let legacy_score = legacy_frag_score(dead_ratio, mod_ratio, idx_scan, relpages);

        // ── Criterion B (physical): measured leaf fill ──────────────────
        // `pgstatindex` performs a FULL INDEX SCAN per call, so we only
        // measure indexes above 100 pages (cost guard). On the first
        // failure we disable probing for the cycle (graceful fallback).
        //
        // NB: the parameter type is declared explicitly (Oid): the OID is
        // passed to the `pgstatindex(regclass)` overload — an untyped $1
        // would resolve to the `pgstatindex(text)` overload and the driver
        // would reject the integer.
        let mut leaf_density: Option<f64> = None;
        if use_index_bloat && !bloat_probe_disabled && relpages > 100 {
            if let Some(schema) = pgstattuple_schema.as_ref() {
                // CWE-426: fully qualified with the catalog-resolved schema
                // (see `extension_schema`) — never via the session search_path.
                let sql = format!(
                    "SELECT ({}.pgstatindex($1::regclass)).avg_leaf_density",
                    schema
                );
                let params = [(&index_oid as &(dyn ToSql + Sync), Type::OID)];
                leaf_density = match client.query_typed_opt(&sql, &params).await {
                    Ok(r) => r
                        .and_then(|r| r.get::<_, Option<f64>>(0))
                        // pgstattuple returns a PERCENT (0..100); normalize to 0..1
                        .map(|d| d / 100.0)
                        .filter(|d| d.is_finite()),
                    Err(e) => {
                        warn!(
                            "pgstattuple probe failed for {}.{}: {e} — physical bloat \
                             detection disabled for this cycle (falling back to the legacy heuristic)",
                            row.get::<_, String>("schemaname"),
                            row.get::<_, String>("indexname"),
                        );
                        bloat_probe_disabled = true;
                        None
                    }
                };
            }
        }

        // Final score: the strongest signal wins (no regression possible —
        // the legacy score alone is the fallback when pgstattuple is absent).
        let bloat_score = leaf_density.map(bloat_score_from_leaf_density);
        let frag_score = bloat_score.map_or(legacy_score, |b| legacy_score.max(b));
        let fragmentation_pct = (frag_score * 100.0).min(100.0);

        result.push(FragmentationInfo {
            schemaname: row.get("schemaname"),
            tablename: row.get("tablename"),
            indexname: row.get("indexname"),
            relpages,
            leaf_density,
            fragmentation_pct,
        });
    }

    debug!(
        "Found {} potentially fragmented btree indexes",
        result.len()
    );
    Ok(result)
}

/// Check whether a column is already covered by an existing index on the
/// table (indexdef parsing, no execution).
///
/// The indexdef is parsed with `sqlparser`: robust against partial-index
/// predicates `WHERE (…)`, expression indexes, `COLLATE`/`ASC`/`DESC`,
/// `INCLUDE (…)`, `WITH (…)`. A bare `Identifier` in the column list counts
/// as coverage; an **expression** column (e.g. `lower(email)`) does NOT
/// cover a bare column (the index serves a different predicate).
///
/// Fallback (indexdef not parseable by sqlparser): the trailing
/// `WHERE …` predicate — which always comes *after* the column list — is
/// stripped before extracting the last parenthesized group.
fn is_column_covered_by_index(indexdef: &str, column_name: &str) -> bool {
    let target = column_name.to_lowercase();

    // ── Primary path: real parsing ─────────────────────────────────────
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    let dialect_ref: &dyn sqlparser::dialect::Dialect = &dialect;
    if let Ok(statements) = sqlparser::parser::Parser::parse_sql(dialect_ref, indexdef) {
        if let Some(sqlparser::ast::Statement::CreateIndex(ci)) = statements.first() {
            return ci.columns.iter().any(|col| {
                matches!(
                    &col.expr,
                    sqlparser::ast::Expr::Identifier(id)
                        if id.value.to_lowercase() == target
                )
            });
        }
    }

    // ── Fallback: string extraction, WHERE clause removed ──────────────
    let stripped = match indexdef.rfind(" WHERE ") {
        Some(pos) => &indexdef[..pos],
        None => indexdef,
    };
    let upper = stripped.to_uppercase();
    if let Some(paren_open) = upper.rfind('(') {
        let inner = &stripped[paren_open + 1..];
        if let Some(paren_close) = inner.find(')') {
            let columns = &inner[..paren_close];
            for col in columns.split(',') {
                let cleaned = col
                    .trim()
                    .trim_matches('"')
                    .trim_matches(|c| c == ' ' || c == '\t');
                // Strip the operator/class (e.g.: col DESC, col COLLATE ...)
                let col_name = cleaned.split_whitespace().next().unwrap_or(cleaned);
                if col_name.to_lowercase() == target {
                    return true;
                }
            }
        }
    }
    false
}

/// Exclusion filter for `pg_stat_statements` SARGable candidates: removes
/// the daemon's own catalog queries and any query on a system schema.
///
/// NB — this is evaluated by PostgreSQL's ARE dialect, not PCRE:
///   - `\y` is the word boundary (`\b` is a LITERAL BACKSPACE — a `\bpg_`
///     filter therefore silently never matched);
///   - `[\s\S]` spans newlines (a plain `.` does not).
const SARGABLE_SYSTEM_QUERY_FILTER: &str = r"^(SELECT|WITH)[\s\S]*\y(pg_|information_schema\.)";

/// `<insufficient privilege>` placeholder: generated by PostgreSQL ITSELF,
/// not by any client tool. `pg_stat_statements` hides the query text (and
/// queryid) of statements executed by ANOTHER role when the viewer is not a
/// superuser and not a member of `pg_read_all_stats` (PG16
/// pg_stat_statements.c: `is_allowed_role =
/// has_privs_of_role(userid, ROLE_PG_READ_ALL_STATS)`); those rows then show
/// the literal placeholder while their call counters remain visible.
/// install.sh grants `pg_read_all_stats` to the daemon role so the full
/// workload is readable; this filter stays as a safety net on
/// misconfigured clusters, where such rows would otherwise occupy the whole
/// candidate budget (observed: 440 rows / 788 k calls on a single cluster)
/// with no analyzable text at all.
const SARGABLE_PLACEHOLDER_INSUFFICIENT_PRIVILEGE: &str = "<insufficient privilege>";

/// Detect SARGable queries with no index covering the filtered column.
///
/// - `min_calls`: minimum number of executions (pg_stat_statements.calls) —
///   applied in the SQL query (no more hardcoded `calls > 10` threshold).
/// - `max_queries`: budget of candidate queries examined (SQL LIMIT).
/// - Exclusions: DDL/DML statements, system-catalog queries, and the
///   `<insufficient privilege>` placeholder (PostgreSQL's own marker for
///   statements whose text the viewer may not read — see
///   SARGABLE_PLACEHOLDER_INSUFFICIENT_PRIVILEGE; without the exclusion it
///   would monopolize the candidate budget on a misconfigured cluster).
///
/// Result grouped by (schema, table): a JOIN query can produce columns
/// attributed to DIFFERENT tables (alias resolution).
pub async fn get_missing_sargable_indexes(
    pool: &Pool,
    schemas: &[String],
    min_calls: i64,
    max_queries: i64,
) -> Result<Vec<MissingSargableIndex>, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;

    // CWE-426: the `pg_stat_statements` view is an EXTENSION object, not a
    // pg_catalog builtin. Referenced unqualified, it would be resolved via
    // the session search_path ("$user", public), where an attacker could
    // replace it with a fabricated view — the daemon would then trust
    // attacker-controlled rows as its workload data and index whatever
    // tables the fake rows point at. Resolve the extension's actual schema
    // from the catalog and fully qualify the reference.
    //
    // Extension absent → error (same semantics as before, when PostgreSQL
    // itself rejected the unknown relation): the daemon should be in
    // DEGRADED mode (main.rs sets that at startup), which skips this
    // detector entirely.
    let pss_schema = extension_schema(&client, "pg_stat_statements")
        .await?
        .ok_or_else(|| {
            Box::new(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "pg_stat_statements extension not found (pg_extension) — \
                 missing-index detection requires it; the daemon should be \
                 in DEGRADED mode",
            ))
        })?;

    let rows = client
        .query(
            &format!(
                r#"
                SELECT
                    s.queryid,
                    s.query,
                    s.calls,
                    s.mean_exec_time,
                    s.min_exec_time,
                    s.max_exec_time,
                    s.rows
                FROM {pss_schema}.pg_stat_statements s
                WHERE s.calls >= $3
                  AND s.query !~* $1
                  AND s.query !~* $2
                  AND s.query <> $5
                  AND s.dbid = (
                      SELECT oid
                      FROM pg_catalog.pg_database
                      WHERE datname = current_database()
                  )
                ORDER BY (s.calls * GREATEST(s.mean_exec_time, 0.1)) DESC
                LIMIT $4
                "#
            ),
            &[
                &r"^(CREATE|ALTER|DROP|DELETE|INSERT|UPDATE|BEGIN|COMMIT|ROLLBACK|EXPLAIN|ANALYZE|VACUUM|GRANT|REVOKE|SET|SHOW)".to_string(),
                &SARGABLE_SYSTEM_QUERY_FILTER.to_string(),
                &min_calls,
                &max_queries,
                &SARGABLE_PLACEHOLDER_INSUFFICIENT_PRIVILEGE.to_string(),
            ],
        )
        .await?;

    // Load the existing indexes per table (multi-schema, filtered on the SQL side)
    let existing_indexes = get_existing_indexes(pool, schemas).await?;

    // Schema gate: if schemas are configured, ignore tables out of scope
    let in_scope = |schemaname: &str| -> bool {
        schemas.is_empty() || schemas.iter().any(|s| s == schemaname)
    };

    // Unqualified-name resolver (CWE-441 fix): a name is mapped to a schema
    // ONLY when it exists in exactly one non-system, in-scope schema. Names
    // that are unknown, that exist in two or more schemas (including a session
    // temp schema such as `pg_temp_5`), or whose unique schema is a system
    // schema (`pg_*` / `information_schema`) are left out on purpose: they
    // must NOT be attributed to `public` (otherwise a user querying a
    // same-named table in another schema or a temp table could steer the
    // daemon to index `public.<name>` with the daemon's own privileges).
    //
    // The catalog is scanned over ALL namespaces (temp included): the rows of
    // OTHER sessions' temp tables are visible here (verified on PG16), so a
    // temp collision correctly makes the name ambiguous. `relkind` is limited
    // to the kinds resolvable in a FROM clause (indexes/TOAST excluded).
    // Reuses the already-checked-out `client` (no extra pool connection).
    //
    // RESIDUAL RISK — ACCEPTED (CodeQL #19, CWE-441; risk accepted by the
    // operator on 2026-12-04, documented in docs/architecture/06-deployment.md
    // §"Accepted risks"):
    //
    // The ambiguity above holds only while the colliding object EXISTS. A
    // database user can therefore:
    //   1. CREATE a TEMP table with the same name and columns as a protected
    //      table (e.g. `orders`);
    //   2. query it hard enough to accumulate `pg_stat_statements.calls`;
    //   3. DROP it (or end the session).
    // The statistics row outlives the temp table, the catalog no longer
    // contains it, so the name is now UNIQUE and gets attributed to the
    // protected table — the daemon may then `CREATE INDEX` on it with its
    // own privileges.
    //
    // Accepted impact: bounded disk + I/O consumption during the index
    // build, on a table the user can already query as a legitimate role —
    // no data exposure, no destructive DDL, no privilege gain. No
    // catalog-level signal can distinguish the two cases: `pg_stat_statements`
    // retains the query text, not the catalog state of each past execution.
    // The induced index still passes the Laya decision gate (confidence
    // >= min_confidence), the per-cycle proposal budget, and the daemon's
    // own later unused-index DROP analysis (it is dropped again if it ends
    // up unused).
    let name_resolver: HashMap<String, String> = {
        let is_system = |nsp: &str| nsp.starts_with("pg_") || nsp == "information_schema";
        let catalog: HashMap<String, std::collections::HashSet<String>> = client
            .query(
                "SELECT c.relname, n.nspname \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r','v','m','p','f','S','c')",
                &[],
            )
            .await?
            .into_iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .fold(HashMap::new(), |mut m, (name, nsp)| {
                m.entry(name).or_default().insert(nsp);
                m
            });
        catalog
            .into_iter()
            .filter_map(|(name, nspnames)| {
                if nspnames.len() != 1 {
                    return None; // unknown (0) or ambiguous (>=2) → drop
                }
                let nsp = nspnames.into_iter().next().unwrap();
                if is_system(&nsp) || !in_scope(&nsp) {
                    return None; // system schema or out of scope → drop
                }
                Some((name, nsp))
            })
            .collect()
    };
    let resolve_unqualified = |name: &str| -> Option<String> { name_resolver.get(name).cloned() };

    let mut by_table: HashMap<(String, String), MissingSargableIndex> = HashMap::new();
    let mut column_queries: Vec<(String, String, String)> = Vec::new(); // (schema, table, column)

    for row in &rows {
        let query: String = row.get("query");
        let Some(attributed) = parse_query_for_sargable(&query, &resolve_unqualified) else {
            continue;
        };

        for (schemaname, tablename, column, operator) in attributed {
            if !in_scope(&schemaname) {
                continue;
            }
            // Ignore the system catalogs (pg_*)
            if tablename.starts_with("pg_") {
                continue;
            }

            let key = (schemaname.clone(), tablename.clone());

            // Filter out columns already covered by an existing index
            if let Some(indexes) = existing_indexes.get(&key) {
                let covered = indexes
                    .iter()
                    .any(|(_name, indexdef)| is_column_covered_by_index(indexdef, &column));
                if covered {
                    continue;
                }
            }

            let entry = by_table
                .entry(key.clone())
                .or_insert_with(|| MissingSargableIndex {
                    schemaname: key.0.clone(),
                    tablename: key.1.clone(),
                    query_text: truncate_query(&query),
                    call_count: row.get("calls"),
                    mean_exec_time_ms: row.get("mean_exec_time"),
                    min_exec_time_ms: row.get("min_exec_time"),
                    max_exec_time_ms: row.get("max_exec_time"),
                    sargable_columns: Vec::new(),
                });

            if !entry
                .sargable_columns
                .iter()
                .any(|c| c.column_name == column)
            {
                entry.sargable_columns.push(SargableColumn {
                    column_name: column.clone(),
                    column_type: "unknown".to_string(),
                    is_nullable: true,
                    null_frac: 0.0,
                    density_bucket: "default".to_string(),
                    matched_operator: operator,
                    // Resolved after type enrichment (below); conservative
                    // default while the type is unknown.
                    index_method: "btree".to_string(),
                });
                column_queries.push((schemaname, tablename, column));
            }
        }
    }

    // Enrich with the actual types (pg_attribute/format_type) and null_frac (pg_stats)
    let column_meta = fetch_column_metadata(pool, &column_queries).await?;
    for miss in by_table.values_mut() {
        for col in miss.sargable_columns.iter_mut() {
            if let Some(meta) = column_meta.get(&(
                miss.schemaname.clone(),
                miss.tablename.clone(),
                col.column_name.clone(),
            )) {
                col.column_type = meta.data_type.clone();
                col.is_nullable = meta.nullable;
                col.null_frac = meta.null_frac;
                col.density_bucket = map_pg_type_to_bucket(&col.column_type);
                // Resolve the index method now that the real type is known
                // ("btree" for scalar operators; "gin"/"gist" for
                // containment / full-text / overlap operators).
                col.index_method =
                    resolve_index_method(&col.matched_operator, &col.column_type).to_string();
            }
        }
    }

    let mut result: Vec<MissingSargableIndex> = by_table.into_values().collect();
    result.sort_by_key(|m| std::cmp::Reverse(m.call_count));

    debug!(
        "Found {} tables with uncovered SARGable columns",
        result.len()
    );
    Ok(result)
}

/// Cardinality of a table (pg_class) — to estimate the size of an index
pub async fn get_table_cardinality(
    pool: &Pool,
    schemaname: &str,
    tablename: &str,
) -> Result<TableCardinality, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT reltuples::float8, relpages::bigint FROM pg_class c WHERE c.oid = to_regclass(format('%I.%I', $1::text, $2::text))",
            &[&schemaname.to_string(), &tablename.to_string()],
        )
        .await?;
    match row {
        Some(r) => Ok(TableCardinality {
            reltuples: r.get("reltuples"),
            relpages: r.get("relpages"),
        }),
        None => Ok(TableCardinality {
            reltuples: 0.0,
            relpages: 0,
        }),
    }
}

/// Check whether an index already exists (multi-schema)
pub async fn index_exists(
    pool: &Pool,
    schemaname: &str,
    index_name: &str,
) -> Result<bool, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT 1 FROM pg_indexes WHERE schemaname = $1 AND indexname = $2",
            &[&schemaname, &index_name],
        )
        .await?;
    Ok(row.is_some())
}

/// Check that an index EXISTS and is VALID (indisvalid).
/// After an interrupted CREATE/REINDEX CONCURRENTLY, the index may exist
/// as INVALID — it must not be considered operational.
pub async fn index_valid(
    pool: &Pool,
    schemaname: &str,
    index_name: &str,
) -> Result<bool, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            r#"
            SELECT i.indisvalid
            FROM pg_index i
            JOIN pg_class c ON c.oid = i.indexrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'i'
            "#,
            &[&schemaname, &index_name],
        )
        .await?;
    Ok(row.map(|r| r.get::<_, bool>(0)).unwrap_or(false))
}

/// Drop the INVALID indexes (indisvalid = false) bearing this name —
/// leftovers of an interrupted CREATE/REINDEX CONCURRENTLY.
/// Returns the number of indexes dropped.
pub async fn cleanup_invalid_indexes(
    pool: &Pool,
    schemaname: &str,
    index_name: &str,
) -> Result<u64, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;
    let rows = client
        .query(
            r#"
            SELECT i.indexrelid
            FROM pg_index i
            JOIN pg_class c ON c.oid = i.indexrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'i'
              AND NOT i.indisvalid
            "#,
            &[&schemaname, &index_name],
        )
        .await?;

    let mut dropped = 0u64;
    for row in &rows {
        // CWE-704: `indexrelid` is an OID (`u32` in tokio-postgres). Reading
        // it as `i32` panics `Row::get` (type mismatch) the moment an invalid
        // index exists — which is exactly when this cleanup runs (a failed or
        // timed-out CREATE/REINDEX CONCURRENTLY), taking the daemon down and
        // leaving the invalid index behind.
        let oid: u32 = row.get(0);
        // pg_drop_index: the internal function of DROP INDEX (works on invalid indexes)
        if client
            .execute("SELECT pg_catalog.pg_drop_index($1)", &[&oid])
            .await?
            > 0
        {
            dropped += 1;
        }
    }
    Ok(dropped)
}

// ─────────────────────────────────────────────
// Real SQL parsing (sqlparser-rs)
// ─────────────────────────────────────────────

/// Parsing result: SARGable columns **attributed to their table**
/// (schema, table, column, operator).
///
/// The fourth element is the operator that matched the predicate
/// ("btree" for classic scalar comparisons, or a GIN/GIST-family operator:
/// "@>", "@@", "&&", "?", "?&", "?|", "@?") — the analyzer uses it to
/// resolve the index method (B-tree / GIN / GIST).
///
/// In case of JOIN, columns are attributed via the aliases (`a.status` →
/// table of alias `a`); a NON qualified column is only accepted if
/// the query references only ONE table (otherwise the attribution would be a
/// false positive — that's the conservative behavior).
type AttributedColumns = Vec<(String, String, String, String)>;

/// Extract the SARGable columns of a query via sqlparser-rs, with
/// table attribution (JOIN aliases included).
///
/// SARGable = column compared directly to a value/literal/placeholder:
/// - **B-tree** patterns: `col = v`, `col > v`, `col IN (v1,v2)`,
///   `col BETWEEN a AND b`, `col IS [NOT] NULL`, `col LIKE 'pref%'`
/// - **GIN/GIST** patterns: `col @> v` (containment), `col @@ v` (full-text /
///   intersects), `col && v` (overlap), `col ? v` / `col ?& v` / `col ?| v`
///   (jsonb/hstore keys), `col @? v` (jsonpath)
///
/// Functions on the column (LOWER(col), CAST(col...)) and `LIKE '%...'`
/// are NOT SARGable. The reverse containment `v <@ col` is NOT collected
/// (its indexable side is the right operand, not the left column).
/// The resolved (schema, table, column, operator) tuples let the analyzer
/// pick the index method (B-tree / GIN / GIST) from the column type.
///
/// `resolve_unqualified` maps an UNQUALIFIED table name (a single identifier
/// in the FROM list) to the schema it actually resolves to. A name that
/// cannot be resolved — unknown, ambiguous across two or more schemas
/// (including session temp schemas such as `pg_temp_5`), or whose unique
/// schema is a system schema / out of scope — resolves to `None` and its
/// columns are DROPPED: they must never fall back to `public`
/// (CWE-441 "confused deputy" — a user querying a same-named table in
/// another schema or a temp schema must not be able to steer the daemon
/// into indexing `public.<name>`).
fn parse_query_for_sargable(
    query: &str,
    resolve_unqualified: &dyn Fn(&str) -> Option<String>,
) -> Option<AttributedColumns> {
    let dialect = sqlparser::dialect::PostgreSqlDialect {};
    let dialect_ref: &dyn sqlparser::dialect::Dialect = &dialect;

    let statements = match sqlparser::parser::Parser::parse_sql(dialect_ref, query) {
        Ok(s) => s,
        Err(e) => {
            tracing::debug!("SQL parse failed for: {query}: {e}");
            return None;
        }
    };

    let mut out: AttributedColumns = Vec::new();

    for stmt in &statements {
        if let sqlparser::ast::Statement::Query(query_ast) = stmt {
            // CTE: its name is a PHANTOM table — `WITH cte AS (…) SELECT …
            // FROM cte` would attribute columns to `public.cte` and produce a
            // phantom CREATE INDEX proposal (regenerated every cycle).
            // Conservative: queries that use CTEs are out of scope.
            if query_ast
                .with
                .as_ref()
                .is_some_and(|with| !with.cte_tables.is_empty())
            {
                continue;
            }
            if let Some(select) = query_ast.body.as_select() {
                // Collect the tables (alias, schema, table) — first table AND JOINed
                // tables. `schema` is None for an UNQUALIFIED table name (a single
                // identifier): it is resolved later against the catalog via
                // `resolve_unqualified`, never defaulted to `public` (CWE-441).
                let mut tables: Vec<(Option<String>, Option<String>, String)> = Vec::new();
                let push_table = |relation: &sqlparser::ast::TableFactor,
                                  tables: &mut Vec<(Option<String>, Option<String>, String)>| {
                    if let sqlparser::ast::TableFactor::Table { name, alias, .. } = relation {
                        let parts: Vec<String> =
                            name.0.iter().map(|p| p.value.clone()).collect();
                        // 1 part → unqualified (schema resolved later); 2 → schema.table;
                        // 3 → catalog.schema.table; 0 or 4+ → not a valid table reference
                        let (schema, table) = match parts.len() {
                            1 => (None, parts[0].clone()),
                            2 => (Some(parts[0].clone()), parts[1].clone()),
                            3 => (Some(parts[1].clone()), parts[2].clone()),
                            _ => return,
                        };
                        let alias = alias.as_ref().map(|a| a.name.value.clone());
                        tables.push((alias, schema, table));
                    }
                };
                for from in &select.from {
                    push_table(&from.relation, &mut tables);
                    for join in &from.joins {
                        push_table(&join.relation, &mut tables);
                    }
                }
                if tables.is_empty() {
                    continue; // FROM subquery / function: out of scope
                }

                if let Some(selection) = &select.selection {
                    let mut raw: Vec<(Option<String>, String, String)> = Vec::new(); // (qualifier, column, operator)
                    collect_sargable(selection, &mut raw);

                    for (qualifier, col, op) in raw {
                        let resolved = match &qualifier {
                            // Qualified column: alias or table name
                            Some(q) => tables.iter().find(|(alias, _, t)| {
                                alias.as_deref() == Some(q.as_str()) || t == q
                            }),
                            // Bare column: safe only if the query references ONE table
                            // (the check counts ALL tables, unresolvable ones included,
                            // so a second table can never be masked)
                            None => tables.first().filter(|_| tables.len() == 1),
                        };
                        if let Some((_, schema, table)) = resolved {
                            // An UNQUALIFIED table name is resolved against the catalog.
                            // It resolves to None when the name is unknown, ambiguous
                            // (two or more schemas, including a session temp schema), or
                            // its unique schema is a system schema / out of scope — the
                            // column is then DROPPED, never defaulted to `public`
                            // (CWE-441).
                            let schema = schema.clone().or_else(|| resolve_unqualified(table));
                            if let Some(s) = schema {
                                let t = table.clone();
                                match out
                                    .iter_mut()
                                    .find(|(s2, t2, c2, _)| s2 == &s && t2 == &t && c2 == &col)
                                {
                                    Some(entry) => {
                                        // Same column matched by a scalar AND a
                                        // GIN/GIST predicate: the GIN/GIST operator
                                        // wins (it is the appropriate access method).
                                        if entry.3 == "btree" && op != "btree" {
                                            entry.3 = op;
                                        }
                                    }
                                    None => out.push((s, t, col, op)),
                                }
                            }
                        }
                        // Unresolved (subquery, function, unknown alias) → ignored
                    }
                }
            }
        }
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Walk the expression tree and collect the SARGable (qualifier, column, operator)
fn collect_sargable(expr: &sqlparser::ast::Expr, out: &mut Vec<(Option<String>, String, String)>) {
    use sqlparser::ast::{BinaryOperator, UnaryOperator};

    match expr {
        // AND / OR: recursive on both operands;
        // simple comparisons: col = v, col > v, col < v, col >= v, col <= v
        sqlparser::ast::Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And | BinaryOperator::Or => {
                collect_sargable(left, out);
                collect_sargable(right, out);
            }
            BinaryOperator::Eq
            | BinaryOperator::Gt
            | BinaryOperator::Lt
            | BinaryOperator::GtEq
            | BinaryOperator::LtEq => {
                if let Some(qualified) = expr_as_qualified_column(left) {
                    // SARGable only if the right side is not a column
                    if !expr_is_column_ref(right) {
                        push_qualified(out, &qualified, "btree");
                    }
                }
            }
            // GIN/GIST-family operators (containment / full-text / overlap /
            // jsonb key existence):
            //   col @> v  (jsonb/array/range containment)
            //   col @@ v  (tsvector full-text | geometry intersects)
            //   col && v  (array overlap | geometry overlap)
            //   col ? v / col ?& v / col ?| v  (jsonb/hstore key existence)
            //   col @? v  (jsonpath existence)
            // The LEFT side must be a column and the RIGHT side must not be
            // one. NB: `v <@ col` (ArrowAt) is deliberately EXCLUDED — its
            // indexable side is the right operand, not the left column.
            BinaryOperator::AtArrow
            | BinaryOperator::AtAt
            | BinaryOperator::PGOverlap
            | BinaryOperator::Question
            | BinaryOperator::QuestionAnd
            | BinaryOperator::QuestionPipe
            | BinaryOperator::AtQuestion => {
                if let Some(qualified) = expr_as_qualified_column(left) {
                    if !expr_is_column_ref(right) {
                        push_qualified(out, &qualified, gin_gist_op_token(op));
                    }
                }
            }
            _ => {}
        },

        // NOT: non-SARGable (negation) → do not descend
        sqlparser::ast::Expr::UnaryOp {
            op: UnaryOperator::Not,
            ..
        }
        | sqlparser::ast::Expr::IsNotDistinctFrom(_, _)
        | sqlparser::ast::Expr::IsDistinctFrom(_, _) => {}

        // (expr): recursive
        sqlparser::ast::Expr::Nested(inner) => {
            collect_sargable(inner, out);
        }

        // col IN (v1, v2, ...)
        sqlparser::ast::Expr::InList {
            expr,
            list,
            negated: false,
            ..
        } => {
            if let Some(qualified) = expr_as_qualified_column(expr) {
                if list.iter().all(|e| !expr_is_column_ref(e)) {
                    push_qualified(out, &qualified, "IN");
                }
            }
        }

        // col BETWEEN a AND b
        sqlparser::ast::Expr::Between {
            expr,
            negated: false,
            low,
            high,
        } => {
            if let Some(qualified) = expr_as_qualified_column(expr) {
                if !expr_is_column_ref(low) && !expr_is_column_ref(high) {
                    push_qualified(out, &qualified, "BETWEEN");
                }
            }
        }

        // col IS NULL  →  "IS NULL"
        sqlparser::ast::Expr::IsNull(expr) => {
            if let Some(qualified) = expr_as_qualified_column(expr) {
                push_qualified(out, &qualified, "IS NULL");
            }
        }
        // col IS NOT NULL  →  "IS NOT NULL" (distinct label: the planner and
        // the index variant it deserves depend on the polarity — see
        // `null_predicate_plan`)
        sqlparser::ast::Expr::IsNotNull(expr) => {
            if let Some(qualified) = expr_as_qualified_column(expr) {
                push_qualified(out, &qualified, "IS NOT NULL");
            }
        }

        // col LIKE 'prefix%' (no leading % = SARGable)
        sqlparser::ast::Expr::Like {
            negated: false,
            expr,
            pattern,
            ..
        } => {
            if let Some(qualified) = expr_as_qualified_column(expr) {
                if like_pattern_is_prefix(pattern) {
                    push_qualified(out, &qualified, "LIKE");
                }
            }
        }
        sqlparser::ast::Expr::ILike {
            negated: false,
            expr,
            pattern,
            ..
        } => {
            if let Some(qualified) = expr_as_qualified_column(expr) {
                if like_pattern_is_prefix(pattern) {
                    push_qualified(out, &qualified, "LIKE");
                }
            }
        }

        _ => {}
    }
}

/// Return (qualifier, column) if the expression is a column reference.
/// - `col` → (None, col)
/// - `alias.col` → (Some(alias), col)
/// - `schema.table.col` → (Some(table), col)
fn expr_as_qualified_column(expr: &sqlparser::ast::Expr) -> Option<(Option<String>, String)> {
    match expr {
        sqlparser::ast::Expr::Identifier(ident) => Some((None, ident.value.clone())),
        sqlparser::ast::Expr::CompoundIdentifier(parts) if parts.len() >= 2 => {
            let col = parts.last()?.value.clone();
            let qualifier = if parts.len() >= 3 {
                Some(parts[parts.len() - 2].value.clone())
            } else {
                Some(parts[0].value.clone())
            };
            Some((qualifier, col))
        }
        _ => None,
    }
}

/// True if the expression references a column (not a literal)
fn expr_is_column_ref(expr: &sqlparser::ast::Expr) -> bool {
    matches!(
        expr,
        sqlparser::ast::Expr::Identifier(_) | sqlparser::ast::Expr::CompoundIdentifier(_)
    )
}

/// Push a (qualifier, column, operator) if it is not already present
fn push_qualified(
    out: &mut Vec<(Option<String>, String, String)>,
    qualified: &(Option<String>, String),
    op: &str,
) {
    if out
        .iter()
        .any(|(q, c, _)| q == &qualified.0 && c == &qualified.1)
    {
        return;
    }
    out.push((qualified.0.clone(), qualified.1.clone(), op.to_string()));
}

/// Map a GIN/GIST-family `BinaryOperator` to its SQL token (used as the
/// `matched_operator` of the column).
fn gin_gist_op_token(op: &sqlparser::ast::BinaryOperator) -> &'static str {
    use sqlparser::ast::BinaryOperator as B;
    match op {
        B::AtArrow => "@>",
        B::AtAt => "@@",
        B::PGOverlap => "&&",
        B::Question => "?",
        B::QuestionAnd => "?&",
        B::QuestionPipe => "?|",
        B::AtQuestion => "@?",
        _ => "btree",
    }
}

/// Selectivity gate for NULL predicates (`IS NULL` / `IS NOT NULL`).
///
/// PostgreSQL's planner picks between an index scan and a sequential scan
/// for these predicates almost purely on SELECTIVITY (verified on PG 16:
/// at 33 % NULL, `IS NULL` (selects 33 %) uses the B-tree while
/// `IS NOT NULL` (selects 67 %) seq-scans; at 99 % NULL the polarity
/// flips). When a predicate is expected to select **at least half** the
/// table, an index on that column will almost never be used — creating it
/// leads to the "ping-pong": index created → never scanned → detected as
/// unused → DROPped → the same query is "SARGable without coverage" again
/// → re-proposed.
///
/// Returns:
/// - `None` — do NOT propose: the predicate is not a NULL predicate, or it
///   is expected to select ≥ `NULL_PREDICATE_MAX_SELECTIVITY` of the table;
/// - `Some(false)` — `IS NULL`: propose the **standard** B-tree. The
///   `WHERE col IS NOT NULL` partial variant structurally CANNOT serve a
///   `col IS NULL` query (the query's WHERE does not imply the index
///   predicate), so it must not even be offered;
/// - `Some(true)` — `IS NOT NULL`: propose the **filtered** variant
///   (`WHERE col IS NOT NULL`) — the ideal partial index, small and exact.
///
/// `null_frac` is the column's measured NULL fraction (0..1); the expected
/// selectivity is `null_frac` for `IS NULL` and `1 - null_frac` for
/// `IS NOT NULL`.
pub fn null_predicate_plan(matched_operator: &str, null_frac: f64) -> Option<bool> {
    const NULL_PREDICATE_MAX_SELECTIVITY: f64 = 0.5;
    let selectivity = match matched_operator {
        "IS NULL" => null_frac,
        "IS NOT NULL" => 1.0 - null_frac,
        _ => return None,
    };
    if !selectivity.is_finite() || selectivity >= NULL_PREDICATE_MAX_SELECTIVITY {
        return None;
    }
    Some(matched_operator == "IS NOT NULL")
}

/// Resolve the index access method from the matched operator and the
/// column's real type.
///
/// Classic scalar operators (`=`, `>`, `IN`, `BETWEEN`, prefix `LIKE`,
/// `IS [NOT] NULL`) always target a **B-tree**. Containment / full-text /
/// overlap operators target GIN or GIST depending on the TYPE:
///
/// | operator | jsonb / hstore / `text[]` | tsvector | geometry / geography | `int4range` & co. |
/// |----------|---------------------------|----------|----------------------|-------------------|
/// | `@>` `?` `?&` `?|` `@?` `&&` `@@` | **GIN** | **GIN** | **GIST** | **GIST** |
///
/// Unknown types with a GIN/GIST operator default to GIN (jsonb is by far
/// the most common case — documented best-effort).
pub fn resolve_index_method(operator: &str, data_type: &str) -> &'static str {
    let is_gin_gist_op = matches!(operator, "@>" | "@@" | "&&" | "?" | "?&" | "?|" | "@?");
    if !is_gin_gist_op {
        return "btree";
    }
    let t = data_type.to_ascii_lowercase();
    // GIST: geometry / geography (PostGIS) and range types
    if t.contains("geometry") || t.contains("geography") || t.ends_with("range") || t == "range" {
        return "gist";
    }
    // GIN: jsonb, hstore, arrays, tsvector
    if t == "jsonb" || t == "hstore" || t.ends_with("[]") || t == "tsvector" {
        return "gin";
    }
    "gin"
}

/// Check whether a LIKE pattern is B-tree SARGable:
/// - a plain literal (`'abc'`) — equivalent to `=`, or
/// - a literal prefix + a single TRAILING `%` (`'abc%'`).
///
/// Any other wildcard defeats a B-tree scan:
/// - leading `%` (`'%abc'`) or mid-string `%` (`'ab%cd'`) → trigram GIN only,
/// - single-char `_` (`'ab_cd'`) → matches any character, no prefix.
///
/// Backslash-escaped `\%` / `\_` are LITERALS (not wildcards) and allowed.
///
/// NB: `pattern` is the sqlparser AST — for a `LIKE` with a non-literal
/// pattern (e.g. `LIKE other_col`) it is not a `Value` → not SARGable.
fn like_pattern_is_prefix(pattern: &sqlparser::ast::Expr) -> bool {
    if let sqlparser::ast::Expr::Value(sqlparser::ast::Value::SingleQuotedString(s)) = pattern {
        like_prefix_is_sargable(s)
    } else {
        false
    }
}

/// Core wildcard check on the unquoted pattern value.
///
/// Scan rules (left to right):
/// - `\x` → literal `x`, skip both characters (escaped wildcards are fine);
/// - `%` → SARGable only if it is the LAST character AND at least one
///   unescaped literal precedes it (`'%'` alone matches everything);
/// - `_` → never SARGable (single-char wildcard);
/// - end of input with no wildcard → exact match, SARGable.
fn like_prefix_is_sargable(s: &str) -> bool {
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '%' => return i == chars.len() - 1 && i > 0,
            '_' => return false,
            _ => i += 1,
        }
    }
    true
}

// ─────────────────────────────────────────────
// Column metadata
// ─────────────────────────────────────────────

#[derive(Debug, Clone)]
struct ColumnMeta {
    data_type: String,
    nullable: bool,
    null_frac: f64,
}

/// Fetch actual type, nullability and null_frac for the candidate columns
async fn fetch_column_metadata(
    pool: &Pool,
    triples: &[(String, String, String)],
) -> Result<HashMap<(String, String, String), ColumnMeta>, Box<dyn std::error::Error + Sync + Send>>
{
    let mut map: HashMap<(String, String, String), ColumnMeta> = HashMap::new();
    if triples.is_empty() {
        return Ok(map);
    }

    let client = pool.get().await?;

    // A targeted query per (schema, table) — no more full scan of information_schema
    let mut seen_tables: Vec<(String, String)> = triples
        .iter()
        .map(|(s, t, _)| (s.clone(), t.clone()))
        .collect();
    seen_tables.sort();
    seen_tables.dedup();

    let wanted: std::collections::HashSet<(String, String, String)> =
        triples.iter().cloned().collect();

    for (s, t) in &seen_tables {
        // `format_type(atttypid, atttypmod)` returns the REAL type name
        // ("jsonb", "text[]", "int4range", "geometry") — unlike
        // information_schema.columns.data_type, which reports "ARRAY" for
        // arrays and "USER-DEFINED" for extension types (hstore, geometry).
        // The real name is required to resolve the index method
        // (B-tree / GIN / GIST).
        let rows = client
            .query(
                r#"
                SELECT a.attname AS column_name,
                       format_type(a.atttypid, a.atttypmod) AS data_type,
                       NOT a.attnotnull AS is_nullable
                FROM pg_class c
                JOIN pg_namespace n ON n.oid = c.relnamespace
                JOIN pg_attribute a ON a.attrelid = c.oid
                WHERE n.nspname = $1 AND c.relname = $2
                  AND a.attnum > 0 AND NOT a.attisdropped
                "#,
                &[s, t],
            )
            .await?;
        for row in rows {
            let key = (s.clone(), t.clone(), row.get::<_, String>("column_name"));
            if !wanted.contains(&key) {
                continue;
            }
            map.insert(
                key,
                ColumnMeta {
                    data_type: row.get("data_type"),
                    nullable: row.get::<_, bool>("is_nullable"),
                    null_frac: 0.0,
                },
            );
        }
    }

    // pg_stats: null_frac (per schema+table, fixed parameters)
    for (s, t) in &seen_tables {
        let rows = client
            .query(
                "SELECT attname, null_frac::float8 FROM pg_stats WHERE schemaname = $1 AND tablename = $2",
                &[s, t],
            )
            .await?;
        for row in rows {
            let attname: String = row.get("attname");
            let null_frac: f64 = row.get("null_frac");
            if let Some(meta) = map.get_mut(&(s.clone(), t.clone(), attname)) {
                meta.null_frac = null_frac;
            }
        }
    }

    Ok(map)
}

/// Map a PostgreSQL type to a density bucket (config density_by_type).
///
/// Handles BOTH `information_schema` names ("character varying",
/// "timestamp with time zone") and `format_type()` names ("varchar",
/// "timestamptz", "text[]"). Non-B-tree types (jsonb, hstore, tsvector,
/// arrays, geometry, ranges) fall back to the `default` bucket — they are
/// size-estimated with the `gin_size_factor` / `gist_size_factor` scaling
/// applied by the analyzer.
fn map_pg_type_to_bucket(data_type: &str) -> String {
    let t = data_type.to_ascii_lowercase();
    // Strip a size typmod: "character varying(255)" → "character varying"
    let base = t.split('(').next().unwrap_or(t.as_str()).trim();
    // Arrays → no B-tree density bucket (GIN territory)
    if base.ends_with("[]") {
        return "default".to_string();
    }
    match base {
        "integer" | "int" | "smallint" | "int2" => "int4".to_string(),
        "bigint" | "int8" => "int8".to_string(),
        "double precision" | "float8" | "real" | "float4" | "numeric" | "decimal" => {
            "float8".to_string()
        }
        "character varying" | "varchar" | "character" | "bpchar" | "char" => "varchar".to_string(),
        "text" => "text".to_string(),
        "date" => "date".to_string(),
        "timestamptz"
        | "timestamp with time zone"
        | "timestamp"
        | "timestamp without time zone"
        | "timetz"
        | "time"
        | "time with time zone"
        | "time without time zone" => "timestamptz".to_string(),
        "uuid" => "uuid".to_string(),
        "boolean" | "bool" => "bool".to_string(),
        _ => "default".to_string(),
    }
}

/// Truncate a query safely (no splitting of a UTF-8 character)
fn truncate_query(query: &str) -> String {
    const MAX: usize = 200;
    if query.len() <= MAX {
        return query.to_string();
    }
    let mut end = MAX;
    while !query.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &query[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Database targeted by the live tests below: overridable via
    /// `PGINDEXAI_TEST_DB` so CI or any machine can point at another
    /// database without a source edit; falls back to the demo database
    /// created by `install.sh`.
    fn test_db() -> String {
        std::env::var("PGINDEXAI_TEST_DB").unwrap_or_else(|_| "pgindexai_demo".to_string())
    }

    /// Test resolver: every unqualified name resolves to `public`. This
    /// preserves the pre-fix behavior for the parsing-focused tests below
    /// (which assert on the parsing/attribution logic, not on resolution).
    fn to_public(_name: &str) -> Option<String> {
        Some("public".to_string())
    }

    /// Returns the attributed (schema, table, column, operator) list
    fn cols(query: &str) -> Vec<(String, String, String, String)> {
        parse_query_for_sargable(query, &to_public).unwrap_or_default()
    }

    fn colset(query: &str) -> std::collections::HashSet<(String, String, String)> {
        cols(query)
            .into_iter()
            .map(|(s, t, c, _op)| (s, t, c))
            .collect()
    }

    /// Returns the operator matched for a column (first occurrence)
    fn operator_of(query: &str, column: &str) -> Option<String> {
        cols(query)
            .into_iter()
            .find(|(_, _, c, _)| c == column)
            .map(|(_, _, _, op)| op)
    }

    #[test]
    fn test_normalized_between_interval_placeholder() {
        // EXACT pg_stat_statements normalized form: the literal interval
        // ('30 days') becomes `interval $1` (a placeholder as the interval
        // qualifier). This is the text the daemon actually parses — it must
        // still extract the BETWEEN predicate on the qualified column.
        let q = "SELECT o.id, o.customer_id, o.status, o.total_amount FROM orders o WHERE o.order_date BETWEEN now() - interval $1 AND now() ORDER BY o.order_date DESC";
        let cols = parse_query_for_sargable(q, &to_public)
            .expect("normalized form with `interval $1` must parse");
        assert!(cols.contains(&(
            "public".to_string(),
            "orders".to_string(),
            "order_date".to_string(),
            "BETWEEN".to_string()
        )));
    }

    #[test]
    fn test_sargable_eq_and_in() {
        let set = colset("SELECT * FROM orders WHERE status = 'open' AND id IN (1,2,3)");
        assert!(set.contains(&(
            "public".to_string(),
            "orders".to_string(),
            "status".to_string()
        )));
        assert!(set.contains(&("public".to_string(), "orders".to_string(), "id".to_string())));
    }

    #[test]
    fn test_sargable_between_and_range() {
        let set = colset(
            "SELECT * FROM orders WHERE created_at BETWEEN '2024-01-01' AND '2024-12-31' AND total > 100",
        );
        assert!(set.contains(&(
            "public".to_string(),
            "orders".to_string(),
            "created_at".to_string()
        )));
        assert!(set.contains(&(
            "public".to_string(),
            "orders".to_string(),
            "total".to_string()
        )));
    }

    #[test]
    fn test_sargable_like_prefix_vs_wildcard() {
        // 'prefix%' is SARGable, '%suffix' is not
        let set = colset("SELECT * FROM users WHERE email LIKE 'a@corp.com' OR name LIKE '%admin'");
        assert!(set.contains(&(
            "public".to_string(),
            "users".to_string(),
            "email".to_string()
        )));
        assert!(!set.contains(&(
            "public".to_string(),
            "users".to_string(),
            "name".to_string()
        )));
    }

    #[test]
    fn test_non_sargable_function_on_column() {
        // LOWER(email) = ... is NOT SARGable (function on the column)
        assert!(cols("SELECT * FROM users WHERE LOWER(email) = 'x@y.z'").is_empty());
    }

    #[test]
    fn test_column_vs_column_not_sargable() {
        // a = b (column vs column) is NOT SARGable
        assert!(cols("SELECT * FROM t WHERE a = b").is_empty());
    }

    #[test]
    fn test_compound_identifier_schema_table() {
        let set = colset("SELECT * FROM myschema.orders WHERE status = 'x'");
        assert!(set.contains(&(
            "myschema".to_string(),
            "orders".to_string(),
            "status".to_string()
        )));
    }

    #[test]
    fn test_invalid_sql_returns_none() {
        assert!(parse_query_for_sargable("SELECT FROM WHERE", &to_public).is_none());
    }

    #[test]
    fn test_join_alias_resolution() {
        // Each column is attributed to the table of ITS alias
        let set = colset(
            "SELECT * FROM public.orders a JOIN public.users b ON a.user_id = b.id \
             WHERE a.status = 'open' AND b.email = 'x@y.z'",
        );
        assert!(set.contains(&(
            "public".to_string(),
            "orders".to_string(),
            "status".to_string()
        )));
        assert!(set.contains(&(
            "public".to_string(),
            "users".to_string(),
            "email".to_string()
        )));
        // a.user_id / b.id: column vs column → non-SARGable
        assert!(!set.contains(&(
            "public".to_string(),
            "orders".to_string(),
            "user_id".to_string()
        )));
        assert!(!set.contains(&("public".to_string(), "users".to_string(), "id".to_string())));
    }

    #[test]
    fn test_join_ambiguous_unqualified_column_is_dropped() {
        // Unqualified `id` with 2 tables: uncertain attribution → excluded (no false positive)
        assert!(cols("SELECT * FROM t1 x JOIN t2 y ON x.k = y.k WHERE id = 5").is_empty());
    }

    #[test]
    fn test_join_qualified_by_table_name_not_alias() {
        // Qualification by the TABLE NAME (not the alias) is resolved
        let set = colset(
            "SELECT * FROM public.orders JOIN public.users u ON orders.user_id = u.id \
             WHERE orders.status = 'shipped'",
        );
        assert!(set.contains(&(
            "public".to_string(),
            "orders".to_string(),
            "status".to_string()
        )));
    }

    #[test]
    fn test_cte_name_is_a_phantom_table_not_attributed() {
        // A CTE name is NOT a real table: `FROM cte` must not yield an index
        // proposal on `public.cte` (a phantom, regenerated every cycle).
        // Conservative behavior: CTE queries are skipped entirely.
        assert!(parse_query_for_sargable(
            "WITH cte AS (SELECT id, status FROM orders) SELECT * FROM cte WHERE status = 'open'",
            &to_public
        )
        .is_none());
        assert!(cols(
            "WITH c AS (SELECT * FROM orders), d AS (SELECT * FROM users) \
             SELECT * FROM c, d WHERE c.status = 'open'"
        )
        .is_empty());
    }

    // ── CWE-441: an unqualified name must NEVER default to `public` ──

    /// Resolver that cannot resolve any name — simulates the catalog showing
    /// the name is AMBIGUOUS (present in `public` AND in another/temp schema)
    /// or unknown. Such names must be DROPPED, never attributed to `public`.
    fn resolves_to_nothing(_name: &str) -> Option<String> {
        None
    }

    fn colset_of(
        query: &str,
        resolve: &dyn Fn(&str) -> Option<String>,
    ) -> std::collections::HashSet<(String, String, String)> {
        parse_query_for_sargable(query, resolve)
            .unwrap_or_default()
            .into_iter()
            .map(|(s, t, c, _op)| (s, t, c))
            .collect()
    }

    #[test]
    fn test_cwe441_unresolvable_unqualified_name_is_dropped_not_public() {
        // The CVE scenario: the caller's session resolves `orders` to a table
        // in another schema (or a temp table), not to `public.orders`. The
        // catalog shows `orders` in >= 2 schemas → the resolver returns None.
        // The column must NOT be attributed to `public.orders`.
        let set = colset_of(
            "SELECT * FROM orders WHERE status = 'open'",
            &resolves_to_nothing,
        );
        assert!(
            set.is_empty(),
            "unresolvable name must not be attributed to `public`: {set:?}"
        );
    }

    #[test]
    fn test_cwe441_unique_schema_is_resolved_not_public() {
        // The catalog shows `orders` exists ONLY in `billing`. The unqualified
        // name must resolve to `billing.orders`, never default to `public`.
        let resolve_billing =
            |name: &str| -> Option<String> { (name == "orders").then(|| "billing".to_string()) };
        let set = colset_of(
            "SELECT * FROM orders WHERE status = 'open'",
            &resolve_billing,
        );
        assert!(
            set.contains(&(
                "billing".to_string(),
                "orders".to_string(),
                "status".to_string()
            )),
            "the unique schema must be resolved: {set:?}"
        );
        assert!(
            !set.contains(&(
                "public".to_string(),
                "orders".to_string(),
                "status".to_string()
            )),
            "must not fall back to `public`: {set:?}"
        );
    }

    #[test]
    fn test_cwe441_qualified_column_on_unresolvable_table_is_dropped() {
        // Even a QUALIFIED column (`orders.status`) must be dropped when the
        // table's schema cannot be resolved.
        let set = colset_of(
            "SELECT * FROM orders WHERE orders.status = 'open'",
            &resolves_to_nothing,
        );
        assert!(
            set.is_empty(),
            "qualified col on unresolvable table: {set:?}"
        );
    }

    #[test]
    fn test_cwe441_bare_column_two_tables_one_unresolvable_is_dropped() {
        // Two tables (`t1` resolvable, `t2` NOT): the single-table rule counts
        // ALL tables (unresolvable included), so a bare column is dropped — we
        // must not silently drop `t2` from the count and mis-attribute.
        let resolve_partial = |name: &str| -> Option<String> {
            (name == "t1").then(|| "public".to_string())
            // `t2` → None (unresolvable)
        };
        let set = colset_of(
            "SELECT * FROM t1 x JOIN t2 y ON x.k = y.k WHERE status = 'open'",
            &resolve_partial,
        );
        assert!(
            set.is_empty(),
            "bare col with 2 tables (one unresolvable): {set:?}"
        );
    }

    // ── GIN/GIST operator detection ────────────────────────────────

    #[test]
    fn test_gin_gist_operators_are_collected() {
        // jsonb containment
        assert_eq!(
            operator_of(
                "SELECT * FROM events WHERE payload @> '{\"type\":\"login\"}'",
                "payload"
            ),
            Some("@>".to_string())
        );
        // jsonb/hstore key existence
        assert_eq!(
            operator_of("SELECT * FROM events WHERE payload ? 'type'", "payload"),
            Some("?".to_string())
        );
        assert_eq!(
            operator_of("SELECT * FROM events WHERE meta ?& ARRAY['a','b']", "meta"),
            Some("?&".to_string())
        );
        assert_eq!(
            operator_of("SELECT * FROM events WHERE meta ?| ARRAY['a','b']", "meta"),
            Some("?|".to_string())
        );
        // jsonpath existence
        assert_eq!(
            operator_of("SELECT * FROM events WHERE payload @? '$.user'", "payload"),
            Some("@?".to_string())
        );
        // tsvector full-text (RHS is a function, not a column → accepted)
        assert_eq!(
            operator_of(
                "SELECT * FROM posts WHERE search @@ to_tsquery('postgres')",
                "search"
            ),
            Some("@@".to_string())
        );
        // array overlap
        assert_eq!(
            operator_of("SELECT * FROM posts WHERE tags && ARRAY['sql']", "tags"),
            Some("&&".to_string())
        );
        // range containment
        assert_eq!(
            operator_of("SELECT * FROM bookings WHERE period @> 42", "period"),
            Some("@>".to_string())
        );
    }

    #[test]
    fn test_arrowat_reverse_containment_not_indexable_on_left() {
        // `v <@ col` and `col <@ literal`: the indexable side is the array
        // (right operand) — never the left column → no candidate.
        assert!(cols("SELECT * FROM t WHERE 5 <@ period").is_empty());
        assert!(cols("SELECT * FROM t WHERE period <@ ARRAY[1,2,3]").is_empty());
    }

    #[test]
    fn test_scalar_and_gin_gist_same_column_prefers_gin_gist() {
        // Same column in a scalar AND a containment predicate → the
        // GIN/GIST operator wins (it is the appropriate access method).
        assert_eq!(
            operator_of(
                "SELECT * FROM t WHERE payload @> '{}' AND payload = '{}'::jsonb",
                "payload"
            ),
            Some("@>".to_string())
        );
    }

    #[test]
    fn test_resolve_index_method() {
        // GIN
        assert_eq!(resolve_index_method("@>", "jsonb"), "gin");
        assert_eq!(resolve_index_method("?", "hstore"), "gin");
        assert_eq!(resolve_index_method("@@", "tsvector"), "gin");
        assert_eq!(resolve_index_method("&&", "text[]"), "gin");
        assert_eq!(
            resolve_index_method("@>", "character varying(255)[]"),
            "gin"
        );
        // GIST
        assert_eq!(resolve_index_method("@>", "int4range"), "gist");
        assert_eq!(resolve_index_method("@@", "geometry"), "gist");
        assert_eq!(resolve_index_method("&&", "geometry"), "gist");
        assert_eq!(resolve_index_method("@@", "geography"), "gist");
        assert_eq!(resolve_index_method("@>", "timestamptz range"), "gist");
        // B-tree (scalar operators always)
        assert_eq!(resolve_index_method("=", "integer"), "btree");
        assert_eq!(resolve_index_method("IN", "text"), "btree");
        assert_eq!(
            resolve_index_method("LIKE", "character varying(100)"),
            "btree"
        );
        assert_eq!(resolve_index_method("btree", "jsonb"), "btree");
        // GIN/GIST operator + unknown type → best-effort GIN (jsonb is the
        // overwhelmingly common case)
        assert_eq!(resolve_index_method("@>", "unknown"), "gin");
        // Case-insensitive on the type
        assert_eq!(resolve_index_method("@>", "JSONB"), "gin");
    }

    #[test]
    fn test_map_pg_type_to_bucket_handles_format_type_names() {
        // information_schema names (legacy)
        assert_eq!(map_pg_type_to_bucket("character varying"), "varchar");
        assert_eq!(
            map_pg_type_to_bucket("timestamp with time zone"),
            "timestamptz"
        );
        // format_type names (new source)
        assert_eq!(map_pg_type_to_bucket("character varying(255)"), "varchar");
        assert_eq!(map_pg_type_to_bucket("timestamptz"), "timestamptz");
        assert_eq!(map_pg_type_to_bucket("integer"), "int4");
        assert_eq!(map_pg_type_to_bucket("bigint"), "int8");
        // Non-B-tree types → default bucket (GIN/GIST territory)
        assert_eq!(map_pg_type_to_bucket("jsonb"), "default");
        assert_eq!(map_pg_type_to_bucket("text[]"), "default");
        assert_eq!(map_pg_type_to_bucket("int4range"), "default");
        assert_eq!(map_pg_type_to_bucket("geometry"), "default");
    }

    #[test]
    fn test_cardinality_live() {
        // Test against the local PG (test_db(), default pgindexai_demo) — verifies the full path of get_table_cardinality.
        // Skipped cleanly if the demo database is not available.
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
            eprintln!("SKIP test_cardinality_live: no local PostgreSQL");
            return;
        };
        let r = rt.block_on(async { get_table_cardinality(&pool, "public", "orders").await });
        match r {
            Ok(t) if t.reltuples > 0.0 => println!("CARDINALITY orders: {t:?}"),
            _ => eprintln!("SKIP test_cardinality_live: no {}.orders data", test_db()),
        }
    }

    #[test]
    fn test_sargable_system_query_filter_live() {
        // Regression: the exclusion filter must ACTUALLY match in
        // PostgreSQL's ARE dialect. The previous `\bpg_` version never
        // matched (`\b` is a literal backspace in ARE, not a word
        // boundary) and the daemon's own high-call queries crowded real
        // user queries out of the candidate window.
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
            eprintln!("SKIP test_sargable_system_query_filter_live: no local PostgreSQL");
            return;
        };
        // create_pool() is lazy (no I/O): the gate above cannot detect a
        // missing PostgreSQL. Probe the socket and skip cleanly instead of
        // panicking in the closures (CI runners have no PostgreSQL).
        if rt.block_on(pool.get()).is_err() {
            eprintln!("SKIP test_sargable_system_query_filter_live: PostgreSQL not reachable");
            return;
        };
        let excluded = |query: &str| {
            rt.block_on(async {
                let client = pool.get().await.unwrap();
                client
                    .query_one("SELECT $1 ~* $2", &[&query, &SARGABLE_SYSTEM_QUERY_FILTER])
                    .await
                    .unwrap()
                    .get::<_, bool>(0)
            })
        };
        // Daemon-internal queries → MUST be excluded (multi-line and single-line)
        assert!(excluded(
            "WITH index_info AS (\n SELECT s.schemaname\n FROM pg_stat_user_indexes s\n WHERE s.schemaname = 'public')"
        ));
        assert!(excluded(
            "SELECT table_schema, table_name, column_name, data_type, is_nullable\nFROM information_schema.columns\nWHERE table_schema = ANY($1)"
        ));
        assert!(excluded(
            "SELECT now() - pg_postmaster_start_time() >= make_interval(mins => 1)"
        ));
        // User queries → must NOT be excluded
        assert!(!excluded(
            "SELECT id, customer_id, total_amount FROM orders WHERE shipping_method = $1"
        ));
        // Word boundary: a user table with a `pg`-like name must survive
        assert!(!excluded("SELECT * FROM my_spg_table WHERE x = 1"));
    }

    #[test]
    fn test_sargable_insufficient_privilege_exclusion_live() {
        // Regression: `<insufficient privilege>` is the placeholder
        // pg_stat_statements itself returns for statements executed by
        // another role when the viewer lacks pg_read_all_stats (observed:
        // 440 rows, 788 k calls on a single cluster — they monopolized the
        // candidate budget and starved every real query). It must be
        // excluded, while real user queries must survive.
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
            eprintln!(
                "SKIP test_sargable_insufficient_privilege_exclusion_live: no local PostgreSQL"
            );
            return;
        };
        // create_pool() is lazy (no I/O): the gate above cannot detect a
        // missing PostgreSQL. Probe the socket and skip cleanly instead of
        // panicking in the closures (CI runners have no PostgreSQL).
        if rt.block_on(pool.get()).is_err() {
            eprintln!(
                "SKIP test_sargable_insufficient_privilege_exclusion_live: PostgreSQL not reachable"
            );
            return;
        };
        let excluded = |query: &str| {
            rt.block_on(async {
                let client = pool.get().await.unwrap();
                client
                    .query_one(
                        "SELECT $1 = $2",
                        &[&query, &SARGABLE_PLACEHOLDER_INSUFFICIENT_PRIVILEGE],
                    )
                    .await
                    .unwrap()
                    .get::<_, bool>(0)
            })
        };
        // Placeholder → MUST be excluded from the candidate pool
        assert!(excluded("<insufficient privilege>"));
        // Real user queries → must NOT be excluded
        assert!(!excluded(
            "SELECT id, customer_id FROM orders WHERE shipping_method = $1"
        ));
        assert!(!excluded("SELECT c.name FROM customers c JOIN orders o ON o.customer_id = c.id WHERE o.status = $1"));
    }

    #[test]
    fn test_sargable_dbid_filter_excludes_other_databases_live() {
        // CWE-441 (CodeQL #6): `pg_stat_statements` is CLUSTER-WIDE — every
        // row carries a `dbid`. Without the `s.dbid = current_database()`
        // filter, a sargable query executed in ANOTHER database on the same
        // cluster would be parsed here, its unqualified table name resolved
        // against THIS database's catalog, and — when a same-named table
        // exists here — a CREATE INDEX proposal generated on OUR table, with
        // the daemon's own privileges, from a workload that never touched it.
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
            eprintln!(
                "SKIP test_sargable_dbid_filter_excludes_other_databases_live: no local PostgreSQL"
            );
            return;
        };
        if rt.block_on(pool.get()).is_err() {
            eprintln!(
                "SKIP test_sargable_dbid_filter_excludes_other_databases_live: PostgreSQL not reachable"
            );
            return;
        };

        const XDB: &str = "pgindexai_xdb";
        const DECOY: &str = "x6_decoy_tbl";

        // ── Setup: a second database holding a same-named table with a
        // sargable workload, plus the same-named table HERE (the bait). ──
        {
            let client = rt.block_on(pool.get()).unwrap();
            rt.block_on(async {
                client
                    .execute("DROP DATABASE IF EXISTS pgindexai_xdb", &[])
                    .await
                    .unwrap();
                client
                    .execute("CREATE DATABASE pgindexai_xdb", &[])
                    .await
                    .unwrap();
            });
        }
        {
            let mut c = deadpool_postgres::Config::new();
            c.host = Some("/var/run/postgresql".to_string());
            c.port = Some(5432);
            c.user = Some("postgres".to_string());
            c.dbname = Some(XDB.to_string());
            let xdb_pool = c
                .create_pool(
                    Some(deadpool_postgres::Runtime::Tokio1),
                    tokio_postgres::NoTls,
                )
                .expect("create xdb pool");
            let xc = rt.block_on(xdb_pool.get()).unwrap();
            rt.block_on(async {
                xc.execute("CREATE TABLE x6_decoy_tbl (x int)", &[])
                    .await
                    .unwrap();
                for _ in 0..3 {
                    xc.execute("SELECT x FROM x6_decoy_tbl WHERE x = 5", &[])
                        .await
                        .unwrap();
                }
            });
            // pool dropped here → connections closed before DROP DATABASE
        }
        let bait_existed = rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .query_one(
                    "SELECT 1 FROM pg_catalog.pg_class c \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE c.relname = $1 AND n.nspname = 'public'",
                    &[&DECOY],
                )
                .await
                .ok()
                .is_some()
        });
        if !bait_existed {
            let client = rt.block_on(pool.get()).unwrap();
            rt.block_on(async {
                client
                    .execute("CREATE TABLE x6_decoy_tbl (x int)", &[])
                    .await
                    .unwrap();
            });
        }

        // Pre-condition: the foreign workload IS visible cluster-wide from
        // this database — otherwise the test could not discriminate at all.
        // The candidate `LIMIT` must span the WHOLE cluster-wide pool: the
        // decoy query is cheap, so its priority (calls × 0.1) would sit far
        // below the demo workload's and a fixed `max_queries` would cut it
        // before the dbid filter ever had a chance to act.
        let (visible, max_queries) = rt.block_on(async {
            let client = pool.get().await.unwrap();
            let schema = extension_schema(&client, "pg_stat_statements")
                .await
                .expect("extension schema")
                .expect("pg_stat_statements installed");
            let visible: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM {schema}.pg_stat_statements \
                         WHERE query ILIKE $1",
                    ),
                    &[&format!("SELECT x FROM {DECOY} WHERE x = %")],
                )
                .await
                .unwrap()
                .get(0);
            let total: i64 = client
                .query_one(
                    &format!(
                        "SELECT count(*) FROM {schema}.pg_stat_statements \
                         WHERE calls >= 1",
                    ),
                    &[],
                )
                .await
                .unwrap()
                .get(0);
            (visible, total + 10)
        });
        assert!(
            visible > 0,
            "setup failed: the cross-database workload is not visible in \
             pg_stat_statements (the test cannot discriminate)"
        );

        // ── Act ────────────────────────────────────────────────────────────
        let missing = rt
            .block_on(get_missing_sargable_indexes(&pool, &[], 1, max_queries))
            .expect("get_missing_sargable_indexes must succeed");

        // ── Assert: the foreign workload produced NO proposal here ────────
        let decoy_hits: Vec<(String, String)> = missing
            .iter()
            .filter(|m| m.tablename == DECOY)
            .map(|m| (m.schemaname.clone(), m.tablename.clone()))
            .collect();
        assert!(
            decoy_hits.is_empty(),
            "a workload from ANOTHER database must not produce a proposal on \
             this database's same-named table; got: {decoy_hits:?}"
        );

        // ── Teardown ───────────────────────────────────────────────────────
        let client = rt.block_on(pool.get()).unwrap();
        rt.block_on(async {
            if !bait_existed {
                client
                    .execute("DROP TABLE IF EXISTS x6_decoy_tbl", &[])
                    .await
                    .unwrap();
            }
            client
                .execute("DROP DATABASE IF EXISTS pgindexai_xdb", &[])
                .await
                .unwrap();
        });
    }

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

    #[test]
    fn test_fragmented_indexes_respect_schema_scope_live() {
        // CWE-863 (CodeQL #5), fragmentation branch: `get_fragmented_indexes`
        // ignored `analysis.schemas` too — bloated indexes in an excluded
        // schema were still REINDEX candidates.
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
            eprintln!(
                "SKIP test_fragmented_indexes_respect_schema_scope_live: no local PostgreSQL"
            );
            return;
        };
        if rt.block_on(pool.get()).is_err() {
            eprintln!(
                "SKIP test_fragmented_indexes_respect_schema_scope_live: PostgreSQL not reachable"
            );
            return;
        };

        const SCHEMA: &str = "x5_frag_decoy";
        const IDX: &str = "x5_frag_decoy_idx";

        // ── Setup: a churned btree index in a schema OUTSIDE the scope.
        // (The score is irrelevant to this assertion: the function returns
        // every btree candidate up to LIMIT and the ANALYZER thresholds —
        // the scope must be enforced at the query level.) ──
        {
            let client = rt.block_on(pool.get()).unwrap();
            rt.block_on(async {
                client
                    .execute("DROP SCHEMA IF EXISTS x5_frag_decoy CASCADE", &[])
                    .await
                    .unwrap();
                client
                    .execute("CREATE SCHEMA x5_frag_decoy", &[])
                    .await
                    .unwrap();
                client
                    .execute("CREATE TABLE x5_frag_decoy.x5_frag_decoy_tbl (id int)", &[])
                    .await
                    .unwrap();
                client
                    .execute(
                        "INSERT INTO x5_frag_decoy.x5_frag_decoy_tbl SELECT g FROM generate_series(1, 5000) g",
                        &[],
                    )
                    .await
                    .unwrap();
                client
                    .execute(
                        "CREATE INDEX x5_frag_decoy_idx ON x5_frag_decoy.x5_frag_decoy_tbl (id)",
                        &[],
                    )
                    .await
                    .unwrap();
                client
                    .execute("DELETE FROM x5_frag_decoy.x5_frag_decoy_tbl WHERE id <= 4000", &[])
                    .await
                    .unwrap();
            });
        }

        // Pre-condition (discrimination): the decoy is a btree index with
        // non-zero size in the catalog.
        let relpages: i64 = rt.block_on(async {
            let client = pool.get().await.unwrap();
            client
                .query_one(
                    "SELECT pg_relation_size(s.indexrelid) / 8192 \
                     FROM pg_stat_user_indexes s \
                     WHERE s.schemaname = $1 AND s.indexrelname = $2",
                    &[&SCHEMA, &IDX],
                )
                .await
                .expect("decoy index must be visible in pg_stat_user_indexes")
                .get(0)
        });
        assert!(
            relpages > 0,
            "setup failed: the decoy index has no pages (relpages={relpages})"
        );

        // ── Act ────────────────────────────────────────────────────────────
        let unscoped = rt
            .block_on(get_fragmented_indexes(&pool, &[], 1000, false))
            .expect("get_fragmented_indexes (no scope) must succeed");
        let scoped = rt
            .block_on(get_fragmented_indexes(
                &pool,
                &["public".to_string()],
                1000,
                false,
            ))
            .expect("get_fragmented_indexes (scope) must succeed");

        // Discrimination: WITHOUT a scope the decoy IS in the candidate pool…
        assert!(
            unscoped
                .iter()
                .any(|i| i.schemaname == SCHEMA && i.indexname == IDX),
            "without a scope the decoy index must be a fragmentation candidate"
        );
        // …but WITH a scope excluding it, it must NOT be.
        assert!(
            !scoped.iter().any(|i| i.schemaname == SCHEMA),
            "an index outside the configured scope must never be a REINDEX \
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
                .execute("DROP SCHEMA IF EXISTS x5_frag_decoy CASCADE", &[])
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

    #[test]
    fn test_truncate_query_multibyte_safe() {
        let long = "中".repeat(300);
        let t = truncate_query(&long);
        assert!(t.len() <= 200 + 3); // 200 + "..."
        assert!(t.ends_with("..."));
        // No panic = cut on a valid character boundary
    }

    // ── bloat_score_from_leaf_density ─────────────────────────────────
    // Anchors below were measured on PostgreSQL 16 / pgstattuple 1.5.

    #[test]
    fn test_bloat_score_healthy_indexes_score_near_zero() {
        // Measured leaf fills of healthy (freshly built) indexes:
        // 89.80, 89.83, 89.92, 90.05 — all must score well below the
        // 50 % proposal threshold.
        for d in [0.8980, 0.8983, 0.8992, 0.9005, 0.95, 1.0] {
            assert!(
                bloat_score_from_leaf_density(d) < 0.02,
                "healthy fill {d} should score < 0.02"
            );
        }
    }

    #[test]
    fn test_bloat_score_worst_case_scores_at_most_one() {
        // 50 % churn + VACUUM anchors: 45.06 % (clean table), and the
        // demo acceptance state: 45.13 % (pkey), 45.87 %, 46.64 %, 51.97 %
        // — all score ~1.0 (the maximum).
        for d in [0.4506, 0.4513, 0.4587, 0.4664, 0.5197] {
            assert!(
                bloat_score_from_leaf_density(d) > 0.84,
                "worst-case fill {d} should score > 0.84"
            );
        }
        // At and below the worst-case anchor → clamped to exactly 1.0
        assert!((bloat_score_from_leaf_density(0.45) - 1.0).abs() < 1e-9);
        assert!((bloat_score_from_leaf_density(0.30) - 1.0).abs() < 1e-9);
        assert!((bloat_score_from_leaf_density(0.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn test_bloat_score_all_demo_acceptance_values_pass_threshold() {
        // Real densities measured on the demo database in the acceptance
        // scenario (50 % churn → VACUUM → ANALYZE), against the 50 %
        // threshold of sql/pgindexai.test.yaml.
        for d in [0.4513, 0.4587, 0.4664, 0.5197] {
            let score = bloat_score_from_leaf_density(d) * 100.0;
            assert!(score >= 50.0, "density {d} → score {score} must be >= 50");
        }
        // The worst case of the demo (idx_items_order, 51.97 % fill):
        let s = bloat_score_from_leaf_density(0.5197) * 100.0;
        assert!((s - 84.5).abs() < 0.2, "expected ~84.5, got {s}");
    }

    #[test]
    fn test_bloat_score_linear_interpolation() {
        // 67.5 % is exactly the midpoint of [45 %, 90 %] → 0.5
        assert!((bloat_score_from_leaf_density(0.675) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn test_bloat_score_nan_and_out_of_range_are_safe() {
        // NaN / infinities must never leak into the score (no panic, no NaN)
        assert_eq!(bloat_score_from_leaf_density(f64::NAN), 0.0);
        assert_eq!(bloat_score_from_leaf_density(f64::INFINITY), 0.0);
        assert_eq!(bloat_score_from_leaf_density(f64::NEG_INFINITY), 0.0);
        // Out-of-range inputs are clamped to [0, 1]
        assert!((bloat_score_from_leaf_density(-0.5) - 1.0).abs() < 1e-9);
        assert_eq!(bloat_score_from_leaf_density(1.5), 0.0);
    }

    // ── like_prefix_is_sargable (wildcards anywhere defeat a B-tree) ───

    #[test]
    fn test_like_prefix_sargable_cases() {
        // SARGable: plain literal, or literal prefix + single trailing %
        assert!(like_prefix_is_sargable("abc"));
        assert!(like_prefix_is_sargable("abc%"));
        assert!(like_prefix_is_sargable("a%"));
        // Escaped wildcards are LITERALS → still SARGable
        assert!(like_prefix_is_sargable(r"ab\%")); // literal "ab%"
        assert!(like_prefix_is_sargable(r"ab\_%")); // literal "ab_%"

        // NOT SARGable: leading %, mid-string %, single-char _
        assert!(!like_prefix_is_sargable("%")); // matches everything
        assert!(!like_prefix_is_sargable("%abc"));
        assert!(!like_prefix_is_sargable("ab%cd")); // regression: mid %
        assert!(!like_prefix_is_sargable("ab_%")); // _ defeats the prefix
        assert!(!like_prefix_is_sargable("ab_cd%"));
    }

    #[test]
    fn test_like_mid_wildcard_is_not_proposed_end_to_end() {
        // Regression: `LIKE 'ab%cd'` used to be marked SARGable → a B-tree
        // was proposed that PostgreSQL can never use for that predicate.
        let set = colset("SELECT * FROM public.t WHERE code LIKE 'ab%cd'");
        assert!(!set.contains(&("public".to_string(), "t".to_string(), "code".to_string())));
        // And the genuine prefix still is proposed
        let set = colset("SELECT * FROM public.t WHERE code LIKE 'ab%'");
        assert!(set.contains(&("public".to_string(), "t".to_string(), "code".to_string())));
    }

    // ── is_column_covered_by_index (partial / expression indexes) ──────

    #[test]
    fn test_index_coverage_simple_columns() {
        let def = "CREATE INDEX idx ON public.t USING btree (a, b DESC)";
        assert!(is_column_covered_by_index(def, "a"));
        assert!(is_column_covered_by_index(def, "b"));
        assert!(!is_column_covered_by_index(def, "c"));
        // Case-insensitive
        assert!(is_column_covered_by_index(def, "A"));
    }

    #[test]
    fn test_index_coverage_partial_index_where_parens() {
        // Regression (rfind('(') bug): the LAST paren group is inside the
        // WHERE clause, not the column list. The column list is (a) — the
        // WHERE mentions column b, which must NOT count as coverage.
        let def = "CREATE INDEX idx ON public.t USING btree (a) WHERE (b > 5)";
        assert!(is_column_covered_by_index(def, "a"));
        assert!(!is_column_covered_by_index(def, "b"));

        // Same column on both sides: coverage comes from the column list
        let def = "CREATE INDEX idx ON public.t USING btree (a) WHERE a IS NULL";
        assert!(is_column_covered_by_index(def, "a"));
        assert!(!is_column_covered_by_index(def, "b"));
    }

    #[test]
    fn test_index_coverage_expression_index() {
        // An expression index does NOT cover the bare column underneath
        // (it serves a different predicate: lower(email) ≠ email).
        let def = "CREATE INDEX idx ON public.t USING btree ((lower(email)))";
        assert!(!is_column_covered_by_index(def, "email"));
    }

    #[test]
    fn test_index_coverage_unique_and_include() {
        let def = "CREATE UNIQUE INDEX idx ON public.t USING btree (a) INCLUDE (b) WHERE c > 0";
        assert!(is_column_covered_by_index(def, "a"));
        // b is in INCLUDE (covered columns) — the check is about the
        // *key* columns; conservatively we do not count it.
        assert!(!is_column_covered_by_index(def, "c"));
    }

    // ── legacy_frag_score (shared 50/30/20 weighting) ──────────────────

    #[test]
    fn test_legacy_frag_score_weights() {
        // All signals at maximum: 0.5 + 0.3 + 0.2 = 1.0
        assert!((legacy_frag_score(1.0, 1.0, 0, 101) - 1.0).abs() < 1e-9);
        // Only the dead-tuples ratio
        assert!((legacy_frag_score(1.0, 0.0, 1, 10) - 0.5).abs() < 1e-9);
        // Only the unanalyzed-modifications ratio
        assert!((legacy_frag_score(0.0, 1.0, 1, 10) - 0.3).abs() < 1e-9);
        // Large index (> 100 pages) never scanned → 0.2 bonus
        assert!((legacy_frag_score(0.0, 0.0, 0, 101) - 0.2).abs() < 1e-9);
        // Never scanned but SMALL (≤ 100 pages) → no bonus
        assert_eq!(legacy_frag_score(0.0, 0.0, 0, 100), 0.0);
        // Scanned, even if large → no bonus
        assert_eq!(legacy_frag_score(0.0, 0.0, 1, 10_000), 0.0);
        // Never exceeds 1.0
        assert!(legacy_frag_score(1.0, 1.0, 0, 10_000) <= 1.0);
    }

    // ── NULL predicate polarity (IS NULL vs IS NOT NULL) ───────────────

    #[test]
    fn test_parser_keeps_null_polarity() {
        // Regression: both polarities used to be labeled "IS NULL",
        // losing the information the planner and the variant choice need.
        let op = operator_of("SELECT * FROM public.t WHERE a IS NULL", "a");
        assert_eq!(op.as_deref(), Some("IS NULL"));
        let op = operator_of("SELECT * FROM public.t WHERE a IS NOT NULL", "a");
        assert_eq!(op.as_deref(), Some("IS NOT NULL"));
    }

    // ── null_predicate_plan (selectivity gate + variant steering) ──────

    #[test]
    fn test_null_plan_is_null_polarity() {
        // IS NULL selects `null_frac` of the table.
        // Non-selective (< 50 %) → propose the STANDARD B-tree (the
        // `WHERE col IS NOT NULL` variant cannot serve it).
        assert_eq!(null_predicate_plan("IS NULL", 0.05), Some(false));
        assert_eq!(null_predicate_plan("IS NULL", 0.49), Some(false));
        // Boundary: exactly 50 % → BLOCKED (planner will seq-scan).
        assert_eq!(null_predicate_plan("IS NULL", 0.50), None);
        // Non-selective (≥ 50 %) → BLOCKED (the ping-pong case: mostly-
        // NULL column queried `IS NULL` = the majority of rows).
        assert_eq!(null_predicate_plan("IS NULL", 0.90), None);
        assert_eq!(null_predicate_plan("IS NULL", 1.0), None);
    }

    #[test]
    fn test_null_plan_is_not_null_polarity() {
        // IS NOT NULL selects `1 - null_frac` of the table.
        // Non-selective (< 50 %) → propose the FILTERED variant
        // (`WHERE col IS NOT NULL` — the ideal partial index).
        assert_eq!(null_predicate_plan("IS NOT NULL", 0.99), Some(true));
        assert_eq!(null_predicate_plan("IS NOT NULL", 0.51), Some(true));
        // Boundary: exactly 50 % → BLOCKED.
        assert_eq!(null_predicate_plan("IS NOT NULL", 0.50), None);
        // Non-selective (≥ 50 %) → BLOCKED (mostly-NOT-NULL column:
        // `IS NOT NULL` = the majority of rows).
        assert_eq!(null_predicate_plan("IS NOT NULL", 0.10), None);
        assert_eq!(null_predicate_plan("IS NOT NULL", 0.0), None);
    }

    #[test]
    fn test_null_plan_ignores_other_operators_and_bad_stats() {
        // Not a NULL predicate → not this function's business (None).
        assert_eq!(null_predicate_plan("=", 0.05), None);
        assert_eq!(null_predicate_plan("IN", 0.99), None);
        // Broken statistics (NaN) → block rather than guess.
        assert_eq!(null_predicate_plan("IS NULL", f64::NAN), None);
        assert_eq!(null_predicate_plan("IS NOT NULL", f64::NAN), None);
    }

    #[test]
    fn test_extension_schema_resolution_cwe426() {
        // CWE-426 regression: extension_schema() must report the schema an
        // extension is ACTUALLY installed in (read from pg_extension, a
        // catalog immune to search_path shadowing) — and None for an absent
        // extension (never a guessed / defaulted schema).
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
            eprintln!("SKIP test_extension_schema_resolution_cwe426: no local PostgreSQL");
            return;
        };
        // create_pool() is lazy (no I/O): probe and skip cleanly instead of
        // panicking (CI runners have no PostgreSQL).
        if rt.block_on(pool.get()).is_err() {
            eprintln!("SKIP test_extension_schema_resolution_cwe426: PostgreSQL not reachable");
            return;
        }

        rt.block_on(async {
            let client = pool.get().await?;

            // Absent extension → None (the CWE-426 invariant: the resolver
            // must never fall back to a guessed schema such as `public`).
            let absent = extension_schema(&client, "pgindexai_absent_probe").await?;
            assert_eq!(absent, None, "absent extension must resolve to None");

            // Every installed extension must resolve to its EXACT catalog
            // schema (cross-checked row by row against pg_extension).
            let installed: Vec<(String, String)> = client
                .query(
                    "SELECT e.extname, n.nspname \
                     FROM pg_catalog.pg_extension e \
                     JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace",
                    &[],
                )
                .await?
                .into_iter()
                .map(|r| (r.get(0), r.get(1)))
                .collect();
            assert!(
                !installed.is_empty(),
                "expected at least one installed extension (plpgsql)"
            );
            for (ext, nspname) in &installed {
                let resolved = extension_schema(&client, ext).await?;
                assert_eq!(
                    resolved.as_deref(),
                    Some(nspname.as_str()),
                    "extension '{ext}' must resolve to its catalog schema '{nspname}'"
                );
            }
            Ok::<_, Box<dyn std::error::Error + Sync + Send>>(())
        })
        .expect("extension_schema resolution failed");
    }
}
