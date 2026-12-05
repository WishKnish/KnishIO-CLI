//! `knishio bundle upgrade` (system mode, root): steps U1-U12 of the contract, a
//! port of the validator's `deploy/upgrade.sh` onto immutable releases under
//! `/opt/knishio/releases/<id>` and the `current` / `previous` symlinks.
//!
//! Root never runs code from the new bundle: `tar` and `--print-migrations` run
//! as `nobody`, `--check-config` runs as the service user in a sandboxed
//! transient unit, and the migrations run through `knishio-migrate.service`.

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use super::backup;
use super::layout::{Layout, Mode, OPT_ROOT};
use super::pg::{Pg, DB_NAME};
use super::proc::{self, RunAs};
use super::release::{self, HostFacts, Manifest, TempDir};
use super::run::{self, systemctl};
use super::state::{BundleState, DbKind};

/// First line of `knishio-validator --print-migrations`.
pub const MIGRATIONS_HEADER: &str = "# knishio-validator --print-migrations manifest v1";
/// Bytes a validator with `--migrate-only` carries (its flag anchor).
pub const MIGRATE_ONLY_ANCHOR: &[u8] = b"--migrate-only\0";
/// Readiness wait after the switch.
const READY_TIMEOUT: Duration = Duration::from_secs(120);
const NOTHING_CHANGED: &str = "Nothing was changed.";

/// `msg` ending in "Nothing was changed."
fn refuse(msg: impl std::fmt::Display) -> anyhow::Error {
    let msg = msg.to_string();
    if msg.ends_with(NOTHING_CHANGED) {
        anyhow::anyhow!(msg)
    } else if msg.ends_with('.') {
        anyhow::anyhow!("{msg} {NOTHING_CHANGED}")
    } else {
        anyhow::anyhow!("{msg}. {NOTHING_CHANGED}")
    }
}

/// Parse `--print-migrations` output: the header, then `<version> <96 hex>` lines.
pub fn parse_print_migrations(text: &str) -> Result<BTreeMap<i64, String>, String> {
    let mut lines = text.lines();
    if lines.next() != Some(MIGRATIONS_HEADER) {
        return Err("the new binary printed no --print-migrations manifest".to_string());
    }
    let mut out = BTreeMap::new();
    for line in lines.filter(|l| !l.trim().is_empty()) {
        let parsed = line.split_once(' ').and_then(|(v, sum)| {
            let ok = sum.len() == 96 && sum.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            v.parse::<i64>().ok().filter(|_| ok).map(|v| (v, sum.to_string()))
        });
        match parsed {
            Some((v, sum)) => {
                out.insert(v, sum);
            }
            None => return Err(format!("unexpected --print-migrations line: {line}")),
        }
    }
    Ok(out)
}

/// One row of `_sqlx_migrations`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    pub version: i64,
    pub checksum: String,
    pub success: bool,
}

/// Why a binary compiled with `compiled` would refuse a database holding `applied`.
pub fn migration_diff(applied: &[Applied], compiled: &BTreeMap<i64, String>) -> Vec<String> {
    let mut out = Vec::new();
    for a in applied {
        if !a.success {
            out.push(format!("migration {} is recorded as failed", a.version));
        } else {
            match compiled.get(&a.version) {
                None => out.push(format!(
                    "migration {} is applied in the database but missing from the new binary",
                    a.version
                )),
                Some(sum) if *sum != a.checksum => {
                    out.push(format!("migration {} was edited after it was applied", a.version))
                }
                Some(_) => {}
            }
        }
    }
    out
}

