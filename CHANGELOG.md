# Changelog

## Unreleased

- **`knishio bundle`: install and run the self-contained validator bundle**
  (validator + this CLI + relocatable PostgreSQL 19 + pgvector). `init`
  provisions the bundled database with split roles and no superuser password
  (peer authentication for the cluster's OS user), or checks an external one
  (`--db-url-file` + `--migration-url-file`), runs the migrations as the schema
  owner and starts the validator. User mode (`start`, `stop`, `status
  [--json]`, `psql`) runs everything as one unprivileged account; system mode
  (`init --system --from <tarball>`, root) installs immutable releases under
  `/opt/knishio/releases/<id>` with `current`/`previous` symlinks, systemd
  units (`knishio-postgres`, `knishio-validator`, one-shot `knishio-migrate`,
  health and nightly backup timers), `/usr/local/bin/knishio` and a pinned
  sudoers drop-in. `inspect` verifies a tarball against its manifest and
  `SHAKE256SUMS` without privileges. `upgrade [--check] [--skip-backup]` /
  `--rollback` ports the bare-metal `upgrade.sh` gates (migration and config
  pre-flight, backup, switch, `knishio-migrate`, readiness on the bundle's
  commit) and rolls back by itself, undoing that run's migrations with the
  shipped `.down.sql` scripts. `backup [--prune]` / `restore <dump> --yes`
  write and check `pg_dump -Fc` dumps with a SHAKE256 sidecar. `deploy --host`
  sends a bundle over ssh to `receive`, the forced command of a CI deploy key
  that accepts only `upgrade <hash>`, `check <hash>`, `rollback` and `status`.
- `deploy ship` hashes the tarball while streaming it instead of reading it
  into memory.
- **Breaking: `deploy bootstrap` provisions split database roles (PG-009).**
  A fresh database gets `knishio_migrator` (owns the schema, runs the
  migrations through the one-shot `knishio-migrate.service`, DSN in the
  root-only `/etc/knishio/migrator.env`, system user `knishio-migrate`) and
  `knishio_app` (serves; `/etc/knishio/.env` now has
  `DATABASE_URL=postgres://knishio_app:…` and `DATABASE_SKIP_MIGRATIONS=true`).
  Grants and ownership come from the tarball's `postgres-init/20-grants.sql`;
  migrations run before the validator first starts. The script refuses a
  tarball without `knishio-migrate.service` and `postgres-init/20-grants.sql`
  before it changes anything, and checks the SHAKE256 sum before any database
  change. An existing database is left as it is; a single-role host gets a
  note pointing at the role cutover (validator `BARE-METAL-DEPLOYMENT.md` §2.1)
  or `DATABASE_ALLOW_SUPERUSER=true`. The `.env` body is now written verbatim
  (quoted heredoc), so its comments are no longer shell-expanded on the host.
- **`deploy bootstrap --pg-major <16|18|19>`**, default **19** (was a fixed
  16). When the host already runs a PostgreSQL cluster of another major, the
  script prints a note and installs no PostgreSQL package, instead of
  creating a second, empty cluster.
- **`init` writes split-role secrets.** A fresh `secrets/` gains
  `db_migrator_password`, `db_app_password` and `db_migration_url`; `db_url`
  now uses `knishio_app` and its own password (`db_password` stays the
  bootstrap superuser's). An existing `secrets/` without `db_migration_url`
  is kept and `init` warns to follow the validator's
  `BARE-METAL-DEPLOYMENT.md` §13.2 before `knishio start`.
- **Ops endpoints through a separate URL.** `health --full`, `metrics`,
  `config`, `db`, `ai`, `p2p`, `osmosis`, `schema export` and the check after
  `backup restore` use `--ops-url` / `KNISHIO_OPS_URL` / `[validator] ops_url`
  (falling back to `--url`), and send `--ops-token` / `KNISHIO_OPS_TOKEN` as a
  bearer token when set. Prefer the environment variable; the token is never
  read from `knishio.toml`. A token sent over plain `http://` to a non-loopback
  host prints a warning (loopback = `127.0.0.0/8`, `::1`, IPv4-mapped
  `::ffff:127.0.0.0/8`, `localhost` and `localhost.`; `*.localhost` names
  warn, since the resolver decides where they go). `knishio init` writes
  `ops_url = "http://127.0.0.1:9090"`.
- **`deploy env` / `deploy bootstrap`: `--ops-bind`** (default `127.0.0.1:9090`)
  sets `OPS_BIND_ADDR` and validates it as a `SocketAddr`. It is refused when
  it would share a socket with the main listener: same port as `--port` and
  either address unspecified or equal (main = `127.0.0.1` with
  `--behind-proxy`, else `0.0.0.0`), so `--behind-proxy --ops-bind
  10.0.0.5:8080` is accepted. **`--cors-allow-any-origin` is now required for
  `--cors '*'`**, and empty `--cors ""` is rejected unless explicitly opted in;
  pass explicit origins to keep CORS restricted. `nginx-generic.conf.tmpl`
  places comments on separate lines above dotenv assignments and includes
  `OPS_BIND_ADDR` and `CORS_ORIGINS`.
- **`verify`**: six more ops paths are checked as blocked at the edge
  (`/db-check`, `/p2p/status`, `/osmosis/status`, `/ai/status`, `/schema`,
  `/health` — 19 baseline checks, 20 with `--write-smoke`); HTTP 401, 403 and
  404 all count as blocked. The `health` check goes through the ops URL and
  skips cleanly on an Edge profile without `--ops-url` when `/health` returns
  403/404 (or 401 without `--ops-token`).
- **`db`**: an HTTP 503 from `/db-check` (pending migrations or an
  inconsistent schema) renders the report and then exits non-zero; 401, 403 and
  404 stop with a hint to set `--ops-url` / `--ops-token`.
- **Security: the deploy sudoers drop-in pins `upgrade.sh` arguments.** The
  deploy user may run `upgrade.sh` as root only as `upgrade.sh <bin>`,
  `--skip-backup <bin>`, `--check <bin>` and `--rollback`, where `<bin>` is the
  CD build's release binary (`/home/<user>/.cargo-target/knishio-validator/release/knishio-validator`,
  or under `/root` for `root`). Earlier drop-ins allowed any argument, so the
  deploy user could have root install any file as the validator binary.
  `deploy upgrade --binary <other path>` now stops at the sudo pre-flight and
  says so; run `upgrade.sh` as root yourself for a binary elsewhere.
- **Security: `deploy bootstrap` tightens ownership.** `/etc/knishio` is
  `root:knishio` 750 and the secrets and `.env` are `root:knishio` 640, so the
  validator can read but not change them; re-running bootstrap on an existing
  host applies the same ownership to files it preserves, and stops if one of
  them is a symbolic link. The database password no longer appears on a `psql`
  command line. Deploy-time database dumps move to `/var/backups/knishio`
  (root only, 600) and the weekly prune follows them; dumps already in
  `/var/lib/knishio/backups` are moved there. The readiness probe
  (`knishio-health.service`) runs as `knishio` instead of root.
- **Deploy failure hook.** The generated `knishio-deploy-build.sh` reports the
  failing line and exit code when a deploy step fails, and runs
  `DEPLOY_ALERT_CMD` (if set) with `DEPLOY_FAIL_LINE` and `DEPLOY_FAIL_RC` in its
  environment.
- **Existing hosts need a one-time change as root** to get this layout (new
  `upgrade.sh`, re-rendered sudoers drop-in, ownership of `/etc/knishio`, the
  backup directory, the service units): see the validator's
  `deploy/BARE-METAL-DEPLOYMENT.md` §11, "Moving an existing host to the
  hardened layout".
- **Security: serde_json 1.0.157** (was 1.0.154) for RUSTSEC-2026-0649 and
  RUSTSEC-2026-0650, and **url 2.5.9** (was 2.5.8, with form_urlencoded
  1.2.3) for RUSTSEC-2026-0592; lock-only, within the existing requirements.

## 0.2.12

- **knishio-client 2.3.1** (was 2.3.0). The bench and every command that signs
  build their molecules with the SDK's 2.3.1 construction (metas, policies and
  token-unit metas in JS key order); the CLI's own commands and options are
  unchanged.
