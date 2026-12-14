#![deny(warnings)]

mod analyzer;
mod config;
mod db;
mod ddl;
mod index_log;
mod laya;
mod naming;
mod profile;
mod state;

use clap::{Parser, Subcommand};
use state::DaemonState;
use std::path::PathBuf;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "pgindexai",
    about = "Real-time PostgreSQL index management driven by Laya decision engine"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Path to configuration file
    #[arg(short, long, global = true)]
    config: Option<PathBuf>,

    /// Analyze and print proposals only — no Laya call, no DDL executed
    #[arg(long, global = true)]
    dry_run: bool,

    /// Emit a per-cycle performance profile (one JSON line per cycle on the
    /// `pgindexai.profile` target): timings per analysis layer, per Laya
    /// call (deep_health + average decision), and DDL time. Zero overhead
    /// when not set. See `sql/bench_profile.sh` for the aggregation.
    #[arg(long, global = true)]
    profile: bool,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run the daemon (continuous analysis cycle)
    Daemon,
    /// Run a single analysis cycle and exit
    Run,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Sync + Send>> {
    let cli = Cli::parse();

    // Load the configuration
    let config_path = cli.config.unwrap_or_else(config::default_config_path);
    let cfg = config::load(&config_path).map_err(|e| format!("Config error: {}", e))?;

    // Initialize logging
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&cfg.logging.level));
    if cfg.logging.format == "json" {
        tracing_subscriber::fmt()
            .with_env_filter(env_filter)
            .with_ansi(false)
            .json()
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    }

    info!("PGindexAI starting...");

    // Create the PostgreSQL connection pool (TLS per ssl_mode, configurable size)
    let pool = db::create_pool(&cfg.postgresql, &cfg.pg_pool).await?;

    // Check that pg_stat_statements is enabled → daemon state
    let daemon_state = check_pg_stat_statements(&pool).await?;
    if daemon_state == DaemonState::Degraded {
        warn!("Daemon running in DEGRADED mode: pg_stat_statements missing.");
        warn!("Missing-index detection is DISABLED until the extension is installed.");
    }

    // Check that pgstattuple is installed (OPTIONAL extension).
    // Absence does NOT degrade the daemon: the fragmentation detector
    // falls back to the legacy heuristic (which is blind to bloat left
    // behind by VACUUM — see the physical bloat criterion in queries.rs).
    check_pgstattuple(&pool).await;

    // Create the Laya client
    //
    // v0.4.0: the channel is ALWAYS TLS — the daemon connects to
    // `laya-tls-proxy` (`laya.url`, 127.0.0.1:8443) with the proxy's SPKI
    // pinned (`laya.tls_pinned_spki_sha256`); a wrong key fails the handshake
    // (fail-closed, no plaintext fallback).
    //
    // CWE-306 (v0.3.3): the bearer token (`laya.api_key` here, `LAYA_API_KEY`
    // on the Laya service — the installer generates both from the same random
    // value) authenticates the daemon to the real Laya engine behind the
    // proxy (defense-in-depth). A 401 from Laya blocks ALL decisions (fail-
    // closed). A missing key keeps pre-v0.3.3 deployments working but leaves
    // the channel unauthenticated — warned, never silent.
    if cfg.laya.api_key.is_none() {
        warn!(
            "laya.api_key is NOT set — the channel to Laya is UNAUTHENTICATED. \
             Set `LAYA_API_KEY` on the Laya service and the same value in \
             `laya.api_key` here (install.sh generates both)."
        );
    }
    let laya = laya::LayaClient::new(
        &cfg.laya.url,
        cfg.laya.timeout_seconds,
        cfg.laya.api_key.clone(),
        cfg.laya.tls_pinned_spki_sha256.as_deref(),
    )?;

    // DEEP health check: an actual test payload, not just GET /health
    match laya.deep_health().await {
        Ok(status) => info!("Laya deep health OK at {} ({})", cfg.laya.url, status),
        Err(e) => {
            warn!("Laya deep health FAILED at {}: {}", cfg.laya.url, e);
            warn!("Decisions will be SKIPPED (no fallback) until Laya is available.");
        }
    }

    if cli.dry_run {
        info!("DRY-RUN mode: proposals will be printed but NOT executed (no Laya, no DDL)");
    }

    match cli.command {
        Command::Daemon => {
            run_daemon(pool, laya, cfg, daemon_state, cli.dry_run, cli.profile).await
        }
        Command::Run => run_once(pool, laya, cfg, daemon_state, cli.dry_run, cli.profile).await,
    }
}

