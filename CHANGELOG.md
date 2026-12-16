# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Per-layer Laya/DDL weight in the `--profile` cycle.** The
  `cycle_profile` line now carries `unused_cost`, `fragmentation_cost` and
  `sargable_cost` (`proposals`, `laya_calls`, `laya_ms`, `ddl`, `ddl_ms`):
  a proposal's action identifies its source layer (`DROP INDEX` → unused,
  `REINDEX` → fragmentation, `CREATE INDEX` → SARGable), so the Laya and
  DDL cost of each analysis layer is attributable in the raw JSON.

### Changed

- **The bench report is now a single per-step table** (« DÉCOUPAGE D'UN
  CYCLE »): the 3 detectors, the Laya liveness check, the Laya decisions
  and the DDLs, in pipeline order, each as a **per-cycle average** (sum
  over the bench ÷ N) with a proportional bar, the number of cycles the
  step ran on, and the engine that pays for the time (**PostgreSQL** for
  the analysis queries and the server-side DDLs, **Laya** for the liveness
  check and decisions) — replacing the former per-layer mean/min/max table
  and the separate Laya/DDL sections.
- **The bench cycles run silently**: the former `cycle N/N … ok` line per
  cycle is gone — a failed cycle is only reported as `attention : N
  cycle(s) en échec (continuation)` right before the report (continuing
  is the policy either way).

## [0.4.7] - 2026-12-14

### Added

