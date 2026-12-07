//! Helpers shared between the detectors.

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::queries::testutil::test_db;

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