/// Run a single cycle
async fn run_once(
    pool: deadpool_postgres::Pool,
    laya: laya::LayaClient,
    cfg: config::Config,
    daemon_state: DaemonState,
    dry_run: bool,
    with_profile: bool,
) -> Result<(), Box<dyn std::error::Error + Sync + Send>> {
    let analyzer = analyzer::Analyzer::new(pool, laya, cfg, daemon_state);

    let cycle_start = std::time::Instant::now();
    // `None` when `--profile` is not set: nothing is measured, zero overhead.
    let mut prof = if with_profile {
        Some(profile::CycleProfile::new(dry_run))
    } else {
        None
    };

    // Analyze
    let proposals = match analyzer.analyze_cycle(prof.as_mut()).await {
        Ok(p) => p,
        Err(e) => {
            error!("Analysis error: {e}");
            Vec::new()
        }
    };
    info!("Analysis complete: {} proposals generated", proposals.len());

    for p in &proposals {
        info!("Proposal: [{}] {}", p.action, p.reason);
    }

    if dry_run {
        info!(
            "DRY-RUN: skipping Laya + DDL — {} proposal(s) NOT applied",
            proposals.len()
        );
        if let Some(p) = prof.as_mut() {
            p.finish(&cycle_start, proposals.len());
            p.emit();
        }
        return Ok(());
    }

    // Apply the Laya decisions
    let result = analyzer.apply_proposals(&proposals, prof.as_mut()).await?;
    info!(
        "Applied: {} proposal(s), skipped (no-op): {}",
        result.applied.len(),
        result.skipped.len()
    );

    if let Some(p) = prof.as_mut() {
        p.finish(&cycle_start, proposals.len());
        p.emit();
    }

    Ok(())
}

/// Daemon mode: continuous analysis loop, graceful shutdown (SIGINT / SIGTERM)
async fn run_daemon(
    pool: deadpool_postgres::Pool,
    laya: laya::LayaClient,
    cfg: config::Config,
    daemon_state: DaemonState,
    dry_run: bool,
    with_profile: bool,
) -> Result<(), Box<dyn std::error::Error + Sync + Send>> {
    let cycle_secs = cfg.thresholds.cycle_seconds;

    info!(
        "Daemon started. Cycle: {}s, state: {:?}, dry_run: {}",
        cycle_secs, daemon_state, dry_run
    );

    // The analyzer (and its log writer) is created once, then reused on each cycle
    let analyzer = analyzer::Analyzer::new(pool, laya, cfg, daemon_state);

    let mut shutdown = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    loop {
        let start = std::time::Instant::now();
        // One profile per cycle (`None` when `--profile` is not set).
        let mut prof = if with_profile {
            Some(profile::CycleProfile::new(dry_run))
        } else {
            None
        };

        // Analyze
        let proposals = match analyzer.analyze_cycle(prof.as_mut()).await {
            Ok(p) => p,
            Err(e) => {
                error!("Analysis error: {e}");
                Vec::new()
            }
        };

        let duration = start.elapsed().as_millis() as f64;

        info!(
            "Analysis complete: {} proposals ({}ms)",
            proposals.len(),
            duration
        );
        for p in &proposals {
            info!("Proposal: [{}] {}", p.action, p.reason);
        }

        // Apply (unless dry-run)
        if !dry_run {
            match analyzer.apply_proposals(&proposals, prof.as_mut()).await {
                Ok(result) => {
                    info!(
                        "Applied: {} proposal(s), skipped (no-op): {}",
                        result.applied.len(),
                        result.skipped.len()
                    );
                }
                Err(e) => {
                    error!("Apply error: {e}");
                }
            }
        } else {
            info!("DRY-RUN: skipping Laya + DDL this cycle");
        }

        if let Some(p) = prof.as_mut() {
            p.finish(&start, proposals.len());
            p.emit();
        }

        // Wait for the next cycle — interruptible by Ctrl-C or SIGTERM
        let sleep_dur = std::time::Duration::from_secs(cycle_secs);
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = tokio::signal::ctrl_c() => {
                info!("SIGINT received — shutting down gracefully (next cycle skipped)");
                break;
            }
            _ = shutdown.recv() => {
                info!("SIGTERM received — shutting down gracefully (next cycle skipped)");
                break;
            }
        }
    }

    info!("Daemon stopped.");
    Ok(())
}