- **Per-cycle performance profile (`--profile`) and bench.**
  `pgindexai run --profile` (opt-in — zero overhead when off) emits one JSON
  line per cycle on the tracing target `pgindexai.profile`: timings (ms) for
  each analysis layer (`unused`, `fragmentation`, `sargable`,
  `analysis_ms`), the Laya calls (`deep_health` + one `decision` per
  proposal, total and average duration per call), the DDLs
  (`ddl_applied`, `ddl_skipped`, `ddl_ms`) and the total cycle time
  (`total_ms`). `sql/bench_profile.sh` runs N cycles (default 7) and
  aggregates them into a mean/min/max report per layer, the average duration
  of a Laya call, and the DDL totals; `--dry-run` (analysis only) and
  `--verbose` (each cycle's raw output teed to the screen) are accepted in
  any argument order, the config is auto-detected when omitted
  (`/etc/PGindexAI/`, `~/.config/PGindexAI/`, the repo's `config/`), and raw
  cycle logs are kept in `sql/bench_profile.log` (gitignored, overwritten
  each run). `sql/rerun_demo.sh --bench[=N]` chains the demo reset and the
  bench in one call — the bench is only meaningful right after a reset,
  because a converged demo yields 0 proposals (empty Laya/DDL rows).
  The report starts with an environment block (also written at the top of
  `sql/bench_profile.log`): the Laya inference method — `GPU — CUDA
  (backend : CUDA0)`, `GPU — Vulkan …`, or `CPU`, `inconnue` if Laya is
  unreachable — queried on Laya's `/health` (the `backend` field, as checked
  by `config/laya-gpu-fallback.sh`), plus the machine characteristics (CPU
  model and core count, RAM, and the GPU in use: the specific CUDA device
  when Laya reports one, otherwise the first `nvidia-smi` GPU, or the VGA/3D
  card via `lspci`).

### Fixed

- **Bench report: the `decision` line now reports the cycles that actually
  ran Laya calls.** It was previously printed against the total number of
  cycles analysed, so a demo converging on the first cycle read
  `7 appel(s) sur 7 cycle(s)` — while all 7 calls happened in that one cycle
  and the six following cycles made no Laya call at all. It now counts the
  cycles with at least one `decision()` call (e.g. `7 appel(s) sur 1
  cycle(s)`).

## [0.4.6] - 2026-12-13

### Added

- **GPU acceleration for the Laya decision engine with guaranteed CPU fallback.**
  Laya (laya.cpp) has no automatic CPU fallback — an unavailable GPU backend
  is a hard error — so `install.sh` now installs a small supervisor,
  `/usr/local/bin/laya-gpu-fallback` (reference: `config/laya-gpu-fallback.sh`,
  ~100 lines of bash, zero Rust): it starts the binary with the GPU backend
  it links (CUDA or Vulkan, detected via `ldd` so a `cuda12` asset never
  attempts Vulkan), verifies `/health` reports that GPU backend within 90 s,
  and falls back to plain `--cpu` on any failure (binary without GPU support,
  driver gone, zombie child). With a CPU-only binary it is a thin `--cpu`
  launcher: one unit, both worlds. The `laya` unit's `ExecStart` points at
  the wrapper and its `PrivateDevices=true` is dropped (it hid the GPU device
  nodes); `MemoryMax`/`CPUQuota` are kept — they still cap the CPU-side work
  and the fallback path. `uninstall.sh` removes the wrapper. Measured on a
  Quadro GV100 (FP32-strict CUDA path, same real payloads as the CPU
  baseline): decisions **10–40× faster** (~1 s → 20–60 ms) with
  **bit-identical confidences** (0.1575 / 0.1517 / 0.1154 / 0.1398, same
  internal probabilities) — no drift at the daemon's `min_confidence`
  threshold.
- `install.sh` adapts the Laya CPU ceiling to the machine: `setup_laya_service`
  computes `clamp(nproc/2, 2, 8) × 100 %` (max `800 %`, `100 %` when
  `nproc ≤ 2`) and writes it to a systemd drop-in
  (`laya.service.d/10-cpuquota.conf`) that overrides the unit's
  `CPUQuota=100%` — which remains the conservative fallback (deleting the
  drop-in reverts to it). Rationale: Laya is a bursty CPU inference server
  (one forward pass of the ~421 M-parameter model per decision), such a pass
  parallelizes well up to ~8 threads, then hits diminishing returns — while
  the quota is a ceiling, not a reservation, so it cannot starve the rest of
  the system.

## [0.4.5] - 2026-12-09

### Added

- `install.sh --rebuild-demo` — a short path that resets the demo database
  after a full install: drops `pgindexai_demo` (terminating its sessions
  first), rebuilds it (schema + workload) and re-applies the daemon's full
  permissions (`setup_role`: `GRANT CREATE ON SCHEMA public`, `CONNECT`,
  `pg_stat_scan_tables`, `pg_read_all_stats`, the `pgindexai.known_indexes`
  table, and the ownership transfer) — the daemon can CREATE/DROP/REINDEX
  immediately after a reset. Reuses the install demo code path (spinner,
  screen/log split); no Laya, TLS, systemd or build steps.

### Changed

- `sql/rerun_demo.sh` is now a thin compatibility wrapper around
  `install.sh --rebuild-demo` — one code path for the demo reset instead of
  a mirrored copy of the psql plumbing. The reset log now lands in
  `demo_install.log` (next to `install.sh`) instead of `rerun_demo.log`.

### Fixed

- Demo reset no longer breaks the daemon's DDL rights: a `DROP DATABASE`
  destroys the per-database GRANTs, and the previous standalone
  `sql/rerun_demo.sh` did not re-apply them. Since PostgreSQL 15 the
  `public` schema no longer grants `CREATE` to everyone, so the daemon lost
  both its `CREATE ON SCHEMA public` right AND table/index ownership — it
  could no longer `CREATE INDEX` (`permission denied for schema public`,
  SQLSTATE 42501). The consolidated `--rebuild-demo` path re-applies the
  daemon's full permissions (`setup_role`, idempotent) after every reset.
- Documentation: the manual PostgreSQL section of `README.md` was missing
  the daemon's per-database GRANTs — notably `GRANT CREATE ON SCHEMA
  public`, which PostgreSQL 15+ no longer grants to everyone (following it
  would leave the daemon unable to `CREATE INDEX`, 42501); the stale demo
  counts in `docs/architecture/` (5 tables / 23 indexes / 8 phases — the
  demo is 7 / 25 / 9) corrected; the "test with the dedicated role" snippet
  in `sql/README.md` aligned with the installer's least-privilege model
  (the exact GRANTs + ownership, not `GRANT ALL` / `ALTER DATABASE OWNER`).

## [0.4.4] - 2026-12-07

### Added

- `sql/rerun_demo.sh` now behaves like the install demo: the screen shows
  only the per-step NOTICE/WARNING/ERROR lines (plus a `|/-\` spinner with a
  `{ elapsed / ≈ETA }` badge while psql is silent — in a terminal only),
  while the full raw psql output, per-section timings and a run summary are
  written to `rerun_demo.log` next to the script. The ETA is re-anchored on
  this machine's measured pace at every `[N/M]` phase marker (same reference
  table as the install).

### Fixed

- Demo docs: the index count said 23, the actual is 25 (15 explicit +
  7 primary keys + 3 unique constraints; 26 after the workload adds its
  filtered index), and the table count said 5, the actual is 7 (the
  `events`/`bookings` GIN/GIST candidates were never folded into the
  docs) — corrected in `sql/README.md`, `README.md` and the
  `sql/rerun_demo.sh` narration. Workload phase count 8 → 9 in README.

## [0.4.3] - 2026-12-07

### Refactored

- **Code structure**: split `src/db/queries.rs` (3868 lines) into a
  per-detector module tree under `src/db/queries/` — `shared` (the
  CWE-426 search-path guard), `index_state` (existence / validity /
  invalid-index cleanup), `unused` (unused-index detection and
  per-index observation windows), `fragmentation` (B-tree bloat
  scoring) and `sargable` (missing-index detection). The `mod.rs`
  facade re-exports the detector modules, so the
  `crate::db::queries::X` API is unchanged; every SQL statement is
  verbatim from the original file. Pure refactor: behavior is
  identical.

## [0.4.2] - 2026-12-06

### Added

- **Demo tooling**: new `sql/rerun_demo.sh` — one command to reset and
  replay the demo after a previous install: drops `pgindexai_demo`
  (terminating its sessions first), rebuilds it (`demo_schema.sql`) and
  replays the 9-phase workload (`demo_workload.sql`), then prints a
  table/row/index summary. It talks to PostgreSQL as the superuser with
  the same modes as `install.sh` (`PGPASSWORD`, `sudo -u postgres`, or
  direct `psql -U postgres`) and picks the first one that answers; the
  SQL files are fed to psql on STDIN so peer mode works even when the
  `postgres` OS user cannot read the caller's home. Documented in
  `sql/README.md`; added to the CI shellcheck scope.

- **Logging**: the request payload sent to Laya is now traced at `debug`
  level in `LayaClient::decision()` (`Laya request: {"state": …,
  "questions": …}`, `src/laya/mod.rs`) — visible with
  `RUST_LOG=info,pgindexai::laya=debug` or `logging.level: "debug"`.
  The response was already logged by the caller (`Laya decision: …`);
  the request side was previously invisible, even though the payload is
  fully deterministic (state + fixed two-option criteria). No secret
  rides in the payload: the bearer token is a header, never part of the
  body.

- **pgstattuple disclaimer banner (custom mode)** (`install.sh`): when
  the `pgstattuple` extension is not active in the target database, the
  installer now prints a banner explaining that the extension is
  **optional and NOT installed by the script** — physical bloat
  detection stays OFF (legacy heuristic only) — and why it is left to
  the operator: least privilege (the daemon role can never create
  extensions), scope (the extension is per-database; activating it in a
  pre-existing production database is an operator decision), and cost
  (`pgstatindex()` performs a FULL INDEX SCAN). The prerequisite grant
  (`pg_stat_scan_tables`) is already in place, so enabling it is one
  command — no restart, no superuser. Demo mode is unaffected: the demo
  schema creates the extension.

- **Pause + highlighted title on that banner** (`install.sh`, custom
  mode): the banner is the only moment the operator reads the
  activation command, so it now waits for a keypress when a terminal is
  available (any key resumes; piped runs — `curl | bash`, CI — have no
  tty and skip it silently, same convention as the interactive
  prompts). The title line is blinked (ANSI SGR 5 + bold): zero wall
  time, and terminals without blink support render it plain — never
  broken.

### Changed

- **Install order — the daemon is compiled BEFORE the database steps**
  (`install.sh`): the installer used to set up PostgreSQL (dedicated
  role, targeted `pg_hba.conf`, target database) before compiling, so a
  broken toolchain or a failing `cargo test` was only discovered after
  the machine had been modified. The build is now split in two:
  `build_daemon` (compile + `--test` gate) runs before any database
  step, and `install_binaries` (binary copy + directories) stays where
  it was, right before the TLS proxy setup. The live cargo tests are
  hermetic (they probe the local socket and skip cleanly when the demo
  database is absent — same as CI), and the database steps need no
  binary (pure `psql`/`systemd`), so the reorder is safe; a failing
  build now aborts on an unmodified machine.

### Fixed

- **Custom mode: a missing target database no longer costs the whole
  run** (`install.sh`): the existence gate already existed
  (`ensure_target_db`), but it ran inside `setup_postgresql` — after
  the Laya download and the ~10-minute cargo build. New
  `check_custom_db_exists()` re-runs the same query (same error
  message) right after the demo/custom choice, before Laya and the
  compile; demo mode returns immediately (the installer creates the
  demo database later). `ensure_target_db` stays as the authoritative
  gate at the database step itself.

- **CodeQL #15 — CWE-287 (improper authentication of the Laya backend)**:
  `laya-tls-proxy` now verifies, **before** the bearer probe, that the
  process holding the backend port runs as the expected UID. The socket
  owner's UID is read from `/proc/net/tcp{,6}` (LISTEN sockets, no
  privilege needed — works under the proxy's `NoNewPrivileges`
  hardening). New flag `--expected-backend-uid` (default: the proxy's
  own real UID — Laya and the proxy run as the same user);
  `install.sh` reads the declared `User=` of `laya.service` and passes
  the resolved UID. Mismatch ⇒ **exit 5** (new exit code),
  unverifiable ⇒ exit 3 (fail-closed). `install.sh` also promotes
  `Wants=laya.service` to `Requires=laya.service` on the proxy unit.
  Residual (accepted): an attacker running as Laya's own UID can still
  read `laya.env` — the check targets **different**-UID local users.
- **CodeQL #16 — CWE-732 (insecure permissions on TLS key install)**:
  the key was previously staged via `sudo tee` + a later `chmod`,
  leaving a window where the file existed with broader bits (other bits
  set) before the final mode. `install.sh` now stages under a
  `0750 root:$TARGET_USER` directory (`sudo install -d`), writes to a
  `0600` `mktemp` staging file, and atomically moves it into place as
  `0640 root:$TARGET_USER` (`sudo install`) — the key is never visible
  at its final path with broader permissions. Verified live: an
  attacker process polling concurrently read the key at mode 664 with
  the old sequence, and never with the new one.
- **CodeQL #17 — CWE-770 (uncontrolled resource consumption on the
  proxy)**: two new bounds on `laya-tls-proxy` —
  `--max-concurrent-relays` (default 64) caps concurrently relayed
  connections via a `tokio::sync::Semaphore` (excess is dropped with a
  warning log), and `--handshake-timeout-secs` (default 15) drops a
  stalled TLS handshake so a client cannot hold a relay slot open
  indefinitely.
- **CodeQL #18 — CWE-829 (inclusion of functionality from untrusted
  control sphere — observation table)**: the unused-index analysis keeps
  its per-index clock in `pgindexai.known_indexes`. A local attacker
  with `CREATE` on the database could pre-create that schema/table
  (e.g. with a malicious `SECURITY INVOKER` trigger or poisoned clocks).
  `ensure_observation_table()` (`src/db/queries.rs`) now applies a
  trust check: untrusted schema or table owner (a role that is neither
  the daemon's own role nor a superuser) ⇒ **fail CLOSED** — the whole
  cycle is aborted with 0 proposals (no Laya call, no DDL). Trusted
  objects ⇒ DDL only for what is missing, or none at all when both
  exist. `install.sh` now pre-creates the schema and table as the
  superuser and grants DML only (`USAGE` on the schema,
  `SELECT, INSERT, DELETE` on the table) — the daemon role holds
  `CREATE ON SCHEMA public` only, so the hardened path never needs DDL
  privileges. 3 new live tests cover the attacker / superuser / daemon
  cases (the planted trigger is proven never to fire).
- **CodeQL #19 — CWE-441 (unqualified name resolver) — risk ACCEPTED**:
  the resolver drops ambiguous or unresolvable unqualified names instead
  of attributing them to `public`. The **residual risk is accepted** by
  the operator (2026-12-04) and documented in
  `docs/architecture/06-deployment.md` §7 "Accepted risks" and in
  `src/db/queries.rs` (resolver comment): a database user can create a
  TEMP table with the same name and columns as a protected table,
  accumulate `pg_stat_statements` calls against it, then drop it — the
  statistics row outlives the temp table, the name becomes unique in
  the catalog, and the daemon may then attribute it to the protected
  table and `CREATE INDEX` on it with its own privileges.
- **CodeQL #20 — CWE-214 (bearer token visible in a process's argv
  during config migration)**: `install.sh` migrated an existing
  `laya:` section with `awk -v key="${LAYA_API_KEY}" …` — the bearer
  token landed in `awk`'s ARGV, readable by any local user via `ps` or
  `/proc/*/cmdline` while the command ran (it could then be reused to
  authenticate to Laya). The token is now passed to `awk` through the
  environment (prefix assignment, the same `psql_env` pattern already
  used for the PostgreSQL password) and read inside the program with
  `ENVIRON["LAYA_API_KEY"]` — it travels in envp only, never in argv.
  The SPKI pin is public (a fingerprint of the public key) so it stays
  on `-v`. Verified live with a fake `awk` that snapshots its own argv
  and environment: the old pattern exposes the token in argv (1
  occurrence), the new pattern does not (0) while the token is present
  in the environment and the config is written with the correct
  `api_key`.

- **Demo install: rare interval parse error** (`sql/demo_schema.sql`):
  the `orders.order_date` and `users.last_login` generators built their
  random interval by float-to-text concatenation
  (`(random() * 365 || ' days')::interval`). Whenever `random()` fell
  below ~2.7e-7, PostgreSQL rendered the value in scientific notation
  (`9.1e-05 days`), which is not a valid interval literal — the whole
  schema install aborted on that one row (~5% chance per install at
  200k rows), and the workload then cascaded into an FK failure. The
  interval is now built arithmetically (`random() * interval '365 days'`),
  which cannot format a number at all. The two remaining `|| ' days'`
  concatenations (workload) are integer-valued and were left as-is.
- **CI least privilege** (CodeQL `actions/missing-workflow-permissions`,
  4 alerts): `ci.yml` now sets an explicit `permissions: contents: read`
  block — the `GITHUB_TOKEN` no longer inherits the repository's default
  scopes. CI only reads the repository (checkout, cargo, shellcheck).
- **Daemon panic on invalid-index cleanup** (CodeQL CWE-704):
  `cleanup_invalid_indexes` read the invalid index's OID as `i32` — a
  `Row::get` type-mismatch panic in tokio-postgres, triggered exactly
  when the cleanup runs (a failed or timed-out
  `CREATE/REINDEX CONCURRENTLY`), taking the daemon down and leaving the
  invalid index behind. Now read as `u32` (OID), the type
  `pg_drop_index` expects.
- **Out-of-range Laya confidence fails closed** (CodeQL CWE-20):
  `LayaClient::decision()` now validates `confidence ∈ [0,1]` and
  returns `InvalidResponse`, so the proposal is skipped at the single
  choke point. Previously only the caller's lower bound (`confidence
  >= min_confidence`) was checked — an incoherent `choice=1` with
  confidence `2.0` would pass it and the DDL would run; `NaN` would
  pass it too (every `<`/`>` comparison is false). The range check also
  rejects `NaN`. Regression test via the pinned-TLS mock responder.
- **`analysis.schemas` now scopes the unused- and fragmentation analyses**
  (CodeQL CWE-863): `get_unused_indexes` and `get_fragmented_indexes`
  read `pg_stat_user_indexes` for ALL user schemas even when the
  operator configured `analysis.schemas` — an index in an EXCLUDED
  schema was still a DROP / REINDEX candidate, i.e. the daemon could act
  on objects outside the management scope the config promised. Both
  queries now apply the scope (`schemaname = ANY($1)`; empty list = all
  non-system schemas, as before), mirroring `get_existing_indexes`.
  Live regression tests with an out-of-scope decoy index: present in the
  unscoped result, absent from the scoped one — verified to FAIL without
  the filter and PASS with it.
- **Installer no longer exposes the connection password in argv**
  (CodeQL CWE-214): `install.sh` (demo phases) and `sql/rerun_demo.sh`
  built their psql command as `env PGPASSWORD=… psql …` inside a command
  array — the password was part of the `env` process's ARGV, readable by
  any local user via `ps` or `/proc/*/cmdline` between the two execs.
  A new `psql_env` helper applies the password as a shell prefix
  assignment at run time, so it travels in envp only (invisible to
  `ps`/proc cmdline); peer mode runs unchanged. Behaviorally verified
  with a fake `psql`/`env` pair: the new path records a clean argv with
  the secret present only in the environment, while the same probe
  against the old pattern captures the secret in argv.
- **Cross-database SARGable workload can no longer steer the daemon**
  (CodeQL CWE-441): `get_missing_sargable_indexes` read
  `pg_stat_statements` without restricting `s.dbid` — the view is
  cluster-wide, so a sargable query executed in ANOTHER database would
  be parsed, its unqualified table name resolved against this database's
  catalog, and (when a same-named table exists here) a `CREATE INDEX`
  proposal generated on OUR table with the daemon's own privileges, from
  a workload that never touched it. The candidate query now filters
  `s.dbid = current_database()`. Live regression test: a second
  database holds a same-named table with a sargable workload — it must
  produce no proposal in the managed database (the test fails without
  the filter and passes with it).
- **A brand-new unused index is no longer instantly DROP-eligible**
  (CodeQL CWE-841): the "unused" gate only compared SERVER uptime
  against the window — but the `pg_stat_*` counters of an index created
  after startup (or whose statistics were just reset) start at zero,
  so on a long-running server it was immediately "unused for the full
  window" and a `DROP INDEX` candidate the moment Laya approved. The
  daemon now keeps a per-index observation clock in the managed
  database (`pgindexai.known_indexes`): each zero-scan index is
  recorded from its FIRST sight, the streak survives observation gaps
  only up to the window (a gap longer than the window — daemon down,
  index dropped and recreated — restarts the clock), and the clock is
  dropped when the index stops being unused. `analyze_unused` now
  proposes a DROP only for indexes observed unused for the full
  `thresholds.unused_minutes` window; the global uptime gate stays as
  defense in depth, and the proposal reason now reports the actual
  observation start. Tracking covers the FULL zero-scan set (not just
  the proposal budget) so out-of-budget indexes keep their clocks.
  Four live regression tests (new index ineligible at first sight,
  eligible once the window has elapsed, clock dropped and restarted on
  re-appearance, stale gap resets the streak) — each verified to FAIL
  with the corresponding logic disabled and PASS with it.

## [0.4.1] - 2026-11-30

### Added

- **install.sh**: OpenSSL is now a declared prerequisite — checked up
  front (the TLS keypair, the SPKI pin and the Laya channel key are all
  generated with it) and offered via `apt-get install openssl` when
  missing, instead of failing mid-TLS-step on a minimal system.
- Docs: new simplified one-glance architecture diagram
  (`docs/architecture/diagrams/architecture-simplified.{mmd,svg}`) — the four
  actors, the protected decision channel (numbered edges) and the
  configuration artifacts; linked from `01-system-overview.md`.

### Fixed

- **install.sh**: the proxy TLS key is now `0640 root:<user>` instead of
  `0600` — with 0600 only the owner (root) could read it, and
  `laya-tls-proxy` (running as `<user>`) failed at startup with
  `cannot read private key /etc/laya/tls/key.pem: Permission denied`
  (exit 4, restart loop).
- **install.sh**: P-256 keypair generation now uses
  `openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256`
  instead of `genpkey -algorithm P-256`, which OpenSSL 3.0 (e.g.
  Ubuntu 24.04) rejects with `inner_evp_generic_fetch: unsupported:
  Algorithm (P-256 : 0)` — the v0.4.0 TLS step aborted before any key
  material existed.

### Changed

- Test hygiene: the `pgindexai_demo` database name is no longer
  duplicated across 12 test fixtures — the YAML fixtures of
  `src/config.rs` now read a single `TEST_DB` const, and the live
  tests of `src/db/queries.rs` read `PGINDEXAI_TEST_DB` (fallback
  `pgindexai_demo`) so any machine can target another database
  without a source edit. No behavior change.

## [0.4.0] - 2026-11-30

### Added

- **CWE-306 (fake responder) — the Laya decision channel is now TLS and
  SPKI-pinned; plaintext HTTP is gone.** The v0.3.3 bearer token
  authenticated the *channel*, not the *process*: a local user who could
  bind port 8080 before Laya started could still run a fake responder that
  accepts any token, and the daemon could not tell a fake 200 from a real
  one. v0.4.0 closes that with a local TLS terminator and **key pinning**:
  - **New binary `laya-tls-proxy`** (`src/bin/laya-tls-proxy.rs`, second
    bin of the same crate): terminates TLS on `127.0.0.1:8443` with a
    self-signed **P-256** certificate (SAN `DNS:localhost, IP:127.0.0.1`)
    and tunnels plaintext to Laya on `127.0.0.1:8080`. **Startup probe
    against fake responders**: it POSTs an *invalid* bearer to
    `/v1/systemone` — real Laya rejects it (4xx) ⇒ the proxy starts; a
    responder that *accepts* an invalid token (2xx) ⇒ **exit 2**;
    unreachable backend or 3xx/5xx ⇒ **exit 3**; TLS material unreadable /
    bind failure ⇒ **exit 4**; clean SIGINT/SIGTERM ⇒ **exit 0**. The proxy
    logs the SPKI SHA-256 of the certificate it serves at startup so an
    operator can check it matches the daemon config. 4 unit tests (fake
    responder detected / 401 accepted / backend down / 5xx).
  - **SPKI pinning in the daemon** (`src/laya/pin.rs`, new): a custom
    rustls `ServerCertVerifier` that accepts **only** the configured
    SPKI SHA-256 (64 hex) — the *key* is the trust anchor (no CA/name
    checks), wired into reqwest via `use_preconfigured_tls`
    (`src/laya/mod.rs`). Any other key ⇒ TLS handshake failure ⇒
    **fail-closed** (no proposal). Crypto-provider discipline: **ring
    only** across the whole dependency graph (`tokio-rustls` with
    `default-features=false`) — an `aws-lc-rs` leak would give rustls two
    providers and panic.
  - **Fail-fast configuration** (`src/config.rs`): `laya.url` must be
    `https://` **and** `laya.tls_pinned_spki_sha256` (64 hex) is
    **mandatory** — a plaintext fallback is rejected at config load.
    7 new validation tests.
  - **Installer** (`install.sh`): generates the P-256 keypair →
    `/etc/laya/tls/{cert,key}.pem` (key `0600 root:<user>`, cert `0644`,
    dir `0750`), computes the SPKI pin
    (`openssl x509 -noout -pubkey | openssl pkey -pubin -outform der |
    openssl dgst -sha256`), installs the hardened
    `laya-tls-proxy.service` (`User=<target>`, `After=laya.service`,
    `Restart=on-failure`) with the binary at
    `/usr/local/bin/laya-tls-proxy`, verifies the TLS channel end-to-end
    (curl `--cacert` on the pinned certificate → `/health` 200), and writes
    `url: https://127.0.0.1:8443` + the pin (+ `api_key`) into the daemon
    config — existing configs are **migrated in place** (single awk pass:
    http→https, pin inserted, `api_key` inserted, pin normalized when the
    certificate changed). An existing keypair is **reused** on re-run so
    the pin in the config keeps matching the served certificate.
  - **Uninstaller** (`uninstall.sh`): removes the `laya-tls-proxy` unit
    (stopped **before** `laya`), the `/etc/laya/tls/` keypair and the
    `/usr/local/bin/laya-tls-proxy` binary.
  - **Docs**: README (features list, config example, installer steps,
    rewritten "Channel security" section incl. the attack model),
    `config/PGindexAI.yaml` template (https + pin), the architecture docs
    (`docs/architecture/01|02|04|05|06`) and all 6 re-rendered diagrams.
  - **The bearer token stays as defense-in-depth** (v0.3.3 behavior
    unchanged): `401` ⇒ fail-closed; `api_key: null` = explicit opt-out
    with a loud startup warning.

### Changed

- `laya.url` must now point at the TLS proxy (`https://127.0.0.1:8443`);
  `http://` values are rejected at config load (no silent plaintext
  fallback).
- `Cargo.toml`: `tokio-rustls 0.26` (`default-features=false`, `ring`) and
  `ring 0.17` added (direct dependencies — the pinned verifier and the
  proxy need them; `tokio-rustls`' default `aws_lc_rs` provider is
  explicitly disabled so rustls sees exactly one provider); version →
  0.4.0.

## [0.3.3] - 2026-11-27

### Fixed

- **CWE-306 (Missing Authentication for Critical Function) — the Laya
  decision channel is now authenticated end-to-end.** Before this release
  every call to the Laya engine (`POST http://127.0.0.1:8080/v1/systemone`)
  was unauthenticated: any local user who occupied port 8080 before Laya
  started (or answered on it) could impersonate the engine and approve
  DROP/CREATE proposals, which the daemon then executes with its PostgreSQL
  privileges. The fix uses the **native laya.cpp bearer token**
  (`LAYA_API_KEY`, verified by laya.cpp on `/v1/systemone`, `/predict`,
  `/v1/models`; `/health` stays open by design):
  - **Daemon** (`src/config.rs`, `src/laya/mod.rs`, `src/main.rs`):
    new `laya.api_key` option (`null`/absent = explicit opt-out, kept for
    pre-v0.3.3 deployments — the daemon warns at startup; an **empty
    string is rejected** by validation). Every decision call — including
    `deep_health()` — now carries `Authorization: Bearer <key>`; an HTTP
    `401` is surfaced as `LayaError::Unauthorized` and **fails closed**
    (proposal rejected, no DDL, loud warning). 3 new transport tests
    (bearer sent / 401 fail-closed / no token when unset).
  - **Installer** (`install.sh`): the key is generated **once** at install
    (`openssl rand -hex 32`) and persisted to `/etc/laya/laya.env`
    (`0640 root:<service user>` — the service user must read it, other
    local users must not), loaded by the `laya.service` unit via
    `EnvironmentFile=-/etc/laya/laya.env`; the **same value** is written
    to `laya.api_key` of the daemon config (existing configs are migrated:
    `api_key:` is inserted after the `laya:` section's `url:` line,
    `null` when no key exists, never an empty string). Re-runs **reuse**
    the stored key. The installer's own deep-check probe sends the bearer
    too, and a `401` is reported as a distinct **token-mismatch** warning
    (rc 2) rather than a broken-pipeline one (rc 1).
  - **Uninstaller** (`uninstall.sh`): removes `/etc/laya/laya.env` (and
    the now-empty `/etc/laya/`) with the Laya service.
  - **Docs**: README (config example, Laya "Channel security" section,
    features list, uninstall) + `config/` reference templates updated.
  - **Residual risk (documented in README):** the token authenticates the
    *channel*, not the *process* — a local user who can bind port 8080
    before Laya starts can still run a fake responder. The hardening path
    is TLS (stunnel/reverse-proxy in front of Laya + certificate pinning
    in the daemon) — deliberately not in scope for v0.3.3, whose threat
    model is "unauthenticated local HTTP", not "malicious local user who
    controls the port".

## [0.3.2] - 2026-11-27

### Fixed

- **CWE-441 (Confused Deputy) — unqualified table names in SARGable
  detection no longer default to `public`.** `parse_query_for_sargable()`
  now resolves every unqualified (1-part) table name against the catalog:
  a name is attributed to a schema ONLY when it exists in exactly one
  non-system, in-scope schema — the scan covers ALL namespaces (temp
  schemas included, so a session temp table with the same name makes the
  name ambiguous and drops it). Unknown, ambiguous, or system-schema
  (`pg_*` / `information_schema`) names are dropped instead of being
  defaulted to `public`. Previously a user querying a same-named table in
  another schema could steer the daemon into indexing `public.<name>` with
  the daemon's own privileges (the daemon connects as `pgindexai`, which is
  trusted by operators and granted DDL).

