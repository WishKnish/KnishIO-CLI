//! `knishio bundle init`: lay out a mode's files, provision (or check) the
//! database, run the migrations as the schema owner, start the validator.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::layout::{Layout, Mode};
use super::pg::{self, Pg};
use super::proc::{self, RunAs};
use super::run;
use super::state::{BundleState, DbKind, STATE_FORMAT};

/// Keys only `knishio bundle` writes; `--set`, `--import-env` and the
/// `start --env-file` layer may never set them.
pub const MANAGED_KEYS: &[&str] = &[
    "KNISHIO_ENV",
    "DATABASE_URL",
    "DATABASE_URL_FILE",
    "DATABASE_MIGRATION_URL",
    "DATABASE_MIGRATION_URL_FILE",
    "DATABASE_SKIP_MIGRATIONS",
    "DATABASE_ALLOW_SUPERUSER",
    "JWT_SECRET",
    "JWT_SECRET_FILE",
    "VALIDATOR_KEM_SECRET",
    "VALIDATOR_KEM_SECRET_FILE",
];

/// Keys set through `init` flags; `--set` and `--import-env` may not set them,
/// the `start --env-file` layer may.
pub const FLAG_KEYS: &[&str] = &[
    "SERVER_HOST",
    "SERVER_PORT",
    "OPS_BIND_ADDR",
    "CORS_ORIGINS",
    "CORS_ALLOW_ANY_ORIGIN",
    "TRUSTED_PROXY_IPS",
];

/// Default validator binary inside `<release>/bin/`.
pub const DEFAULT_VALIDATOR_BIN: &str = "knishio-validator";

/// Flags of `knishio bundle init`.
#[derive(clap::Args, Debug, Clone)]
pub struct InitOpts {
    /// System mode (root, systemd, upgrades). Needs --from and --cors.
    #[arg(long)]
    pub system: bool,

    /// Bundle tarball to install (system mode).
    #[arg(long, value_name = "TARBALL")]
    pub from: Option<PathBuf>,

    /// User-mode state directory (default $KNISHIO_BUNDLE_STATE, else <bundle>/var).
    #[arg(long, value_name = "DIR")]
    pub state_dir: Option<PathBuf>,

    /// Validator HTTP port.
    #[arg(long, default_value_t = 8080)]
    pub port: u16,

    /// Validator listen address (SERVER_HOST).
    #[arg(long, default_value = "127.0.0.1")]
    pub listen: String,

    /// Port of the bundled PostgreSQL (loopback only).
    #[arg(long, default_value_t = pg::DEFAULT_PG_PORT)]
    pub pg_port: u16,

    /// Dedicated ops listener (OPS_BIND_ADDR). Default: 127.0.0.1:9090 (system),
    /// 127.0.0.1:<port+1> (user).
    #[arg(long, value_name = "ADDR")]
    pub ops_bind: Option<String>,

    /// CORS_ORIGINS (required with --system; user default http://127.0.0.1:<port>).
    #[arg(long, value_name = "ORIGINS")]
    pub cors: Option<String>,

    /// Allow `--cors '*'` (CORS_ALLOW_ANY_ORIGIN=true).
    #[arg(long)]
    pub cors_allow_any_origin: bool,

    /// The validator sits behind a reverse proxy on this host (TRUSTED_PROXY_IPS=127.0.0.1).
    #[arg(long)]
    pub behind_proxy: bool,

    /// External database: file holding the serving DSN (knishio_app). Needs --migration-url-file.
    #[arg(long, value_name = "FILE", requires = "migration_url_file")]
    pub db_url_file: Option<PathBuf>,

    /// External database: file holding the migration DSN (schema owner). Needs --db-url-file.
    #[arg(long, value_name = "FILE", requires = "db_url_file")]
    pub migration_url_file: Option<PathBuf>,

    /// Extra validator environment line (repeatable). Managed and flag keys are refused.
    #[arg(long = "set", value_name = "KEY=VALUE")]
    pub set: Vec<String>,

    /// Import KEY=VALUE lines from an existing env file (managed and flag keys are dropped).
    #[arg(long, value_name = "FILE")]
    pub import_env: Option<PathBuf>,

    /// Extra postgresql.conf setting (repeatable), appended after the bundle defaults.
    #[arg(long = "pg-set", value_name = "NAME=VALUE")]
    pub pg_set: Vec<String>,

