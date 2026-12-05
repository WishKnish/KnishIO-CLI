//! The bundle's PostgreSQL: cluster lifecycle, admin SQL, dumps, provisioning.
//!
//! Every PostgreSQL program runs from `<release>/pgsql/bin` with
//! `LD_LIBRARY_PATH=<release>/pgsql/lib`, a cleared environment, and as the
//! cluster's OS user (system mode, through `setpriv`) or the current user. The
//! superuser `postgres` has no password: admin access is peer authentication on
//! the Unix socket, mapped from the cluster's OS user (`pg_ident.conf`).
//!
//! An external database is administered with the migration DSN instead; its
//! password travels in a 0600 temporary `PGPASSFILE`, never in argv.

use anyhow::{Context, Result};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::layout::{Layout, Mode};
use super::proc::{self, RunAs};
use super::state::{BundleState, DbKind};

/// Default port of the bundled PostgreSQL.
pub const DEFAULT_PG_PORT: u16 = 55432;
/// The application database.
pub const DB_NAME: &str = "knishio";
/// OS account that runs migrations and external-database admin in system mode.
pub const MIGRATE_OS_USER: &str = "knishio-migrate";
/// Lowest pgvector with halfvec + HNSW, which the migrations need.
pub const VECTOR_FLOOR: (u64, u64) = (0, 7);

/// Role creation: the SQL of `deploy/postgres-init/10-roles.sh` (lines 47-53 of the
/// validator repo). Passwords come from the psql child's environment via `\getenv`.
const ROLES_SQL: &str = "SET log_statement = 'none';
SET log_min_error_statement = 'panic';
\\getenv migpw MIGRATOR_PASSWORD
\\getenv apppw APP_PASSWORD
SELECT format('CREATE ROLE knishio_migrator LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD %L', :'migpw') \\gexec
SELECT format('CREATE ROLE knishio_app LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE PASSWORD %L', :'apppw') \\gexec
";

/// `pg_hba.conf` of a bundled cluster.
pub fn pg_hba_content() -> String {
    "local   all   postgres                 peer map=knishio\n\
     local   all   all                      reject\n\
     host    all   all   127.0.0.1/32       scram-sha-256\n\
     host    all   all   ::1/128            scram-sha-256\n"
        .to_string()
}

/// `pg_ident.conf`: the cluster's OS user may connect as `postgres`.
pub fn pg_ident_content(pg_os_user: &str) -> String {
    format!("knishio {pg_os_user} postgres\n")
}

/// `shared_buffers` and `effective_cache_size` in MB for `mem_total_mb` of RAM:
/// 25 % clamped to [256, 4096] and 75 % clamped to [1024, 16384].
pub fn shared_buffers_mb(mem_total_mb: u64) -> (u64, u64) {
    (
        (mem_total_mb / 4).clamp(256, 4096),
        (mem_total_mb * 3 / 4).clamp(1024, 16384),
    )
}

/// Total RAM in MB: `MemTotal` of `/proc/meminfo`, else `sysctl -n hw.memsize`.
pub fn mem_total_mb() -> Result<u64> {
    if let Ok(info) = std::fs::read_to_string("/proc/meminfo") {
        if let Some(kb) = info
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|r| r.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
        {
            return Ok(kb / 1024);
        }
    }
    let out = std::process::Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .context("cannot read the amount of RAM (no /proc/meminfo, no sysctl)")?;
    let bytes: u64 = String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .context("cannot read the amount of RAM")?;
    Ok(bytes / (1024 * 1024))
}

/// A single-quoted postgresql.conf value.
fn conf_quote(v: &str) -> String {
    format!("'{}'", v.replace('\\', "\\\\").replace('\'', "''"))
}

/// Split one `--pg-set name=value` into a checked (name, value).
pub fn parse_pg_set(item: &str) -> Result<(String, String)> {
    let (name, value) = item
        .split_once('=')
        .with_context(|| format!("--pg-set {item:?}: expected name=value"))?;
    let name = name.trim();
    let valid_name = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '.');
    if !valid_name {
        anyhow::bail!("--pg-set {item:?}: {name:?} is not a PostgreSQL setting name");
    }
    if value.is_empty() || value.chars().any(char::is_control) {
        anyhow::bail!("--pg-set {name}: the value must be non-empty and on one line");
    }
    Ok((name.to_string(), value.to_string()))
}