/// The `.down.sql` scripts that undo `applied_in_run` (newest first), from
/// `rollback_dir`; `Err(version)` names the first one without a script.
pub fn rollback_plan(applied_in_run: &[i64], rollback_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let names: Vec<String> = std::fs::read_dir(rollback_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    let mut versions = applied_in_run.to_vec();
    versions.sort_unstable_by(|a, b| b.cmp(a));
    versions.dedup();
    let mut plan = Vec::new();
    for v in versions {
        let prefix = format!("{v}_");
        let mut found: Vec<&String> = names
            .iter()
            .filter(|n| n.starts_with(&prefix) && n.ends_with(".down.sql"))
            .collect();
        found.sort();
        match found.first() {
            Some(name) => plan.push(rollback_dir.join(name.as_str())),
            None => return Err(v.to_string()),
        }
    }
    Ok(plan)
}

/// Whether the file at `path` contains `needle` (read in 1 MiB chunks).
pub fn file_contains(path: &Path, needle: &[u8]) -> Result<bool> {
    let mut file = release::open_regular(path)?;
    let mut buf = vec![0u8; (1 << 20) + needle.len()];
    let mut carry = 0usize;
    loop {
        let n = file.read(&mut buf[carry..])?;
        if n == 0 {
            return Ok(false);
        }
        let filled = carry + n;
        if buf[..filled].windows(needle.len()).any(|w| w == needle) {
            return Ok(true);
        }
        carry = needle.len().saturating_sub(1).min(filled);
        buf.copy_within(filled - carry..filled, 0);
    }
}

/// Paths of a system-mode install.
struct Paths {
    releases: PathBuf,
    current: PathBuf,
    previous: PathBuf,
    stage_root: PathBuf,
    lock: PathBuf,
}

impl Paths {
    fn new(layout: &Layout) -> Self {
        let opt = Path::new(OPT_ROOT);
        Paths {
            releases: layout.releases_dir.clone(),
            current: layout.release_root.clone(),
            previous: opt.join("previous"),
            stage_root: opt.join(".stage"),
            lock: opt.join(".upgrade.lock"),
        }
    }
}

/// Release id a symlink points at (`releases/<id>` → `<id>`).
fn link_id(link: &Path) -> Option<String> {
    let target = std::fs::read_link(link).ok()?;
    target.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// Atomically point `link` at `releases/<id>` (or remove it for `None`).
fn point(link: &Path, id: Option<&str>) -> Result<()> {
    match id {
        None => match std::fs::remove_file(link) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("cannot remove {}", link.display()))
            }
            _ => Ok(()),
        },
        Some(id) => {
            let name = link.file_name().context("link without a name")?.to_string_lossy();
            let tmp = link.with_file_name(format!(".{name}.tmp-{}", proc::random_hex(6)));
            std::os::unix::fs::symlink(Path::new("releases").join(id), &tmp)
                .with_context(|| format!("cannot create {}", tmp.display()))?;
            std::fs::rename(&tmp, link).with_context(|| {
                let _ = std::fs::remove_file(&tmp);
                format!("cannot replace {}", link.display())
            })
        }
    }
}

/// One upgrade at a time: a lock file holding our pid; a lock left by a dead
/// process is taken over.
struct Lock(PathBuf);

impl Lock {
    fn take(path: &Path) -> Result<Self> {
        use std::io::Write;
        for _ in 0..2 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut f) => {
                    writeln!(f, "{}", std::process::id())?;
                    return Ok(Lock(path.to_path_buf()));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let holder = std::fs::read_to_string(path)
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok());
                    match holder {
                        Some(pid) if proc::pid_alive(pid) => {
                            return Err(refuse(format!("another upgrade is running (pid {pid})")))
                        }
                        _ => {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
                Err(e) => return Err(e).with_context(|| format!("cannot create {}", path.display())),
            }
        }
        Err(refuse(format!("cannot take the upgrade lock {}", path.display())))
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// U1: root and a system-mode state file.
fn system_context() -> Result<(Layout, BundleState)> {
    if !proc::is_root() {
        return Err(refuse("knishio bundle upgrade must run as root"));
    }
    let layout = Layout::system();
    if !layout.state_file.exists() {
        return Err(refuse(format!(
            "{} not found: this host has no system-mode bundle (knishio bundle init --system)",
            layout.state_file.display()
        )));
    }
    let state = BundleState::load(&layout.state_file).map_err(|e| refuse(format!("{e:#}")))?;
    if state.mode != Mode::System {
        return Err(refuse(format!("{} is not a system-mode state file", layout.state_file.display())));
    }
    Ok((layout, state))
}

/// `_sqlx_migrations` rows (empty when the table does not exist yet).
async fn applied_migrations(pg: &Pg) -> Result<Vec<Applied>> {
    let has = pg
        .admin_sql(DB_NAME, "SELECT to_regclass('_sqlx_migrations') IS NOT NULL;\n", &[])
        .await?;
    if has.trim() != "t" {
        return Ok(Vec::new());
    }
    let out = pg
        .admin_sql(
            DB_NAME,
            "SELECT version || ' ' || encode(checksum, 'hex') || ' ' || success::text \
             FROM _sqlx_migrations ORDER BY version;\n",
            &[],
        )
        .await?;
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            match f.as_slice() {
                [v, sum, ok] => Ok(Applied {
                    version: v.parse().context("bad migration version")?,
                    checksum: sum.to_string(),
                    success: *ok == "true",
                }),
                _ => anyhow::bail!("unexpected _sqlx_migrations row"),
            }
        })
        .collect()
}