    /// Validator binary inside <release>/bin/ (a bare file name).
    #[arg(long, default_value = DEFAULT_VALIDATOR_BIN, value_name = "NAME")]
    pub validator_bin: String,

    /// User mode: stop after the migrations (PostgreSQL left running, validator not started).
    #[arg(long)]
    pub no_start: bool,

    /// System mode: account allowed to run the bundle's psql and pg_dump as the cluster user.
    #[arg(long, value_name = "USER")]
    pub operator_user: Option<String>,

    /// System mode: public key allowed to push bundles (`knishio bundle receive`).
    #[arg(long, value_name = "PUBKEY_FILE")]
    pub deploy_key_file: Option<PathBuf>,

    /// System mode: health-monitor alert command (ALERT_CMD).
    #[arg(long, value_name = "CMD")]
    pub alert_cmd: Option<String>,

    /// System mode: health-monitor dead-man ping URL (PING_URL).
    #[arg(long, value_name = "URL")]
    pub ping_url: Option<String>,
}

impl InitOpts {
    pub fn db_kind(&self) -> DbKind {
        if self.db_url_file.is_some() {
            DbKind::External
        } else {
            DbKind::Bundled
        }
    }

    /// The effective ops listener for `mode`.
    pub fn ops_bind_for(&self, mode: Mode) -> Result<String> {
        if let Some(addr) = &self.ops_bind {
            return Ok(addr.trim().to_string());
        }
        Ok(match mode {
            Mode::System => "127.0.0.1:9090".to_string(),
            Mode::User => {
                let port = self
                    .port
                    .checked_add(1)
                    .context("--port 65535 leaves no default ops port; pass --ops-bind")?;
                format!("127.0.0.1:{port}")
            }
        })
    }

    /// The effective CORS origins for `mode`.
    pub fn cors_for(&self, mode: Mode) -> Result<String> {
        match (&self.cors, mode) {
            (Some(c), _) => Ok(c.trim().to_string()),
            (None, Mode::User) => Ok(format!("http://127.0.0.1:{}", self.port)),
            (None, Mode::System) => anyhow::bail!("--system needs --cors <origins>"),
        }
    }
}

/// Refuse a `--validator-bin` that is not a bare file name.
pub fn check_validator_bin(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !ok {
        anyhow::bail!("--validator-bin {name:?} must be a bare file name inside <release>/bin/ (no '/')");
    }
    Ok(())
}

fn one_line(what: &str, v: &str) -> Result<()> {
    if v.chars().any(char::is_control) {
        anyhow::bail!("{what} must be a single line");
    }
    Ok(())
}

/// Check the flags that feed the env file.
pub(crate) fn validate_flags(opts: &InitOpts, mode: Mode) -> Result<()> {
    let listen: std::net::IpAddr = opts
        .listen
        .trim()
        .parse()
        .with_context(|| format!("--listen {:?} must be an IP address", opts.listen))?;
    if opts.port == 0 || opts.pg_port == 0 {
        anyhow::bail!("--port and --pg-port must be non-zero");
    }
    let cors = opts.cors_for(mode)?;
    one_line("--cors", &cors)?;
    crate::deploy::validate_cors(&cors, opts.cors_allow_any_origin)?;
    let ops = opts.ops_bind_for(mode)?;
    let ops_addr: std::net::SocketAddr = ops.parse().with_context(|| {
        format!("--ops-bind {ops:?} must be a host:port socket address (e.g. 127.0.0.1:9090)")
    })?;
    let ops_ip = ops_addr.ip();
    if ops_addr.port() == opts.port && (ops_ip.is_unspecified() || listen.is_unspecified() || ops_ip == listen) {
        anyhow::bail!("--ops-bind {ops} collides with --port {} on the same address", opts.port);
    }
    check_validator_bin(&opts.validator_bin)?;
    for item in &opts.pg_set {
        pg::parse_pg_set(item)?;
    }
    Ok(())
}