- **CWE-426 (Untrusted Search Path) — extension objects are now fully
  qualified and can no longer be shadowed via the session `search_path`.**
  The daemon connects as `pgindexai` with the default `search_path =
  "$user", public`, so any role with CREATE privilege on the database
  could shadow extension objects with its own in a schema placed before
  `public` (the default vector: a schema named after the daemon role), and
  the daemon would then resolve the unqualified reference to the shadow —
  executing attacker code with the daemon's privileges. Every extension
  reference is now qualified against the extension's ACTUAL installation
  schema, resolved at runtime from `pg_catalog.pg_extension` +
  `pg_namespace` (a catalog that PostgreSQL always searches first, so the
  resolver itself cannot be shadowed) and validated with
  `naming::is_simple_identifier` before interpolation:
  - the `pgstattuple` bloat probe: `pgstatindex($1::regclass)` →
    `<schema>.pgstatindex($1::regclass)` (a shadowed function would have
    run attacker SQL with the daemon's privileges);
  - the `pg_stat_statements` workload read: `FROM pg_stat_statements` →
    `FROM <schema>.pg_stat_statements` (a shadowed view would have fed
    the daemon fabricated workload rows, steering it to index whatever
    tables the fake rows point at);
  - the startup privilege check in `main.rs`: the function name argument
    of `has_function_privilege()` is resolved via the session
    `search_path` when unqualified — it is now qualified with the same
    catalog-resolved schema.
  Graceful degradation is preserved: `pgstattuple` absent → the physical
  bloat criterion is silently skipped (as before); `pg_stat_statements`
  absent → the detector errors out and the daemon runs DEGRADED (as
  before). No behavioral change for a normally installed setup — the
  schema simply becomes explicit.

## [0.3.1] - 2026-11-26

### Added

- **`install.sh`: `--pg-password` / `PG_PASSWORD` — admin connection by password.**
  New option `--pg-password PASS` (or the `PG_PASSWORD` environment variable —
  the flag wins) connects to the instance as the `postgres` role with a
  password (`PGPASSWORD` is exported only for each psql command, so it never
  lingers in the installer's environment or shows up in `ps`), instead of the
  default `sudo -u postgres psql` (peer auth, no password). `PGHOST` /
  `PGPORT` (honored natively by psql) select a TCP endpoint instead of the
  local socket. The daemon is unchanged: it still connects as `pgindexai` via
  peer auth with `password: null` — this password is installer-admin only.
  All installer psql calls route through a single `pg_psql` helper, so the
  connection mode switches everywhere at once.

- **`install.sh`: `check_postgres` now runs a fail-fast admin-connection
  probe.** A broken admin connection (either mode) aborts **before any
  modification**, with mode-specific diagnostics: password mode points at the
  password, the pg_hba `scram-sha-256`/`md5` requirement and `PGHOST`/`PGPORT`
  for TCP; peer mode checks `sudo -u postgres psql` and suggests the
  `--pg-password` alternative. A working connection is announced explicitly
  (`Admin connection OK (…)`), and the `verify()` summary now reports the
  active mode as `PG admin`.

- **`install.sh`: choose the demo database vs. an existing one, and opt into the test suite.**
  New options: `--demo` (default — previous behavior: create `pgindexai_demo`,
  load the demo schema + workload, attach the daemon), `--no-demo` (skip the
  demo and attach the daemon to a database of yours), `--db NAME` (target
  database, implies `--no-demo`), `--test` (run `cargo test --all-targets`
  before installing — a failing test aborts the installation; OFF by
  default). Before starting it, the installer announces that the full
  suite can take about ten minutes.
  With no flag and a terminal, the installer asks which mode to use (demo is
  the default answer). In custom mode the installer grants `pgindexai`
  `CONNECT` + `CREATE ON SCHEMA public` + `pg_stat_scan_tables` on the
  pre-existing database — and never transfers ownership of your objects;
  `rebuild_fragmented` is then set to `false` in the generated config
  (REINDEX requires table ownership, which the daemon legitimately does not
  hold on a database it does not own). `--db` values are validated as
  unquoted PostgreSQL identifiers (no injection into the generated SQL).

- **`demo_install.log` is now self-explanatory.** Every statement in the demo
  SQL files carries a `▸` annotation line (`psql \echo` — log-only, so the
  screen flow is unchanged), naming the table, index or query being executed;
  each section then closes with a trailer (`finished in M:SS (exit 0)` /
  `FAILED after M:SS (exit N)`) and the log ends with a run summary
  (start/finish, per-section durations, overall status). The spinner badge
  and the section trailers share one clock, so the two never disagree.

### Changed

- **`install.sh`: the demo spinner's elapsed time no longer blends with
  the step label.** The TTY-only activity spinner now renders the
  duration as a braced `{ mm:ss }` badge on its own tabstop (instead of
  a trailing `mm:ss elapsed` glued to the label), and the FIFO drain now
  clears the spinner before printing any remaining line — so the counter
  stays visually isolated, even in narrow terminals or with incomplete
  erase-to-end-of-line support.

- **`install.sh`: the spinner badge now shows a live, calibrated ETA next
  to the elapsed time.** The TTY-only badge reads `{ mm:ss / ≈M:SS }`: the
  estimate starts from a per-section reference table (`DEMO_ETA_REF`,
  measured on a reference machine — schema ≈13 s, workload ≈231 s) and
  re-anchors on **this** machine's measured pace every time a `[N/M]`
  phase marker arrives (observed ÷ reference scales the remaining
  reference work), so a slower machine sees the ETA grow and a faster one
  see it shrink. The displayed total is clamped to at least the elapsed
  time, and the `≈` marks it as an estimate, not a promise; a section
  without a reference entry keeps the plain `{ mm:ss }` badge.
  Screen-only by construction — `demo_install.log` gains no bytes, and
  dry-run and non-TTY output are unchanged. Re-measure the table whenever
  the demo SQL changes (recipe in the `DEMO_ETA_REF` comment).

- **`install.sh`: every step that needs sudo now explains why, before the
  first privileged call.** A new `sudo_note()` helper prints a one-line
  `[sudo]` reason at the top of each sudo-using step, so a password prompt
  never appears out of the blue: the `sudo` check summarizes the whole
  privileged surface (PostgreSQL config files, the `laya` / `pgindexai`
  systemd services, `/usr/local/bin`, and — in peer mode — running queries
  as the `postgres` role); the `pg_ident.conf` / `pg_hba.conf` /
  `postgresql.conf` steps name the root-owned file they edit and the
  reload/restart that follows; the role step, the demo step and
  `transfer_ownership` explain the `sudo -u postgres psql` peer connection
  (these notes are **conditional** — in `PG_PASSWORD` mode psql does not go
  through sudo, so the notes are hidden); the binary/directory steps explain
  the `/usr/local/bin` copy and the `/var/log/pgindexai` chown; the systemd
  steps (unit write, daemon start) explain that systemd is root-owned.
  Root-only branches (rustup, `cargo test` / `build`, Laya sanity check)
  explain their `sudo -u <user>` runs. The last step of the install —
  `transfer_ownership`, previously completely silent — now gets a proper
  `Transferring ownership of '<db>' objects to 'pgindexai'...` step line
  plus the reason (the demo objects belong to the `postgres` superuser;
  re-attributing them to `pgindexai` needs superuser rights).

- **`install.sh` + `sql/`: the demo install narration is now plain
  language — one short line per step, with the 3-detector legend up
  front.** `demo_schema.sql` opens by naming the 3 problems the daemon
  hunts for and what it does about each (`(1) unused indexes → DROP
  them`, `(2) fragmented indexes → REBUILD them`, `(3) missing indexes
  → CREATE them`); `demo_workload.sql` replaces its dense 2–3 line jargon
  blocks (SARGable, B-tree holes, "detector #1") with one self-explanatory
  line per phase (e.g. `[2/9] "My orders" page: 5,000 per-customer
  lookups (last 90 days) — real scan counts for the indexed columns`). The
  closing digests are re-labelled to map one-to-one to the legend —
  `(1) unused →`, `(2) fragmented →`, `(3) missing →` — and the installer
  step now reads `Installing the demo (schema + workload)`. One quietness
  fix with the same goal: the idempotent drop of the 4 core tables is now
  gated on the tables existing, so a fresh install no longer shows the
  four `table "…" does not exist, skipping` notices — a real reinstall
  still drops them. No digest computation or detector logic changed —
  the daemon sees exactly the same conditions as before.

- **`install.sh`: Laya is now a hard prerequisite, set up BEFORE the target
  database.** The installer now configures the Laya decision engine (binary
  + model + hardened `laya.service`) before creating the demo database or
  attaching to an existing one, and **aborts** if Laya is missing or
  unhealthy — previously Laya was optional and a missing Laya only left the
  daemon in observation mode (no database work was blocked). A successful
  in-place install now deploys the `laya` service in the **same run** (no
  installer re-run needed); without a terminal (`curl | bash`) the installer
  aborts with the runbook instead of triggering an unrequested ~2 GB
  download.

- **`install.sh`: official Laya install runbook + optional in-place download.**
  When the Laya decision engine is missing, the installer now prints a
  self-contained, copy-pasteable procedure (always, even via `curl | bash`):
  1) download the official **laya.cpp** `r0004` linux-amd64 binary
  (`lkarlslund/laya.cpp`, SHA-256 verified — `cuda12` build when the NVIDIA
  driver is present, otherwise the ~78 MB `vulkan` build),
  2) download the `convaiinnovations/laya-typed-decisions` model from
  Hugging Face (HF CLI or plain curl), 3) sanity-check
  `laya --model <dir> --cpu --server --port 8080` + `GET /health`,
  4) re-run `./install.sh` to deploy the hardened `laya` systemd service.
  Interactively, the installer can also perform steps 1–3 in place
  (`Install Laya now?` prompt — defaults to **no** in non-interactive /
  piped installs, so `curl | bash` never triggers an unrequested ~2 GB
  download); existing binaries/models are kept (idempotent), and a binary
  whose checksum cannot be verified is refused. The daemon still needs no
  restart: it auto-detects Laya on its next decision batch (deep health
  check).

