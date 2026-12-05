//! psql transport: run SQL against the validator's Postgres through one of four
//! mechanisms — the LOCAL docker stack (`docker exec psql`, the historical
//! behavior), a LOCAL bare-metal Postgres (`sudo -n -u postgres psql`, CLI-7), a
//! REMOTE host over ssh (`ssh <host> sudo -n -u postgres psql`), or plain `psql`
//! driven by the libpq environment (opt-in `direct`, for an unprivileged Postgres).
//!
//! This is the structural CLI-2 fix (validator repo
//! docs/audits/TESTNET-DEPLOY-2026-07-23.md): cell/audit administration is
//! database-side, not HTTP — so `--url` never could aim it at a remote
//! deployment, and silently acted on the local stack instead. The transport
//! makes the destination explicit: `--host user@host` for a remote server,
//! `--local` to explicitly choose this machine when the validator URL points
//! elsewhere.
//!
//! CLI-7 added the bare-metal variant because "local" had been hardcoded to mean
//! "docker": on a runbook host (PGDG Postgres, no Docker) every cell/audit command
//! dead-ended on "is the stack running?" for a stack that cannot exist there.
//!
//! SQL is fed via STDIN (`psql -f -`) on both paths — that sidesteps nested
//! shell-quoting entirely for the ssh case and keeps one code path.

use anyhow::{Context, Result};
use std::path::Path;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::config::{Config, DbTransport};

/// Default hint used for "relation does not exist"-class errors.
const DEFAULT_MISSING_HINT: &str =
    "Database operation failed — run `knishio db` to check consistency";

#[derive(Debug, Clone)]
pub enum PsqlTransport {
    /// `docker exec -i <container> psql -U <user> -d <db> …` on the local daemon.
    DockerExec {
        container: String,
        user: String,
        db: String,
    },
    /// `ssh <host> sudo -n -u postgres psql -d <db> …`. Requires the scoped
    /// sudoers grant installed by `knishio deploy bootstrap`.
    Ssh { host: String, db: String },
    /// `sudo -n -u postgres psql -d <db> …` on THIS machine — a bare-metal
    /// deployment (CLI-7).
    ///
    /// The runbook's hosts run PGDG PostgreSQL directly with no Docker at all, so
    /// `DockerExec` — previously the only "local" option — could never work there:
    /// every invocation dead-ended on "is the stack running?" for a stack that does
    /// not exist. This is the same command [`Ssh`] runs remotely, minus the hop,
    /// and exactly what the `(postgres) NOPASSWD: /usr/bin/psql` grant that
    /// `deploy bootstrap` already installs permits.
    LocalPsql { db: String },
    /// Plain `psql -d <db> …` from PATH, connecting through the standard libpq
    /// environment (`PGHOST`, `PGPORT`, `PGUSER`, `PGPASSWORD`/`PGPASSFILE`). No sudo,
    /// no Docker: for a Postgres the operator runs unprivileged on an appliance with
    /// no root access. Opt-in only (`KNISHIO_DB_TRANSPORT=direct`); never probed.
    /// `host` is `PGHOST` as seen at resolve time, kept so [`is_local`] stays pure.
    Direct { db: String, host: Option<String> },
    /// The admin psql of a `knishio bundle` install: `argv_prefix` is the full command
    /// up to (not including) `-d <db>` — `[sudo -n -u <pg_os_user> | setpriv …]
    /// <release>/pgsql/bin/psql -h <socket dir> -p <pg_port> -U postgres`, behind
    /// `ssh … <host>` when `host` is set (`--host` with `[deploy] bundle = true`).
    Bundle { argv_prefix: Vec<String>, db: String, host: Option<String> },
}

/// Which local psql mechanism is usable, as observed on this machine.
///
/// Split out so [`select_local`] stays pure and every branch is unit-testable without
/// a Docker daemon or a Postgres.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalCapabilities {
    /// The configured postgres container exists (running *or* stopped).
    pub container_exists: bool,
    /// …and is currently running.
    pub container_running: bool,
    /// `sudo -n -u postgres psql` connects on this host.
    pub local_psql_ok: bool,
}

/// Choose the local transport, or `None` when neither mechanism is available.
///
/// Ordering is deliberate and the container-**exists** test is load-bearing:
///
/// * If the container exists at all — even stopped — prefer Docker. On a developer
///   laptop with a stopped stack, "start the stack" is the correct diagnosis, and
///   falling through to some *other* local Postgres would be far worse than an
///   error: it would silently administer the wrong database.
/// * Only when there is no container to speak of (or Docker is not installed) do we
///   consider bare metal.
pub fn select_local(caps: LocalCapabilities, container: &str, db: &str, user: &str) -> Option<PsqlTransport> {
    if caps.container_exists {
        // Running or stopped, Docker owns this host's Postgres. A stopped container
        // surfaces the existing "is the stack running?" error at exec time.
        let _ = caps.container_running;
        return Some(PsqlTransport::DockerExec {
            container: container.to_string(),
            user: user.to_string(),
            db: db.to_string(),
        });
    }
    if caps.local_psql_ok {
        return Some(PsqlTransport::LocalPsql { db: db.to_string() });
    }
    None
}