/// Lines to add to (or replace in) the env file from `--set` and `--import-env`
/// content, plus the names of imported keys that were dropped.
pub fn merge_extra_lines(set: &[String], import: Option<&str>) -> Result<(Vec<String>, Vec<String>)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    let put = |pairs: &mut Vec<(String, String)>, k: String, v: String| {
        match pairs.iter_mut().find(|(key, _)| *key == k) {
            Some(slot) => slot.1 = v,
            None => pairs.push((k, v)),
        }
    };
    if let Some(text) = import {
        for (k, v) in pg::parse_env_lines(text).context("--import-env")? {
            if MANAGED_KEYS.contains(&k.as_str()) || FLAG_KEYS.contains(&k.as_str()) {
                if !dropped.contains(&k) {
                    dropped.push(k);
                }
                continue;
            }
            one_line(&format!("--import-env {k}"), &v)?;
            put(&mut pairs, k, v);
        }
    }
    for item in set {
        let (k, v) = item
            .split_once('=')
            .with_context(|| format!("--set {item:?}: expected KEY=VALUE"))?;
        if !pg::valid_env_key(k) {
            anyhow::bail!("--set: {k:?} is not a valid variable name (^[A-Z][A-Z0-9_]*$)");
        }
        if MANAGED_KEYS.contains(&k) {
            anyhow::bail!("--set cannot change {k}: knishio bundle manages it");
        }
        if FLAG_KEYS.contains(&k) {
            anyhow::bail!("--set cannot change {k}: use the matching `knishio bundle init` flag");
        }
        one_line(&format!("--set {k}"), v)?;
        put(&mut pairs, k.to_string(), v.to_string());
    }
    Ok((pairs.into_iter().map(|(k, v)| format!("{k}={v}")).collect(), dropped))
}

/// [`merge_extra_lines`] reading the `--import-env` file.
pub fn merge_extra(set: &[String], import_file: Option<&Path>) -> Result<(Vec<String>, Vec<String>)> {
    let text = match import_file {
        Some(p) => Some(std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))?),
        None => None,
    };
    merge_extra_lines(set, text.as_deref())
}

/// The validator env file (`knishio.env`): fixed keys in contract order, then
/// `extra` (a line whose key is already present replaces that line).
pub fn render_env(opts: &InitOpts, layout: &Layout, extra: &[String]) -> Result<String> {
    let cors = opts.cors_for(layout.mode)?;
    let path = |p: PathBuf| p.to_string_lossy().into_owned();
    let mut lines: Vec<(String, String)> = vec![
        ("KNISHIO_ENV".into(), "production".into()),
        ("SERVER_HOST".into(), opts.listen.trim().to_string()),
        ("SERVER_PORT".into(), opts.port.to_string()),
        ("DATABASE_URL_FILE".into(), path(layout.db_url_file())),
        ("DATABASE_SKIP_MIGRATIONS".into(), "true".into()),
        ("JWT_SECRET_FILE".into(), path(layout.jwt_secret_file())),
        ("VALIDATOR_KEM_SECRET_FILE".into(), path(layout.kem_secret_file())),
        ("DATABASE_MIN_CONNECTIONS".into(), "2".into()),
        ("DATABASE_MAX_CONNECTIONS".into(), "10".into()),
        ("CORS_ORIGINS".into(), cors),
    ];
    if opts.cors_allow_any_origin {
        lines.push(("CORS_ALLOW_ANY_ORIGIN".into(), "true".into()));
    }
    lines.push(("OPS_BIND_ADDR".into(), opts.ops_bind_for(layout.mode)?));
    if opts.behind_proxy {
        lines.push(("TRUSTED_PROXY_IPS".into(), "127.0.0.1".into()));
    }
    lines.push(("RUST_LOG".into(), "info".into()));
    lines.push(("JSON_LOGGING".into(), "true".into()));
    for line in extra {
        let (k, v) = line.split_once('=').context("extra env line without '='")?;
        if MANAGED_KEYS.contains(&k) {
            anyhow::bail!("{k} is managed by knishio bundle");
        }
        match lines.iter_mut().find(|(key, _)| key == k) {
            Some(slot) => slot.1 = v.to_string(),
            None => lines.push((k.to_string(), v.to_string())),
        }
    }
    Ok(lines.iter().map(|(k, v)| format!("{k}={v}\n")).collect())
}

/// `migrator.env`: the environment of `knishio-validator --migrate-only`.
pub fn migrator_env_content(migration_dsn: &str) -> String {
    format!("KNISHIO_ENV=production\nDATABASE_MIGRATION_URL={migration_dsn}\n")
}

fn secret_hex() -> String {
    proc::random_hex(48)
}