- **Tag-triggered publish (`.github/workflows/publish.yml`).** Pushing a bare
  version tag runs a version gate (`.github/scripts/check-version.sh`: the tag,
  Cargo.toml and the lock's own entry must agree), clippy and the tests, then
  `cargo publish --locked` through crates.io Trusted Publishing (no stored
  token) and a GitHub Release whose body is the tag's CHANGELOG section. A
  `workflow_dispatch` run with a `tag` input is a dry run and publishes nothing.
  CI runs the same version gate on every push.

## 0.2.11

- **Bench plans write `accessControl` instead of `accessPolicy`.** The validator
  (0.9.0 and later) reads any `<Base>Policy` metaType as the access policy of
  `<Base>`, owned by whoever first wrote `<Base>`; the bench never writes
  `access`, so every `accessPolicy` meta write was refused (8 of 40 meta and
  4 of 40 mixed molecules in a quick plan). The rule targets use the same name.
  Plans generated by earlier versions keep the old type and are still refused.

## 0.2.10

- **Dependency updates (the eight held back from 0.2.9):** colored 3.1
  (was 2.1), toml 1.2 (was 0.8), indicatif 0.18 (was 0.17), rand 0.10 (was
  0.8), tokio-tungstenite 0.30 (was 0.24), x509-parser 0.18 (was 0.16).
- **`deploy ship` takes SHAKE256 from the `shake` crate** (sha3 0.12 moved
  `Shake256` there); the digest is unchanged, and a unit test pins it to
  Python's `hashlib.shake_256(...).hexdigest(32)` on two inputs.
- **`tabled` removed:** nothing used it.
- rand 0.10 removed `thread_rng`; `knishio init` secrets and the bench's
  random endpoint choice use `rand::random` / `rand::random_range`, which
  draw from the same thread-local generator.

## 0.2.9

- **Security: the repository no longer ships `knishio.toml` with
  `insecure_tls = true`.** Running any command inside a checkout used to turn off
  TLS certificate checks for every validator URL, including remote ones, without
  `--insecure`. The file is now untracked, gitignored and excluded from the
  published crate; `knishio.toml.example` is the template and sets
  `insecure_tls = false`. Copy it to `knishio.toml` (or run `knishio init`) and
  set `insecure_tls = true` only for a local stack with a self-signed certificate.
- **knishio-client 2.3.0** (was 0.9.3). `Wallet::create` takes the ML-KEM
  parameter set; the CLI passes `None` (ML-KEM-1024). Bench and smoke molecules
  stay OTS v1 (standalone wallets).
- **Bench workload change: wallet keys are now ML-KEM-1024.** 0.9.3 always
  generated ML-KEM-768 keys (1184-byte public key); 2.2.0's default is
  ML-KEM-1024 (1568 bytes). The remainder wallet's key rides in every bench
  molecule's ContinuID I-atom, so each signed molecule is about 520 base64
  characters larger. PERF-2 results from a validator kit built with this CLI
  are a new baseline, not comparable with runs that used CLI 0.2.8 or earlier.
- **`bench execute` resends molecules the validator answers with
  `VALIDATOR_TRANSIENT`**: up to 3 resends, backoff 50/100/200 ms. A molecule
  never accepted leaves the identity's next molecule signing from a position
  the ledger never recorded, so the rest of that chain is rejected "Wallet not
  found". The resends recover brief faults only: a fault that outlasts the
  backoff (a 5 s statement timeout repeating, for example) is still reported
  as a transient failure and its chain still breaks. When the validator could
  not undo its pre-insert, a resend is answered as a rejection and counted as
  one. Each phase reports `Transient retries: N  failures: M`, and
  the `bench-report-<unix>.json` phases carry `transient_retries` and `transient_failures`.
  A molecule's latency now includes its resends and backoff.
- **`bench generate` / `bench run --created-at wall|step:<ms>`** (default
  `wall`, unchanged; `<ms>` at most 86400000). `step:<ms>` stamps molecule *i* of the plan and all its
  atoms with base + *i*·ms: `step:1` gives every molecule a distinct createdAt
  whatever the signing speed, `step:0` gives every molecule the same one. A
  client that signs faster than one molecule per millisecond sends equal
  createdAt values; this option reproduces either case on purpose.
- **Security: rusqlite 0.41** (was 0.31), bundling SQLite 3.54.1 through
  libsqlite3-sys 0.39.1, for RUSTSEC-2026-0459 (SQLite before 3.54.0 can return
  uninitialized page-cache memory for a crafted database/WAL pair). Only the
  bench plan store uses SQLite. rusqlite 0.38 dropped `FromSql` for `usize`, so
  `bench execute` reads the phase-2 identity count as `i64` and converts it;
  behaviour is unchanged.

- Dependency updates within the existing version requirements: clap 4.6.7,
  clap_complete 4.6.11, tokio 1.54.1, serde 1.0.229, serde_json 1.0.154,
  anyhow 1.0.104, thiserror 2.0.21, futures-util 0.3.34, rustls-pki-types
  1.15.1, webpki-roots 1.0.11. The updates that need new major or minor
  versions (colored, tabled, toml, indicatif, rand, tokio-tungstenite,
  x509-parser, sha3) are not taken.
- **Security: quinn-udp 0.5.16** (was 0.5.14) for RUSTSEC-2026-0538 (the receive
  loop can spin after a truncated datagram); lock-only, within the existing
  requirement.
- `tests/validator-schema.graphql` is the validator's current SDL again (it
  adds the peer-authentication and anti-entropy operations), so the
  `vendored_sdl_matches_validator_repo` test passes.