impl PsqlTransport {
    /// Pick the transport from flags + config.
    ///
    /// CLI-2 guard: when the validator URL is non-local and the operator gave
    /// neither `--host` nor `--local`, refuse — the URL *looks* like the
    /// target but psql-side admin cannot travel over it.
    pub fn resolve(cfg: &Config, host: Option<&str>, local: bool) -> Result<Self> {
        Self::resolve_with_probes(
            cfg,
            host,
            local,
            || Path::new(crate::bundle::layout::SYSTEM_STATE_FILE).exists(),
            || crate::bundle::run::local_transport(&cfg.database.name),
            || Self::probe_local_caps(&cfg.docker.postgres_container, &cfg.database.name),
        )
    }

    /// [`resolve`] with the local-capability probe injected, so the flag/URL
    /// decision table is testable without Docker or Postgres. The probe runs only
    /// when the local path is actually taken — never for `--host` or the CLI-2
    /// refusal — matching the production order. No bundle install is assumed.
    #[cfg(test)]
    pub fn resolve_with_probe(
        cfg: &Config,
        host: Option<&str>,
        local: bool,
        probe: impl FnOnce() -> LocalCapabilities,
    ) -> Result<Self> {
        Self::resolve_with_probes(
            cfg,
            host,
            local,
            || false,
            || anyhow::bail!("no knishio bundle install on this machine"),
            probe,
        )
    }

    /// [`resolve_with_probe`] with the bundle detection injected too:
    /// `system_state_exists` reports whether `/etc/knishio/bundle.toml` exists and
    /// `bundle_local` builds this machine's `Bundle` transport. A bundle is chosen
    /// (before the Docker probe) for `transport = "bundle"`, or for `auto` when the
    /// system state file exists.
    pub fn resolve_with_probes(
        cfg: &Config,
        host: Option<&str>,
        local: bool,
        system_state_exists: impl FnOnce() -> bool,
        bundle_local: impl FnOnce() -> Result<Self>,
        probe: impl FnOnce() -> LocalCapabilities,
    ) -> Result<Self> {
        if let Some(h) = host {
            if cfg.deploy.bundle {
                let ssh = std::env::var("KNISHIO_SSH_BIN").unwrap_or_else(|_| "ssh".to_string());
                return Ok(PsqlTransport::Bundle {
                    argv_prefix: crate::bundle::pg::ssh_admin_prefix(
                        &ssh,
                        h,
                        cfg.deploy.pg_port.unwrap_or(crate::bundle::pg::DEFAULT_PG_PORT),
                    ),
                    db: cfg.database.name.clone(),
                    host: Some(h.to_string()),
                });
            }
            return Ok(PsqlTransport::Ssh {
                host: h.to_string(),
                db: cfg.database.name.clone(),
            });
        }
        if !local && !crate::target::is_local_url(&cfg.validator.url) {
            anyhow::bail!(
                "this command administers the DATABASE, not the HTTP API — the \
                 validator URL ({}) cannot be its target. Pass --host <user@host> \
                 to run psql on the server over ssh, or --local to explicitly \
                 target this machine's database (a docker stack or a bare-metal \
                 PostgreSQL, whichever is present).",
                cfg.validator.url
            );
        }
        // After the CLI-2 guard: an exported KNISHIO_DB_TRANSPORT=direct must never let
        // a remote --url silently administer whatever PGHOST points at.
        if cfg.database.transport == DbTransport::Direct {
            return Ok(PsqlTransport::Direct {
                db: cfg.database.name.clone(),
                host: std::env::var("PGHOST").ok().filter(|h| !h.is_empty()),
            });
        }
        if cfg.database.transport == DbTransport::Bundle
            || (cfg.database.transport == DbTransport::Auto && system_state_exists())
        {
            return bundle_local();
        }
        let caps = probe();
        select_local(
            caps,
            &cfg.docker.postgres_container,
            &cfg.database.name,
            &cfg.database.user,
        )
        .ok_or_else(|| {
            // Name BOTH attempted paths. The old message assumed Docker unconditionally
            // and told bare-metal operators to start a stack that cannot exist (CLI-7).
            anyhow::anyhow!(
                "no local Postgres available for database administration. Tried:\n  \
                 • docker container `{}` — not found\n  \
                 • `sudo -n -u postgres psql -d {}` — unavailable\n\
                 For a Docker stack run `knishio start`. On a bare-metal host, the \
                 sudoers grant comes from `knishio deploy bootstrap`. For a remote \
                 server pass --host <user@host>.",
                cfg.docker.postgres_container,
                cfg.database.name
            )
        })
    }

