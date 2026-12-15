use deadpool_postgres::Pool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, info, warn};

use crate::config::Config;
use crate::db::queries;
use crate::ddl;
use crate::index_log::IndexLogWriter;
use crate::laya::{DecisionAction, LayaClient, Proposal};
use crate::naming;
use crate::profile::CycleProfile;
use crate::state::DaemonState;

/// Length limit for identifiers copied into a `reason` (Laya payload)
const SANITIZED_MAX_LEN: usize = 64;

/// Result of a proposal application pass: the DDL actually
/// executed (`applied`) is distinguished from idempotent no-ops (`skipped`:
/// index already present / already absent). Previously, no-ops were
/// counted as "applied" — the two are now reported separately.
#[derive(Debug, Clone)]
pub struct ApplyResult {
    /// Proposals whose DDL was executed
    pub applied: Vec<Proposal>,
    /// Proposals with no effect (object already present / already absent)
    pub skipped: Vec<Proposal>,
}

pub struct Analyzer {
    pool: Pool,
    laya: LayaClient,
    config: Config,
    daemon_state: DaemonState,
    /// Shared (synchronous log, short-lived mutex) — never locked
    /// across an `await` by the caller.
    log_writer: Arc<IndexLogWriter>,
}

impl Analyzer {
    pub fn new(pool: Pool, laya: LayaClient, config: Config, daemon_state: DaemonState) -> Self {
        let il = &config.index_logging;
        let log_writer = Arc::new(IndexLogWriter::new(
            il.enabled,
            &il.verbosity,
            &il.log_file,
            il.max_file_size_bytes,
            il.max_files,
        ));
        Self {
            pool,
            laya,
            config,
            daemon_state,
            log_writer,
        }
    }

    /// Proposal budget per cycle (config default: 20)
    fn cap(&self) -> u32 {
        self.config.thresholds.max_proposals_per_cycle
    }

    /// Run a full analysis cycle.
    ///
    /// `profile` (opt-in via `--profile`): when `Some`, each analysis layer
    /// records its wall time; the cycle is then profiled end-to-end by the
    /// caller. When `None`, nothing is measured.
    pub async fn analyze_cycle(
        &self,
        mut profile: Option<&mut CycleProfile>,
    ) -> Result<Vec<Proposal>, Box<dyn std::error::Error + Sync + Send>> {
        let mut proposals = Vec::new();

        // 1. Unused index analysis (observation window required)
        if self.config.actions.drop_unused {
            let t = Instant::now();
            let layer = self.analyze_unused().await?;
            if let Some(p) = profile.as_mut() {
                p.set_unused(&t);
            }
            proposals.extend(layer);
        }

        // 2. Fragmentation analysis
        if self.config.actions.rebuild_fragmented {
            let t = Instant::now();
            let layer = self.analyze_fragmentation().await?;
            if let Some(p) = profile.as_mut() {
                p.set_fragmentation(&t);
            }
            proposals.extend(layer);
        }

        // 3. Missing SARGable index detection
        //    → DISABLED in degraded state (pg_stat_statements missing)
        if self.daemon_state.is_degraded() {
            warn!("DEGRADED mode: missing-index detection is DISABLED (pg_stat_statements unavailable)");
        } else {
            let t = Instant::now();
            let layer = self.analyze_missing_sargable().await?;
            if let Some(p) = profile.as_mut() {
                p.set_sargable(&t);
            }
            proposals.extend(layer);
        }

        // Total budget per cycle (each detector is also bounded in SQL)
        let cap = self.cap();
        if proposals.len() > cap as usize {
            warn!(
                "Proposals cap reached: {} > {} — {} proposal(s) dropped this cycle (will be re-detected next)",
                proposals.len(),
                cap,
                proposals.len() - cap as usize
            );
            proposals.truncate(cap as usize);
        }

        // Attribute the proposals (post-cap) to their source layer: each
        // detector emits exactly one action kind, so the action is the layer.
        if let Some(p) = profile.as_mut() {
            for proposal in &proposals {
                p.add_layer_proposal(proposal.action);
            }
        }

        debug!(
            "Analysis cycle complete: {} proposals generated",
            proposals.len()
        );
        Ok(proposals)
    }

    /// Check that a catalog identifier is safe to inject into DDL /
    /// a Laya payload. Otherwise: warning + exclusion (no blind execution).
    fn guard_identifier(&self, kind: &str, name: &str) -> bool {
        if naming::is_simple_identifier(name) {
            true
        } else {
            warn!("Identifier '{name}' ({kind}) does not match [a-z_][a-z0-9_]* — excluded from the management scope");
            false
        }
    }