## 0.2.8

Remote bench replay, a direct psql/pg_dump transport for unprivileged Postgres, and `init`
generating every secret the production compose needs.

- **`knishio bench execute --no-cell-admin`** replays a plan against a remote
  validator without psql/ssh cell administration. It skips `cell create`/`purge`
  and never resolves the psql transport (so the CLI-2 remote guard is not hit);
  `--cell-slug` is required and names an existing `BENCH_CLI_` cell on the
  validator. Conflicts with `--keep`.
- **Bench plans no longer share metaIds across runs.** `bench generate` now
  appends the plan's `run_id` to every meta and rule id
  (`bench-<type>-<identity>-<slot>-<run_id>`). The validator gives a metaId to
  the first bundle that writes it, so two plans replayed into one database
  without a purge in between (`--no-cell-admin`) had the second plan's metas
  rejected with "does not have write permission".

- **`knishio init` now generates `secrets/validator_kem_secret`** (64 hex chars,
  mode 0600). The production compose requires it: the validator refuses to boot
  in production with the default ML-KEM secret. Re-running `init` on an existing
  `secrets/` adds a missing `validator_kem_secret` and leaves every other file
  untouched. jwt/db files are never backfilled because `db_url` embeds
  `db_password`.
- **CI no longer depends on the build host's Postgres.** `psql::tests::resolve_matrix`
  called `PsqlTransport::resolve`, which probes for a real `knishio-postgres`
  container or `sudo -u postgres psql`; it passed only on machines with that
  container and failed on every CI runner since 0.2.7. The decision table now
  lives in `resolve_with_probe` with the capability probe injected; `resolve`
  is unchanged for callers and still probes only on the local path.