    /// Observe which local psql mechanisms work on this machine.
    ///
    /// Cheap in the common case: developer machines have the container, so the
    /// `sudo` probe is skipped entirely.
    fn probe_local_caps(container: &str, db: &str) -> LocalCapabilities {
        let inspect = |args: &[&str]| -> Option<String> {
            let out = std::process::Command::new("docker").args(args).output().ok()?;
            out.status
                .success()
                .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        // `ps -a` includes stopped containers — the distinction that keeps a laptop
        // with a stopped stack from silently falling through to another database.
        let all = inspect(&["ps", "-a", "--filter", &format!("name=^{container}$"), "--format", "{{.Names}}"]);
        let container_exists = all.as_deref().is_some_and(|s| !s.is_empty());
        let container_running = if container_exists {
            inspect(&["ps", "--filter", &format!("name=^{container}$"), "--format", "{{.Names}}"])
                .as_deref()
                .is_some_and(|s| !s.is_empty())
        } else {
            false
        };

        let local_psql_ok = if container_exists {
            false // not consulted; skip the probe
        } else {
            std::process::Command::new("sudo")
                .args(["-n", "-u", "postgres", "psql", "-d", db, "-tAc", "select 1"])
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };

        LocalCapabilities { container_exists, container_running, local_psql_ok }
    }

    /// Human-readable destination for the TARGET banner.
    pub fn describe(&self) -> String {
        match self {
            PsqlTransport::DockerExec { container, .. } => {
                format!("docker://{} (docker exec psql — local stack)", container)
            }
            PsqlTransport::Ssh { host, .. } => {
                format!("ssh://{} (sudo -u postgres psql)", host)
            }
            PsqlTransport::LocalPsql { .. } => {
                "local://postgres (sudo -u postgres psql — bare metal)".to_string()
            }
            PsqlTransport::Direct { host, .. } => format!(
                "direct://{} (psql via libpq env — no sudo)",
                host.as_deref().unwrap_or("local socket")
            ),
            PsqlTransport::Bundle { argv_prefix, host, .. } => match host {
                Some(h) => format!("ssh://{} (knishio bundle admin psql)", h),
                None => format!("bundle://local ({})", argv_prefix.join(" ")),
            },
        }
    }

    /// True when effects land on this machine.
    ///
    /// `LocalPsql` counts: the database is on this host. ⚠️ On a deployed node that
    /// means "local" is *production*, so a mutating `cell`/`audit` command there runs
    /// without the confirmation prompt (settled deliberately 2026-07-28 — read-only
    /// commands never prompted anyway). `--yes` remains available for scripts.
    pub fn is_local(&self) -> bool {
        match self {
            PsqlTransport::DockerExec { .. } | PsqlTransport::LocalPsql { .. } => true,
            PsqlTransport::Ssh { .. } => false,
            PsqlTransport::Direct { host, .. } => direct_host_is_local(host.as_deref()),
            PsqlTransport::Bundle { host, .. } => host.is_none(),
        }
    }

    /// Run SQL (via stdin) and return trimmed stdout. Errors are scrubbed to
    /// operator-friendly messages; `missing_hint` customizes the
    /// "relation does not exist" case (audit uses its own).
    pub async fn exec_with_hint(&self, sql: &str, missing_hint: &str) -> Result<String> {
        let (program, args) = self.psql_stdin_argv(self.db_name());
        let mut cmd = Command::new(&program);
        cmd.args(&args);

        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context(match self {
                PsqlTransport::DockerExec { .. } => {
                    "Failed to exec into postgres container — is the stack running?"
                }
                PsqlTransport::Ssh { .. } => "Failed to spawn ssh — is it installed?",
                PsqlTransport::LocalPsql { .. } => {
                    "Failed to spawn sudo/psql — is a local PostgreSQL client installed?"
                }
                PsqlTransport::Direct { .. } => {
                    "Failed to spawn psql — is the PostgreSQL client on PATH?"
                }
                PsqlTransport::Bundle { host: Some(_), .. } => "Failed to spawn ssh — is it installed?",
                PsqlTransport::Bundle { host: None, .. } => "Failed to spawn the bundle's psql",
            })?;

        child
            .stdin
            .as_mut()
            .expect("stdin piped")
            .write_all(sql.as_bytes())
            .await
            .context("Failed to write SQL to psql stdin")?;
        // Close stdin so psql sees EOF.
        drop(child.stdin.take());

        let out = child
            .wait_with_output()
            .await
            .context("Failed to collect psql output")?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            // Scrub: don't expose raw SQL errors with schema details.
            if stderr.contains("does not exist") {
                anyhow::bail!("{}", missing_hint);
            } else if stderr.contains("is not running") {
                // `docker exec` against a stopped container. Now that stopped-vs-absent
                // decides which transport is chosen (CLI-7), this case deserves an
                // actionable message rather than the generic fallthrough it used to hit.
                anyhow::bail!(
                    "The postgres container exists but is stopped — run `knishio start` \
                     (or `docker start` it)."
                );
            } else if stderr.contains("connection refused") || stderr.contains("could not connect")
            {
                anyhow::bail!("Cannot connect to database — is the stack running?");
            } else if matches!(self, PsqlTransport::Bundle { .. })
                && (stderr.contains("Permission denied")
                    || stderr.contains("a password is required")
                    || stderr.contains("sudo:")
                    || stderr.contains("setpriv:"))
            {
                anyhow::bail!(
                    "The bundle's admin psql was refused: run as root, as the cluster's OS user, \
                     or as the --operator-user given to `knishio bundle init --system`."
                );
            } else if stderr.contains("Permission denied")
                || stderr.contains("a password is required")
                || stderr.contains("sudo:")
            {
                anyhow::bail!(
                    "Remote psql refused: the scoped sudoers grant for `sudo -u postgres psql` \
                     is missing on the host (installed by `knishio deploy bootstrap`)."
                );
            } else {
                anyhow::bail!("Database operation failed (run with RUST_LOG=debug for details)");
            }
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// The database this transport administers.
    pub fn db_name(&self) -> &str {
        match self {
            PsqlTransport::DockerExec { db, .. }
            | PsqlTransport::Ssh { db, .. }
            | PsqlTransport::LocalPsql { db }
            | PsqlTransport::Direct { db, .. }
            | PsqlTransport::Bundle { db, .. } => db,
        }
    }

    /// The stdin-fed `psql` command line for an arbitrary database, as (program, args).
    ///
    /// Single source for the exec path and for restore's dump pipe, so the two cannot
    /// drift the way the banner drifted from the transport in CLI-7b.
    pub fn psql_stdin_argv(&self, db: &str) -> (String, Vec<String>) {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        match self {
            PsqlTransport::DockerExec { container, user, .. } => (
                "docker".into(),
                owned(&[
                    "exec", "-i", container, "psql", "-U", user, "-d", db, "-q", "-t", "-A", "-f",
                    "-",
                ]),
            ),
            PsqlTransport::LocalPsql { .. } => (
                "sudo".into(),
                owned(&[
                    "-n", "-u", "postgres", "psql", "-d", db, "-q", "-t", "-A", "-f", "-",
                ]),
            ),
            PsqlTransport::Ssh { host, .. } => (
                std::env::var("KNISHIO_SSH_BIN").unwrap_or_else(|_| "ssh".to_string()),
                owned(&[
                    "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host, "sudo", "-n", "-u",
                    "postgres", "psql", "-d", db, "-q", "-t", "-A", "-f", "-",
                ]),
            ),
            PsqlTransport::Direct { .. } => (
                "psql".into(),
                owned(&["-d", db, "-q", "-t", "-A", "-f", "-"]),
            ),
            PsqlTransport::Bundle { argv_prefix, .. } => {
                let mut args = argv_prefix[1..].to_vec();
                args.extend(owned(&["-d", db, "-q", "-t", "-A", "-f", "-"]));
                (argv_prefix[0].clone(), args)
            }
        }
    }

    /// The `pg_dump` command line for this transport, as (program, args).
    ///
    /// Pure so the three shapes are unit-assertable without spawning anything. Note the
    /// bare-metal and ssh arms take **no `-U`**: they already run *as* the `postgres`
    /// role via sudo, exactly as their `psql` counterparts do. Only the Docker arm needs
    /// `-U`, because there the client runs inside the container as root.
    pub fn pg_dump_argv(&self) -> (String, Vec<String>) {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        match self {
            PsqlTransport::DockerExec { container, user, db } => (
                "docker".into(),
                owned(&[
                    "exec", container, "pg_dump", "-U", user, "-d", db, "--no-owner", "--no-acl",
                ]),
            ),
            PsqlTransport::LocalPsql { db } => (
                "sudo".into(),
                owned(&[
                    "-n", "-u", "postgres", "pg_dump", "-d", db, "--no-owner", "--no-acl",
                ]),
            ),
            PsqlTransport::Ssh { host, db } => (
                std::env::var("KNISHIO_SSH_BIN").unwrap_or_else(|_| "ssh".to_string()),
                owned(&[
                    "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host, "sudo", "-n", "-u",
                    "postgres", "pg_dump", "-d", db, "--no-owner", "--no-acl",
                ]),
            ),
            PsqlTransport::Direct { db, .. } => (
                "pg_dump".into(),
                owned(&["-d", db, "--no-owner", "--no-acl"]),
            ),
            // The same prefix with the release's pg_dump in place of its psql.
            PsqlTransport::Bundle { argv_prefix, db, .. } => {
                let mut argv: Vec<String> = argv_prefix
                    .iter()
                    .map(|a| match a.strip_suffix("/psql") {
                        Some(dir) => format!("{dir}/pg_dump"),
                        None => a.clone(),
                    })
                    .collect();
                argv.extend(owned(&["-d", db, "--no-owner", "--no-acl"]));
                (argv.remove(0), argv)
            }
        }
    }

    /// Stream a `pg_dump` of the database to bytes.
    pub async fn pg_dump(&self) -> Result<Vec<u8>> {
        let (program, args) = self.pg_dump_argv();
        let out = Command::new(&program)
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .with_context(|| format!("Failed to run {program} for pg_dump"))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("a password is required") || stderr.contains("sudo:") {
                if matches!(self, PsqlTransport::Bundle { .. }) {
                    anyhow::bail!(
                        "pg_dump refused: run as root, as the cluster's OS user, or as the \
                         --operator-user given to `knishio bundle init --system`."
                    );
                }
                anyhow::bail!(
                    "pg_dump refused: the sudoers grant for `sudo -u postgres pg_dump` is \
                     missing on this host. It is installed by `knishio deploy bootstrap` \
                     (0.2.7+); hosts provisioned earlier only granted psql."
                );
            }
            anyhow::bail!("pg_dump failed: {}", stderr.trim());
        }
        Ok(out.stdout)
    }

    /// Run SQL against an ARBITRARY database on this transport.
    ///
    /// Restore needs the `postgres` maintenance database to drop/recreate the target, which
    /// [`exec`] cannot express since it is pinned to the configured database.
    pub async fn exec_on_db(&self, db: &str, sql: &str) -> Result<String> {
        self.with_db(db).exec(sql).await
    }

    /// This transport retargeted at another database. Pure, so the retargeting itself is
    /// unit-testable — restore depends on it to drop the database it is not connected to.
    pub fn with_db(&self, db: &str) -> Self {
        let mut t = self.clone();
        match &mut t {
            PsqlTransport::DockerExec { db: d, .. }
            | PsqlTransport::Ssh { db: d, .. }
            | PsqlTransport::LocalPsql { db: d }
            | PsqlTransport::Direct { db: d, .. }
            | PsqlTransport::Bundle { db: d, .. } => *d = db.to_string(),
        }
        t
    }

    /// [`exec_with_hint`] with the default missing-relation hint.
    pub async fn exec(&self, sql: &str) -> Result<String> {
        self.exec_with_hint(sql, DEFAULT_MISSING_HINT).await
    }
}

/// Whether a `direct` transport's `PGHOST` points at this machine: unset (libpq's
/// default local socket), a socket directory, or a loopback name/address.
fn direct_host_is_local(host: Option<&str>) -> bool {
    match host {
        None => true,
        Some(h) => h.starts_with('/') || matches!(h, "localhost" | "127.0.0.1" | "::1"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn caps(exists: bool, running: bool, psql_ok: bool) -> LocalCapabilities {
        LocalCapabilities { container_exists: exists, container_running: running, local_psql_ok: psql_ok }
    }

    /// The full local-selection matrix (CLI-7). Pure function, so no daemon or DB needed.
    #[test]
    fn select_local_matrix() {
        // Container running → Docker, as always.
        let t = select_local(caps(true, true, false), "pg", "knishio", "knishio").unwrap();
        assert!(matches!(t, PsqlTransport::DockerExec { .. }));
        assert!(t.describe().contains("docker://pg"));

        // THE REGRESSION GUARD: container exists but is STOPPED, and a local Postgres
        // happens to be reachable. Must still pick Docker — falling through would
        // silently administer a DIFFERENT database on a developer laptop, and the
        // "is the stack running?" error is the correct diagnosis there.
        let t = select_local(caps(true, false, true), "pg", "knishio", "knishio").unwrap();
        assert!(
            matches!(t, PsqlTransport::DockerExec { .. }),
            "a stopped container must NOT fall through to bare metal"
        );

        // No container at all + local psql works → bare metal (the testnet box).
        let t = select_local(caps(false, false, true), "pg", "knishio", "knishio").unwrap();
        assert!(matches!(t, PsqlTransport::LocalPsql { .. }));
        assert!(t.describe().contains("bare metal"), "banner must not claim docker: {}", t.describe());
        assert!(!t.describe().contains("docker"));

        // Neither → None, so the caller can name both attempted paths.
        assert!(select_local(caps(false, false, false), "pg", "knishio", "knishio").is_none());
    }

    /// The exact pg_dump command line per transport (CLI-8). Pure, so this asserts the
    /// real argv without a daemon, a database, or a network.
    #[test]
    fn pg_dump_argv_per_transport() {
        let docker = PsqlTransport::DockerExec {
            container: "pg".into(),
            user: "knishio".into(),
            db: "knishio".into(),
        };
        let (p, a) = docker.pg_dump_argv();
        assert_eq!(p, "docker");
        assert_eq!(
            a,
            vec!["exec", "pg", "pg_dump", "-U", "knishio", "-d", "knishio", "--no-owner", "--no-acl"]
        );

        // Bare metal runs AS postgres via sudo, so it must NOT pass -U (that would try to
        // connect as a role that may not exist on a server).
        let bare = PsqlTransport::LocalPsql { db: "knishio".into() };
        let (p, a) = bare.pg_dump_argv();
        assert_eq!(p, "sudo");
        assert_eq!(
            a,
            vec!["-n", "-u", "postgres", "pg_dump", "-d", "knishio", "--no-owner", "--no-acl"]
        );
        assert!(!a.contains(&"-U".to_string()), "bare metal must not pass -U");

        let ssh = PsqlTransport::Ssh { host: "forge@h".into(), db: "knishio".into() };
        let (_, a) = ssh.pg_dump_argv();
        assert!(a.contains(&"forge@h".to_string()));
        assert!(a.contains(&"pg_dump".to_string()));
        assert!(a.contains(&"BatchMode=yes".to_string()), "ssh must never prompt");
        assert!(!a.contains(&"-U".to_string()));
    }

    /// `exec_on_db` must retarget the database (restore drops the configured one) while
    /// leaving the transport's other fields alone.
    #[test]
    fn psql_stdin_argv_retargets_the_database() {
        let docker = PsqlTransport::DockerExec {
            container: "pg".into(),
            user: "knishio".into(),
            db: "knishio".into(),
        };
        let (_, a) = docker.psql_stdin_argv("postgres");
        assert!(a.windows(2).any(|w| w == ["-d", "postgres"]), "argv: {a:?}");
        // stdin-fed, so no nested shell quoting anywhere.
        assert_eq!(a.last().map(String::as_str), Some("-"));

        let bare = PsqlTransport::LocalPsql { db: "knishio".into() };
        let (p, a) = bare.psql_stdin_argv("postgres");
        assert_eq!(p, "sudo");
        assert!(a.windows(2).any(|w| w == ["-d", "postgres"]), "argv: {a:?}");
        assert_eq!(bare.db_name(), "knishio", "db_name must reflect the transport, not the override");

        // `exec_on_db` retargets via `with_db`. If this silently returned the original
        // transport, restore would issue DROP DATABASE while connected to the very database
        // it is dropping — the whole reason the maintenance DB is used.
        for t in [
            PsqlTransport::DockerExec { container: "pg".into(), user: "u".into(), db: "knishio".into() },
            PsqlTransport::LocalPsql { db: "knishio".into() },
            PsqlTransport::Ssh { host: "h".into(), db: "knishio".into() },
        ] {
            assert_eq!(t.with_db("postgres").db_name(), "postgres", "with_db must retarget: {t:?}");
            assert_eq!(t.db_name(), "knishio", "with_db must not mutate the original");
        }
    }

    /// Bare-metal counts as local, so mutations are not gated behind a prompt
    /// (deliberate 2026-07-28) — and the banner still says which mechanism is in play.
    #[test]
    fn local_psql_is_local_and_honestly_described() {
        let t = PsqlTransport::LocalPsql { db: "knishio".into() };
        assert!(t.is_local());
        assert!(!PsqlTransport::Ssh { host: "h".into(), db: "d".into() }.is_local());
    }

    /// The flag/URL decision table, with the host probe injected so it runs on any
    /// machine (CI runners have neither the container nor `sudo -u postgres psql`).
    #[test]
    fn resolve_matrix() {
        fn no_probe() -> LocalCapabilities {
            panic!("probe must not run on this path")
        }
        let mut cfg = Config::default();

        // Local URL, no flags, container exists → DockerExec.
        let t = PsqlTransport::resolve_with_probe(&cfg, None, false, || caps(true, true, false)).unwrap();
        assert!(matches!(t, PsqlTransport::DockerExec { .. }), "got {t:?}");
        assert!(t.is_local());

        // Local URL, no container, local psql works → bare metal.
        let t = PsqlTransport::resolve_with_probe(&cfg, None, false, || caps(false, false, true)).unwrap();
        assert!(matches!(t, PsqlTransport::LocalPsql { .. }), "got {t:?}");

        // Local URL, neither available → the error names both attempted paths.
        let err = PsqlTransport::resolve_with_probe(&cfg, None, false, || caps(false, false, false))
            .unwrap_err()
            .to_string();
        assert!(err.contains("docker container `knishio-postgres`"), "err: {err}");
        assert!(err.contains("`sudo -n -u postgres psql -d knishio`"), "err: {err}");

        // Explicit --host → Ssh regardless of URL, without probing this machine.
        let t = PsqlTransport::resolve_with_probe(&cfg, Some("forge@testnet.knish.io"), false, no_probe).unwrap();
        assert!(!t.is_local());
        assert!(t.describe().contains("ssh://forge@testnet.knish.io"));

        // Remote URL, no flags → the CLI-2 hard error, without probing.
        cfg.validator.url = "https://testnet.knish.io".into();
        let err = PsqlTransport::resolve_with_probe(&cfg, None, false, no_probe).unwrap_err();
        assert!(err.to_string().contains("--host"), "err: {err}");
        assert!(err.to_string().contains("--local"), "err: {err}");

        // Remote URL + explicit --local → local path (operator opted in).
        let t = PsqlTransport::resolve_with_probe(&cfg, None, true, || caps(true, false, false)).unwrap();
        assert!(matches!(t, PsqlTransport::DockerExec { .. }), "got {t:?}");

        // Direct does NOT bypass the CLI-2 guard: remote URL + direct → refusal,
        // without probing (this is what stops an exported KNISHIO_DB_TRANSPORT=direct
        // from silently acting on the local DB while the banner names a remote URL).
        cfg.database.transport = DbTransport::Direct;
        let err = PsqlTransport::resolve_with_probe(&cfg, None, false, no_probe).unwrap_err();
        assert!(err.to_string().contains("--local"), "err: {err}");

        // Remote URL + --local + direct → Direct (operator opted in), no probe. Only the
        // variant and db are asserted: `host` comes from the caller's PGHOST.
        let t = PsqlTransport::resolve_with_probe(&cfg, None, true, no_probe).unwrap();
        assert!(matches!(t, PsqlTransport::Direct { .. }), "got {t:?}");
        assert_eq!(t.db_name(), "knishio");

        // Local URL + direct → Direct, no probe.
        cfg.validator.url = "http://127.0.0.1:18080".into();
        let t = PsqlTransport::resolve_with_probe(&cfg, None, false, no_probe).unwrap();
        assert!(matches!(t, PsqlTransport::Direct { .. }), "got {t:?}");

        // --host still wins over direct.
        let t = PsqlTransport::resolve_with_probe(&cfg, Some("forge@h"), false, no_probe).unwrap();
        assert!(matches!(t, PsqlTransport::Ssh { .. }), "got {t:?}");
    }

    /// The bundle transport's exact command lines: user mode, system mode as root
    /// (setpriv) and as an operator (sudo to the cluster user), and over ssh.
    #[test]
    fn bundle_transport_argv() {
        use crate::bundle::pg::{admin_prefix, ssh_admin_prefix, Caller};
        let sv = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let conn = ["-h", "/run/knishio-pg", "-p", "55432", "-U", "postgres"];
        let bin = Path::new("/opt/knishio/current/pgsql/bin");
        let sock = Path::new("/run/knishio-pg");
        let tail = ["-d", "knishio", "-q", "-t", "-A", "-f", "-"];

        // User mode: the bundle's own psql, no privilege change.
        let user = PsqlTransport::Bundle {
            argv_prefix: admin_prefix(&Caller::PgUser, Path::new("/k/pgsql/bin"), "psql", Path::new("/k/var/run"), 55432, "me"),
            db: "knishio".into(),
            host: None,
        };
        let (p, a) = user.psql_stdin_argv("knishio");
        assert_eq!(p, "/k/pgsql/bin/psql");
        let mut want = sv(&["-h", "/k/var/run", "-p", "55432", "-U", "postgres"]);
        want.extend(sv(&tail));
        assert_eq!(a, want);
        assert!(user.is_local());
        let (p, a) = user.pg_dump_argv();
        assert_eq!(p, "/k/pgsql/bin/pg_dump");
        assert_eq!(a.last().map(String::as_str), Some("--no-acl"));
        assert_eq!(user.with_db("postgres").db_name(), "postgres");

        // System mode as root: setpriv to the cluster user's ids.
        let root = PsqlTransport::Bundle {
            argv_prefix: admin_prefix(&Caller::Root { uid: 998, gid: 997 }, bin, "psql", sock, 55432, "knishio-pg"),
            db: "knishio".into(),
            host: None,
        };
        let (p, a) = root.psql_stdin_argv("knishio");
        assert_eq!(p, "setpriv");
        let mut want = sv(&["--reuid=998", "--regid=997", "--init-groups", "--no-new-privs", "--", "/opt/knishio/current/pgsql/bin/psql"]);
        want.extend(sv(&conn));
        want.extend(sv(&tail));
        assert_eq!(a, want);

        // System mode as the operator: exactly the sudoers-pinned binary path.
        let op = PsqlTransport::Bundle {
            argv_prefix: admin_prefix(&Caller::Other, bin, "psql", sock, 55432, "knishio-pg"),
            db: "knishio".into(),
            host: None,
        };
        let (p, a) = op.psql_stdin_argv("knishio");
        assert_eq!(p, "sudo");
        let mut want = sv(&["-n", "-u", "knishio-pg", "/opt/knishio/current/pgsql/bin/psql"]);
        want.extend(sv(&conn));
        want.extend(sv(&tail));
        assert_eq!(a, want);
        let (p, a) = op.pg_dump_argv();
        assert_eq!(p, "sudo");
        assert_eq!(a[3], "/opt/knishio/current/pgsql/bin/pg_dump");

        // Over ssh: the system-mode command behind ssh, never prompting.
        let ssh = PsqlTransport::Bundle {
            argv_prefix: ssh_admin_prefix("ssh", "forge@h", 55432),
            db: "knishio".into(),
            host: Some("forge@h".into()),
        };
        let (p, a) = ssh.psql_stdin_argv("knishio");
        assert_eq!(p, "ssh");
        let mut want = sv(&["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "forge@h", "sudo", "-n", "-u", "knishio-pg", "/opt/knishio/current/pgsql/bin/psql"]);
        want.extend(sv(&conn));
        want.extend(sv(&tail));
        assert_eq!(a, want);
        assert!(!ssh.is_local());
        assert!(ssh.describe().contains("ssh://forge@h"));
    }

    /// The bundle is chosen before the Docker probe when the system state file exists
    /// (auto) or `transport = "bundle"`; never past the CLI-2 guard or over `direct`.
    #[test]
    fn resolve_prefers_bundle_when_state_file_exists() {
        fn no_probe() -> LocalCapabilities {
            panic!("the docker/sudo probe must not run when a bundle is selected")
        }
        let fake = || {
            Ok(PsqlTransport::Bundle {
                argv_prefix: vec!["/b/pgsql/bin/psql".into()],
                db: "knishio".into(),
                host: None,
            })
        };
        let mut cfg = Config::default();

        // auto + state file → Bundle, without probing Docker.
        let t = PsqlTransport::resolve_with_probes(&cfg, None, false, || true, fake, no_probe).unwrap();
        assert!(matches!(t, PsqlTransport::Bundle { host: None, .. }), "got {t:?}");

        // auto, no state file → the existing probe path.
        let t = PsqlTransport::resolve_with_probes(
            &cfg,
            None,
            false,
            || false,
            || panic!("bundle_local must not run"),
            || caps(true, true, false),
        )
        .unwrap();
        assert!(matches!(t, PsqlTransport::DockerExec { .. }), "got {t:?}");

        // Explicit transport = "bundle" without a system state file (user mode, kit).
        cfg.database.transport = DbTransport::Bundle;
        let t = PsqlTransport::resolve_with_probes(&cfg, None, false, || false, fake, no_probe).unwrap();
        assert!(matches!(t, PsqlTransport::Bundle { .. }), "got {t:?}");

        // Explicit direct wins over a present state file.
        cfg.database.transport = DbTransport::Direct;
        let t = PsqlTransport::resolve_with_probes(&cfg, None, false, || true, fake, no_probe).unwrap();
        assert!(matches!(t, PsqlTransport::Direct { .. }), "got {t:?}");

        // The CLI-2 guard still applies.
        cfg.database.transport = DbTransport::Auto;
        cfg.validator.url = "https://testnet.knish.io".into();
        assert!(PsqlTransport::resolve_with_probes(&cfg, None, false, || true, fake, no_probe).is_err());

        // --host with [deploy] bundle = true → the bundle over ssh, on the configured port.
        cfg.deploy.bundle = true;
        cfg.deploy.pg_port = Some(55433);
        let t = PsqlTransport::resolve_with_probes(&cfg, Some("forge@h"), false, || panic!("no local check"), fake, no_probe).unwrap();
        match &t {
            PsqlTransport::Bundle { argv_prefix, host, .. } => {
                assert_eq!(host.as_deref(), Some("forge@h"));
                assert!(argv_prefix.windows(2).any(|w| w == ["-p", "55433"]), "{argv_prefix:?}");
            }
            other => panic!("got {other:?}"),
        }
        // Without it, --host stays the legacy ssh transport.
        cfg.deploy.bundle = false;
        let t = PsqlTransport::resolve_with_probes(&cfg, Some("forge@h"), false, || false, fake, no_probe).unwrap();
        assert!(matches!(t, PsqlTransport::Ssh { .. }), "got {t:?}");
    }

    /// The direct transport runs plain psql/pg_dump (no sudo, no -U: libpq env names the
    /// role), and is local only when PGHOST is this machine.
    #[test]
    fn direct_transport_argv_and_locality() {
        let t = PsqlTransport::Direct { db: "knishio".into(), host: Some("127.0.0.1".into()) };
        let (p, a) = t.psql_stdin_argv("postgres");
        assert_eq!(p, "psql");
        assert!(a.windows(2).any(|w| w == ["-d", "postgres"]), "argv: {a:?}");
        assert_eq!(a.last().map(String::as_str), Some("-"));
        assert!(!a.iter().any(|s| s == "sudo"), "argv: {a:?}");

        let (p, a) = t.pg_dump_argv();
        assert_eq!(p, "pg_dump");
        assert!(!a.iter().any(|s| s == "-U"), "argv: {a:?}");
        assert_eq!(t.with_db("postgres").db_name(), "postgres");

        for local in [None, Some("/tmp/x"), Some("127.0.0.1"), Some("localhost"), Some("::1")] {
            assert!(direct_host_is_local(local), "{local:?} must be local");
        }
        assert!(!direct_host_is_local(Some("db.internal")));
        let remote = PsqlTransport::Direct { db: "d".into(), host: Some("db.internal".into()) };
        assert!(!remote.is_local());
        assert!(remote.describe().contains("direct://db.internal"));
    }
}