/// `<validator> --print-migrations` as `nobody`, cleared environment, 10 s limit.
async fn print_migrations(validator: &Path) -> Result<BTreeMap<i64, String>> {
    let mut cmd = proc::command(&RunAs::User("nobody".to_string()), validator, ["--print-migrations"])?;
    cmd.current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| refuse("--print-migrations did not finish within 10 s"))?
        .context("cannot run --print-migrations")?;
    parse_print_migrations(&String::from_utf8_lossy(&out.stdout)).map_err(refuse)
}

/// U4: refuse when `validator` would not start on this database.
async fn migration_parity(pg: &Pg, validator: &Path) -> Result<Vec<Applied>> {
    let compiled = print_migrations(validator).await?;
    let applied = applied_migrations(pg)
        .await
        .map_err(|e| refuse(format!("Migration pre-flight: cannot query the database ({e:#})")))?;
    let diff = migration_diff(&applied, &compiled);
    if !diff.is_empty() {
        for line in &diff {
            eprintln!("ERROR: {line}");
        }
        return Err(anyhow::anyhow!(
            "Refusing to upgrade: the new binary would not start on this database. Nothing was changed."
        ));
    }
    println!(
        ">> Migration pre-flight OK ({} applied, {} in the new binary).",
        applied.len(),
        compiled.len()
    );
    Ok(applied)
}

/// U6: `--check-config` of the new validator against the service environment.
async fn config_preflight(layout: &Layout, validator: &Path) -> Result<()> {
    let env_prop = format!("EnvironmentFile={}", layout.env_file.display());
    let mut cmd = proc::command(
        &RunAs::Current,
        "systemd-run",
        [
            "--quiet",
            "--wait",
            "--pipe",
            "--collect",
            "-p",
            "User=knishio",
            "-p",
            "Group=knishio",
            "-p",
            env_prop.as_str(),
            "-p",
            "NoNewPrivileges=yes",
            "-p",
            "ProtectSystem=strict",
            "-p",
            "PrivateNetwork=yes",
            "-p",
            "RuntimeMaxSec=15",
            "-p",
            "WorkingDirectory=/",
        ],
    )?;
    let out = cmd
        .arg(validator)
        .arg("--check-config")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| refuse(format!("Config pre-flight could not run ({e})")))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    match out.status.code() {
        Some(0) => {
            for line in text.lines().filter(|l| l.starts_with("WARNING:")) {
                eprintln!("{line}");
            }
            println!(">> Config pre-flight OK ({} validated by the new binary).", layout.env_file.display());
            Ok(())
        }
        Some(2) => {
            eprint!("{text}");
            Err(anyhow::anyhow!(
                "Config pre-flight FAILED (exit 2): the new binary refused {}. Nothing was changed.",
                layout.env_file.display()
            ))
        }
        code => {
            eprint!("{text}");
            Err(anyhow::anyhow!(
                "Config pre-flight could not run (exit {}). Nothing was changed.",
                code.map(|c| c.to_string()).unwrap_or_else(|| "signal".to_string())
            ))
        }
    }
}

/// U2/U3: unpack and verify. Returns the manifest, the verified top-level
/// directory and the guard of the stage holding it.
async fn stage_tarball(paths: &Paths, tarball: &Path, host: &HostFacts) -> Result<(Manifest, PathBuf, TempDir)> {
    proc::ensure_dir(&paths.stage_root, 0o711, Some((0, 0)))?;
    let stage = TempDir::new(paths.stage_root.join(proc::random_hex(8)));
    release::extract_untrusted(tarball, stage.path(), true)
        .await
        .map_err(|e| refuse(format!("{e:#}")))?;
    let (manifest, top) = release::verify_stage(stage.path(), Some(host)).map_err(|e| refuse(format!("{e:#}")))?;
    Ok((manifest, top, stage))
}

/// U3: copy a verified tree into a hidden directory under `releases/`.
fn ingest_partial(paths: &Paths, top: &Path, manifest: &Manifest) -> Result<TempDir> {
    proc::ensure_dir(&paths.releases, 0o755, Some((0, 0)))?;
    let dest = TempDir::new(paths.releases.join(format!(".partial-{}", proc::random_hex(8))));
    release::ingest(top, manifest, dest.path()).map_err(|e| refuse(format!("{e:#}")))?;
    Ok(dest)
}