- **`cell`, `audit`, `bench` and `backup` can reach a Postgres the operator runs
  unprivileged.** `KNISHIO_DB_TRANSPORT=direct` (or `[database] transport = "direct"`
  in `knishio.toml`) runs plain `psql`/`pg_dump` from PATH with libpq's
  `PGHOST`/`PGPORT`/`PGUSER`/`PGPASSFILE` — no sudo, no Docker. For appliances where
  the account has no sudo and Postgres runs as that user. The remote-URL refusal
  still applies (`--local` opts in), `--host` still wins, and the default
  auto-selection is unchanged.
- **`bench --types meta,value-transfer` plans are accepted.** The generator
  interleaved metas and transfers on one identity's chain, but a meta moves the
  ContinuID pointer to a fresh position holding no token balance, so every
  transfer after the first meta was rejected `Wallet not found` (36 of 40 in a
  4-identity plan). Mixed plans now split identities: even identities run metas,
  odd ones run transfers, so concurrent identities still put mixed load on the
  validator. `--metas-per-identity` / `--transfers-per-identity` apply to the
  identities running that type; the plan header prints the split.
- **The generated deploy build script fetches kcore when the validator needs it.** Before
  `cargo build --release --locked` it runs `make fetch-kcore` if the validator's Makefile
  has that target, so a validator built with the default `kcore` feature links the pinned
  KnishIO-Crypto-Core package; older validator revisions without the target still build.
- The README's `cell usage` example uses a generic cell slug.
- **The committed `Cargo.lock` takes rustls 0.23.46, quinn-proto 0.11.19 and chacha20
  0.10.2**, so `cargo install knishio-cli --locked` no longer builds against rustls 0.23.37
  (RUSTSEC-2026-0285, -0346, -0348, -0349), quinn-proto 0.11.16 (RUSTSEC-2026-0338 to
  -0342) or the yanked chacha20 0.10.1.
- **TLS no longer trusts the distrusted emSign intermediates** (CVE-2026-111943). The bundled
  roots used by the HTTP client and the `watch` WebSocket client move to webpki-roots 1.0.10
  (RUSTSEC-2026-0381; the direct dependency leaves the 0.26 shim), and certificate
  verification takes rustls-webpki 0.103.16 (RUSTSEC-2026-0382). `cargo audit` on the
  committed lock: no vulnerabilities.

## 0.2.7

Bug-fix release: **every database-side command now works on a bare-metal deployment** —
`cell`, `audit`, `backup` and `restore`. Found by running the CLI on the testnet server
itself, where "local" had been hardcoded to mean "docker" in two separate places.