    /// Upper bound on the zero-scan indexes tracked per cycle. The
    /// observation clock must cover EVERY unused index (not just the
    /// proposal budget) or the clocks of the indexes outside the budget
    /// would be pruned and they could never become eligible.
    const TRACKING_MAX_ROWS: i64 = 10_000;

    /// Analyze unused indexes
    ///
    /// Two gates (CodeQL #9 / CWE-841): the global one (server uptime
    /// ≥ window) and the per-index one — each index must have been
    /// observed unused for the full window before it is a DROP
    /// candidate. A brand-new index (created after startup, or whose
    /// statistics were just reset) starts its clock at first sight.
    async fn analyze_unused(
        &self,
    ) -> Result<Vec<Proposal>, Box<dyn std::error::Error + Sync + Send>> {
        let threshold_minutes = self.config.thresholds.unused_minutes;

        // Observation window: counters are reset on restart.
        // If the server has been up for less than `unused_minutes`, we don't judge.
        if !queries::observation_window_ok(&self.pool, threshold_minutes).await? {
            debug!(
                "Server uptime < {}min (unused threshold): skipping unused-index analysis this cycle",
                threshold_minutes
            );
            return Ok(Vec::new());
        }

        let schemas = &self.config.analysis.schemas;
        let candidates =
            queries::get_unused_indexes(&self.pool, schemas, Self::TRACKING_MAX_ROWS).await?;

        // Per-index observation window: the clock of each zero-scan
        // index starts (or continues) now; only indexes observed unused
        // for the full window are eligible.
        let tracked = queries::track_unused_indexes(
            &self.pool,
            &candidates
                .iter()
                .map(|i| (i.schemaname.clone(), i.indexname.clone()))
                .collect::<Vec<_>>(),
            threshold_minutes,
        )
        .await?;
        let eligible: HashMap<(String, String), chrono::DateTime<chrono::Utc>> = tracked
            .into_iter()
            .map(|t| ((t.schemaname, t.indexname), t.first_seen))
            .collect();

        let mut proposals = Vec::new();
        // Proposal budget (top-N by size, as before).
        for idx in candidates.iter().take(self.cap() as usize) {
            if !(self.guard_identifier("schema", &idx.schemaname)
                && self.guard_identifier("table", &idx.tablename)
                && self.guard_identifier("index", &idx.indexname))
            {
                continue;
            }

            let Some(since) = eligible.get(&(idx.schemaname.clone(), idx.indexname.clone())) else {
                debug!(
                    "{}.{} observed unused for less than {}min — not a DROP candidate yet",
                    idx.schemaname, idx.indexname, threshold_minutes
                );
                continue;
            };

            let reason = format!(
                "Index {} on {}.{} never scanned; observed unused since {} (window: {}min). Size: {} bytes.",
                idx.indexname,
                idx.schemaname,
                idx.tablename,
                since.to_rfc3339(),
                threshold_minutes,
                idx.size_bytes
            );

            let ddl = format!("DROP INDEX IF EXISTS {}.{}", idx.schemaname, idx.indexname);

            proposals.push(Proposal {
                action: DecisionAction::DropIndex,
                ddl,
                reason,
                confidence: 0.0, // Will be updated by Laya
                table: idx.tablename.clone(),
                schema: idx.schemaname.clone(),
                index_name: Some(idx.indexname.clone()),
                column: None,
                index_method: None, // DROP INDEX: not applicable
                null_predicate: None,
            });
        }

        Ok(proposals)
    }

    /// Analyze index fragmentation (online rebuild: CONCURRENTLY)
    async fn analyze_fragmentation(
        &self,
    ) -> Result<Vec<Proposal>, Box<dyn std::error::Error + Sync + Send>> {
        let schemas = &self.config.analysis.schemas;
        let fragmented = queries::get_fragmented_indexes(
            &self.pool,
            schemas,
            self.cap() as i64,
            self.config.thresholds.use_index_bloat,
        )
        .await?;
        let mut proposals = Vec::new();
        let threshold_pct = self.config.thresholds.fragmentation_pct;

        for idx in fragmented {
            if idx.fragmentation_pct >= threshold_pct as f64 {
                if !(self.guard_identifier("schema", &idx.schemaname)
                    && self.guard_identifier("table", &idx.tablename)
                    && self.guard_identifier("index", &idx.indexname))
                {
                    continue;
                }

                // When the physical bloat criterion (pgstattuple) was
                // available, surface the measured leaf fill — the real
                // evidence behind the score.
                let reason = match idx.leaf_density {
                    Some(d) => format!(
                        "Index {}.{} fragmentation at {:.1}% (threshold: {}%). Pages: {}, leaf fill: {:.1}% (healthy ~90%).",
                        idx.schemaname,
                        idx.indexname,
                        idx.fragmentation_pct,
                        threshold_pct,
                        idx.relpages,
                        d * 100.0
                    ),
                    None => format!(
                        "Index {}.{} fragmentation at {:.1}% (threshold: {}%). Pages: {}.",
                        idx.schemaname,
                        idx.indexname,
                        idx.fragmentation_pct,
                        threshold_pct,
                        idx.relpages
                    ),
                };

                let ddl = format!(
                    "REINDEX INDEX CONCURRENTLY {}.{}",
                    idx.schemaname, idx.indexname
                );

                proposals.push(Proposal {
                    action: DecisionAction::RebuildIndex,
                    ddl,
                    reason,
                    confidence: 0.0,
                    table: idx.tablename,
                    schema: idx.schemaname,
                    index_name: Some(idx.indexname),
                    column: None,
                    index_method: None, // REINDEX: not applicable
                    null_predicate: None,
                });
            }
        }

        Ok(proposals)
    }