- **`install.sh`: the Laya gate now runs the daemon's `deep_health()` check,
  not only `/health` (review note M2).** A new `laya_deep_health_up()` POSTs
  a real decision payload to `/v1/systemone` (the same shape as
  `LayaClient::deep_health` in `src/laya/mod.rs`) and validates the answer
  the same way the daemon does: `choice ∈ {0,1}` and `confidence ∈ [0,1]` —
  the confidence regex carries a terminator that rejects `12` / `1.5`
  false-positives (verified against 17 mock responses). It runs at both
  installer gates: after the `laya` systemd service is up (non-fatal — the
  install continues, with the exact fix printed, because the daemon still
  works for REINDEX + unused-index analysis) and in the official-channel
  sanity check (fatal there — it flips `sanity_ok`, so the run is reported
  as installed but NOT verified). A broken decision pipeline (model not
  loaded, malformed answers) can no longer hide behind a green `/health`.
  The probe needs `curl`; without it, the check is skipped with a warning
  and the daemon's own `deep_health` gate still guards the first proposal
  batch.

- **`install.sh` + `sql/`: the demo install now prints a compact digest
  instead of ~1,400 raw psql lines — without losing any of it.** The demo
  SQL runs with `psql -q` (no welcome banner, no `CREATE TABLE` /
  `INSERT 0 N` / `DO` command tags), and the **full raw output is teed to
  `demo_install.log` in the directory that contains `install.sh`**
  (reported in the `verify()` summary); on failure the last 20 lines of
  that log are shown for diagnosis. On screen, `demo_schema.sql` now ends with one digest line
  (`Schema: 7 tables, 767000 rows, 25 indexes, 45 MB`) instead of a
  30-line per-object listing, and `demo_workload.sql` shows:
  `[1/9]…[9/9]` phase progress lines; a one-line sanity check
  (`Users: 430 active admins, 160 logins in the last 7 days`) replacing
  the 426 + 152-row sample dumps; and three report digests — index usage
  (`11 of 26 indexes never scanned (11 unused per detector #1), 10 MB
  reclaimable — largest: …`), fragmentation (`9 indexes on
  orders/order_items — largest: order_items_pkey (363 rows/page)`), and
  SARGable (`22 tracked queries (>100 calls) — slowest: …`) — instead of
  four multi-row tables. Every digest keeps the counts, sizes and top
  offenders the old tables showed (the "unused indexes" report is merged
  into the index-usage line), and the workload itself (22,000+ queries,
  DML, fragmentation) is byte-for-byte untouched, so the three detectors
  see exactly the same conditions as before.