/// Stop the validator (and PostgreSQL when `restart_pg`), point the links, start
/// PostgreSQL again. A bundled cluster is restarted on every switch: the postmaster
/// resolves its own path to `releases/<id>`, and its backends load `$libdir`
/// (plpgsql, vector, uuid-ossp) and `share/` from there, so a postmaster left on a
/// release that is later pruned breaks every new session.
async fn switch(paths: &Paths, current: &str, previous: Option<&str>, restart_pg: bool) -> Result<()> {
    if restart_pg {
        systemctl(&["stop", "knishio-postgres"]).await?;
    }
    point(&paths.previous, previous)?;
    point(&paths.current, Some(current))?;
    if restart_pg {
        // A release whose PostgreSQL failed to start leaves the unit failed (and
        // possibly start-limited); switching back must still be able to start it.
        systemctl(&["reset-failed", "knishio-postgres"]).await.ok();
        systemctl(&["start", "knishio-postgres"]).await?;
    }
    Ok(())
}

async fn start_validator_ready(state: &BundleState, commit: &str) -> Result<serde_json::Value> {
    systemctl(&["reset-failed", "knishio-validator"]).await.ok();
    systemctl(&["start", "knishio-validator"]).await?;
    run::wait_ready(&state.http_host, state.http_port, READY_TIMEOUT, Some(commit), || None).await
}

/// `knishio bundle upgrade [--check] [--skip-backup] <tarball>` / `--rollback`.
pub async fn upgrade(tarball: Option<&Path>, check: bool, skip_backup: bool, rollback: bool) -> Result<()> {
    let (layout, state) = system_context()?;
    let paths = Paths::new(&layout);
    let _lock = Lock::take(&paths.lock)?;
    if rollback {
        return roll_back_to_previous(&layout, &state, &paths).await;
    }
    let tarball = tarball.context("a bundle tarball is required")?;
    let host = HostFacts::detect().map_err(|e| refuse(format!("{e:#}")))?;

    // U2-U3.
    let (manifest, top, stage) = stage_tarball(&paths, tarball, &host).await?;
    let new_id = manifest.release_id.clone();
    let old_id = link_id(&paths.current).ok_or_else(|| refuse(format!("{} is missing", paths.current.display())))?;
    let old_previous = link_id(&paths.previous);
    if new_id == old_id {
        println!("already current: {new_id}");
        return Ok(());
    }
    let old_manifest = Manifest::load(&paths.current).map_err(|e| refuse(format!("{e:#}")))?;
    if state.db == DbKind::Bundled && manifest.postgres.major != old_manifest.postgres.major {
        return Err(refuse(format!(
            "the bundle carries PostgreSQL {} but the cluster runs major {}; a major upgrade needs a dump and restore",
            manifest.postgres.version, old_manifest.postgres.major
        )));
    }
    let mut partial = ingest_partial(&paths, &top, &manifest)?;
    drop(stage);
    let new_validator = partial.path().join("bin").join(&state.validator_bin);

    // U4: migration parity with the database (queried with the current release's psql).
    let pg = Pg::new(&layout, &state, &paths.current)?;
    let before = migration_parity(&pg, &new_validator).await?;

    // U5.
    if !file_contains(&new_validator, MIGRATE_ONLY_ANCHOR).map_err(|e| refuse(format!("{e:#}")))? {
        return Err(refuse("the new binary predates --migrate-only."));
    }

    // U6.
    config_preflight(&layout, &new_validator).await?;

    if check {
        println!("CHECK-OK {new_id}");
        return Ok(());
    }

    // U7: backup with the current release's pg_dump.
    let backup = if skip_backup {
        println!(">> Skipping the database backup (--skip-backup).");
        None
    } else {
        println!(">> Backing up the database...");
        let (path, _) = backup::backup_now(&layout, &state, &paths.current, None)
            .await
            .map_err(|e| refuse(format!("{e:#}")))?;
        println!(">> Backup: {}", path.display());
        Some(path)
    };

    // Move the verified copy into place under its id.
    let dest = paths.releases.join(&new_id);
    if std::fs::symlink_metadata(&dest).is_ok() {
        std::fs::remove_dir_all(&dest).with_context(|| format!("cannot replace {}", dest.display()))?;
    }
    std::fs::rename(partial.path(), &dest).with_context(|| format!("cannot create {}", dest.display()))?;
    partial.keep();

    let before_versions: BTreeSet<i64> = before.iter().map(|a| a.version).collect();
    let restart_pg = state.db == DbKind::Bundled;
    let ctx = Rollback {
        layout: &layout,
        state: &state,
        paths: &paths,
        before: &before_versions,
        old_id: &old_id,
        old_previous: old_previous.as_deref(),
        old_commit: &old_manifest.validator.commit,
        new_id: &new_id,
        restart_pg,
        backup: backup.as_deref(),
    };

    // U8.
    println!(">> Switching to {new_id}...");
    let switched = async {
        systemctl(&["stop", "knishio-validator"]).await?;
        switch(&paths, &new_id, Some(&old_id), restart_pg).await
    }
    .await;
    if let Err(e) = switched {
        eprintln!("ERROR: switching releases failed: {e:#}");
        return Err(ctx.run("knishio-postgres", false).await);
    }

    // U9.
    println!(">> Running migrations (knishio-migrate)...");
    systemctl(&["reset-failed", "knishio-migrate"]).await.ok();
    if let Err(e) = systemctl(&["start", "knishio-migrate"]).await {
        eprintln!("ERROR: migrations failed: {e:#}. journalctl -u knishio-migrate");
        return Err(ctx.run("knishio-migrate", true).await);
    }

    // U10.
    println!(">> Starting knishio-validator; waiting up to {}s for readiness...", READY_TIMEOUT.as_secs());
    let body = match start_validator_ready(&state, &manifest.validator.commit).await {
        Ok(b) => b,
        Err(e) => {
            eprintln!("ERROR: {e:#}");
            return Err(ctx.run("knishio-validator", true).await);
        }
    };
    println!("{}", run::ready_line(&body, &new_id));

    // U11.
    prune_releases(&paths, &[new_id.as_str(), old_id.as_str()]);
    println!("Upgrade complete — {new_id} is ready. Previous release kept: {old_id}.");
    if let Ok(admin) = release::shake256_file(&layout.admin_cli) {
        if admin != manifest.cli.shake256 {
            println!(
                "NOTE: the admin CLI differs from this bundle's; as root: install -m 755 -o root -g root /opt/knishio/current/bin/knishio /usr/local/bin/knishio"
            );
        }
    }
    Ok(())
}