fn read_dsn_file(path: &Path, flag: &str) -> Result<String> {
    let dsn = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read {flag} {}", path.display()))?
        .trim()
        .to_string();
    if !(dsn.starts_with("postgres://") || dsn.starts_with("postgresql://")) || dsn.contains('\n') {
        anyhow::bail!("{flag} {} must hold one postgres:// URL", path.display());
    }
    Ok(dsn)
}

/// Run `pgsql/bin/postgres --version` and `psql --version` from the release.
pub async fn check_host_libraries(release_root: &Path) -> Result<()> {
    for tool in ["postgres", "psql"] {
        let ok = proc::command(&RunAs::Current, release_root.join("pgsql").join("bin").join(tool), ["--version"])
            .map(|mut c| {
                c.env("LD_LIBRARY_PATH", release_root.join("pgsql").join("lib"));
                c
            })?
            .output()
            .await
            .is_ok_and(|o| o.status.success());
        if !ok {
            anyhow::bail!(
                "this host is missing a library the bundle needs (packages: libssl3 zlib1g liblz4-1 libuuid1)"
            );
        }
    }
    Ok(())
}

/// Provision the bundled database (or check the external one), write the secrets,
/// `knishio.env` and `migrator.env` of the layout, and run
/// `<release>/bin/<validator_bin> --migrate-only` as the schema owner's OS account
/// (`knishio-migrate` in system mode). Returns the applied migration count.
///
/// System mode: the caller runs as root and has created the OS users and
/// directories, and `layout.release_root` points at the release to use. A bundled
/// cluster is left running.
pub async fn provision_and_migrate(layout: &Layout, state: &BundleState, opts: &InitOpts) -> Result<u64> {
    let system = layout.mode == Mode::System;
    validate_flags(opts, layout.mode)?;
    let (extra, dropped) = merge_extra(&opts.set, opts.import_env.as_deref())?;
    if !dropped.is_empty() {
        println!("NOTE: not imported: {}", dropped.join(" "));
    }
    let env_text = render_env(opts, layout, &extra)?;

    // Secret files: root:knishio 0640 (system), 0600 (user).
    let (secret_mode, secret_owner) = if system {
        (0o640, Some((0, proc::lookup_group("knishio")?)))
    } else {
        (0o600, None)
    };

    let mut pg = Pg::new(layout, state, &layout.release_root)?;
    let (app_dsn, migration_dsn) = match state.db {
        DbKind::Bundled => {
            let app_pw = secret_hex();
            let mig_pw = secret_hex();
            pg.initdb().await?;
            pg.write_auth_and_conf(&opts.pg_set)?;
            pg.start().await?;
            pg.provision(&app_pw, &mig_pw).await?;
            (
                format!("postgres://knishio_app:{app_pw}@127.0.0.1:{}/{}", state.pg_port, pg::DB_NAME),
                format!("postgres://knishio_migrator:{mig_pw}@127.0.0.1:{}/{}", state.pg_port, pg::DB_NAME),
            )
        }
        DbKind::External => {
            let app = read_dsn_file(opts.db_url_file.as_deref().context("--db-url-file")?, "--db-url-file")?;
            let mig = read_dsn_file(
                opts.migration_url_file.as_deref().context("--migration-url-file")?,
                "--migration-url-file",
            )?;
            pg.set_migration_dsn(mig.clone());
            pg.check_extensions()
                .await
                .context("the external database is not ready for the validator")?;
            (app, mig)
        }
    };

    proc::write_private_owned(&layout.jwt_secret_file(), secret_hex().as_bytes(), secret_mode, secret_owner)?;
    proc::write_private_owned(&layout.kem_secret_file(), secret_hex().as_bytes(), secret_mode, secret_owner)?;
    proc::write_private_owned(&layout.db_url_file(), app_dsn.as_bytes(), secret_mode, secret_owner)?;
    proc::write_private_owned(&layout.env_file, env_text.as_bytes(), secret_mode, secret_owner)?;
    proc::write_private_owned(
        &layout.migrator_env,
        migrator_env_content(&migration_dsn).as_bytes(),
        0o600,
        if system { Some((0, 0)) } else { None },
    )?;

    run_migrate(layout, state, &migration_dsn).await?;
    pg.applied_migrations().await
}