    /// Detect SARGable queries lacking an index
    async fn analyze_missing_sargable(
        &self,
    ) -> Result<Vec<Proposal>, Box<dyn std::error::Error + Sync + Send>> {
        let schemas = &self.config.analysis.schemas;
        let min_calls = self.config.thresholds.min_sargable_rows;
        let missing = queries::get_missing_sargable_indexes(
            &self.pool,
            schemas,
            min_calls as i64,
            self.cap() as i64,
        )
        .await?;
        let mut proposals = Vec::new();

        for miss in missing {
            // Ignore system catalogs (pg_* tables) and system schemas:
            // we never index monitoring views or information_schema views.
            if miss.tablename.starts_with("pg_")
                || matches!(
                    miss.schemaname.as_str(),
                    "pg_catalog" | "information_schema" | "pg_toast"
                )
            {
                debug!(
                    "Skipping system table {}.{}",
                    miss.schemaname, miss.tablename
                );
                continue;
            }

            // Table cardinality to estimate the size of the future index
            let cardinality =
                queries::get_table_cardinality(&self.pool, &miss.schemaname, &miss.tablename)
                    .await
                    .unwrap_or(crate::db::queries::TableCardinality {
                        reltuples: 0.0,
                        relpages: 0,
                    });

            for col in &miss.sargable_columns {
                if !(self.guard_identifier("schema", &miss.schemaname)
                    && self.guard_identifier("table", &miss.tablename)
                    && self.guard_identifier("column", &col.column_name))
                {
                    continue;
                }

                // GIN/GIST detection can be disabled (B-tree-only proposals —
                // the pre-GIN/GIST behavior). `index_method` already encodes
                // the decision ("btree" for scalar operators, "gin"/"gist"
                // for containment / full-text / overlap operators).
                if !col.index_method.eq_ignore_ascii_case("btree")
                    && !self.config.thresholds.use_gin_gist_detection
                {
                    debug!(
                        "GIN/GIST detection disabled — skipping {}.{} (would be a {} index)",
                        miss.schemaname, miss.tablename, col.index_method
                    );
                    continue;
                }

                // NULL predicates (IS NULL / IS NOT NULL): the planner's
                // choice is selectivity-driven (verified on PG 16 — an index
                // scan wins only while the predicate selects less than ~half
                // the table). `null_predicate_plan` therefore:
                //  - BLOCKS predicates expected to select ≥ 50 % of the
                //    table: the index would be created, never scanned,
                //    DROPped as unused, and the same query re-proposed —
                //    the "ping-pong";
                //  - STEERS the variant by polarity: a
                //    `WHERE col IS NOT NULL` partial index CANNOT serve an
                //    `IS NULL` workload (and vice versa), so the default
                //    `null_frac > 0.1` heuristic must not decide here.
                let null_predicate: Option<String> =
                    matches!(col.matched_operator.as_str(), "IS NULL" | "IS NOT NULL")
                        .then(|| col.matched_operator.clone());
                let filtered_override: Option<bool> = if let Some(pred) = &null_predicate {
                    match queries::null_predicate_plan(pred, col.null_frac) {
                        Some(f) => Some(f),
                        None => {
                            let selectivity = if pred.as_str() == "IS NULL" {
                                col.null_frac
                            } else {
                                1.0 - col.null_frac
                            };
                            info!(
                                "Skipping {}.{} ({}) — `{pred}` selects ~{:.0}% of the table; \
                                 an index would not be used (planner will seq-scan)",
                                miss.schemaname,
                                miss.tablename,
                                col.column_name,
                                (selectivity.clamp(0.0, 1.0) * 100.0)
                            );
                            continue;
                        }
                    }
                } else {
                    None
                };

                // Explicit naming convention + length validation
                let idx_name = match naming::generate_index_name(
                    &miss.schemaname,
                    &miss.tablename,
                    &col.column_name,
                ) {
                    Ok(name) => name,
                    Err(e) => {
                        warn!(
                            "Cannot generate index name for {}.{}: {}",
                            miss.schemaname, miss.tablename, e
                        );
                        continue;
                    }
                };

                // Target density per column type (config) → size estimation
                let density = self.density_for_bucket(&col.density_bucket);
                let est_pages = if density > 0.0 && cardinality.reltuples > 0.0 {
                    (cardinality.reltuples / density).ceil() as i64
                } else {
                    0
                };
                // GIN/GIST indexes are typically larger than a B-tree for the
                // same column: apply the configured size factor (1.0 for B-tree).
                let size_factor = self.gin_gist_size_factor(&col.index_method);
                let est_bytes = ((est_pages as f64 * 8192.0) * size_factor).ceil() as i64;

                let method_label = match col.index_method.to_ascii_lowercase().as_str() {
                    "gin" => "GIN",
                    "gist" => "GIST",
                    _ => "B-tree",
                };
                let factor_note = if size_factor > 1.0 {
                    format!(" (×{size_factor} {method_label} size factor)")
                } else {
                    String::new()
                };
                let reason = format!(
                    "SARGable query on {}.{}: {} {} (type: {}, {} calls, {:.1}ms avg, null_frac: {:.2}). \
                     No covering index. Proposed {method_label} index{factor_note}. \
                     Target density for {}: {:.0} tuples/page, estimated index size: {} bytes.",
                    miss.schemaname,
                    miss.tablename,
                    col.column_name,
                    col.matched_operator,
                    sanitize_reason_field(&col.column_type),
                    miss.call_count,
                    miss.mean_exec_time_ms,
                    col.null_frac,
                    col.density_bucket,
                    density,
                    est_bytes
                );

                // Filtered index if the column is nullable by > 10%
                // (default proposed variant — LAYA is free to choose
                // the other variant at apply time, see apply_proposals).
                // NULL predicates OVERRIDE the default: the variant that can
                // actually serve the observed polarity (see
                // `queries::null_predicate_plan`).
                let filtered = filtered_override.unwrap_or(col.is_nullable && col.null_frac > 0.1);

                // Online DDL: CREATE INDEX CONCURRENTLY (does not block writes).
                // The access method (btree/gin/gist) is resolved from
                // (matched operator, column type) — byte-identical to the
                // pre-GIN/GIST DDL when the method is btree.
                let ddl = ddl::build_create_index_ddl(
                    &miss.schemaname,
                    &idx_name,
                    &miss.tablename,
                    &col.column_name,
                    filtered,
                    &col.index_method,
                );

                let action = if filtered {
                    DecisionAction::CreateFilteredIndex
                } else {
                    DecisionAction::CreateIndex
                };

                proposals.push(Proposal {
                    action,
                    ddl,
                    reason,
                    confidence: 0.0,
                    table: miss.tablename.clone(),
                    schema: miss.schemaname.clone(),
                    index_name: Some(idx_name),
                    column: Some(col.column_name.clone()),
                    index_method: Some(col.index_method.clone()),
                    null_predicate,
                });
            }
        }

        Ok(proposals)
    }

