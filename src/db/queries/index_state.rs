//! Index state helpers: existence, validity, invalid-index cleanup.

use deadpool_postgres::Pool;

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