/// `<validator> --migrate-only` with a cleared environment plus the migrator env.
pub async fn run_migrate(layout: &Layout, state: &BundleState, migration_dsn: &str) -> Result<()> {
    let run_as = match layout.mode {
        Mode::System => RunAs::User(pg::MIGRATE_OS_USER.to_string()),
        Mode::User => RunAs::Current,
    };
    let validator = layout.validator_path(&state.validator_bin);
    let cwd = match layout.mode {
        Mode::System => PathBuf::from("/"),
        Mode::User => layout.run_dir.clone(),
    };
    let status = proc::command(&run_as, &validator, ["--migrate-only"])?
        .env("KNISHIO_ENV", "production")
        .env("DATABASE_MIGRATION_URL", migration_dsn)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .with_context(|| format!("cannot run {} --migrate-only", validator.display()))?;
    if !status.success() {
        anyhow::bail!("{} --migrate-only failed ({status})", validator.display());
    }
    Ok(())
}

/// User-mode `init`.
pub async fn init_user(opts: &InitOpts) -> Result<()> {
    for (set, flag) in [
        (opts.from.is_some(), "--from"),
        (opts.operator_user.is_some(), "--operator-user"),
        (opts.deploy_key_file.is_some(), "--deploy-key-file"),
        (opts.alert_cmd.is_some(), "--alert-cmd"),
        (opts.ping_url.is_some(), "--ping-url"),
    ] {
        if set {
            anyhow::bail!("{flag} is only valid with --system");
        }
    }
    if proc::is_root() {
        anyhow::bail!("user mode runs as an unprivileged account; as root use `knishio bundle init --system`");
    }
    let layout = Layout::user_from_exe(opts.state_dir.as_deref())?;
    validate_flags(opts, Mode::User)?;
    let db = opts.db_kind();
    match db {
        DbKind::Bundled if layout.pgdata.exists() => anyhow::bail!(
            "refusing: {} already exists; this bundle is already initialized",
            layout.pgdata.display()
        ),
        DbKind::External if layout.state_file.exists() => anyhow::bail!(
            "refusing: {} already exists; this bundle is already initialized",
            layout.state_file.display()
        ),
        _ => {}
    }
    if !layout.validator_path(&opts.validator_bin).is_file() {
        anyhow::bail!("{} does not exist", layout.validator_path(&opts.validator_bin).display());
    }
    check_host_libraries(&layout.release_root).await?;

    for dir in [&layout.state_dir, &layout.secrets_dir, &layout.run_dir, &layout.pg_log_dir, &layout.backups_dir] {
        proc::ensure_dir(dir, 0o700, None)?;
    }
    let state = BundleState {
        format: STATE_FORMAT,
        mode: Mode::User,
        db,
        http_host: opts.listen.trim().to_string(),
        http_port: opts.port,
        pg_port: opts.pg_port,
        validator_bin: opts.validator_bin.clone(),
        pg_os_user: proc::current_user_name()?,
    };
    let applied = provision_and_migrate(&layout, &state, opts).await?;
    state.save(&layout.state_file)?;
    if opts.state_dir.is_some() {
        println!(
            "NOTE: later commands find this install with KNISHIO_BUNDLE_STATE={}",
            layout.state_dir.display()
        );
    }
    if opts.no_start {
        println!("INITIALIZED migrations {applied}");
        return Ok(());
    }
    run::start_user(&layout, state, None, None, Duration::from_secs(180)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::pg::shared_buffers_mb;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrap {
        #[command(flatten)]
        opts: InitOpts,
    }

    fn opts(args: &[&str]) -> InitOpts {
        let mut argv = vec!["init"];
        argv.extend_from_slice(args);
        Wrap::parse_from(argv).opts
    }

    #[test]
    fn render_env_has_skip_migrations_and_no_bypass() {
        let layout = Layout::user(Path::new("/b"), Path::new("/s"));
        let env = render_env(&opts(&[]), &layout, &["RUST_LOG=warn".into(), "P2P_ENABLED=false".into()]).unwrap();
        let keys: Vec<&str> = env.lines().map(|l| l.split('=').next().unwrap()).collect();
        assert_eq!(
            keys,
            vec![
                "KNISHIO_ENV",
                "SERVER_HOST",
                "SERVER_PORT",
                "DATABASE_URL_FILE",
                "DATABASE_SKIP_MIGRATIONS",
                "JWT_SECRET_FILE",
                "VALIDATOR_KEM_SECRET_FILE",
                "DATABASE_MIN_CONNECTIONS",
                "DATABASE_MAX_CONNECTIONS",
                "CORS_ORIGINS",
                "OPS_BIND_ADDR",
                "RUST_LOG",
                "JSON_LOGGING",
                "P2P_ENABLED",
            ]
        );
        assert!(env.contains("KNISHIO_ENV=production\n"));
        assert!(env.contains("DATABASE_SKIP_MIGRATIONS=true\n"));
        assert!(env.contains("DATABASE_URL_FILE=/s/secrets/db_url\n"));
        assert!(env.contains("CORS_ORIGINS=http://127.0.0.1:8080\n"));
        assert!(env.contains("OPS_BIND_ADDR=127.0.0.1:8081\n"));
        // An extra line replaces the default in place.
        assert!(env.contains("RUST_LOG=warn\n") && !env.contains("RUST_LOG=info"));
        assert!(!env.contains("DATABASE_ALLOW_SUPERUSER"), "{env}");
        assert!(!env.contains("DATABASE_MIGRATION_URL"), "{env}");
        assert!(render_env(&opts(&[]), &layout, &["DATABASE_ALLOW_SUPERUSER=true".into()]).is_err());

        // System mode: --cors required, ops default 9090, proxy line present.
        let sys = Layout::system();
        assert!(render_env(&opts(&[]), &sys, &[]).is_err());
        let env = render_env(
            &opts(&["--cors", "https://a.example", "--behind-proxy", "--cors-allow-any-origin"]),
            &sys,
            &[],
        )
        .unwrap();
        assert!(env.contains("JWT_SECRET_FILE=/etc/knishio/jwt_secret\n"));
        assert!(env.contains("OPS_BIND_ADDR=127.0.0.1:9090\nTRUSTED_PROXY_IPS=127.0.0.1\n"));
        assert!(env.contains("CORS_ALLOW_ANY_ORIGIN=true\n"));
        assert!(!env.contains("DATABASE_ALLOW_SUPERUSER"));
    }

    #[test]
    fn merge_extra_refuses_managed_keys_and_reports_dropped_imports() {
        for key in MANAGED_KEYS.iter().chain(FLAG_KEYS) {
            let err = merge_extra_lines(&[format!("{key}=x")], None).unwrap_err().to_string();
            assert!(err.contains(key), "{key}: {err}");
        }
        assert!(merge_extra_lines(&["lower=x".into()], None).is_err());
        assert!(merge_extra_lines(&["NOEQUALS".into()], None).is_err());

        let import = "# legacy\nexport KNISHIO_ENV=production\nDATABASE_URL=postgres://u:secret@h/d\n\
                      DATABASE_ALLOW_SUPERUSER=true\nOPS_BIND_ADDR=127.0.0.1:9090\nRUST_LOG=debug\n\
                      RATE_LIMIT_ENABLED=\"false\"\n";
        let (lines, dropped) = merge_extra_lines(&["RUST_LOG=warn".into()], Some(import)).unwrap();
        assert_eq!(lines, vec!["RUST_LOG=warn", "RATE_LIMIT_ENABLED=false"]);
        assert_eq!(dropped, vec!["KNISHIO_ENV", "DATABASE_URL", "DATABASE_ALLOW_SUPERUSER", "OPS_BIND_ADDR"]);
        // Only names are reported, never values.
        assert!(!dropped.iter().any(|d| d.contains("secret")));
    }

    #[test]
    fn shared_buffers_formula() {
        assert_eq!(shared_buffers_mb(512).0, 256);
        assert_eq!(shared_buffers_mb(15 * 1024).0, 3840);
        assert_eq!(shared_buffers_mb(64 * 1024).0, 4096);
        assert_eq!(shared_buffers_mb(512).1, 1024);
        assert_eq!(shared_buffers_mb(15 * 1024).1, 11520);
        assert_eq!(shared_buffers_mb(64 * 1024).1, 16384);
    }

    #[test]
    fn validator_bin_is_a_bare_name() {
        assert!(check_validator_bin("knishio-validator-kcore").is_ok());
        for bad in ["", ".", "..", "../x", "/bin/true", "a/b", "x y"] {
            assert!(check_validator_bin(bad).is_err(), "{bad:?}");
        }
    }
}