- **`cell` / `audit` had no transport for a local bare-metal PostgreSQL** (CLI-7).
  `PsqlTransport` offered only `DockerExec` and `Ssh`, so **"local" was hardcoded to
  mean "docker"** — and a runbook host runs PGDG Postgres with no Docker at all.
  Every route dead-ended: bare `cell list` and `--local` both hit
  `docker exec` → *"Failed to exec into postgres container — is the stack running?"*,
  telling the operator to start a stack that cannot exist there, while
  `--host user@host` meant ssh-ing to yourself. New `LocalPsql` variant runs
  `sudo -n -u postgres psql`, which is exactly what the
  `(postgres) NOPASSWD: /usr/bin/psql` grant that `deploy bootstrap` already installs
  permits — so nothing new needs provisioning. No new flags, no new config.
- **Selection cannot regress a developer machine.** A container that *exists but is
  stopped* still resolves to Docker, preserving the correct "start the stack"
  diagnosis; only a genuinely absent container (or no Docker) falls through to bare
  metal. Silently connecting to some *other* local Postgres would be far worse than
  an error, so the decision is a pure function over observed capabilities with the
  whole matrix unit-tested — including a guard, verified failing, that a stopped
  container must not fall through.
- **The TARGET banner no longer lies.** `main.rs` re-derived the banner inline and
  hardcoded `docker://…` for anything non-ssh — a *second* copy of the same
  assumption, which would have reported `docker://` while actually using
  `sudo -u postgres psql`. It now derives from the resolved transport's
  `describe()`, removing the drift structurally (same class as CLI-4/CLI-5), and
  prints nothing when no transport resolves rather than naming a target it could not
  determine.
- **Better errors.** A stopped container now says *"exists but is stopped — run
  `knishio start`"* instead of falling through to a generic message; when nothing is
  available the error names **both** attempted paths (docker container and the sudo
  psql command) plus the `--host` option. The CLI-2 guard's wording no longer says
  `--local` means "the local docker stack", since it now means this machine's
  database either way.
- **Note on confirmation:** bare-metal local psql counts as local, so mutating
  `cell`/`audit` commands there do **not** prompt (deliberate). On a deployed node
  "local" is production — read-only commands never prompted anyway, and `--yes`
  remains for scripts.
- **`backup` / `restore` also worked only on Docker** (CLI-8). `backup.rs` hardcoded
  `docker exec` at 7 sites and kept its own container check, so it failed on a
  bare-metal host for the same root cause — the docker-only assumption had simply been
  re-implemented on a second surface. Both now go through `PsqlTransport`, so they work
  on a Docker stack, a bare-metal host, or a remote server over ssh from one dispatch.
  `verify_container()` and `run_psql()` are gone; transport resolution already reports
  every mechanism it tried.
- **New sudoers grant: `(postgres) NOPASSWD: /usr/bin/pg_dump`.** `pg_dump` is not
  reachable through `psql`, so bare-metal backup needs it. This adds **no new
  authority** — the existing psql-as-postgres grant can already read and write every
  table. Hosts provisioned before 0.2.7 need the grant added; `backup` there fails with
  an error saying exactly that instead of something generic.
- **`restore` now requires confirmation on every transport.** It DROPs and recreates the
  database, and previously had *no* confirmation at all — safe only by accident, because
  it needed Docker and so merely failed on a server. Making it work on bare metal would
  otherwise have meant dropping a production database with no prompt. New
  `confirm_destructive` helper: same TTY / `--yes` mechanics as `confirm_mutation` but no
  locality escape, since `cell activate` edits recoverable metadata while this is
  irreversible. It also drops the locality *claim* from the message — the old wording
  would have said "non-local target docker://…" about a target that is local.

Verified on the testnet box (built from source there, since `cell list` had no way to
work before this): banner reads `local://postgres (… bare metal)`, `cell list` matches
raw `psql` exactly (2 cells), `cell usage` and `audit list` work, and
`activate`/`archive` were confirmed against the database on each transition. `--host`
and the CLI-2 guard behave as before.

The destructive path was proven on the **local dev stack**, never on testnet: backup →
create a marker cell → restore → the marker is gone (0) while a cell from the backup
survives (1). On the box only the *gate* was exercised — proving a destructive operation
by running it against production would be an outage, not a verification. Bare-metal
`backup` was confirmed to fail with the actionable missing-grant message before the
sudoers update, and `pg_dump` argv is unit-asserted per transport (bare metal and ssh
correctly omit `-U`, since they already run as `postgres`).

## 0.2.6

Day-2 ops release: alerting that can actually reach a human, and bounded CD disk
usage. Pairs with validator-side changes to `deploy/health-monitor.sh` and a new
`deploy/cargo-target-prune.sh`.

### New