/// Delete every release directory except `keep`.
fn prune_releases(paths: &Paths, keep: &[&str]) {
    let Ok(rd) = std::fs::read_dir(&paths.releases) else {
        return;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep.contains(&name.as_str()) {
            continue;
        }
        if let Err(e) = std::fs::remove_dir_all(entry.path()) {
            eprintln!("WARN cannot delete {}: {e}", entry.path().display());
        }
    }
}

/// What U12 needs to undo a failed upgrade.
struct Rollback<'a> {
    layout: &'a Layout,
    state: &'a BundleState,
    paths: &'a Paths,
    before: &'a BTreeSet<i64>,
    old_id: &'a str,
    old_previous: Option<&'a str>,
    old_commit: &'a str,
    new_id: &'a str,
    restart_pg: bool,
    backup: Option<&'a Path>,
}

impl Rollback<'_> {
    /// The database still holds a migration this run applied. Point the links back
    /// at the old release (the backup matches its schema) and leave the validator
    /// stopped, so the printed restore starts the old binary.
    async fn incomplete(&self, what: &str) -> anyhow::Error {
        let backup = self
            .backup
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<your backup>".to_string());
        let links = match switch(self.paths, self.old_id, self.old_previous, self.restart_pg).await {
            Ok(()) => format!("current points back to {}", self.old_id),
            Err(e) => {
                eprintln!("ERROR: cannot point current back to {}: {e:#}", self.old_id);
                format!("current still points to {}", self.new_id)
            }
        };
        anyhow::anyhow!(
            "ROLLBACK INCOMPLETE: {what} has no rollback script (or it failed); {links} and knishio-validator is stopped. Restore with: knishio bundle restore {backup} --yes"
        )
    }

    /// U12. Always returns the error to exit with. `unit` names the journal to read.
    /// `migrations_ran` is false when the switch itself failed (for example the new
    /// release's PostgreSQL did not start): knishio-migrate never ran, so there is
    /// nothing to undo and the database need not be reachable.
    async fn run(&self, unit: &str, migrations_ran: bool) -> anyhow::Error {
        eprintln!(">> AUTO-ROLLING BACK to {} (journalctl -u {unit})", self.old_id);
        if let Err(e) = systemctl(&["stop", "knishio-validator"]).await {
            eprintln!("ERROR: cannot stop knishio-validator: {e:#}");
        }
        if migrations_ran {
            if let Err(e) = self.undo_migrations().await {
                return e;
            }
        }
        let restored = async {
            switch(self.paths, self.old_id, self.old_previous, self.restart_pg).await?;
            start_validator_ready(self.state, self.old_commit).await
        }
        .await;
        match restored {
            Ok(_) => {
                if self.old_previous != Some(self.new_id) {
                    let _ = std::fs::remove_dir_all(self.paths.releases.join(self.new_id));
                }
                anyhow::anyhow!("Upgrade failed and was rolled back to {}.", self.old_id)
            }
            Err(e) => {
                eprintln!("ERROR: {e:#}");
                anyhow::anyhow!("Upgrade failed AND rollback failed — manual intervention required.")
            }
        }
    }

    /// Run the new release's `.down.sql` for each migration this run applied, newest
    /// first. `Err` is the `ROLLBACK INCOMPLETE` error to exit with.
    async fn undo_migrations(&self) -> Result<(), anyhow::Error> {
        let pg = match Pg::new(self.layout, self.state, &self.paths.current) {
            Ok(pg) => pg,
            Err(e) => return Err(self.incomplete(&format!("the database ({e:#})")).await),
        };
        let now = match applied_migrations(&pg).await {
            Ok(a) => a,
            Err(e) => {
                eprintln!("ERROR: cannot read _sqlx_migrations: {e:#}");
                return Err(self.incomplete("the migration state").await);
            }
        };
        let in_run: Vec<i64> = now
            .iter()
            .map(|a| a.version)
            .filter(|v| !self.before.contains(v))
            .collect();
        let rollback_dir = self.paths.releases.join(self.new_id).join("share").join("rollback");
        let plan = match rollback_plan(&in_run, &rollback_dir) {
            Ok(p) => p,
            Err(v) => return Err(self.incomplete(&format!("migration {v}")).await),
        };
        for script in &plan {
            println!(">> Running {}", script.display());
            let sql = match std::fs::read_to_string(script) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("ERROR: cannot read {}: {e}", script.display());
                    return Err(self.incomplete(&format!("migration {}", script_version(script))).await);
                }
            };
            if let Err(e) = pg.admin_sql(DB_NAME, &sql, &[]).await {
                eprintln!("ERROR: {e:#}");
                return Err(self.incomplete(&format!("migration {}", script_version(script))).await);
            }
        }
        Ok(())
    }
}