- **`install.sh` + `sql/`: the demo run is now explained step by step on
  screen, and `demo_install.log` is strictly more detailed than the
  standard output.** Every demo step now carries a short explanation of
  *what* it does and *which detector* it feeds (e.g. `[7/9] Fragmentation
  — deliberately churning orders and order_items: ~350k deletes + 100k
  inserts + mass UPDATE, then VACUUM FULL … a clean unused-index target`),
  and `demo_schema.sql` narrates its 3 steps (extensions → tables +
  indexes → data) before the digest. The screen/log split is now
  asymmetric by design: `demo_psql` runs psql **without** `-q`, tees the
  **full raw output** (every `CREATE TABLE` / `INSERT 0 N` / `DO` command
  tag, all server messages) to `demo_install.log`, and
  shows **only** the curated `NOTICE`/`WARNING`/`ERROR` lines on screen —
  the log is a strict superset of what you see. While psql is silent
  (e.g. the long `[8/9]` phase) an ASCII activity spinner (`|/-\` +
  elapsed time) keeps ticking on screen so the run visibly works —
  screen-only: it appears only when stdout is a terminal and is never
  written to `demo_install.log`. The screen filter runs in a bash read
  loop because `sed`/`awk` fully buffer a non-tty stdout until EOF
  (every line would arrive only at the end of the run). `stdbuf -oL`
  (optional,
  coreutils) keeps the raw log interleaved in execution order. The
  workload (queries, DML, counts) is unchanged — only the narration and
  the screen/log split changed.

- **`install.sh`: the sudo password is asked at most once per run.** When a
  password is required, the installer now asks for it up front (via `sudo -v`)
  and keeps the credential ticket alive for the duration of the run (bounded
  background refresh every 15 s, stopped with the script — on exit, error,
  Ctrl-C or kill). The long `cargo build` / `cargo test` step can no longer
  let the default 5-minute ticket expire and trigger a second prompt
  mid-install. The password is read only by sudo itself, from the terminal —
  it never enters the installer's memory. With no controlling terminal
  (tty-less `curl | bash`) the previous behavior is kept.

- **`install.sh`: the start banner now states the prerequisites up front —
  and makes explicit that Laya, the decision engine the daemon relies on for
  its index decisions, is a REQUIRED prerequisite of PGindexAI.** It is
  checked BEFORE any database step; when missing, the installer offers to
  install the official Laya release in place.

### Fixed

- **`install.sh`: a missing `pg_stat_statements` is now announced loudly
  instead of swallowed by `|| true` (review note L6).** When the extension
  cannot be enabled (no `shared_preload_libraries` write, restart refused,
  …), the install used to continue silently — a green install with half the
  daemon disabled (no missing-index / SARGable detection). It still
  continues (the daemon works in DEGRADED mode: REINDEX + unused-index
  analysis only, and announces the degraded state every cycle), but now
  prints a banner naming the exact consequence and the three-step fix
  (`shared_preload_libraries += 'pg_stat_statements'` + restart +
  `CREATE EXTENSION`) plus the hint to re-run the idempotent installer.

- **`install.sh`: generated config shipped `min_confidence: 0.7` — the
  calibrated value is `0.1`.** The installer's config template still wrote
  the pre-calibration threshold, while the Rust default, the config
  template, and every doc say `0.1`. The laya-typed-decisions model's
  confidence head reports ~0.10–0.38 (measured: 0.09–0.26 across
  decisions) and **never reaches 0.7** — so on an installed daemon every
  Laya-approved decision was silently skipped by the confidence gate
  (debug-level log only, not counted) and the daemon logged
  `Applied: 0 proposal(s)` forever, even with `choice=1` (observed on a
  real VM: two CREATE INDEX approved at confidence 0.149/0.140, both
  under 0.7). The generated config now writes `min_confidence: 0.1` with
  the calibration note. Existing installs:
  `sed -i 's/min_confidence: 0\.7/min_confidence: 0.1/' ~/.config/PGindexAI/PGindexAI.yaml`
  then `sudo systemctl restart pgindexai`.

- **The daemon can now read the `pg_stat_statements` query text of OTHER
  roles — the root cause of "0 proposals" on fresh installs.**
  `pg_stat_statements` itself hides the query text (and queryid) of
  statements executed by ANOTHER role when the viewer is not a superuser and
  not a member of `pg_read_all_stats` (PG16 `pg_stat_statements.c`:
  `is_allowed_role = has_privs_of_role(userid, ROLE_PG_READ_ALL_STATS)`);
  those rows then show the literal `<insufficient privilege>` placeholder
  while their call counters stay visible. On a fresh install the workload is
  run as `postgres`, so the `pgindexai` daemon saw **only** placeholders —
  every SARGable candidate row was filtered as noise and the detector
  produced 0 proposals per cycle. `setup_role()` now grants the read-only
  predefined role (`GRANT pg_read_all_stats TO pgindexai;` — idempotent,
  **not** superuser), so the daemon sees the full workload regardless of
  which role runs it (demo mode AND custom mode). Verified live on PG16:
  before the grant, 449 of 449 `postgres`-owned rows were placeholders
  (0 readable); after the grant, 451 of 451 are readable. The
  `<insufficient privilege>` exclusion filter stays as a safety net on
  misconfigured clusters, and its comments now document the real mechanism
  instead of the earlier "tool noise" misdiagnosis. Existing installs:
  `sudo -u postgres psql -d <db> -c "GRANT pg_read_all_stats TO pgindexai;"`
  (takes effect on the daemon's next cycle — no restart needed).

- **`install.sh`: the audit-log directory is no longer left root-owned when
  the installer runs as a regular user.** `/var/log/pgindexai` is created
  via `sudo mkdir` (→ `root:root`), but the `chown` to the service user was
  gated on the installer ITSELF being root (`id -u -eq 0`) — so a
  regular-user `./install.sh` left the directory root-owned and the daemon
  (systemd `User=<you>`) failed to open
  `/var/log/pgindexai/index_operations.log` with EACCES ("Permission denied
  (os error 13)" → "FILE LOGGING DISABLED until fixed"). The chown is now
  unconditional (via `sudo`) and re-attributes any pre-existing root-owned
  log file inside the directory.

- **`install.sh`: fresh-install failures (reported from a real clean VM
  install) and re-run state bugs in the official Laya install:**
  - The model subdirectories (`encoder/`, `tokenizer/`) are now created
    before the file downloads. Previously `curl` failed with error 23
    ("Failure writing output to destination") on the 3 nested model files,
    aborting **every fresh install** — while the manual runbook (which did
    create the subdirectories) worked.
  - The demo SQL (`demo_schema.sql`, `demo_workload.sql`) is now fed to
    `psql` via **stdin** instead of `psql -f`: the `postgres` user cannot
    read files under a private (`drwxr-x---`) home directory, so the old
    form failed with "Permission non accordée" — and the installer still
    printed `[✓] Demo schema installed`. Success/failure messages are now
    conditional on the actual `psql` exit status.
  - The "model already present" check now requires **all six** model files
    to be present and non-empty, plus a `model.safetensors` of at least
    100 MB. A partial or truncated download from a failed run is detected
    and the missing pieces are re-fetched (previously a re-run could accept
    a 10 MB weights file, or permanently skip the 3 nested files that were
    never downloaded).
  - A failed sanity check no longer ends with "Laya is installed and
    verified." and exit code 0 — it now reports the failure and returns a
    non-zero status. The installation as a whole still completes: Laya
    remains optional, and the daemon stays in observation mode until Laya
    answers on port 8080.
  - An invalid `LAYA_BACKEND` value (e.g. `cuda11`) is now warned about
    before falling back to auto-detection, instead of being silently
    ignored.
  - The generated systemd units now quote the binary/model/config paths
    (`ExecStart=`, `ReadWritePaths=`), so a target home directory that
    contains a space can no longer split the command line.
  - The model file list is now a single shared constant
    (`LAYA_MODEL_FILES`) used by the runbook, the in-place installer, the
    subdirectory creation and the completeness check — the two lists can no
    longer drift apart.
  - The "re-run the installer" instruction is no longer printed twice when
    the in-place install succeeded (the installer announces it once; the
    surrounding message is only shown when Laya was not installed in place).
  - Step 4 of the printed runbook no longer assumes `./install.sh` is in the
    current directory: it now states both how to re-run from a cloned repo
    and that the original `curl | bash` command can simply be re-run.
  - The official Laya binary (up to ~1.1 GB for the `cuda12` build) is now
    staged inside the target `~/.local/share/laya` directory instead of
    `/tmp` — avoiding tmpfs size limits and a cross-filesystem copy; the
    final placement is an atomic rename.

## [0.3.0] - 2026-11-18

### Added

- **`laya.service` systemd unit for the Laya decision engine**
  (`config/laya.service` reference template): `install.sh` now detects the
  Laya binary and model (neutral `~/.local/share/laya/` layout first, then
  the legacy `~/.local/share/pgindexai/` and `~/.local/share/laya-sql/`
  layouts) and deploys a hardened unit
  (`Restart=always`, `MemoryMax=4G`, `CPUQuota=100%`, `NoNewPrivileges`,
  `ProtectSystem=strict`, …), stops any orphan manual instance holding port
  8080, and polls `http://127.0.0.1:8080/health` for up to 30 s before
  declaring the service active. Laya is an **optional** external component:
  when it is missing, the install **never aborts** — the daemon runs in
  observation mode (proposals generated, no DDL applied) until Laya is
  reachable, per the "no fallback" policy.
- `uninstall.sh` now stops, disables and removes the `laya.service` unit
  (and kills orphan `laya` processes) — while **preserving** the Laya binary
  and models, which are external components possibly used by other tools.
- **Least-privilege documentation for the physical bloat criterion**
  (05-configuration, 06-deployment, README): since `pgstattuple` ≥ 1.5,
  `pgstatindex()` (full index scan) is restricted to `SUPERUSER` or members of
  the predefined role `pg_stat_scan_tables`. The daemon role `pgindexai` stays
  non-superuser — the minimal grant is `GRANT pg_stat_scan_tables TO pgindexai;`
  — and without it the criterion degrades gracefully (`WARN` per cycle + legacy
  catalog heuristic; detection and DDL are unaffected).

### Changed

- **Binary Laya question + calibrated `min_confidence`** (measured against
  the live `laya-typed-decisions` model, Nov 2026): the CREATE decision is
  now a strict 2-option question ("Ignore" / "Create index") instead of
  3 options — the 2-option format is the model's best-calibrated bucket
  (`rl_agent_config.json` `temperature_by_options` `"choice:2"`), and the
  same real payload scored confidence **0.12 with two options vs 0.014 with
  three**; offering a near-duplicate "standard" / "filtered" pair only split
  probability between two structurally equivalent choices. The STANDARD vs
  FILTERED variant is decided **deterministically at analysis time**
  (NULL polarity + `null_frac`) — Laya answers only create/ignore, and a
  `"1"` confirmation applies the variant the daemon computed
  (`src/analyzer.rs::proposal_options`, choice mapping). Consequence:
  `thresholds.min_confidence` default **0.7 → 0.1** — the model's RL
  confidence head reports ~0.10 for weak cases and ~0.38 for strong ones
  (never ≥ 0.7, so the old default rejected every decision). Raise to
  ~0.2-0.3 to apply only unambiguous cases. Shipped config, README and
  architecture docs updated accordingly. Covered by
  `test_proposal_options_stay_short` and `test_create_question_is_binary`.
- **Peer authentication replaces the password (local setup)**: `install.sh`
  now configures a `pg_ident` map (`pgindexai_map: <daemon OS user> → pgindexai`)
  and a targeted `local all pgindexai peer map=pgindexai_map` line in
  `pg_hba.conf`. The `pgindexai` role is created **without a password** and
  the generated configuration ships `password: null` — **no secret** in
  `~/.config/PGindexAI/PGindexAI.yaml` for the default Unix-socket setup.
- **Automatic migration from scram-sha-256 installations**: re-running
  `sudo ./install.sh` replaces the old `scram-sha-256` / `md5` pg_hba line
  with the peer line, adds the ident map, and — only after a live peer
  connection as the daemon OS user is verified — clears the role password
  (`ALTER ROLE pgindexai PASSWORD NULL`) and rewrites `password:` to `null`
  in the existing configuration. If the peer check fails, the password is
  kept and the install stops with the diagnostics (no broken state).
- `postgresql.password` remains available for **remote TCP** deployments
  (scram-sha-256 / md5) — set it in the configuration when `pg_hba.conf`
  requires it.
- `config/PGindexAI.yaml` (shipped default): `password: ""` →
  `password: null` with an explanatory comment.
- `uninstall.sh --purge` now also removes the `pgindexai_map` line (and its
  comment) from `pg_ident.conf`.

### Fixed

- **Every real decision failed with HTTP 422 from Laya**
  (`src/analyzer.rs::apply_proposals`): the option texts sent to the
  typed-decisions model embedded the full proposal `reason` (~60-100 tokens)
  in every option, while the model enforces a **48-token limit per
  question's options** and rejects the payload with `422 "Question 'action'
  exceeds option token limit (48)"`. The deep health check passed (short
  test options), so Laya looked healthy while every real proposal was
  silently skipped (no-fallback policy). Options are now short action
  labels ("Ignore" / "Create index" / "Keep the index" / "Drop the index"
  / "Rebuild the index"); the full context is already carried in the
  payload `state` field, so no information is lost. (The CREATE question
  is binary — see the "Binary Laya question" entry under Changed.)
  Covered by `test_proposal_options_stay_short` and
  `test_create_question_is_binary`.