    /// Get the target density for a bucket from the config
    fn density_for_bucket(&self, bucket: &str) -> f64 {
        let d = &self.config.density_by_type;
        match bucket {
            "int4" => d.int4,
            "int8" => d.int8,
            "float8" => d.float8,
            "varchar" => d.varchar,
            "text" => d.text,
            "date" => d.date,
            "timestamptz" => d.timestamptz,
            "uuid" => d.uuid,
            "bool" => d.bool,
            _ => d.default_density,
        }
    }

    /// GIN/GIST size factor for the access method (1.0 for B-tree).
    /// GIN is typically ~3× a B-tree, GIST ~2× (configurable, validated > 0).
    fn gin_gist_size_factor(&self, method: &str) -> f64 {
        let d = &self.config.density_by_type;
        match method.to_ascii_lowercase().as_str() {
            "gin" => d.gin_size_factor,
            "gist" => d.gist_size_factor,
            _ => 1.0,
        }
    }

    /// Send the proposals to Laya and apply those with sufficient confidence.
    ///
    /// "No fallback" policy: if Laya is unreachable, NO decision
    /// is applied (the proposals are simply logged).
    ///
    /// `profile` (opt-in via `--profile`): when `Some`, the `deep_health()`
    /// call, every `decision()` call, and every executed DDL record their
    /// wall time. When `None`, nothing is measured.
    pub async fn apply_proposals(
        &self,
        proposals: &[Proposal],
        mut profile: Option<&mut CycleProfile>,
    ) -> Result<ApplyResult, Box<dyn std::error::Error + Sync + Send>> {
        let mut applied = Vec::new();
        let mut skipped = Vec::new();

        if proposals.is_empty() {
            return Ok(ApplyResult { applied, skipped });
        }

        // Single check of Laya availability (deep health check)
        let t = Instant::now();
        match self.laya.deep_health().await {
            Ok(_) => debug!("Laya available (deep health OK)"),
            Err(e) => {
                warn!(
                    "Laya unavailable ({}): {} proposals SKIPPED (no fallback policy).",
                    e,
                    proposals.len()
                );
                if let Some(p) = profile.as_mut() {
                    p.set_laya_deep_health(&t);
                }
                return Ok(ApplyResult { applied, skipped });
            }
        }
        if let Some(p) = profile.as_mut() {
            p.set_laya_deep_health(&t);
        }

        for proposal in proposals {
            // Build the payload. Options stay short (Laya enforces a 48-token
            // limit on a question's options — HTTP 422 beyond); the full
            // context (proposal.reason) rides in the `state` field.
            let criteria = proposal_options(proposal);
            let payload = LayaClient::build_payload(&proposal.reason, criteria);

            // Call Laya
            let t = Instant::now();
            match self.laya.decision(&payload).await {
                Ok(response) => {
                    if let Some(p) = profile.as_mut() {
                        p.add_laya_decision(proposal.action, &t);
                    }
                    let choice = response.answers.action.choice;
                    let confidence = response.answers.action.confidence;

                    info!(
                        "Laya decision: choice={}, confidence={}, input_tokens={}",
                        choice, confidence, response.usage.input_tokens
                    );

                    // Check the confidence
                    if confidence < self.config.thresholds.min_confidence {
                        debug!(
                            "Confidence {} < threshold {}, skipping",
                            confidence, self.config.thresholds.min_confidence
                        );
                        continue;
                    }

                    // Apply if Laya confirms (choice=1 = APPLY for this proposal)
                    let decision = match proposal.action {
                        DecisionAction::DropIndex => {
                            if choice == "1" {
                                Some(DecisionAction::DropIndex)
                            } else {
                                Some(DecisionAction::Ignore)
                            }
                        }
                        DecisionAction::RebuildIndex => {
                            if choice == "1" {
                                Some(DecisionAction::RebuildIndex)
                            } else {
                                Some(DecisionAction::Ignore)
                            }
                        }
                        DecisionAction::CreateIndex | DecisionAction::CreateFilteredIndex => {
                            // The question asks only "create, or ignore?" (2
                            // options — the model's best-calibrated format,
                            // measured). The STANDARD vs FILTERED variant was
                            // already decided deterministically at analysis
                            // time (NULL polarity + null_frac), so a
                            // "create" confirmation applies the computed
                            // variant.
                            match choice.as_str() {
                                "1" => Some(proposal.action),
                                _ => Some(DecisionAction::Ignore),
                            }
                        }
                        _ => None,
                    };
                    if let Some(d) = decision {
                        match d {
                            DecisionAction::Ignore => {
                                info!("Laya recommended IGNORE: {}", proposal.reason);
                            }
                            DecisionAction::CreateIndex | DecisionAction::CreateFilteredIndex => {
                                info!("Laya recommended CREATE INDEX: {}", proposal.reason);
                                if self.config.actions.create_index {
                                    // Laya's "1" confirms the CREATE; the STANDARD vs
                                    // FILTERED variant was fixed at analysis time
                                    // (NULL polarity + null_frac) — the DDL below uses it.
                                    let filtered = matches!(d, DecisionAction::CreateFilteredIndex);
                                    let ddl_to_run = match (
                                        proposal.index_name.as_deref(),
                                        proposal.column.as_deref(),
                                    ) {
                                        (Some(idx_name), Some(column))
                                            if !proposal.schema.is_empty() =>
                                        {
                                            ddl::build_create_index_ddl(
                                                &proposal.schema,
                                                idx_name,
                                                &proposal.table,
                                                column,
                                                filtered,
                                                proposal.index_method.as_deref().unwrap_or("btree"),
                                            )
                                        }
                                        _ => proposal.ddl.clone(),
                                    };
                                    let t_ddl = Instant::now();
                                    match ddl::execute_create_index(
                                        &self.pool,
                                        &ddl_to_run,
                                        self.config.thresholds.ddl_timeout_seconds,
                                        &self.log_writer,
                                        Some(confidence),
                                        Some(proposal.reason.clone()),
                                        Some(proposal.index_method.as_deref().unwrap_or("btree")),
                                    )
                                    .await
                                    {
                                        Ok(ddl::DdlOutcome::Applied) => {
                                            if let Some(p) = profile.as_mut() {
                                                p.add_ddl(proposal.action, &t_ddl);
                                            }
                                            applied.push(proposal.clone());
                                        }
                                        Ok(ddl::DdlOutcome::Skipped) => {
                                            if let Some(p) = profile.as_mut() {
                                                p.add_ddl(proposal.action, &t_ddl);
                                            }
                                            skipped.push(proposal.clone());
                                        }
                                        Err(e) => warn!("Failed to create index: {}", e),
                                    }
                                }
                            }
                            DecisionAction::DropIndex => {
                                info!("Laya recommended DROP INDEX: {}", proposal.reason);
                                if self.config.actions.drop_unused {
                                    // Get the index size before dropping
                                    let size_bytes =
                                        self.get_index_size(&proposal.ddl).await.unwrap_or(0);
                                    let t_ddl = Instant::now();
                                    match ddl::execute_drop_index(
                                        &self.pool,
                                        &proposal.ddl,
                                        self.config.thresholds.ddl_timeout_seconds,
                                        &self.log_writer,
                                        Some(confidence),
                                        size_bytes,
                                        Some(proposal.reason.clone()),
                                    )
                                    .await
                                    {
                                        Ok(ddl::DdlOutcome::Applied) => {
                                            if let Some(p) = profile.as_mut() {
                                                p.add_ddl(proposal.action, &t_ddl);
                                            }
                                            applied.push(proposal.clone());
                                        }
                                        Ok(ddl::DdlOutcome::Skipped) => {
                                            if let Some(p) = profile.as_mut() {
                                                p.add_ddl(proposal.action, &t_ddl);
                                            }
                                            skipped.push(proposal.clone());
                                        }
                                        Err(e) => warn!("Failed to drop index: {}", e),
                                    }
                                }
                            }
                            DecisionAction::RebuildIndex => {
                                info!("Laya recommended REINDEX: {}", proposal.reason);
                                if self.config.actions.rebuild_fragmented {
                                    // Get the fragmentation
                                    let frag = self
                                        .get_index_fragmentation(&proposal.ddl)
                                        .await
                                        .unwrap_or(0.0);
                                    let t_ddl = Instant::now();
                                    match ddl::execute_reindex(
                                        &self.pool,
                                        &proposal.ddl,
                                        self.config.thresholds.ddl_timeout_seconds,
                                        &self.log_writer,
                                        Some(confidence),
                                        self.get_index_size(&proposal.ddl).await.unwrap_or(0),
                                        frag,
                                        Some(proposal.reason.clone()),
                                    )
                                    .await
                                    {
                                        Ok(ddl::DdlOutcome::Applied) => {
                                            if let Some(p) = profile.as_mut() {
                                                p.add_ddl(proposal.action, &t_ddl);
                                            }
                                            applied.push(proposal.clone());
                                        }
                                        Ok(ddl::DdlOutcome::Skipped) => {
                                            // REINDEX has no IF EXISTS: in practice
                                            // this branch is never reached.
                                            if let Some(p) = profile.as_mut() {
                                                p.add_ddl(proposal.action, &t_ddl);
                                            }
                                            skipped.push(proposal.clone());
                                        }
                                        Err(e) => warn!("Failed to rebuild index: {}", e),
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    if let Some(p) = profile.as_mut() {
                        p.add_laya_decision(proposal.action, &t);
                    }
                    warn!(
                        "Laya decision failed: {} — proposal skipped (no fallback)",
                        e
                    );
                }
            }
        }

        if let Some(p) = profile.as_mut() {
            p.set_ddl_counts(applied.len() as u32, skipped.len() as u32);
        }

        if !skipped.is_empty() {
            info!(
                "Apply summary: {} applied, {} skipped (no-op idempotent)",
                applied.len(),
                skipped.len()
            );
        }
        Ok(ApplyResult { applied, skipped })
    }

    /// Get the size of an index from a DDL (schema-qualified)
    async fn get_index_size(
        &self,
        ddl: &str,
    ) -> Result<u64, Box<dyn std::error::Error + Sync + Send>> {
        let index_name = crate::ddl::extract_index_name(ddl);
        if let Some(name) = index_name {
            let schema = crate::ddl::extract_schema_from_ddl(ddl);
            let client = self.pool.get().await?;
            let row = client
                .query_opt(
                    r#"
                    SELECT pg_relation_size(c.oid)::bigint
                    FROM pg_class c
                    JOIN pg_namespace n ON n.oid = c.relnamespace
                    WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'i'
                    "#,
                    &[&schema, &name],
                )
                .await?;
            Ok(row.map(|r| r.get::<_, i64>(0) as u64).unwrap_or(0))
        } else {
            Ok(0)
        }
    }

    /// Get the fragmentation rate of an index (same score as the analysis:
    /// dead tuples 50% + unanalyzed modifications 30% + large index never scanned 20%)
    async fn get_index_fragmentation(
        &self,
        ddl: &str,
    ) -> Result<f64, Box<dyn std::error::Error + Sync + Send>> {
        let index_name = crate::ddl::extract_index_name(ddl);
        if let Some(name) = index_name {
            let schema = crate::ddl::extract_schema_from_ddl(ddl);
            let client = self.pool.get().await?;
            let row = client
                .query_opt(
                    r#"
                    WITH ii AS (
                        SELECT s.idx_scan,
                               pg_relation_size(s.indexrelid) / 8192 AS relpages,
                               pi.indrelid AS table_oid
                        FROM pg_stat_user_indexes s
                        JOIN pg_index pi ON s.indexrelid = pi.indexrelid
                        JOIN pg_class c ON c.oid = s.indexrelid
                        JOIN pg_namespace n ON n.oid = c.relnamespace
                        WHERE n.nspname = $1 AND s.indexrelname = $2
                        LIMIT 1
                    )
                    SELECT ii.relpages, ii.idx_scan,
                           COALESCE(t.n_live_tup, 0) AS n_live_tup,
                           COALESCE(t.n_dead_tup, 0) AS n_dead_tup,
                           COALESCE(t.n_mod_since_analyze, 0) AS n_mod_since_analyze
                    FROM ii
                    LEFT JOIN pg_stat_user_tables t ON t.relid = ii.table_oid
                    "#,
                    &[&schema, &name],
                )
                .await?;

            if let Some(r) = row {
                let relpages: i64 = r.get("relpages");
                let idx_scan: i64 = r.get("idx_scan");
                let n_live_tup: i64 = r.get("n_live_tup");
                let n_dead_tup: i64 = r.get("n_dead_tup");
                let n_mod_since_analyze: i64 = r.get("n_mod_since_analyze");

                // Same legacy weighting as the initial analysis — via the
                // shared `queries::legacy_frag_score` (single source of
                // truth for the 50/30/20 weights), so the post-REINDEX
                // re-validation can never drift from the original decision.
                let total = (n_live_tup + n_dead_tup) as f64;
                let dead_ratio = if total > 0.0 {
                    n_dead_tup as f64 / total
                } else {
                    0.0
                };
                let mod_ratio = if n_live_tup > 0 {
                    (n_mod_since_analyze as f64 / n_live_tup as f64).min(1.0)
                } else {
                    0.0
                };

                Ok(
                    (queries::legacy_frag_score(dead_ratio, mod_ratio, idx_scan, relpages) * 100.0)
                        .min(100.0),
                )
            } else {
                Ok(0.0)
            }
        } else {
            Ok(0.0)
        }
    }
}

/// Build the SHORT option list (`criteria`) for a proposal.
///
/// Two constraints shape the options:
///
/// - **Length**: the Laya typed-decisions model enforces a **48-token limit
///   on a question's options** and rejects the payload with HTTP 422 beyond
///   it. The full context (`proposal.reason`) is already carried in the
///   payload `state` field (see `apply_proposals`), so options only name the
///   action — they must never embed the reason (regression: long reasons
///   duplicated in every option made every real proposal fail with 422).
/// - **Shape**: the CREATE question is **binary** ("Ignore" / "Create
///   index") — measured against the live model, the 2-option format is its
///   best-calibrated bucket (`rl_agent_config.json` `temperature_by_options`
///   `"choice:2"`): the same real payload scored confidence 0.12 with two
///   options vs 0.014 with three, and offering a near-duplicate
///   "standard" / "filtered" pair split probability between two structurally
///   equivalent choices. The STANDARD vs FILTERED variant is decided
///   deterministically at analysis time (NULL polarity + null_frac); Laya
///   only answers the create/ignore question.
fn proposal_options(proposal: &Proposal) -> HashMap<String, String> {
    match proposal.action {
        DecisionAction::DropIndex => HashMap::from([
            ("0".to_string(), "Keep the index".to_string()),
            ("1".to_string(), "Drop the index".to_string()),
        ]),
        DecisionAction::RebuildIndex => HashMap::from([
            ("0".to_string(), "Keep the index".to_string()),
            ("1".to_string(), "Rebuild the index".to_string()),
        ]),
        DecisionAction::CreateIndex | DecisionAction::CreateFilteredIndex => HashMap::from([
            ("0".to_string(), "Ignore".to_string()),
            ("1".to_string(), "Create index".to_string()),
        ]),
        DecisionAction::Ignore => {
            HashMap::from([("0".to_string(), "No action needed".to_string())])
        }
    }
}

/// Sanitize a field (column type from the catalog) before inserting it
/// into a `reason` sent to Laya: alphanumeric + `_ ()/,` only,
/// bounded length. Everything else is removed — never uncontrolled raw text.
fn sanitize_reason_field(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .take(SANITIZED_MAX_LEN)
        .filter(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | ' ' | '(' | ')' | ',' | '/' | '[' | ']')
        })
        .collect();
    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A realistic (long) reason, as produced by the SARGable analysis.
    fn long_reason() -> String {
        "SARGable query on public.orders: shipping_method = (type: text, 226963 calls, \
         1835.2ms avg, null_frac: 0.00). No covering index. Proposed btree index. \
         Target density for text: 25 tuples/page, estimated index size: 4194304 bytes."
            .to_string()
    }

    /// A proposal of the given action, carrying the long reason.
    fn sample_proposal(action: DecisionAction, null_predicate: Option<&str>) -> Proposal {
        Proposal {
            action,
            ddl: "CREATE INDEX idx ON public.orders (shipping_method)".to_string(),
            reason: long_reason(),
            confidence: 0.0,
            table: "orders".to_string(),
            schema: "public".to_string(),
            index_name: Some("orders_shipping_method_idx".to_string()),
            column: Some("shipping_method".to_string()),
            index_method: Some("btree".to_string()),
            null_predicate: null_predicate.map(str::to_string),
        }
    }

    /// Regression (HTTP 422 "option token limit (48)"): Laya rejects any
    /// payload whose options exceed 48 tokens per question. The full reason
    /// travels in `state`, so options must stay short — assert every option
    /// is far below the limit and embeds none of the reason.
    #[test]
    fn test_proposal_options_stay_short() {
        for action in [
            DecisionAction::Ignore,
            DecisionAction::CreateIndex,
            DecisionAction::CreateFilteredIndex,
            DecisionAction::DropIndex,
            DecisionAction::RebuildIndex,
        ] {
            let opts = proposal_options(&sample_proposal(action, None));
            assert!(!opts.is_empty(), "{action:?}: options missing");
            for (k, v) in &opts {
                // 64 chars ≈ 20 tokens max — comfortably under Laya's 48.
                assert!(v.len() <= 64, "{action:?}: option {k} too long: {v}");
                assert!(
                    !v.contains("SARGable") && !v.contains("orders"),
                    "{action:?}: option {k} must not embed the reason: {v}"
                );
            }
        }
    }

    /// The CREATE question is binary for every NULL polarity: Laya only
    /// answers "create, or ignore?" — the STANDARD vs FILTERED variant is
    /// fixed deterministically at analysis time (NULL polarity + null_frac),
    /// so it must never appear as a third option (the 2-option format is the
    /// model's best-calibrated bucket; a near-duplicate "standard" /
    /// "filtered" pair split probability between equivalent choices).
    #[test]
    fn test_create_question_is_binary() {
        for null_predicate in [None, Some("IS NULL"), Some("IS NOT NULL")] {
            for action in [
                DecisionAction::CreateIndex,
                DecisionAction::CreateFilteredIndex,
            ] {
                let opts = proposal_options(&sample_proposal(action, null_predicate));
                let label = format!("{action:?} / null_predicate={null_predicate:?}");
                assert_eq!(
                    opts.len(),
                    2,
                    "{label}: expected exactly 2 options, got: {opts:?}"
                );
                assert!(
                    opts.contains_key("0") && opts.contains_key("1"),
                    "{label}: expected options keyed 0 and 1, got: {opts:?}"
                );
                assert_eq!(opts.get("0"), Some(&"Ignore".to_string()), "{label}");
                assert_eq!(opts.get("1"), Some(&"Create index".to_string()), "{label}");
            }
        }
    }

    #[test]
    fn test_sanitize_reason_field() {
        assert_eq!(
            sanitize_reason_field("character varying"),
            "character varying"
        );
        assert_eq!(sanitize_reason_field("int[]"), "int[]"); // array brackets kept (real type)
        assert_eq!(sanitize_reason_field(""), "unknown");
        assert_eq!(
            sanitize_reason_field("a; DROP TABLE x; --"),
            "a DROP TABLE x "
        );
        let long = &"x".repeat(200);
        assert!(sanitize_reason_field(long).len() <= SANITIZED_MAX_LEN);
    }
}