- **`deploy bootstrap --alert-cmd` / `--ping-url`** wire the readiness monitor to a
  real channel. Both are opt-in: with neither flag the generated unit is unchanged,
  so nothing silently starts paging. `--alert-cmd` runs on sustained failure;
  `--ping-url` is a **dead-man's-switch check-in** curled on every *successful*
  probe (Sentry Crons / Healthchecks.io style). The check-in exists because nothing
  running **on** the host can report that the host died — an external service
  noticing check-ins stopped is the only way to learn that. It also covers the edge
  blind spot: the monitor probes `127.0.0.1`, so an nginx/TLS/certificate failure
  takes the public site down while the local probe still reports healthy.
- **`Environment=STATE_DIR=/var/lib/knishio`** on `knishio-health.service`, which is
  what makes `FAIL_THRESHOLD` mean anything in the `--once` mode the timer actually
  uses. Each firing is a fresh process, so the consecutive-failure count has to be
  persisted; without it every single transient blip alerted. Asserted to be created
  before the probe timer starts.
- **`knishio-cargo-prune` unit + weekly timer** (mirroring `knishio-backup-prune`).
  `make deploy-gate` compiles the test targets, and Forge builds each release in a
  fresh path, so the crate's artifacts are re-emitted under a new metadata hash every
  deploy (~1–2 GB) and cargo never collects the old ones. The prune wipes the **dev**
  profile only when free space is genuinely low; the release profile holding the
  installed binary is never touched.

### Internal

- Both the prune-script install and its unit are **guarded** on the file existing:
  tarballs built before this work do not ship `cargo-target-prune.sh`, and an
  unguarded `install` of a missing file would abort the whole bootstrap under
  `set -e`. Same reasoning as the `make -n deploy-gate` guard — the generator and the
  validator revision being installed can legitimately differ in age.
- New assertions cover STATE_DIR, its ordering before the timer, both guards, and
  that the alert/ping `Environment=` lines land inside the health unit *before* its
  `ExecStart`. All three were confirmed to fail when their generated line is removed
  or moved.

## 0.2.5

Single-purpose release: the generated Forge CD script disables incremental
compilation, which on a deploy box is pure write-only waste.

- **`deploy forge` exports `CARGO_INCREMENTAL=0`.** Incremental caches are keyed to
  the source directory, and Forge compiles every deploy in a fresh
  `releases/<id>` path — so each session dir is written once and never read again.
  Measured on testnet: **43 session dirs, 4.6 GB, after only two gated deploys**,
  growing with every push. The gate's speed comes from the dependency artifacts in
  `$CARGO_TARGET_DIR/debug/deps`, which are path-independent and untouched by this,
  so disabling incremental costs nothing here. A new assertion requires the export
  and requires it to appear **before** the build it applies to.

## 0.2.4

Single-purpose release: the generated Forge CD script now gates the deploy on the
validator's own test suite.

- **`deploy forge` runs `make deploy-gate` before the binary swap.** The generated
  build script previously gated only on `cargo build --release --locked`, so a
  commit that compiled but failed the validator's gates (patent traceability,
  no-unwrap, GraphQL SDL / OpenAPI drift, protocol invariants, offline tests) still
  reached production — and with Forge quick-deploy enabled, *every push* takes that
  path automatically. `set -euo pipefail` makes a failing gate abort **before**
  `upgrade.sh`, so there is no pg_dump, no swap and no restart: production keeps
  the running binary. The call is guarded by `make -n deploy-gate`, so validator
  revisions that predate the target skip it with a notice instead of failing every
  deploy. A new assertion checks the gate is emitted **before** `upgrade.sh` — a
  gate placed after the swap would report failures on an already-deployed build,
  which is worse than no gate because it reads as protection. Verified by breaking
  a gate in a scratch release directory and confirming the script exits non-zero
  with the installed binary and service start time untouched.

## 0.2.3

Closes the CLI-5 bug class with two independent nets, and completes `watch`
coverage of the validator's subscriptions.

- **Schema-contract tests (build-time net).** Every subscription query is now
  validated against the validator's GraphQL SDL — recursing into nested
  selections — so a wire-name mismatch fails `cargo test` instead of shipping.
  This is the check that CLI-5 needed: the SDL *is* the wire contract, so
  `#[graphql(name = …)]` renames are handled by construction. The SDL is vendored
  at `tests/validator-schema.graphql` so the test also runs in CI (which checks
  out only this repo), plus a monorepo-only test that fails if the vendored copy
  drifts from the validator's committed baseline. All three were verified to FAIL
  on purpose (reintroduced CLI-5, drifted the SDL, unregistered a subscription).