- **`<insufficient privilege>` placeholder no longer starves the SARGable
  candidate budget** (`src/db/queries.rs::get_missing_sargable_indexes`):
  some client tools log statements they cannot read under the literal text
  `<insufficient privilege>`, and `pg_stat_statements` records that
  placeholder verbatim (observed on a single cluster: **440 rows, ~788 k
  calls**, all from the `postgres` role). Because the candidate pool is the
  top-N rows ranked by `calls × GREATEST(mean_exec_time, 0.1)` with
  `min_sargable_rows` as the only floor, these high-score noise rows occupied
  every slot of the `max_proposals_per_cycle` budget and **starved every real
  query** — a genuinely slow, unindexed predicate could never be proposed.
  The placeholder is now excluded from the pool with an exact-match filter
  (`AND s.query <> '<insufficient privilege>'`), so the budget is spent only
  on actual workload statements. Exact match (not `LIKE`) because the
  evidence shows a single uniform text; a real user query can never be
  mis-excluded. Covered by the live regression test
  `test_sargable_insufficient_privilege_exclusion_live`.
- **Live regression tests no longer panic on CI runners without PostgreSQL**
  (`src/db/queries.rs`, `src/ddl.rs`): `deadpool` `create_pool()` is lazy
  (no I/O), so the `Some(pool)` gate passed even when PostgreSQL was absent
  and the first `pool.get()` panicked the whole test job. Each live test now
  probes the socket after pool creation and skips cleanly
  (`SKIP ...: PostgreSQL not reachable`), mirroring the long-proven
  `test_cardinality_live` pattern. All four CI jobs are green again
  (fmt / clippy / tests+release / shellcheck).