/// The block appended to `postgresql.conf`.
pub fn conf_block(
    port: u16,
    socket_dir: &Path,
    log_dir: &Path,
    mem_total_mb: u64,
    pg_set: &[String],
) -> Result<String> {
    let (shared, cache) = shared_buffers_mb(mem_total_mb);
    let mut lines = vec![
        "# --- knishio bundle ---".to_string(),
        "listen_addresses = '127.0.0.1'".to_string(),
        format!("port = {port}"),
        format!("unix_socket_directories = {}", conf_quote(&socket_dir.to_string_lossy())),
        "max_connections = 100".to_string(),
        format!("shared_buffers = {shared}MB"),
        format!("effective_cache_size = {cache}MB"),
        "work_mem = 16MB".to_string(),
        "maintenance_work_mem = 512MB".to_string(),
        "wal_buffers = 16MB".to_string(),
        "max_wal_size = 4GB".to_string(),
        "checkpoint_completion_target = 0.9".to_string(),
        "random_page_cost = 1.1".to_string(),
        "effective_io_concurrency = 200".to_string(),
        "jit = off".to_string(),
        "wal_compression = on".to_string(),
        "synchronous_commit = on".to_string(),
        "password_encryption = 'scram-sha-256'".to_string(),
        "logging_collector = on".to_string(),
        format!("log_directory = {}", conf_quote(&log_dir.to_string_lossy())),
        "log_filename = 'postgresql-%a.log'".to_string(),
        "log_truncate_on_rotation = on".to_string(),
        "log_rotation_age = 1d".to_string(),
        "log_rotation_size = 0".to_string(),
        "log_min_duration_statement = 1000".to_string(),
        "log_lock_waits = on".to_string(),
        "log_parameter_max_length = 0".to_string(),
        "log_parameter_max_length_on_error = 0".to_string(),
    ];
    for item in pg_set {
        let (name, value) = parse_pg_set(item)?;
        lines.push(format!("{name} = {}", conf_quote(&value)));
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

/// Whether a pgvector `extversion` meets [`VECTOR_FLOOR`].
pub fn vector_version_ok(version: &str) -> bool {
    let mut parts = version.trim().split('.').map(|p| p.parse::<u64>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= VECTOR_FLOOR,
        _ => false,
    }
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn pgpass_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace(':', "\\:")
}

/// Split a `postgres[ql]://user:pass@rest` DSN into the password-free connection
/// URI `postgresql://user@rest` and a `PGPASSFILE` line `*:*:*:user:pass`
/// (port of `run_pg_with_pgpass` in the validator's `deploy/upgrade.sh`). A DSN
/// without a password yields `None`: use it unchanged.
pub fn split_dsn(dsn: &str) -> Option<(String, String)> {
    let rest = dsn
        .strip_prefix("postgresql://")
        .or_else(|| dsn.strip_prefix("postgres://"))?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let at = authority.rfind('@')?;
    let userinfo = &authority[..at];
    let (user_raw, pass_raw) = userinfo.split_once(':')?;
    let tail = &rest[userinfo.len() + 1..];
    Some((
        format!("postgresql://{user_raw}@{tail}"),
        format!(
            "*:*:*:{}:{}\n",
            pgpass_escape(&pct_decode(user_raw)),
            pgpass_escape(&pct_decode(pass_raw))
        ),
    ))
}

/// A 0600 `PGPASSFILE` in a fresh 0700 directory, owned by the account that will
/// read it; removed on drop.
pub struct PgPass {
    dir: PathBuf,
    file: PathBuf,
}

impl PgPass {
    pub fn create(line: &str, reader: &RunAs) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("knishio-pgpass-{}", proc::random_hex(8)));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let guard = PgPass { file: dir.join("pgpass"), dir };
        let owner = match reader {
            RunAs::User(name) if proc::is_root() => Some(proc::lookup_user(name)?),
            _ => None,
        };
        if let Some((uid, gid)) = owner {
            std::os::unix::fs::chown(&guard.dir, Some(uid), Some(gid))
                .with_context(|| format!("cannot set the owner of {}", guard.dir.display()))?;
        }
        proc::write_private_owned(&guard.file, line.as_bytes(), 0o600, owner)?;
        Ok(guard)
    }

    pub fn path(&self) -> &Path {
        &self.file
    }
}