- **`verify` now opens a real subscription (runtime net).** The `ws-graphql` /
  `ws-alias` checks previously stopped at the `connection_init`→`ack` handshake,
  which reports a green socket even when the server rejects the query document —
  exactly how CLI-5 passed verification while being completely broken. They now
  subscribe: a rejection is a Fail, while silence in the window is a Pass (an
  idle DAG legitimately emits nothing). Confirmed live: with CLI-5 reintroduced,
  `verify` fails with the server's own rejection message.
- **`watch` covers all six validator subscriptions** — added `wallet-status`
  (`--bundle --token`), `active-user` (`--meta-type --meta-id`) and
  `active-wallet` (`--bundle`). Previously only `embeddings`, `dag` and
  `molecules` were watchable, while the docstring wrongly claimed those were "the
  validator's only subscriptions". A new test asserts the registry covers every
  subscription the SDL exposes, so a newly added server subscription surfaces
  instead of going unnoticed.
- **Internal:** subscription queries now live in one `SUBSCRIPTIONS` registry
  (single source of truth for dispatch and the contract tests, so a new
  subscription is covered automatically), and graphql-transport-ws message
  classification is single-sourced in `src/ws.rs` — shared by `watch`'s streaming
  loop and `verify`'s probe rather than written twice.

## 0.2.2

Bug-fix release. Both HIGH items were found by exercising the CLI against a
live deployment (testnet.knish.io) — neither was reachable by the unit/stub
tests, and both shipped broken in 0.2.0/0.2.1.

- **`deploy ship --execute` was broken on its own default `--dest`** (CLI-4).
  The remote SHAKE256 command embedded the path in a *Python string literal*,
  and `open("~/…")` does not expand `~` (tilde expansion is a shell feature) —
  so verification raised `FileNotFoundError` and the CLI reported a bogus
  **"chain-of-custody FAILED"** on an upload that had actually succeeded. The
  remote command now uses `os.path.expanduser`, is generated by a single helper
  shared by the printed (artifact-mode) and executed paths so the two cannot
  drift, and an empty hash now surfaces the remote stderr instead of a
  misleading mismatch. Regression test added.
- **`knishio watch dag` could never emit an event** (CLI-5). The subscription
  selected `bundle` on `DagChange`, but the validator exposes that field as
  `bundleHash` (`#[graphql(name = …)]`), so GraphQL rejected the whole document
  and tore the subscription down at subscribe time. Worse, the client logged the
  rejection as a warning and kept waiting on a dead socket — printing
  "streaming events…" and hanging until an external timeout, which looks like a
  healthy idle stream. Fixed the field name, and a server-reported error or an
  immediate `complete` with **zero** events delivered now fails loudly with a
  non-zero exit instead of blocking. Verified live: `watch dag` now streams real
  `MOLECULE_ACCEPTED` / `BOND_CREATED` events through the nginx edge.
- **`audit list`**: a target type with no target id rendered as a dangling
  `config=`; it now prints `config` (all four empty/non-empty combinations
  handled).

## 0.2.1

Patch release: honest bench banners, portable Linux installs, and a real
libcrux vulnerability fix (via the SDK).

- **CLI-3 fix — honest `bench` target banners.** `bench` printed the HTTP-URL
  banner even for its `--host` psql/ssh cell-admin transport, so
  `bench clean --host <remote>` showed a wrong `TARGET: https://localhost:8080`
  while correctly operating on the remote. Each bench subcommand now prints its
  own precise banner(s): run/execute show the HTTP submit target **and** the
  cell-admin transport; clean shows the psql/ssh transport; generate is silent.
- **Portable Linux installs / green CI — dropped the built-in bench PNG.** The
  latency plot used `plotters`' `ttf` feature → `font-kit` → system
  `fontconfig`, which broke `cargo clippy`/build in CI and **every
  `cargo install knishio-cli` on a Linux box without libfontconfig**. `bench`
  still writes the latency **CSV** + report **JSON** (plot them with the repo's
  Python script); the `plotters` dependency and its font/image subtree are gone.
- **Security — cleared 3 libcrux advisories at the source.** RUSTSEC-2026-0207,
  -0208 (`libcrux-sha3`) and -0212 (`libcrux-secrets`) reached the CLI
  transitively via `knishio-client`. Fixed in the SDK (bumped `libcrux-ml-kem`
  0.0.9→0.0.10, pulling libcrux-sha3 0.0.10 + libcrux-secrets 0.0.6) and
  consumed here by bumping **`knishio-client` 0.9.2 → 0.9.3** — a real fix, not
  an audit-ignore. `cargo audit` is clean (0 vulnerabilities). ML-KEM byte-parity
  with the other SDKs was validated across the bump.

## 0.2.0

