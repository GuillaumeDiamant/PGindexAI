//! B-tree fragmentation detector: legacy heuristic + physical (pgstattuple) scoring.

use deadpool_postgres::Pool;
use serde::{Deserialize, Serialize};
use tokio_postgres::types::{ToSql, Type};
use tracing::{debug, warn};

use super::shared::extension_schema;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::testutil::test_db;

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
}
