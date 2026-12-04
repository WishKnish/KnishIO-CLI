//! Deploy-artifact generation tests — run in CI (no live stack needed).
//! Drives the built binary (CARGO_BIN_EXE_knishio, same pattern as
//! cell_integration.rs), then asserts the generated artifacts carry the
//! invariants learned from the live testnet deployment.

use std::path::{Path, PathBuf};
use std::process::Command;

fn knishio() -> Command {
    Command::new(env!("CARGO_BIN_EXE_knishio"))
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("knishio-deploy-test-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn bash_n(path: &Path) {
    let out = Command::new("bash").arg("-n").arg(path).output().unwrap();
    assert!(
        out.status.success(),
        "bash -n failed for {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn bootstrap_artifact_invariants() {
    let dir = tmpdir("bootstrap");
    let out = knishio()
        .args([
            "deploy", "bootstrap",
            "--user", "forge",
            "--behind-proxy",
            "--cors-allow-any-origin",
            "--output", dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let script = dir.join("knishio-bootstrap.sh");
    bash_n(&script);
    let s = std::fs::read_to_string(&script).unwrap();

    // F-13: uuid-ossp AND vector created before the service starts.
    let uuid = s.find(r#"CREATE EXTENSION IF NOT EXISTS "uuid-ossp""#).expect("uuid-ossp");
    let vector = s.find("CREATE EXTENSION IF NOT EXISTS vector").expect("vector");
    let enable = s.find("systemctl enable --now knishio-validator").expect("enable");
    assert!(uuid < enable && vector < enable, "extensions must precede first boot");
    // F-1: directive-only docker check.
    assert!(s.contains(r"^(Requires|After)=.*docker\.service"));
    // Forge sudoers lesson: scoped validation only.
    assert!(s.contains("visudo -cf /etc/sudoers.d/knishio-deploy"));
    // hex-only DB password (base64 breaks DSN parsing).
    assert!(s.contains("openssl rand -hex"));
    assert!(!s.contains("rand -base64"));
    // F-5: behind-proxy env carries TRUSTED_PROXY_IPS.
    assert!(s.contains("TRUSTED_PROXY_IPS=127.0.0.1"));
    // F-10: KEM secret file.
    assert!(s.contains("VALIDATOR_KEM_SECRET_FILE=/etc/knishio/kem.secret"));
    // F-11: stray CWD .env check.
    assert!(s.contains("/var/lib/knishio/.env"));
    // F-3: endpoint-driven migration comparison, no hardcoded count.
    assert!(s.contains("m.get('applied') == m.get('expected')"));
    assert!(!s.contains("== 50"), "must not hardcode a migration count");
    // pgvector floor gate.
    assert!(s.contains("0.7.0"));

    // F-19/F-20 day-2 ops. STATE_DIR is what makes FAIL_THRESHOLD mean anything in --once
    // mode: a fresh process per timer firing cannot hold a counter, so without it every
    // single blip alerts. /var/lib/knishio must exist before the timer starts using it.
    assert!(s.contains("Environment=STATE_DIR=/var/lib/knishio"));
    let statedir = s.find("install -d -m 700 -o knishio -g knishio /var/lib/knishio").expect("state dir");
    let health_timer = s.find("knishio-health.timer").expect("health timer");
    assert!(statedir < health_timer, "/var/lib/knishio must be created before the probe timer");

    // The prune script + its unit are guarded: tarballs predating F-20 do not ship the
    // script, and an unguarded `install` of a missing file would abort the whole bootstrap.
    assert!(s.contains("if [ -f cargo-target-prune.sh ]; then"));
    assert!(s.contains("if [ -x /usr/local/bin/cargo-target-prune.sh ]; then"));
    // It must prune the DEV profile only, never the release binary's directory.
    assert!(s.contains("knishio-cargo-prune.timer"));
    assert!(!s.contains("rm -rf /home/forge/.cargo-target/knishio-validator/release"));

    // Alerting is opt-in: with neither flag the unit must not gain either Environment line,
    // so bootstrap stays byte-identical for anyone not configuring a channel.
    assert!(!s.contains("Environment=ALERT_CMD="), "ALERT_CMD must be absent unless requested");
    assert!(!s.contains("Environment=PING_URL="), "PING_URL must be absent unless requested");

    // PROD-009 hardening invariants:
    // - DB passwords never placed on psql argv (uses \getenv + \gexec)
    assert!(s.contains("\\getenv migpass MIGPASS"));
    assert!(s.contains("\\getenv apppass APPPASS"));
    assert!(!s.contains("WITH PASSWORD '${"));
    // - /etc/knishio and secrets are root:knishio 750/640 (validator cannot tamper)
    assert!(s.contains("install -d -m 750 -o root -g knishio /etc/knishio"));
    assert!(s.contains("install -d -m 700 -o root -g root /var/backups/knishio"));
    // ... on a fresh host AND on a re-run over an existing host ("already present" branches).
    assert_eq!(
        s.matches("chown root:knishio /etc/knishio/jwt.secret /etc/knishio/kem.secret").count(),
        2,
        "secrets must be re-owned in both the create and the preserve branch"
    );
    assert_eq!(s.matches("chmod 640 /etc/knishio/jwt.secret /etc/knishio/kem.secret").count(), 2);
    assert_eq!(
        s.matches("chown root:knishio /etc/knishio/.env && chmod 640 /etc/knishio/.env").count(),
        2,
        ".env must be re-owned in both the create and the preserve branch"
    );
    assert!(s.contains("chown root:knishio /etc/knishio && chmod 750 /etc/knishio"));
    // Root must refuse to chown through a link the knishio user planted under /etc/knishio.
    let link_gate = s
        .find("for f in /etc/knishio/jwt.secret /etc/knishio/kem.secret /etc/knishio/.env /etc/knishio/migrator.env; do")
        .expect("symlink gate");
    let preserve = s.find("secrets already present").expect("preserve branch");
    assert!(link_gate < preserve, "symlink gate must run before any chown of the secrets");
    // - knishio-health.service drops root to knishio:knishio; a state file left by the root-run
    //   probe is re-owned (without following links) before the unit is written.
    assert!(s.contains("User=knishio\nGroup=knishio"));
    let state_chown = s
        .find("chown -h knishio:knishio /var/lib/knishio/health-monitor.state")
        .expect("health state chown");
    let health_unit = s.find("cat > /etc/systemd/system/knishio-health.service").expect("health unit");
    assert!(state_chown < health_unit, "state file must be re-owned before the unit runs as knishio");
    // - backups live in the root-only /var/backups/knishio; dumps from the old location move there.
    assert!(s.contains("ExecStart=/usr/bin/find /var/backups/knishio -name 'knishio-*.sql'"));
    assert!(!s.contains("find /var/lib/knishio/backups"), "prune must not target the old dir");
    let backups_dir = s.find("install -d -m 700 -o root -g root /var/backups/knishio").unwrap();
    let migrate = s.find("for f in /var/lib/knishio/backups/knishio-*.sql; do").expect("dump move");
    assert!(backups_dir < migrate, "the root-only dir must exist before old dumps move into it");
    assert!(s.contains("mv -n -- \"$f\" \"$dest\""));
    assert!(s.contains("chown root:root -- \"$dest\""));
    assert!(s.contains("chmod 600 -- \"$dest\""));
    assert!(s.contains("rmdir /var/lib/knishio/backups 2>/dev/null || true"));

    // PG-009 split roles: knishio_migrator owns the schema, knishio_app serves.
    assert!(!s.contains("CREATE USER knishio WITH"), "the single owner+serving role is gone");
    assert!(s.contains("ROLE knishio_migrator LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD %L"));
    assert!(s.contains("ROLE knishio_app LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD %L"));
    assert!(!s.contains("GRANT ALL"), "grants come from the validator's canonical grants file");
    let grants = s
        .find("-d knishio -f - < \"$PKG/postgres-init/20-grants.sql\"")
        .expect("canonical grants file run as postgres");
    let vector_ext = s.find("CREATE EXTENSION IF NOT EXISTS vector").unwrap();
    assert!(vector_ext < grants, "extensions exist before the grants file assigns ownership");
    assert!(s.contains("useradd --system --user-group --no-create-home --shell /usr/sbin/nologin knishio-migrate"));
    // The tarball must carry the split-role files; checked before any change to the host.
    let tar_gate = s
        .find("FATAL: this bootstrap needs a validator tarball that ships knishio-migrate.service and postgres-init/20-grants.sql")
        .expect("tarball content gate");
    let first_apt = s.find("apt-get update").expect("apt");
    assert!(tar_gate < first_apt, "tarball gate must run before anything is installed");
    // SHAKE256 chain of custody is checked before the database is touched.
    let shake = s.find("FATAL: SHAKE256 mismatch").expect("shake gate");
    let create_db = s.find("CREATE DATABASE knishio;").expect("create db");
    assert!(shake < create_db, "tarball hash must be checked before any database change");
    // An existing cluster of another major is kept, never doubled.
    assert!(s.contains("pg_lsclusters -h"));
    assert!(s.contains("NOTE: existing PostgreSQL $OTHER_PG cluster found; not installing 19 (see BARE-METAL-DEPLOYMENT.md §13 to upgrade)"));
    assert!(!s.contains("parity"), "the banner must not claim parity with the compose pins");
    // Existing single-role database: create nothing, point at the cutover.
    assert!(s.contains("NOTE: existing single-role database: follow BARE-METAL-DEPLOYMENT.md §2.1 (role cutover) or set DATABASE_ALLOW_SUPERUSER=true in /etc/knishio/.env"));
    // The migrator DSN lives only in the root-only migrator.env, never in the server's .env.
    assert!(s.contains("install -m 600 -o root -g root /dev/null /etc/knishio/migrator.env"));
    assert!(s.contains("chown root:root /etc/knishio/migrator.env && chmod 600 /etc/knishio/migrator.env"));
    assert_eq!(s.matches("DATABASE_MIGRATION_URL").count(), 1, "one migrator DSN line only");
    let dsn_line = s.lines().find(|l| l.contains("DATABASE_MIGRATION_URL")).unwrap();
    assert!(dsn_line.starts_with("  printf 'KNISHIO_ENV=production\\nDATABASE_MIGRATION_URL=postgres://knishio_migrator:%s@127.0.0.1:5432/knishio"));
    // The server's .env is written verbatim (quoted heredoc) and serves as knishio_app.
    assert!(s.contains("cat > /etc/knishio/.env <<'ENVEOF'"));
    assert!(s.contains("DATABASE_URL=postgres://knishio_app:__KNISHIO_DB_PASS__@127.0.0.1:5432/knishio"));
    assert!(s.contains("DATABASE_SKIP_MIGRATIONS=true"));
    assert!(s.contains("sed -i \"s|__KNISHIO_DB_PASS__|${APPPASS}|\" /etc/knishio/.env"));
    // Migrations run as knishio_migrator before the validator first starts.
    assert!(s.contains("install -m 644 -o root -g root knishio-migrate.service   /etc/systemd/system/"));
    let migrate = s
        .find("systemctl start knishio-migrate.service || { journalctl -u knishio-migrate -n 80 --no-pager; exit 1; }")
        .expect("migrate unit start");
    let reload = s.find("systemctl daemon-reload").expect("daemon-reload");
    assert!(reload < migrate && migrate < enable, "migrate after daemon-reload, before the validator starts");
}

/// `--pg-major` reaches the package names and the existing-cluster check; anything outside
/// 16/18/19 is refused before an artifact is written.
#[test]
fn bootstrap_pg_major_selects_the_packages() {
    for major in ["16", "18", "19"] {
        let dir = tmpdir(&format!("bootstrap-pg{major}"));
        let out = knishio()
            .args([
                "deploy", "bootstrap",
                "--user", "forge",
                "--cors", "https://app.example.com",
                "--pg-major", major,
                "--output", dir.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let script = dir.join("knishio-bootstrap.sh");
        bash_n(&script);
        let s = std::fs::read_to_string(&script).unwrap();
        assert!(s.contains(&format!("apt-get install -y postgresql-{major} postgresql-{major}-pgvector")));
        assert!(s.contains(&format!("awk '$1 != \"{major}\" {{ print $1; exit }}'")));
        for other in ["16", "18", "19"].iter().filter(|o| **o != major) {
            assert!(!s.contains(&format!("postgresql-{other}")), "pg {major} script names postgresql-{other}");
        }
    }

    let dir = tmpdir("bootstrap-pg17");
    let out = knishio()
        .args([
            "deploy", "bootstrap",
            "--user", "forge",
            "--cors", "https://app.example.com",
            "--pg-major", "17",
            "--output", dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "--pg-major 17 must be refused");
    assert!(String::from_utf8_lossy(&out.stderr).contains("--pg-major"));
    assert!(!dir.join("knishio-bootstrap.sh").exists());
}

/// The alerting channel is opt-in, so the flags must actually reach the generated unit —
/// and the dead-man's-switch must land on the health service (the only unit that knows
/// whether a probe SUCCEEDED, which is what makes missing check-ins meaningful).
#[test]
fn bootstrap_alerting_flags_reach_the_unit() {
    let dir = tmpdir("bootstrap-alert");
    let out = knishio()
        .args([
            "deploy", "bootstrap",
            "--user", "forge",
            "--cors-allow-any-origin",
            "--alert-cmd", "/usr/local/bin/pager.sh",
            "--ping-url", "https://example.invalid/ping/abc",
            "--output", dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let s = std::fs::read_to_string(dir.join("knishio-bootstrap.sh")).unwrap();
    bash_n(&dir.join("knishio-bootstrap.sh"));

    assert!(s.contains("Environment=ALERT_CMD=/usr/local/bin/pager.sh"));
    assert!(s.contains("Environment=PING_URL=https://example.invalid/ping/abc"));
    // Both must sit inside the health unit, before its ExecStart — systemd ignores
    // Environment= lines that land after the ExecStart of a different unit.
    let health = s.find("knishio-health.service").expect("health unit");
    let ping = s.find("Environment=PING_URL=").expect("ping env");
    let exec = s.find("ExecStart=/usr/local/bin/health-monitor.sh").expect("exec");
    assert!(health < ping && ping < exec, "PING_URL must be inside the health unit");
}

#[test]
fn env_artifact_variants() {
    let dir = tmpdir("env");
    // Behind proxy.
    assert!(knishio()
        .args(["deploy", "env", "--behind-proxy", "--cors-allow-any-origin", "--output", dir.to_str().unwrap()])
        .output()
        .unwrap()
        .status
        .success());
    let e = std::fs::read_to_string(dir.join("knishio.env")).unwrap();
    assert!(e.contains("SERVER_HOST=127.0.0.1"));
    assert!(e.contains("OPS_BIND_ADDR=127.0.0.1:9090"));
    assert!(e.contains("CORS_ALLOW_ANY_ORIGIN=true"));
    assert!(e.contains("TRUSTED_PROXY_IPS=127.0.0.1"));
    assert!(e.contains("KNISHIO_ENV=production"));
    assert!(e.contains("JWT_SECRET_FILE="));
    assert!(e.contains("VALIDATOR_KEM_SECRET_FILE="));
    // PG-009: the server connects as the non-owner app role and never migrates; the
    // migrator DSN is not part of this file.
    assert!(e.contains("DATABASE_URL=postgres://knishio_app:__KNISHIO_DB_PASS__@127.0.0.1:5432/knishio"));
    assert!(e.contains("DATABASE_SKIP_MIGRATIONS=true"));
    assert!(!e.contains("DATABASE_MIGRATION_URL"));
    assert!(!e.contains("postgres://knishio:"));

    // Explicit origin without wildcard keeps CORS_ALLOW_ANY_ORIGIN commented out.
    let dir2 = tmpdir("env-explicit-cors");
    assert!(knishio()
        .args([
            "deploy", "env",
            "--cors", "https://app.example.com",
            "--ops-bind", "0.0.0.0:9090",
            "--output", dir2.to_str().unwrap(),
        ])
        .output()
        .unwrap()
        .status
        .success());
    let e2 = std::fs::read_to_string(dir2.join("knishio.env")).unwrap();
    assert!(e2.contains("OPS_BIND_ADDR=0.0.0.0:9090"));
    assert!(e2.contains("CORS_ORIGINS=https://app.example.com"));
    assert!(e2.contains("# CORS_ALLOW_ANY_ORIGIN=false"));
}

#[test]
fn edge_artifacts_generic_and_forge() {
    let dir = tmpdir("edge");
    for flavor in ["generic", "forge"] {
        assert!(knishio()
            .args([
                "deploy", "edge",
                "--domain", "testnet.example.com",
                "--flavor", flavor,
                "--forge-server-id", "12345",
                "--output", dir.to_str().unwrap(),
            ])
            .output()
            .unwrap()
            .status
            .success());
    }
    let generic = std::fs::read_to_string(dir.join("nginx-testnet.example.com.conf")).unwrap();
    let forge = std::fs::read_to_string(dir.join("nginx-testnet.example.com.forge.conf")).unwrap();
    for conf in [&generic, &forge] {
        // WS on BOTH routes; SSE unbuffered; body limit; HSTS at edge;
        // internals blocked; X-Forwarded on every location.
        assert!(conf.contains("location ~ ^/(graphql/ws|ws)$"));
        assert!(conf.contains("proxy_buffering off"));
        assert!(conf.contains("client_max_body_size 10m"));
        assert!(conf.contains("Strict-Transport-Security"));
        assert!(conf.contains("location = /metrics { return 404; }"));
        assert!(conf.contains("location = /config  { return 404; }"));
        assert!(conf.contains("location = /db-check       { return 404; }"));
        assert!(conf.contains("location = /p2p/status     { return 404; }"));
        assert!(conf.contains("location = /osmosis/status { return 404; }"));
        assert!(conf.contains("location = /ai/status      { return 404; }"));
        assert!(conf.contains("location = /schema         { return 404; }"));
        assert!(conf.contains("location = /health         { return 404; }"));
        assert!(conf.contains("proxy_set_header X-Forwarded-For"));
        assert!(conf.contains("map $http_upgrade $connection_upgrade"));
    }
    // Forge flavor: markers preserved, shared site.conf NOT included.
    assert!(forge.contains("# FORGE CONFIG (DO NOT REMOVE!)"));
    assert!(forge.contains("# FORGE SSL (DO NOT REMOVE!)"));
    assert!(forge.contains("forge-conf/12345/before/*"));
    // The shared site.conf must not be *included* (its location / collides);
    // it may be mentioned in an explanatory comment.
    assert!(!forge
        .lines()
        .any(|l| l.trim_start().starts_with("include") && l.contains("site.conf")));
}

#[test]
fn forge_pair_invariants() {
    let dir = tmpdir("forge");
    assert!(knishio()
        .args(["deploy", "forge", "--user", "forge", "--output", dir.to_str().unwrap()])
        .output()
        .unwrap()
        .status
        .success());
    let deploy_script = std::fs::read_to_string(dir.join("forge-deploy-script.txt")).unwrap();
    // Forge template expansion breaks on non-ASCII / comments / long scripts —
    // validated live (a working upgrade was marked FAILED by a parse error).
    assert!(deploy_script.is_ascii());
    assert!(!deploy_script.contains('#'));
    assert!(deploy_script.lines().filter(|l| !l.trim().is_empty()).count() <= 6);
    assert!(deploy_script.contains("|| exit 1"));
    assert!(deploy_script.contains("$CREATE_RELEASE()"));
    assert!(deploy_script.contains("$ACTIVATE_RELEASE()"));

    let build = dir.join("knishio-deploy-build.sh");
    bash_n(&build);
    let b = std::fs::read_to_string(&build).unwrap();
    assert!(b.contains("cargo build --release --locked"));
    assert!(b.contains("CARGO_TARGET_DIR"));
    // Incremental caches are keyed to the source dir, and every Forge deploy compiles a
    // fresh releases/<id> path — so they are written once, never read, and grew to 4.6 GB
    // in two deploys. Must be off, and must be exported BEFORE the build that would
    // otherwise write them.
    let incr = b
        .find("CARGO_INCREMENTAL=0")
        .expect("build script must disable incremental compilation (write-only on a CD box)");
    assert!(
        incr < b.find("cargo build --release").unwrap(),
        "CARGO_INCREMENTAL=0 must be exported before the build it applies to"
    );
    // Each gated deploy adds ~12 GB of dev-profile artifacts. The cache is bounded AFTER the
    // binary swap: a prune before the build makes that deploy's gate build cold, which can
    // exceed Forge's ~10-minute limit and leave the old binary running.
    let prune = b
        .find("/usr/local/bin/cargo-target-prune.sh")
        .expect("build script must bound the dev-profile cache");
    assert!(
        prune > b.find("/usr/local/bin/upgrade.sh").unwrap(),
        "the prune must run after the swap, off the deploy path"
    );
    assert!(b.contains("MIN_FREE_GB=40"));
    assert!(b.contains("setsid nohup make deploy-gate"), "a wiped cache is rebuilt in the background");
    assert!(b.contains("/usr/local/bin/upgrade.sh"));
    assert!(b.contains("knishio-Cargo.lock.pinned"), "F-12 interim line expected without --lock-committed");

    // The pre-deploy gate must run BEFORE the binary swap. That ordering IS the
    // safety property: with `set -e`, a failed gate aborts before pg_dump, before
    // the swap and before the restart, so production keeps the running binary.
    // A gate placed after upgrade.sh would report failures on an already-deployed
    // build — worse than no gate, because it reads as protection.
    let gate = b
        .find("make deploy-gate")
        .expect("build script must invoke the validator's pre-deploy gate");
    let swap = b.find("/usr/local/bin/upgrade.sh").unwrap();
    assert!(gate < swap, "deploy-gate must precede upgrade.sh, not follow it");
    // Guarded with `make -n` so validator revisions predating the target skip the
    // gate with a notice instead of failing every deploy.
    assert!(
        b.contains("make -n deploy-gate"),
        "gate call must be guarded for older validator revisions"
    );
    assert!(
        b.contains("trap 'on_deploy_err $LINENO' ERR"),
        "PROD-009 D-4: deploy build script must trap failures with diagnostic output"
    );
}

/// Remote targets must never infer accel from local hardware: the deploy /
/// verify / psql-ssh modules must not import the detection machinery.
#[test]
fn no_accel_detection_in_remote_modules() {
    let src_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for f in ["deploy/mod.rs", "deploy/ship.rs", "deploy/upgrade.rs", "deploy/ssh.rs", "verify.rs"] {
        let content = std::fs::read_to_string(src_root.join(f)).unwrap();
        assert!(
            !content.contains("detect::") && !content.contains("resolve_accel_and_files"),
            "{} must not use local hardware detection",
            f
        );
    }
}