## [0.2.1] - 2026-11-13

### Changed

- **NULL predicates are now selectivity-gated** (`null_predicate_plan`): a
  `IS NULL` / `IS NOT NULL` predicate expected to select ≥ 50 % of the table
  no longer yields an index proposal. PostgreSQL's planner picks
  index-scan vs sequential-scan almost purely on selectivity for these
  predicates (verified on PG 16), so an index created for a majority-selecting
  NULL predicate would be created, never scanned, dropped as "unused", and the
  same query re-proposed — the "ping-pong".
- **NULL-predicate polarity now steers the index variant.** The parser labeled
  both `IS NULL` and `IS NOT NULL` as `"IS NULL"`, so the
  `null_frac > 0.10` heuristic could propose a `WHERE col IS NOT NULL`
  partial index for an `IS NULL` workload — an index the query **cannot use**
  (the query's WHERE does not imply the index predicate). The polarities are
  now distinct (`"IS NULL"` / `"IS NOT NULL"`); `IS NULL` always proposes the
  standard B-tree, `IS NOT NULL` the filtered variant, and Laya is no longer
  offered the filtered option for `IS NULL` proposals (a stray "filtered"
  answer is downgraded to a standard CREATE as a safety net).
- **Removed never-read statistics from the unused-index detector.**
  `idx_tup_read` / `idx_tup_fetch` were selected from `pg_stat_user_indexes`
  into `UnusedIndexInfo` but never consumed (dead-tuple counters are a
  VACUUM-side metric, not an index-usage signal). The `idx_tup_read = 0`
  filter is kept — it is part of the "unused" definition.

### Fixed

- **Observation window could be silently disabled by a config typo**
  (`thresholds.unused_minutes`). The value was cast `u64 → i32` before being
  sent to `make_interval(mins => …)`; a value beyond the 32-bit range wrapped
  into a *negative* interval, making the check **always true** — so "unused
  index" detection (and therefore DROPs) could fire immediately after a server
  restart, exactly when the `pg_stat_*` counters had just been reset. `unused_minutes`
  now has an upper bound (`<= 525600`, i.e. 1 year) enforced by `Config::validate`,
  and the query parameter is now `i64` so any out-of-range value is rejected
  loudly by PostgreSQL instead of wrapping.
- **`is_column_covered_by_index` mis-parsed partial and expression indexes.**
  It used `rfind('(')`, which — for a partial index — landed inside the
  `WHERE (…)​` predicate instead of the column list, so a column mentioned only
  in the predicate was wrongly considered "covered" (missed proposal) or a real
  key column was missed (false CREATE). The indexdef is now parsed with
  `sqlparser`; a bare column in the key list counts as coverage, an expression
  column does not. A string-based fallback (WHERE clause stripped) remains for
  indexdefs sqlparser cannot parse.
- **`LIKE` with a mid-string wildcard was wrongly proposed as SARGable.**
  `'ab%cd'` (and `'ab_cd'`) used to pass the prefix check, leading to a B-tree
  proposal PostgreSQL can never use for that predicate. A pattern is now
  SARGable only if it is a plain literal or a literal prefix with a single
  trailing `%`; any other `%`/`_` wildcard (unless backslash-escaped) rejects it.
- **Fragmentation 50/30/20 weighting was duplicated** across the initial analysis
  (`get_fragmented_indexes`) and the post-REINDEX re-validation
  (`get_index_fragmentation`). The weights now live in a single function,
  `legacy_frag_score`, so the two can no longer drift apart.
- **A Laya response missing `usage` used to fail the whole cycle** at
  deserialization even though the decision (`answers`) — the only field that
  drives the action — was present. `usage` is now optional (`#[serde(default)]`).
- **`logging.format` was not validated.** A typo silently degraded to the plain
  format at runtime (main.rs only compares `== "json"`). Invalid values are now
  rejected at startup (accepted: `json`, `plain`, `text`).

### Documentation

- Documented the new `thresholds.unused_minutes` upper bound (max `525600`).
- Clarified the accepted `logging.format` values across the README, the config
  template, and the configuration reference.
- **Clarified the `index_log` module semantics**: the verbosity levels
  (minimal / standard / verbose) apply to the **console only**; the `log_file`
  audit trail always receives the complete JSON entry, whatever the console
  level — by design, the audit record must not depend on the console
  verbosity. Only `index_logging.enabled` (off) suppresses the file, and
  `max_size` / `max_files` bound it.
- **Documented the NULL-predicate selectivity gate and variant steering**
  (README, module reference, protocols) and the new `null_predicate_plan`
  function.
- **Corrected the documented `matched_operator` value set** (comparison
  operators are bucketed as `btree`; the GIN/GIST token set follows
  `gin_gist_op_token`) and the `UnusedIndexInfo` field list (dead tuple
  counters removed).

## [0.2.0] - 2026-11-12

### Added

- **Vacuum-resistant fragmentation detection (physical bloat criterion)**: when
  the optional `pgstattuple` extension is installed, detector #2 now also
  measures the actual B-tree leaf page fill (`pgstatindex()`, one full index
  scan per index above 100 pages — cost guard) and maps it to a score with
  empirically calibrated anchors (healthy ≈ 90 % fill → 0, worst case ≈ 45 % → 1,
  linear in between). Unlike the catalog statistics, this is **not reset by
  VACUUM/ANALYZE/autovacuum** — a bloated index is now detected even after
  maintenance has reclaimed the dead tuples.
- **`thresholds.use_index_bloat`** config knob (default `true`): set to `false`
  to restore the previous behavior (legacy heuristic only).
- **Startup check for `pgstattuple`** — warn-only (absence does not degrade the
  daemon; detector #2 falls back to the legacy heuristic, and a probe failure
  disables only the physical criterion for the current cycle).
- `sql/demo_schema.sql` now also runs `CREATE EXTENSION IF NOT EXISTS pgstattuple`,
  so detector #2's physical criterion works out of the box in the demo.
- **GIN/GIST index-need detection (detector #3)**: the SARGable detector now
  recognizes the containment / key-existence / full-text / overlap / range /
  spatial operators and resolves the index access method from the
  **(operator, real column type)** pair via `resolve_index_method`:
    - **GIN**: `jsonb @> / ? / ?& / ?| / @?`, `hstore @> / ?`, array `@> / &&`,
      `tsvector @@`
    - **GIST**: geometry/geography `@@ / &&` (spatial), range types (`int4range`,
      `tsrange`, …) `@>`
  The generated DDL emits `USING gin` / `USING gist` (B-tree DDL is unchanged —
  no `USING` clause). The column's **real type** is read with
  `format_type(atttypid, atttypmod)` (`information_schema.data_type` is too lossy
  for arrays / user types — it reports `ARRAY` / `USER-DEFINED`).
- **`thresholds.use_gin_gist_detection`** config knob (default `true`): set to
  `false` to restrict detector #3 to B-tree proposals (pre-GIN/GIST behavior).
- **`density_by_type.gin_size_factor` (default `3.0`) and `.gist_size_factor`
  (default `2.0`)**: GIN/GIST indexes are typically larger than a B-tree, so the
  size estimate is multiplied by these factors (validated > 0 and finite).
- **`index_method` made explicit** in the structured audit log
  (`IndexOperationLog.index_method`: `btree` / `gin` / `gist`, set at every CREATE
  site) and in the proposal (`Proposal.index_method`, `#[serde(default)]` for
  backward compatibility) — the audit trail now states which kind of index was built.

### Fixed

- **Detector #2 was blind to bloat after VACUUM/ANALYZE**: the legacy score is
  built from `n_dead_tup` / `n_mod_since_analyze`, which autovacuum resets — a
  physically bloated index (half-empty leaf pages) scored 0. The final score is
  now `max(legacy, physical)`, with the legacy heuristic untouched as the
  fallback (no regression when `pgstattuple` is absent).
- `FragmentationInfo.leaf_density` was an **estimate** derived from
  `pg_class.reltuples/relpages` (unreliable — e.g. multi-TID leaf items make it
  look like > 100 % "density"); it is now the **measured** leaf fill (0..1
  fraction), or `None` when the probe is unavailable.
- **Detector #3 (SARGable) could be blinded by the daemon's own queries**: the
  `pg_stat_statements` filter that excludes the daemon's internal catalog
  queries used `\b` as a "word boundary" — but in PostgreSQL's regex dialect
  `\b` is a **literal backspace**, so the filter never matched. The daemon's
  own high-call queries then dominated the `calls × time` ranking window and
  could push real user queries out of it (demo: 0 `CREATE INDEX` proposals
  instead of 4 — and it worsens the longer the daemon runs). Fixed with the
  correct ARE syntax (`\y` word boundary + `[\s\S]` to span newlines),
  extended to `information_schema`, plus a safety-net skip of `pg_catalog` /
  `information_schema` / `pg_toast` tables in the proposal loop and a live
  regression test.
- **`SET statement_timeout` / `SET lock_timeout` were syntax errors** — the DDL
  path built `SET statement_timeout = {n}s`, `SET LOCAL statement_timeout = {n}s`
  and `SET LOCAL lock_timeout = {n}s` **without quotes**, which PostgreSQL
  rejects (`trailing junk after numeric literal`). This broke **every** real
  index create / drop / reindex with `ddl_timeout_seconds > 0` — all prior runs
  were dry-run / Laya-unavailable, so it was never hit. Now emitted as `'{n}s'`.
  The `test_transactional_path_applies_statement_timeout` regression test now
  genuinely verifies the timeout (it had been passing for the wrong reason — the
  SET syntax error, not the timeout itself).
- **`CREATE INDEX` DDL was invalid** — `build_create_index_ddl` emitted a
  schema-qualified index name (`CREATE INDEX … public.idx ON public.tbl (col)`),
  but PostgreSQL forbids a schema prefix on the index in `CREATE INDEX`
  ("No schema name can be included here; the index is always created in the same
  schema as its parent table"). Every real `CREATE INDEX` failed with
  `syntax error at or near "."`. The index name is now unqualified (the table
  name stays schema-qualified, which is what places the index in the intended
  schema). Surfaced by the new `test_execute_create_index_audit_log_states_method`
  end-to-end test (the DDL was previously only string-tested, never executed).
- **`sanitize_reason_field` stripped array brackets** — the allowed-character
  filter removed `[`/`]`, so an array column type displayed as `text` instead of
  `text[]` in the proposal `reason`. Brackets are now preserved (matters for GIN
  detection on arrays).

### Changed

- `sql/README.md` — "Triggering the fragmentation detector" rewritten: honest
  documentation of the legacy criterion's limitation (counters reset by
  VACUUM/ANALYZE), the new scoring, the vacuum-proof trigger recipe (churn →
  VACUUM → 4 verified `REINDEX` proposals), the autovacuum caveat, the
  pgstattuple prerequisite and the `use_index_bloat` knob.
- `README.md` — fragmentation detector section and configuration reference
  updated to match.
- `README.md` — detector #3 section: rewritten to document the new **GIN/GIST
  support** — GIN (jsonb / hstore / array / tsvector) and GIST (geometry /
  range) operator patterns, `resolve_index_method`, the `USING gin|gist` DDL,
  the `use_gin_gist_detection` toggle and the honest limitations (operator- not
  function-driven; unknown type → GIN best-effort; GIN/GIST bloat not covered by
  detector #2). Replaces the prior "B-tree-only scope" note.
- `docs/architecture/01-system-overview.md` — behavioral-guarantees table
  updated: detector #2 remains B-tree-only (technical — `pgstatindex()` is
  B-tree-only) while detector #3 now covers B-tree + GIN + GIST.
- `docs/architecture/03-module-reference.md`, `04-protocols.md`,
  `05-configuration.md` — signatures (the `build_create_index_ddl` method
  parameter, `resolve_index_method`, the `index_method` fields), the SARGable
  patterns, and the new config keys (`use_gin_gist_detection`,
  `gin_size_factor`, `gist_size_factor`).
- `sql/demo_workload.sql` — added a `SET pg_stat_statements.track = 'all'` block
  (required: with the default `track = top`, the workload's `EXECUTE … USING`
  queries inside PL/pgSQL DO blocks are not recorded per-query, so detector #3
  would see nothing — requires superuser, which the demo runs as) and a
  **Phase 8 GIN/GIST workload** (events.payload `@>` ×2000, events.tags `&&`
  ×1500, bookings.period `@>` ×1500) alongside the existing Phase 7 B-tree
  SARGable workload.
- `sql/demo_schema.sql` — added `events` (jsonb `payload` + `text[]` `tags`, no
  index) and `bookings` (int4range `period`, no index) tables as GIN/GIST
  candidates.
- `sql/README.md` — added the GIN/GIST trigger recipe (Phase 7 + 8 workload), the
  verified `track = 'all'` note, and the verified expected output (GIN for
  events.payload + events.tags, GIST for bookings.period, B-tree for the scalar
  columns).

## [0.1.2] - 2026-11-04

### Added

- **Testing guide**: `sql/README.md` — how to test PGindexAI end-to-end with the demo
  (prerequisites, quick start, dry-run / real run / daemon, verified expected output,
  DDL verification queries, fragmentation-detector trigger recipe, reset, troubleshooting)
- **Test configuration**: `sql/pgindexai.test.yaml` — peer-auth `postgres` user (no
  password), lowered thresholds, index-op log disabled: a fast local test with no secret

### Fixed

- **`sql/demo_schema.sql`**: summary block now uses the correct
  `pg_stat_user_tables.relname` column (was `tablename` — aborted the load with
  `column "tablename" does not exist`)
- **`sql/demo_schema.sql`**: summary block now uses the correct
  `pg_stat_user_indexes.indexrelname` column (was `indexname`)
- **`sql/demo_schema.sql`**: now runs `CREATE EXTENSION IF NOT EXISTS pg_stat_statements`
  itself — previously the extension only existed when `install.sh` had created it, and
  was lost after any drop/reload of the demo database (SARGable detection silently off)
- **`sql/demo_workload.sql`**: fragmentation report no longer fails with
  `function pg_size_pretty(integer) is not unique` (explicit `::bigint` cast)

## [0.1.1] - 2026-11-04

### Fixed

- **DDL timeout now applies to the transactional path** (`DROP INDEX` / non-concurrent
  `REINDEX`): previously `thresholds.ddl_timeout_seconds` was only applied to
  `CONCURRENTLY` builds, so a `DROP INDEX` blocked on a lock held by a long-running
  transaction could hang the daemon forever. Now `SET LOCAL statement_timeout` and
  `SET LOCAL lock_timeout` bound the DDL and its lock waits inside the transaction
  (transaction-scoped, so the pooled connection stays clean).
- **Config value validation**: `logging.level` and `index_logging.verbosity` are now
  validated at load time. A bad `level` used to panic at startup (`EnvFilter::new`),
  and a typo'd `verbosity` was silently treated as `Minimal` — both now fail fast with
  a clear `ConfigError`.
- **Laya criteria order is now deterministic**: `ActionQuestion.criteria` is a
  `BTreeMap` (was `HashMap`), so the serialized JSON criteria keys are always emitted
  in sorted order ("0" < "1" < "2" < …) instead of an arbitrary hash-seeded order.

## [0.1.0] - 2026-11-03

First tagged release.

### Added

- **Core daemon**: continuous PostgreSQL index monitoring and optimization cycle
  (`daemon` loop, one-shot `run`, `run --dry-run` — analysis only, no Laya call, no DDL)
- **Three detectors**:
  - unused indexes (never scanned since last restart, observation-window gate on server uptime)
  - fragmented B-tree indexes (multi-criteria heuristic score: dead tuples 50 %,
    unanalyzed modifications 30 %, unused-index bonus 20 %)
  - unindexed SARGable queries (real SQL parser — sqlparser AST analysis, no regex false positives)
- **No-fallback policy**: Laya unreachable or invalid response ⇒ no DDL applied
- **Deep health check** of Laya (real test payload to `/v1/systemone`, structurally validated) before each batch
- **Online DDL**: `CREATE/REINDEX … CONCURRENTLY` (auto-commit), `DROP INDEX` in a transaction,
  post-DDL validation + cleanup of INVALID indexes
- **Per-column-type target density** (`density_by_type`) for created-index size estimation
- **Explicit naming convention** `idx_<table>_<col>` with 63-byte limit (short hash)
- **Sized connection pool** (deadpool-postgres) with configurable max size and wait timeout
- **Explicit degraded state**: `pg_stat_statements` absent ⇒ missing-index detection disabled, daemon reported `DEGRADED`
- **Multi-schema analysis scope** (`analysis.schemas`)
- **Proposal cap** per cycle (`max_proposals_per_cycle`)
- **Validated TLS** (rustls) on the PostgreSQL connection — chain + hostname always validated, optional `ssl_root_cert` (PEM)
- **Structured audit log** of index operations (JSONL, verbosity levels, file rotation 0640)
- **Hardened installer** (`install.sh`): dedicated non-superuser role, targeted `pg_hba.conf` line,
  0600 config, hardened systemd unit (`MemoryMax`, `NoNewPrivileges`, `ProtectSystem=strict`), `--dry-run`
- **Idempotent uninstaller** (`uninstall.sh`): service, binary, config, data, logs;
  `--purge` (database + role + pg_hba line, with confirmation), `--clean-legacy` (old laya-sql leftovers), `--dry-run`;
  never touches `shared_preload_libraries` / `pg_stat_statements`
- **Demo schema and workload**: 5 tables, 23 indexes (some intentionally unused), 8 workload phases
- **CI**: fmt, clippy `-D warnings`, tests, shellcheck
- **Architecture documentation** (7 files): system overview, component diagrams, module reference,
  protocols, configuration, deployment

### Changed

- Removed the legacy SQL Server POC (`jit_indexer.py`, `requirements.txt`) — replaced by the Rust daemon
- Translated README and architecture documentation to English

### Fixed

- **Installer**: works under sudo — `TARGET_USER`/`TARGET_HOME` derived from `SUDO_USER`
  (config, unit `User=`, chown), cargo detection outside root's PATH, recent rustup-init flags,
  build as the target user
- **Installer**: `ask()` prompt now visible (the `read` question was swallowed by `2>/dev/null`)
- **Installer**: `pg_hba.conf` line corrected to `local all pgindexai` (the database column was
  never matched), detection/correction of the defective variant, PostgreSQL reload after any hba change
- **Installer**: config regenerated/restored under sudo is chowned to the target user
  (was root:root 0600 → daemon could not read it, EACCES)
- **Installer**: `ssl_mode` always `disable` on a local Unix socket — `require` on a socket
  is rejected by the daemon and caused a crash loop at startup
- **Installer**: daemon DDL path fixed on fresh installs and on pre-existing installations
- **Installer**: password no longer visible in `ps`, DDL timeout + `skipped` status, safer purge
- **Config**: absent sections no longer silently break behavior — robust defaults apply
- **Analyzer**: Laya's standard vs filtered index choice is now honored