impl Drop for PgPass {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Who is asking for an admin `psql`, relative to the cluster's OS user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    /// The cluster's OS user itself (always so in user mode).
    PgUser,
    /// root: drops to the cluster's OS user with `setpriv`.
    Root { uid: u32, gid: u32 },
    /// Anyone else: `sudo -n -u <pg_os_user>` (the `--operator-user` grant).
    Other,
}

impl Caller {
    pub fn detect(mode: Mode, pg_os_user: &str) -> Result<Self> {
        if mode == Mode::User || proc::current_user_name()? == pg_os_user {
            return Ok(Caller::PgUser);
        }
        if proc::is_root() {
            let (uid, gid) = proc::lookup_user(pg_os_user)?;
            return Ok(Caller::Root { uid, gid });
        }
        Ok(Caller::Other)
    }
}

/// Admin argv up to (not including) `-d <db>`:
/// `[sudo -n -u <pg_os_user> | setpriv …] <bin_dir>/<tool> -h <socket> -p <port> -U postgres`.
pub fn admin_prefix(
    caller: &Caller,
    bin_dir: &Path,
    tool: &str,
    socket_dir: &Path,
    port: u16,
    pg_os_user: &str,
) -> Vec<String> {
    let mut argv = match caller {
        Caller::PgUser => Vec::new(),
        Caller::Root { uid, gid } => proc::setpriv_prefix(*uid, *gid),
        Caller::Other => vec!["sudo".into(), "-n".into(), "-u".into(), pg_os_user.to_string()],
    };
    argv.push(bin_dir.join(tool).to_string_lossy().into_owned());
    argv.extend([
        "-h".to_string(),
        socket_dir.to_string_lossy().into_owned(),
        "-p".to_string(),
        port.to_string(),
        "-U".to_string(),
        "postgres".to_string(),
    ]);
    argv
}