/// Check that pg_stat_statements is enabled and return the daemon state
async fn check_pg_stat_statements(
    pool: &deadpool_postgres::Pool,
) -> Result<DaemonState, Box<dyn std::error::Error + Sync + Send>> {
    let client = pool.get().await?;
    let row = client
        .query_opt(
            "SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements'",
            &[],
        )
        .await?;

    if row.is_none() {
        warn!("pg_stat_statements is NOT installed!");
        warn!("This extension is REQUIRED for missing-index detection.");
        warn!("To fix:");
        warn!("  1. Add to postgresql.conf: shared_preload_libraries = 'pg_stat_statements'");
        warn!("  2. Restart PostgreSQL");
        warn!("  3. Run: CREATE EXTENSION IF NOT EXISTS pg_stat_statements;");
        warn!("Daemon continues in DEGRADED mode: unused/fragmentation detection works,");
        warn!("but missing-index detection is DISABLED (no data source).");
        Ok(DaemonState::Degraded)
    } else {
        info!("pg_stat_statements is active");
        Ok(DaemonState::Healthy)
    }
}

/// Check that pgstattuple is installed (OPTIONAL extension).
/// Absence does NOT change the daemon state: the fragmentation detector
/// degrades gracefully to the legacy heuristic (dead tuples + unanalyzed
/// modifications), which underestimates bloat after VACUUM/ANALYZE.
async fn check_pgstattuple(pool: &deadpool_postgres::Pool) {
    let Ok(client) = pool.get().await else {
        return;
    };
    let Ok(row) = client
        .query_opt(
            "SELECT n.nspname \
             FROM pg_catalog.pg_extension e \
             JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
             WHERE e.extname = 'pgstattuple'",
            &[],
        )
        .await
    else {
        return;
    };
    let Some(schema) = row.and_then(|r| r.get::<_, Option<String>>(0)) else {
        warn!("pgstattuple is NOT installed: PHYSICAL BLOAT detection is DISABLED.");
        warn!("The fragmentation detector falls back to the legacy heuristic, which is");
        warn!("blind to bloat left behind by VACUUM/ANALYZE (dead-tuple counters are reset).");
        warn!("To enable:  CREATE EXTENSION pgstattuple;");
        warn!("(since pgstattuple 1.5, the connection user must be a SUPERUSER");
        warn!("or a member of pg_stat_scan_tables to call pgstatindex()).");
        return;
    };
    // CWE-426 (Untrusted Search Path): the function name in
    // has_function_privilege() is resolved via the session search_path when
    // unqualified — a shadow function in a schema placed before `public`
    // could fake the privilege answer. Qualify it with the extension's
    // actual schema (from the catalog), and refuse exotic names outright.
    if !crate::naming::is_simple_identifier(&schema) {
        warn!("pgstattuple is installed in schema '{schema}' (not a simple identifier) —");
        warn!("privilege check skipped, PHYSICAL BLOAT detection is DISABLED.");
        return;
    }
    // Extension present — also verify the CALL privilege. Since
    // pgstattuple 1.5, pgstatindex() (full index scan) is restricted to
    // SUPERUSER or members of pg_stat_scan_tables; a missing grant would
    // otherwise surface as a per-cycle WARN. Report it ONCE at startup,
    // with the least-privilege fix (no superuser needed).
    let has_priv = client
        .query_opt(
            &format!(
                "SELECT has_function_privilege(current_user, '{schema}.pgstatindex(regclass)', 'EXECUTE')"
            ),
            &[],
        )
        .await
        .ok()
        .flatten()
        .and_then(|r| r.get::<_, Option<bool>>(0))
        .unwrap_or(false);
    if has_priv {
        info!("pgstattuple is active (physical bloat detection enabled)");
    } else {
        warn!("pgstattuple is installed, but the connection role CANNOT call pgstatindex()");
        warn!("(permission denied — since pgstattuple 1.5 it requires SUPERUSER or pg_stat_scan_tables).");
        warn!("PHYSICAL BLOAT detection degrades to the legacy heuristic (a WARN repeats every cycle).");
        warn!("Least-privilege fix (no superuser needed):");
        warn!("  sudo -u postgres psql -d <db> -c \"GRANT pg_stat_scan_tables TO <role>;\"");
    }
}