Deployment-orchestration release. Turns the CLI into the single tool for
standing up and operating a KnishIO validator, encoding the OPS-010 bare-metal
runbook and the 14 findings from the first live testnet deployment
(`testnet.knish.io`, validator repo `docs/audits/TESTNET-DEPLOY-2026-07-23.md`).

### New

- **`knishio verify`** — deployment acceptance gauntlet against any validator
  URL: liveness/readiness (migrations `applied == expected`, read from the
  endpoint — never hardcoded), GraphQL, WebSocket subscriptions on
  `/graphql/ws` **and** `/ws`, unbuffered SSE, edge hardening (HSTS,
  http→https redirect, `/metrics` + `/config` blocked), rate-limit headers,
  and TLS certificate expiry. `--json` for CI; `--edge auto|edge|direct`;
  `--write-smoke` runs the full crypto write path (U-isotope auth →
  OTS-signed `createMeta` → readback, leaving one `KNISHIO_VERIFY_SMOKE` meta).
- **`knishio deploy`** — generates the validated deployment artifacts (run
  with `--execute` for the ssh steps):
  - `bootstrap` — one idempotent root script (runbook §1–§7 + day-2 timers)
    with every learned hard gate: PGDG PG16 + pgvector (≥0.7 floor),
    `uuid-ossp` **and** `vector` pre-created before first boot, SHAKE256
    chain-of-custody, directive-only docker-unit check, `_FILE` secrets
    generated on-server, mandatory `TRUSTED_PROXY_IPS` behind a proxy,
    scoped-`visudo -cf` sudoers.
  - `env` — the `/etc/knishio/.env` production baseline.
  - `edge` — nginx reverse-proxy vhost, generic or `--flavor forge`
    (preserves FORGE markers, drops the colliding shared `site.conf`).
  - `forge` — the Forge CD pair (minimal ASCII deploy script + server-side
    build script; multi-line deploy scripts break Forge's template expansion).
  - `ship` — scp a release tarball with SHAKE256 verified on both ends.
  - `upgrade` — drive the server's `upgrade.sh` (backup → swap → readiness
    gate → auto-rollback) over ssh, with a `sudo -n -l` preflight.
- **`--profile dev|production`** (+ `[docker] profile`) — makes
  `docker-compose.production.yml` reachable from `start`/`update`/etc.
  **Fixes CLI-1** (no accel profile could select the production stack).
- **`--host user@host` / `--local`** — cell/audit administration can now run
  `psql` on a remote server over ssh, not only the local docker stack.
- `package --arch amd64|arm64|all` — multi-arch Linux tarballs.
- `[deploy]` config section (`host`/`domain`/`arch`/`staging_dir`).

### Changed (behavior)

- **Uniform target model (CLI-2 fix).** Every command prints a `TARGET:`
  banner naming where its effects land — the HTTP URL (with the precedence
  source), the local docker container, or the ssh host — and **never the URL
  for a command that doesn't speak HTTP**. Mutating commands aimed at a
  non-local target now **prompt for confirmation** (`--yes` to bypass;
  non-interactive sessions must pass `--yes` or they fail fast).
- `--url` is honored everywhere with precedence
  `--url` > `KNISHIO_URL` > `knishio.toml` > default; an explicit
  `--url https://localhost:8080` now correctly overrides a config-file URL.
- **`bench --endpoint` is deprecated** — bench now uses the resolved target
  URL like every other command (it silently ignored `--url` before).
- **`cell`/`audit` refuse a bare non-local `--url`** with guidance to pass
  `--host` (remote psql) or `--local` (explicit local) — this is the exact
  footgun that cost hours in the first deployment.
- `update` errors instead of restarting the local stack while health-checking
  a non-local URL.
- `[docker] compose_file` is deprecated (it was never consulted); a
  non-default value warns and points at `profile`. `knishio init` now writes
  `profile = "production"`.

### Internal

- Shared HTTP client (`src/http.rs`) replaces ~11 duplicated `reqwest`
  builders; shared WS handshake (`src/ws.rs`) is reused by `watch` and
  `verify`. Removed `update.rs`'s private `compose()` (it applied
  `.env.production` only when "production" was in the file *name*).
- **`Cargo.lock` is now committed** (binary-crate convention; F-12): the
  test CI job builds `--locked`; the audit job resolves fresh (`cargo update`)
  so advisory coverage still tracks new consumers.
- New dependencies: `x509-parser` (cert expiry), `sha3` + `hex` (ship
  chain-of-custody).

## 0.1.8

Prior release (Docker-stack lifecycle, health, bench, cells, embed, AI
introspection).