fn script_version(script: &Path) -> String {
    script
        .file_name()
        .map(|n| n.to_string_lossy().split('_').next().unwrap_or("?").to_string())
        .unwrap_or_else(|| "?".to_string())
}

/// `--rollback`: switch `current` and `previous` when the previous release would
/// start on this database.
async fn roll_back_to_previous(layout: &Layout, state: &BundleState, paths: &Paths) -> Result<()> {
    let cur = link_id(&paths.current).ok_or_else(|| refuse(format!("{} is missing", paths.current.display())))?;
    let prev = link_id(&paths.previous).ok_or_else(|| refuse("there is no previous release to roll back to"))?;
    let prev_root = paths.releases.join(&prev);
    let prev_manifest = Manifest::load(&prev_root).map_err(|e| refuse(format!("{e:#}")))?;

    let pg = Pg::new(layout, state, &paths.current)?;
    let compiled = print_migrations(&prev_root.join("bin").join(&state.validator_bin)).await?;
    let applied = applied_migrations(&pg)
        .await
        .map_err(|e| refuse(format!("Migration pre-flight: cannot query the database ({e:#})")))?;
    let diff = migration_diff(&applied, &compiled);
    if !diff.is_empty() {
        for line in &diff {
            eprintln!("ERROR: {line}");
        }
        let extra: Vec<i64> = applied
            .iter()
            .filter(|a| !compiled.contains_key(&a.version))
            .map(|a| a.version)
            .collect();
        let scripts = match rollback_plan(&extra, &paths.current.join("share").join("rollback")) {
            Ok(p) if !p.is_empty() => p.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", "),
            Ok(_) => "(none; the difference is not a newer migration)".to_string(),
            Err(v) => format!("(migration {v} has no rollback script)"),
        };
        return Err(refuse(format!(
            "Refusing to roll back: {prev} would not start on this database. Run these as the database admin first, newest first: {scripts}"
        )));
    }
    let restart_pg = state.db == DbKind::Bundled;
    println!(">> Rolling back {cur} -> {prev}...");
    systemctl(&["stop", "knishio-validator"]).await?;
    switch(paths, &prev, Some(&cur), restart_pg).await?;
    let body = start_validator_ready(state, &prev_manifest.validator.commit).await?;
    println!("{}", run::ready_line(&body, &prev));
    println!("Rolled back to {prev}. Previous release is now {cur}.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sum(c: char) -> String {
        c.to_string().repeat(96)
    }

    #[test]
    fn migration_diff_lines() {
        let compiled: BTreeMap<i64, String> = [(1, sum('a')), (2, sum('b')), (3, sum('c'))].into_iter().collect();
        let ok = |v, s: String| Applied { version: v, checksum: s, success: true };
        // Fewer applied than compiled: the new binary migrates forward.
        assert!(migration_diff(&[ok(1, sum('a')), ok(2, sum('b'))], &compiled).is_empty());
        assert!(migration_diff(&[], &compiled).is_empty());
        let applied = vec![
            ok(1, sum('a')),
            ok(2, sum('f')),
            Applied { version: 3, checksum: sum('c'), success: false },
            ok(4, sum('d')),
        ];
        assert_eq!(
            migration_diff(&applied, &compiled),
            vec![
                "migration 2 was edited after it was applied",
                "migration 3 is recorded as failed",
                "migration 4 is applied in the database but missing from the new binary",
            ]
        );

        let text = format!("{MIGRATIONS_HEADER}\n1 {}\n2 {}\n", sum('a'), sum('b'));
        assert_eq!(parse_print_migrations(&text).unwrap().len(), 2);
        assert!(parse_print_migrations("1 abc\n").is_err(), "a missing header is refused");
        assert!(parse_print_migrations(&format!("{MIGRATIONS_HEADER}\n1 {}\n", "A".repeat(96))).is_err());
        assert!(parse_print_migrations(&format!("{MIGRATIONS_HEADER}\nx {}\n", sum('a'))).is_err());
    }

    #[test]
    fn rollback_plan_requires_every_down_script() {
        let dir = crate::bundle::release::tests::scratch("rollback");
        for name in ["20261204000001_audit.down.sql", "20261203000001_osmosis.down.sql", "README.txt"] {
            std::fs::write(dir.join(name), b"--").unwrap();
        }
        let plan = rollback_plan(&[20261203000001, 20261204000001], &dir).unwrap();
        assert_eq!(
            plan,
            vec![dir.join("20261204000001_audit.down.sql"), dir.join("20261203000001_osmosis.down.sql")],
            "newest first"
        );
        assert_eq!(rollback_plan(&[], &dir).unwrap(), Vec::<PathBuf>::new());
        assert_eq!(rollback_plan(&[20261204000001, 29990101000000], &dir), Err("29990101000000".to_string()));
        // A prefix of another version does not count as its script.
        assert_eq!(rollback_plan(&[2026120400000], &dir), Err("2026120400000".to_string()));
        assert_eq!(rollback_plan(&[1], &dir.join("missing")), Err("1".to_string()));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn migrate_only_anchor_across_chunks() {
        let dir = crate::bundle::release::tests::scratch("anchor");
        let mut bytes = vec![b'x'; (1 << 20) - 5];
        bytes.extend_from_slice(MIGRATE_ONLY_ANCHOR);
        bytes.extend_from_slice(b"tail");
        std::fs::write(dir.join("with"), &bytes).unwrap();
        assert!(file_contains(&dir.join("with"), MIGRATE_ONLY_ANCHOR).unwrap());
        std::fs::write(dir.join("without"), b"--migrate-only without the NUL").unwrap();
        assert!(!file_contains(&dir.join("without"), MIGRATE_ONLY_ANCHOR).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refusals_end_with_nothing_changed() {
        assert_eq!(refuse("x").to_string(), "x. Nothing was changed.");
        assert_eq!(refuse("x.").to_string(), "x. Nothing was changed.");
        assert_eq!(refuse("x. Nothing was changed.").to_string(), "x. Nothing was changed.");
    }
}