/// The system-mode admin prefix run on `host` over ssh.
pub fn ssh_admin_prefix(ssh_bin: &str, host: &str, pg_port: u16) -> Vec<String> {
    let sys = Layout::system();
    let mut argv: Vec<String> = [ssh_bin, "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host]
        .iter()
        .map(|s| s.to_string())
        .collect();
    argv.extend(["sudo", "-n", "-u", SYSTEM_PG_OS_USER].iter().map(|s| s.to_string()));
    argv.extend(admin_prefix(
        &Caller::PgUser,
        &sys.pg_bin_dir(),
        "psql",
        &sys.pg_socket_dir,
        pg_port,
        SYSTEM_PG_OS_USER,
    ));
    argv
}

/// The cluster's OS account in system mode.
pub const SYSTEM_PG_OS_USER: &str = "knishio-pg";

pub struct Pg {
    mode: Mode,
    db: DbKind,
    bin_dir: PathBuf,
    lib_dir: PathBuf,
    pgdata: PathBuf,
    socket_dir: PathBuf,
    log_dir: PathBuf,
    port: u16,
    pg_os_user: String,
    run_as: RunAs,
    migrate_run_as: RunAs,
    grants_file: PathBuf,
    migration_dsn: Option<String>,
}

impl Pg {
    /// From a layout, its state and a release root (normally `layout.release_root`).
    /// For an external database the migration DSN is read from the migrator env
    /// file when it exists ([`Pg::set_migration_dsn`] sets it before that).
    pub fn new(layout: &Layout, state: &BundleState, release_root: &Path) -> Result<Self> {
        let (run_as, migrate_run_as) = match state.mode {
            Mode::System => (
                RunAs::User(state.pg_os_user.clone()),
                RunAs::User(MIGRATE_OS_USER.to_string()),
            ),
            Mode::User => (RunAs::Current, RunAs::Current),
        };
        let migration_dsn = if state.db == DbKind::External && layout.migrator_env.exists() {
            read_env_file(&layout.migrator_env)?
                .into_iter()
                .find(|(k, _)| k == "DATABASE_MIGRATION_URL")
                .map(|(_, v)| v)
        } else {
            None
        };
        Ok(Pg {
            mode: state.mode,
            db: state.db,
            bin_dir: release_root.join("pgsql").join("bin"),
            lib_dir: release_root.join("pgsql").join("lib"),
            pgdata: layout.pgdata.clone(),
            socket_dir: layout.pg_socket_dir.clone(),
            log_dir: layout.pg_log_dir.clone(),
            port: state.pg_port,
            pg_os_user: state.pg_os_user.clone(),
            run_as,
            migrate_run_as,
            grants_file: release_root.join("share").join("postgres-init").join("20-grants.sql"),
            migration_dsn,
        })
    }

    pub fn set_migration_dsn(&mut self, dsn: String) {
        self.migration_dsn = Some(dsn);
    }

    pub fn is_bundled(&self) -> bool {
        self.db == DbKind::Bundled
    }

    fn require_bundled(&self, what: &str) -> Result<()> {
        if !self.is_bundled() {
            anyhow::bail!("{what} needs the bundled database; this install uses an external one");
        }
        Ok(())
    }

    /// uid/gid of the cluster's OS user when this process must hand files to it.
    fn pg_owner(&self) -> Result<Option<(u32, u32)>> {
        if self.mode == Mode::System && proc::is_root() {
            Ok(Some(proc::lookup_user(&self.pg_os_user)?))
        } else {
            Ok(None)
        }
    }

    /// A PostgreSQL program from the release, as `run_as`, with the library path set.
    fn tool(&self, run_as: &RunAs, tool: &str, args: &[String]) -> Result<Command> {
        let mut cmd = proc::command(run_as, self.bin_dir.join(tool), args)?;
        cmd.env("LD_LIBRARY_PATH", &self.lib_dir).current_dir("/");
        Ok(cmd)
    }

    fn conn_args(&self, db: &str) -> Vec<String> {
        vec![
            "-h".into(),
            self.socket_dir.to_string_lossy().into_owned(),
            "-p".into(),
            self.port.to_string(),
            "-U".into(),
            "postgres".into(),
            "-d".into(),
            db.to_string(),
        ]
    }

    /// A client program (`psql`, `pg_dump`, `pg_restore`) connected as the admin:
    /// connection arguments first, then `args`. The returned guard keeps an
    /// external database's `PGPASSFILE` alive until the command finishes.
    pub fn client(&self, tool: &str, db: &str, args: &[String]) -> Result<(Command, Option<PgPass>)> {
        if self.is_bundled() {
            let mut all = self.conn_args(db);
            all.extend(args.iter().cloned());
            return Ok((self.tool(&self.run_as, tool, &all)?, None));
        }
        let dsn = self
            .migration_dsn
            .as_deref()
            .context("no migration DSN for the external database (migrator env file missing)")?;
        let (target, pass) = match split_dsn(dsn) {
            Some((uri, line)) => (uri, Some(PgPass::create(&line, &self.migrate_run_as)?)),
            None => (dsn.to_string(), None),
        };
        let mut all = vec!["-d".to_string(), target];
        all.extend(args.iter().cloned());
        let mut cmd = self.tool(&self.migrate_run_as, tool, &all)?;
        if let Some(p) = &pass {
            cmd.env("PGPASSFILE", p.path());
        }
        Ok((cmd, pass))
    }

    /// Admin `psql` argv for an interactive session on `db` (bundled only), for
    /// whoever runs this CLI.
    pub fn admin_argv(&self, db: &str) -> Result<Vec<String>> {
        self.require_bundled("an admin psql argv")?;
        let caller = Caller::detect(self.mode, &self.pg_os_user)?;
        let mut argv = admin_prefix(&caller, &self.bin_dir, "psql", &self.socket_dir, self.port, &self.pg_os_user);
        argv.extend(["-d".to_string(), db.to_string()]);
        Ok(argv)
    }

    /// Run `sql` (on stdin, `ON_ERROR_STOP`) as the admin on `db`; `env` is added to
    /// the psql child's environment (for `\getenv`). Returns trimmed stdout.
    pub async fn admin_sql(&self, db: &str, sql: &str, env: &[(&str, &str)]) -> Result<String> {
        let args: Vec<String> = ["-X", "-v", "ON_ERROR_STOP=1", "-q", "-t", "-A", "-f", "-"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (mut cmd, _pass) = self.client("psql", db, &args)?;
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot start the bundle's psql")?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(sql.as_bytes()).await.context("cannot write SQL to psql")?;
        }
        let out = child.wait_with_output().await.context("psql did not finish")?;
        if !out.status.success() {
            anyhow::bail!("psql failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// `initdb` of a new cluster (bundled only).
    pub async fn initdb(&self) -> Result<()> {
        self.require_bundled("initdb")?;
        if let Some(parent) = self.pgdata.parent() {
            proc::ensure_dir(parent, 0o700, self.pg_owner()?)?;
        }
        let args: Vec<String> = [
            "-D",
            &self.pgdata.to_string_lossy(),
            "-U",
            "postgres",
            "--auth-local=peer",
            "--auth-host=scram-sha-256",
            "-E",
            "UTF8",
            "--locale=C",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_quiet(self.tool(&self.run_as, "initdb", &args)?, "initdb").await
    }

    /// Overwrite `pg_hba.conf` and `pg_ident.conf`; append the bundle block and
    /// each `--pg-set` to `postgresql.conf`.
    pub fn write_auth_and_conf(&self, pg_set: &[String]) -> Result<()> {
        self.require_bundled("cluster configuration")?;
        let block = conf_block(self.port, &self.socket_dir, &self.log_dir, mem_total_mb()?, pg_set)?;
        // Truncating writes keep the files' owner (the cluster's OS user).
        std::fs::write(self.pgdata.join("pg_hba.conf"), pg_hba_content())
            .context("cannot write pg_hba.conf")?;
        std::fs::write(self.pgdata.join("pg_ident.conf"), pg_ident_content(&self.pg_os_user))
            .context("cannot write pg_ident.conf")?;
        let mut conf = std::fs::OpenOptions::new()
            .append(true)
            .open(self.pgdata.join("postgresql.conf"))
            .context("cannot open postgresql.conf")?;
        conf.write_all(format!("\n{block}").as_bytes())
            .context("cannot append to postgresql.conf")?;
        Ok(())
    }

    /// `pg_ctl start -w -t 60` with the startup log in the log directory.
    pub async fn start(&self) -> Result<()> {
        self.require_bundled("starting PostgreSQL")?;
        let owner = self.pg_owner()?;
        proc::ensure_dir(&self.socket_dir, 0o750, owner)?;
        proc::ensure_dir(&self.log_dir, 0o750, owner)?;
        let log = self.log_dir.join("postgres-startup.log");
        let args: Vec<String> = [
            "-D",
            &self.pgdata.to_string_lossy(),
            "-l",
            &log.to_string_lossy(),
            "-w",
            "-t",
            "60",
            "start",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        run_quiet(self.tool(&self.run_as, "pg_ctl", &args)?, "pg_ctl start")
            .await
            .with_context(|| format!("PostgreSQL did not start; see {}", log.display()))
    }

    /// `pg_ctl stop -m fast -w -t 60`.
    pub async fn stop(&self) -> Result<()> {
        self.require_bundled("stopping PostgreSQL")?;
        let args: Vec<String> = ["-D", &self.pgdata.to_string_lossy(), "-m", "fast", "-w", "-t", "60", "stop"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        run_quiet(self.tool(&self.run_as, "pg_ctl", &args)?, "pg_ctl stop").await
    }

    /// `pg_ctl status` exits 0 only while the server runs.
    pub async fn is_running(&self) -> bool {
        if !self.is_bundled() || !self.pgdata.exists() {
            return false;
        }
        let args = vec!["-D".to_string(), self.pgdata.to_string_lossy().into_owned(), "status".to_string()];
        match self.tool(&self.run_as, "pg_ctl", &args) {
            Ok(mut cmd) => cmd
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await
                .is_ok_and(|s| s.success()),
            Err(_) => false,
        }
    }

    /// `pg_dump -Fc` of the application database into a new 0600 file at `path`
    /// (opened by this process, so the dump user never needs access to its directory).
    pub async fn dump_to(&self, path: &Path) -> Result<()> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        let (mut cmd, _pass) = self.client("pg_dump", DB_NAME, &["-Fc".to_string()])?;
        // spawn + wait_with_output, not output(): tokio's Command::output() replaces
        // stdout with a pipe, which would leave the dump file empty.
        let out = cmd
            .stdout(Stdio::from(file))
            .stderr(Stdio::piped())
            .spawn()
            .context("cannot run pg_dump")?
            .wait_with_output()
            .await
            .context("cannot run pg_dump")?;
        if !out.status.success() {
            let _ = std::fs::remove_file(path);
            anyhow::bail!("pg_dump failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// `pg_restore --exit-on-error` of a custom-format dump into the application
    /// database (bundled only; the dump is fed on stdin).
    pub async fn restore_from(&self, path: &Path) -> Result<()> {
        self.require_bundled("restore")?;
        let file = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let (mut cmd, _pass) = self.client("pg_restore", DB_NAME, &["--exit-on-error".to_string()])?;
        let out = cmd
            .stdin(Stdio::from(file))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .await
            .context("cannot run pg_restore")?;
        if !out.status.success() {
            anyhow::bail!("pg_restore failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    /// Roles, database, extensions, pgvector gate, grants file (bundled only;
    /// the cluster must be running).
    pub async fn provision(&self, app_pw: &str, migrator_pw: &str) -> Result<()> {
        self.require_bundled("provisioning")?;
        self.admin_sql(
            "postgres",
            ROLES_SQL,
            &[("MIGRATOR_PASSWORD", migrator_pw), ("APP_PASSWORD", app_pw)],
        )
        .await
        .context("creating the database roles failed")?;
        self.admin_sql("postgres", &format!("CREATE DATABASE {DB_NAME};\n"), &[])
            .await
            .context("creating the database failed")?;
        self.admin_sql(
            DB_NAME,
            "CREATE EXTENSION IF NOT EXISTS \"uuid-ossp\";\nCREATE EXTENSION IF NOT EXISTS vector;\n",
            &[],
        )
        .await
        .context("creating the extensions failed")?;
        self.check_extensions().await?;
        self.apply_grants().await
    }

    /// Feed the release's `share/postgres-init/20-grants.sql` to the admin psql.
    pub async fn apply_grants(&self) -> Result<()> {
        let grants = std::fs::read_to_string(&self.grants_file)
            .with_context(|| format!("cannot read {}", self.grants_file.display()))?;
        self.admin_sql(DB_NAME, &grants, &[])
            .await
            .context("applying 20-grants.sql failed")?;
        Ok(())
    }

    /// Require `uuid-ossp` and `vector` >= 0.7.0; returns the vector version.
    pub async fn check_extensions(&self) -> Result<String> {
        let out = self
            .admin_sql(
                DB_NAME,
                "SELECT extname || '=' || extversion FROM pg_extension \
                 WHERE extname IN ('vector', 'uuid-ossp') ORDER BY 1;\n",
                &[],
            )
            .await?;
        let mut vector = None;
        let mut uuid = false;
        for line in out.lines() {
            match line.split_once('=') {
                Some(("vector", v)) => vector = Some(v.to_string()),
                Some(("uuid-ossp", _)) => uuid = true,
                _ => {}
            }
        }
        if !uuid {
            anyhow::bail!("the database has no uuid-ossp extension (CREATE EXTENSION \"uuid-ossp\" as a superuser first)");
        }
        let vector = vector.context(
            "the database has no vector extension (CREATE EXTENSION vector as a superuser first)",
        )?;
        if !vector_version_ok(&vector) {
            anyhow::bail!("pgvector {vector} is older than 0.7.0 (halfvec/HNSW floor)");
        }
        Ok(vector)
    }

    /// Successfully applied migrations in `_sqlx_migrations`.
    pub async fn applied_migrations(&self) -> Result<u64> {
        let out = self
            .admin_sql(DB_NAME, "SELECT count(*) FROM _sqlx_migrations WHERE success;\n", &[])
            .await?;
        out.trim().parse().context("cannot read the migration count")
    }
}

/// Run a command with captured output; on failure, its stderr and stdout tails.
async fn run_quiet(mut cmd: Command, what: &str) -> Result<()> {
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("cannot run {what}"))?;
    if !out.status.success() {
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
        let tail: Vec<&str> = text.trim().lines().rev().take(20).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        anyhow::bail!("{what} failed ({}):\n{}", out.status, tail.join("\n"));
    }
    Ok(())
}

/// Parse a `KEY=VALUE` env file: blank lines and `#` comments skipped, one optional
/// `export ` prefix and one layer of matching quotes removed.
pub fn read_env_file(path: &Path) -> Result<Vec<(String, String)>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse_env_lines(&text).with_context(|| format!("in {}", path.display()))
}

pub fn parse_env_lines(text: &str) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, value) = line
            .split_once('=')
            .with_context(|| format!("line {} is not KEY=VALUE", n + 1))?;
        let key = key.trim();
        if !valid_env_key(key) {
            anyhow::bail!("line {}: {key:?} is not a valid variable name", n + 1);
        }
        let value = value.trim();
        let value = ['"', '\'']
            .iter()
            .find_map(|q| value.strip_prefix(*q).and_then(|v| v.strip_suffix(*q)))
            .unwrap_or(value);
        out.push((key.to_string(), value.to_string()));
    }
    Ok(out)
}

/// `^[A-Z][A-Z0-9_]*$`
pub fn valid_env_key(key: &str) -> bool {
    key.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && key.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pg_hba_and_ident_content() {
        let hba = pg_hba_content();
        let lines: Vec<Vec<&str>> = hba.lines().map(|l| l.split_whitespace().collect()).collect();
        assert_eq!(
            lines,
            vec![
                vec!["local", "all", "postgres", "peer", "map=knishio"],
                vec!["local", "all", "all", "reject"],
                vec!["host", "all", "all", "127.0.0.1/32", "scram-sha-256"],
                vec!["host", "all", "all", "::1/128", "scram-sha-256"],
            ]
        );
        assert!(!hba.contains("trust"), "no trust line may exist: {hba}");
        assert_eq!(pg_ident_content("knishio-pg"), "knishio knishio-pg postgres\n");

        let block = conf_block(
            55432,
            Path::new("/run/knishio-pg"),
            Path::new("/var/log/knishio-pg"),
            15 * 1024,
            &["work_mem=32MB".to_string(), "max_connections=60".to_string()],
        )
        .unwrap();
        assert!(block.starts_with("# --- knishio bundle ---\nlisten_addresses = '127.0.0.1'\nport = 55432\n"));
        assert!(block.contains("unix_socket_directories = '/run/knishio-pg'"));
        assert!(block.contains("shared_buffers = 3840MB"));
        assert!(block.contains("log_directory = '/var/log/knishio-pg'"));
        // --pg-set lines come last, in order, so they win over the defaults.
        assert!(block.ends_with("work_mem = '32MB'\nmax_connections = '60'\n"), "{block}");
        assert!(conf_block(1, Path::new("/s"), Path::new("/l"), 1024, &["work_mem=1\nfsync=off".into()]).is_err());
        assert!(conf_block(1, Path::new("/s"), Path::new("/l"), 1024, &["Bad-Name=1".into()]).is_err());
    }

    #[test]
    fn split_dsn_moves_password_to_pgpass() {
        let (uri, line) = split_dsn("postgres://knishio_migrator:p%40ss:w@db.example:5432/knishio?sslmode=require").unwrap();
        assert_eq!(uri, "postgresql://knishio_migrator@db.example:5432/knishio?sslmode=require");
        assert_eq!(line, "*:*:*:knishio_migrator:p@ss\\:w\n");
        assert!(!uri.contains("p%40ss"));
        assert!(split_dsn("postgresql://user@host/db").is_none());
        assert!(split_dsn("host=x dbname=y").is_none());
    }

    #[test]
    fn vector_floor() {
        assert!(vector_version_ok("0.8.7"));
        assert!(vector_version_ok("0.7.0"));
        assert!(vector_version_ok("1.0"));
        assert!(!vector_version_ok("0.6.2"));
        assert!(!vector_version_ok("garbage"));
    }
}
