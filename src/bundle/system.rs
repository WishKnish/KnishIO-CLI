//! `knishio bundle init --system`: install a bundle on a systemd host as root.
//!
//! Lays out the system-mode files of the modes table (OS users, directories,
//! `/opt/knishio/releases/<id>` + `current`, `/etc/knishio`), installs the admin
//! CLI and the health monitor, provisions the bundled database (or checks the
//! external one) and runs the migrations through CliCore's
//! [`init::provision_and_migrate`], then hands the cluster and the validator to
//! systemd units, writes the pinned sudoers grant and the deploy key, and waits
//! for readiness.

use anyhow::{Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::init::{self, InitOpts};
use super::layout::{Layout, Mode, OPT_ROOT};
use super::pg::{Pg, SYSTEM_PG_OS_USER};
use super::proc::{self, RunAs};
use super::receive::{ADMIN_CLI, INCOMING_DIR, INCOMING_TARBALL};
use super::release::{self, HostFacts, Manifest, TempDir};
use super::run;
use super::state::{BundleState, DbKind, STATE_FORMAT};

/// First line of every file `knishio bundle` owns.
pub const MANAGED_MARKER: &str = "# managed-by: knishio bundle";
/// The validator's OS account.
pub const VALIDATOR_OS_USER: &str = "knishio";
/// The account of the CI deploy key.
pub const DEPLOY_OS_USER: &str = "knishio-deploy";
pub const DEPLOY_HOME: &str = "/var/lib/knishio-deploy";
pub const SUDOERS_FILE: &str = "/etc/sudoers.d/knishio-bundle";
pub const HEALTH_MONITOR: &str = "/usr/local/bin/health-monitor.sh";
const UNIT_DIR: &str = "/etc/systemd/system";
/// Files whose presence without [`MANAGED_MARKER`] means a legacy install.
const LEGACY_FILES: [&str; 3] = [
    "/etc/knishio/knishio.env",
    "/etc/knishio/.env",
    "/etc/systemd/system/knishio-validator.service",
];
const READY_TIMEOUT: Duration = Duration::from_secs(180);

/// `/etc/sudoers.d/knishio-bundle`: the deploy account may run exactly the three
/// upgrade commands as root; `operator` may run the current release's psql and
/// pg_dump as the cluster's OS user.
pub fn sudoers_content(operator: Option<&str>) -> String {
    let mut s = format!(
        "{MANAGED_MARKER}\n\
         {DEPLOY_OS_USER} ALL=(root) NOPASSWD: {ADMIN_CLI} bundle upgrade {INCOMING_TARBALL}\n\
         {DEPLOY_OS_USER} ALL=(root) NOPASSWD: {ADMIN_CLI} bundle upgrade --check {INCOMING_TARBALL}\n\
         {DEPLOY_OS_USER} ALL=(root) NOPASSWD: {ADMIN_CLI} bundle upgrade --rollback\n"
    );
    if let Some(u) = operator {
        s.push_str(&format!(
            "{u} ALL=({SYSTEM_PG_OS_USER}) NOPASSWD: {OPT_ROOT}/current/pgsql/bin/psql, {OPT_ROOT}/current/pgsql/bin/pg_dump\n"
        ));
    }
    s
}

/// One `Environment="KEY=VALUE"` line, quoted for systemd (spaces kept, `%`
/// specifiers disabled). The value must be a single line.
fn systemd_env_line(key: &str, value: &str) -> Result<String> {
    if value.chars().any(char::is_control) {
        anyhow::bail!("{key} must be a single line");
    }
    let v = value.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%");
    Ok(format!("Environment=\"{key}={v}\"\n"))
}

/// The unit files of a system-mode install: `(file name, content)`.
pub fn render_units(state: &BundleState, opts: &InitOpts) -> Result<Vec<(String, String)>> {
    let bundled = state.db == DbKind::Bundled;
    let (after, wants) = if bundled {
        ("network-online.target knishio-postgres.service", "network-online.target knishio-postgres.service")
    } else {
        ("network-online.target", "network-online.target")
    };
    let mut alert = String::new();
    if let Some(cmd) = opts.alert_cmd.as_deref().filter(|c| !c.trim().is_empty()) {
        alert.push_str(&systemd_env_line("ALERT_CMD", cmd)?);
    }
    if let Some(url) = opts.ping_url.as_deref().filter(|u| !u.trim().is_empty()) {
        alert.push_str(&systemd_env_line("PING_URL", url)?);
    }
    let readyz = format!("{}/readyz", run::base_url(&state.http_host, state.http_port));
    let render = crate::deploy::render;
    let mut units = Vec::new();
    if bundled {
        units.push((
            "knishio-postgres.service".to_string(),
            render(include_str!("templates/knishio-postgres.service"), &[])?,
        ));
    }
    units.push((
        "knishio-validator.service".to_string(),
        render(
            include_str!("templates/knishio-validator.service"),
            &[("AFTER", after), ("WANTS", wants), ("VALIDATOR_BIN", &state.validator_bin)],
        )?,
    ));
    units.push((
        "knishio-migrate.service".to_string(),
        render(
            include_str!("templates/knishio-migrate.service"),
            &[
                ("AFTER", "network-online.target knishio-postgres.service"),
                ("VALIDATOR_BIN", &state.validator_bin),
            ],
        )?,
    ));
    units.push((
        "knishio-health.service".to_string(),
        render(
            include_str!("templates/knishio-health.service"),
            &[("READYZ_URL", &readyz), ("HEALTH_ALERT_ENV", &alert)],
        )?,
    ));
    units.push((
        "knishio-health.timer".to_string(),
        render(include_str!("templates/knishio-health.timer"), &[])?,
    ));
    units.push((
        "knishio-backup.service".to_string(),
        render(include_str!("templates/knishio-backup.service"), &[("AFTER", after)])?,
    ));
    units.push((
        "knishio-backup.timer".to_string(),
        render(include_str!("templates/knishio-backup.timer"), &[])?,
    ));
    Ok(units)
}

/// An `authorized_keys` key: `<type> <base64> [comment]` on one line, no options.
pub fn parse_deploy_key(text: &str) -> Result<String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    let [line] = lines.as_slice() else {
        anyhow::bail!("--deploy-key-file must hold exactly one public key");
    };
    if line.chars().any(char::is_control) {
        anyhow::bail!("--deploy-key-file: the key line holds control characters");
    }
    let mut fields = line.split_whitespace();
    let kind = fields.next().unwrap_or("");
    let blob = fields.next().unwrap_or("");
    let known = matches!(
        kind,
        "ssh-ed25519"
            | "ssh-rsa"
            | "ecdsa-sha2-nistp256"
            | "ecdsa-sha2-nistp384"
            | "ecdsa-sha2-nistp521"
            | "sk-ssh-ed25519@openssh.com"
            | "sk-ecdsa-sha2-nistp256@openssh.com"
    );
    let base64 = !blob.is_empty() && blob.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='));
    if !known || !base64 {
        anyhow::bail!("--deploy-key-file must hold a public key line `<type> <base64> [comment]` without options");
    }
    Ok(line.to_string())
}

/// `authorized_keys` of the deploy account: the key may only run `bundle receive`.
pub fn authorized_keys_content(key: &str) -> String {
    format!("restrict,command=\"{ADMIN_CLI} bundle receive\" {key}\n")
}

fn valid_account_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase() || c == '_')
        && name.len() <= 32
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn has_marker(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| t.lines().next().map(|l| l.trim() == MANAGED_MARKER))
        .unwrap_or(false)
}

/// Refusals before anything is changed.
fn refuse_existing(layout: &Layout, db: DbKind) -> Result<()> {
    if std::fs::symlink_metadata(&layout.state_file).is_ok() {
        anyhow::bail!(
            "refusing: {} already exists; this host is already initialized",
            layout.state_file.display()
        );
    }
    for p in LEGACY_FILES {
        if std::fs::symlink_metadata(p).is_ok() && !has_marker(Path::new(p)) {
            anyhow::bail!(
                "refusing: {p} belongs to a legacy install; move it aside first (deploy/BUNDLE-DEPLOYMENT.md, \"Migrating a legacy host\")"
            );
        }
    }
    if db == DbKind::Bundled && std::fs::symlink_metadata(&layout.pgdata).is_ok() {
        anyhow::bail!("refusing: {} already exists", layout.pgdata.display());
    }
    Ok(())
}

async fn run_checked(program: &str, args: &[&str]) -> Result<()> {
    let out = proc::command(&RunAs::Current, program, args)?
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .with_context(|| format!("cannot run {program}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "{program} {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Create a system account unless it exists (`--user-group`, or the existing
/// group of the same name).
async fn ensure_user(name: &str, home: Option<&str>, shell: &str) -> Result<()> {
    if proc::lookup_user(name).is_ok() {
        return Ok(());
    }
    let mut args = vec!["--system"];
    if proc::lookup_group(name).is_ok() {
        args.extend(["-g", name]);
    } else {
        args.push("--user-group");
    }
    if let Some(h) = home {
        args.extend(["--home-dir", h]);
    }
    args.extend(["--no-create-home", "--shell", shell, name]);
    run_checked("useradd", &args).await?;
    println!(">> created system user {name}");
    Ok(())
}

/// Copy `src` to `dst` through a temporary file in `dst`'s directory, root-owned
/// with `mode`, then rename into place.
fn install_copy(src: &Path, dst: &Path, mode: u32) -> Result<()> {
    let name = dst.file_name().context("destination without a name")?.to_string_lossy();
    let tmp = dst.with_file_name(format!(".{name}.tmp-{}", proc::random_hex(6)));
    let result = (|| -> Result<()> {
        let mut input = release::open_regular(src)?;
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("cannot create {}", tmp.display()))?;
        std::io::copy(&mut input, &mut output).with_context(|| format!("cannot copy {}", src.display()))?;
        output.set_permissions(std::fs::Permissions::from_mode(mode))?;
        std::os::unix::fs::fchown(&output, Some(0), Some(0))?;
        output.sync_all()?;
        std::fs::rename(&tmp, dst).with_context(|| format!("cannot install {}", dst.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Unpack, verify and copy the bundle into `/opt/knishio/releases/<id>`, then
/// point `current` at it.
async fn install_release(tarball: &Path, host: &HostFacts) -> Result<Manifest> {
    let opt = Path::new(OPT_ROOT);
    let releases = opt.join("releases");
    proc::ensure_dir(opt, 0o755, Some((0, 0)))?;
    proc::ensure_dir(&releases, 0o755, Some((0, 0)))?;
    proc::ensure_dir(&opt.join(".stage"), 0o711, Some((0, 0)))?;
    let stage = TempDir::new(opt.join(".stage").join(proc::random_hex(8)));
    release::extract_untrusted(tarball, stage.path(), true).await?;
    let (manifest, top) = release::verify_stage(stage.path(), Some(host))?;
    let dest = releases.join(&manifest.release_id);
    if std::fs::symlink_metadata(&dest).is_ok() {
        std::fs::remove_dir_all(&dest).with_context(|| format!("cannot replace {}", dest.display()))?;
    }
    let mut partial = TempDir::new(releases.join(format!(".partial-{}", proc::random_hex(8))));
    release::ingest(&top, &manifest, partial.path())?;
    std::fs::rename(partial.path(), &dest).with_context(|| format!("cannot create {}", dest.display()))?;
    partial.keep();
    let link = opt.join("current");
    let tmp = opt.join(format!(".current.tmp-{}", proc::random_hex(6)));
    std::os::unix::fs::symlink(Path::new("releases").join(&manifest.release_id), &tmp)?;
    std::fs::rename(&tmp, &link).with_context(|| format!("cannot point {}", link.display()))?;
    println!(">> installed release {} in {}", manifest.release_id, dest.display());
    Ok(manifest)
}

/// Install the bundle's `bin/knishio` as `/usr/local/bin/knishio` unless that is
/// the running binary; note when the two differ.
fn install_admin_cli(release_root: &Path, manifest: &Manifest) -> Result<()> {
    let admin = Path::new(ADMIN_CLI);
    let running = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    let installed = admin.canonicalize().ok();
    if running.is_some() && running == installed {
        if release::shake256_file(admin)? != manifest.cli.shake256 {
            println!(
                "NOTE: the admin CLI differs from this bundle's; as root: install -m 755 -o root -g root /opt/knishio/current/bin/knishio /usr/local/bin/knishio"
            );
        }
        return Ok(());
    }
    install_copy(&release_root.join("bin").join("knishio"), admin, 0o755)?;
    println!(">> installed {ADMIN_CLI} from the bundle");
    Ok(())
}

fn write_root_file(path: &Path, content: &str, mode: u32) -> Result<()> {
    proc::write_private_owned(path, content.as_bytes(), mode, Some((0, 0)))
}

/// The sudoers drop-in, checked with `visudo -cf` before it takes effect.
async fn install_sudoers(operator: Option<&str>) -> Result<()> {
    let dir = Path::new("/etc/sudoers.d");
    if !dir.is_dir() {
        anyhow::bail!("/etc/sudoers.d is missing: install sudo first");
    }
    // A name with a dot is ignored by sudo until it is renamed.
    let staged = dir.join(".knishio-bundle.new");
    write_root_file(&staged, &sudoers_content(operator), 0o440)?;
    let checked = run_checked("visudo", &["-cf", &staged.to_string_lossy()]).await;
    if let Err(e) = checked {
        let _ = std::fs::remove_file(&staged);
        return Err(e.context("the sudoers drop-in did not pass visudo -cf"));
    }
    std::fs::rename(&staged, SUDOERS_FILE).with_context(|| format!("cannot install {SUDOERS_FILE}"))
}

/// `knishio bundle init --system`.
pub async fn init_system(opts: &InitOpts) -> Result<()> {
    if opts.state_dir.is_some() {
        anyhow::bail!("--state-dir is a user-mode flag; system mode keeps its state in /etc/knishio");
    }
    if opts.no_start {
        anyhow::bail!("--no-start is only valid in user mode");
    }
    let tarball = opts.from.as_deref().context("--system needs --from <tarball>")?;
    init::validate_flags(opts, Mode::System)?;
    if let Some(op) = &opts.operator_user {
        if !valid_account_name(op) {
            anyhow::bail!("--operator-user {op:?} is not a valid account name");
        }
    }
    let deploy_key = match &opts.deploy_key_file {
        Some(p) => Some(parse_deploy_key(
            &std::fs::read_to_string(p).with_context(|| format!("cannot read {}", p.display()))?,
        )?),
        None => None,
    };
    if !proc::is_root() {
        anyhow::bail!("system mode: run as root");
    }
    if !Path::new("/run/systemd/system").is_dir() {
        anyhow::bail!("system mode needs systemd as the init system (/run/systemd/system is missing)");
    }
    if let Some(op) = &opts.operator_user {
        proc::lookup_user(op).with_context(|| format!("--operator-user {op}: no such account"))?;
    }
    let layout = Layout::system();
    let db = opts.db_kind();
    refuse_existing(&layout, db)?;
    let host = HostFacts::detect()?;
    // Verify and install the release before creating any account or directory, so a
    // refused bundle (wrong arch, bad digest, …) leaves the host as it was apart from
    // /opt/knishio.
    let manifest = install_release(tarball, &host).await?;

    // OS users.
    let nologin = "/usr/sbin/nologin";
    for name in [VALIDATOR_OS_USER, super::pg::MIGRATE_OS_USER, SYSTEM_PG_OS_USER] {
        ensure_user(name, None, nologin).await?;
    }
    ensure_user(DEPLOY_OS_USER, Some(DEPLOY_HOME), "/bin/sh").await?;
    let knishio = proc::lookup_user(VALIDATOR_OS_USER)?;
    let pg_user = proc::lookup_user(SYSTEM_PG_OS_USER)?;
    let deploy = proc::lookup_user(DEPLOY_OS_USER)?;

    // Directories of the modes table.
    proc::ensure_dir(&layout.state_dir, 0o755, Some((0, 0)))?;
    proc::ensure_dir(&layout.run_dir, 0o700, Some(knishio))?;
    proc::ensure_dir(&layout.backups_dir, 0o700, Some((0, 0)))?;
    if db == DbKind::Bundled {
        if let Some(parent) = layout.pgdata.parent() {
            proc::ensure_dir(parent, 0o700, Some(pg_user))?;
        }
        proc::ensure_dir(&layout.pg_log_dir, 0o750, Some(pg_user))?;
    }
    proc::ensure_dir(Path::new(DEPLOY_HOME), 0o755, Some((0, 0)))?;
    proc::ensure_dir(Path::new(INCOMING_DIR), 0o700, Some(deploy))?;

    // Release, admin CLI, health monitor.
    install_admin_cli(&layout.release_root, &manifest)?;
    install_copy(
        &layout.release_root.join("share").join("health-monitor.sh"),
        Path::new(HEALTH_MONITOR),
        0o755,
    )?;
    init::check_host_libraries(&layout.release_root).await?;
    if !layout.validator_path(&opts.validator_bin).is_file() {
        anyhow::bail!("{} does not exist", layout.validator_path(&opts.validator_bin).display());
    }

    // Database, secrets, env files, migrations.
    let state = BundleState {
        format: STATE_FORMAT,
        mode: Mode::System,
        db,
        http_host: opts.listen.trim().to_string(),
        http_port: opts.port,
        pg_port: opts.pg_port,
        validator_bin: opts.validator_bin.clone(),
        pg_os_user: SYSTEM_PG_OS_USER.to_string(),
    };
    let applied = init::provision_and_migrate(&layout, &state, opts).await?;
    println!(">> migrations applied: {applied}");
    if db == DbKind::Bundled {
        Pg::new(&layout, &state, &layout.release_root)?.stop().await?;
    }
    state.save(&layout.state_file)?;

    // systemd units, sudoers, deploy key.
    for (name, content) in render_units(&state, opts)? {
        write_root_file(&Path::new(UNIT_DIR).join(&name), &content, 0o644)?;
    }
    install_sudoers(opts.operator_user.as_deref()).await?;
    if let Some(key) = deploy_key {
        let ssh_dir = PathBuf::from(DEPLOY_HOME).join(".ssh");
        proc::ensure_dir(&ssh_dir, 0o755, Some((0, 0)))?;
        write_root_file(&ssh_dir.join("authorized_keys"), &authorized_keys_content(&key), 0o644)?;
        println!(">> deploy key installed for {DEPLOY_OS_USER} (forced command: {ADMIN_CLI} bundle receive)");
    }

    run::systemctl(&["daemon-reload"]).await?;
    if db == DbKind::Bundled {
        run::systemctl(&["enable", "--now", "knishio-postgres.service"]).await?;
    }
    run::systemctl(&["enable", "--now", "knishio-validator.service"]).await?;
    run::systemctl(&["enable", "--now", "knishio-health.timer", "knishio-backup.timer"]).await?;
    let body = run::wait_ready(
        &state.http_host,
        state.http_port,
        READY_TIMEOUT,
        Some(&manifest.validator.commit),
        || None,
    )
    .await?;
    println!("{}", run::ready_line(&body, &manifest.release_id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn state(db: DbKind) -> BundleState {
        BundleState {
            format: STATE_FORMAT,
            mode: Mode::System,
            db,
            http_host: "127.0.0.1".into(),
            http_port: 8080,
            pg_port: 55432,
            validator_bin: "knishio-validator".into(),
            pg_os_user: SYSTEM_PG_OS_USER.into(),
        }
    }

    #[test]
    fn sudoers_content_pins_exact_paths() {
        let s = sudoers_content(None);
        assert!(!s.contains('*'), "{s}");
        let deploy: Vec<&str> = s.lines().filter(|l| l.starts_with("knishio-deploy ")).collect();
        assert_eq!(
            deploy,
            vec![
                "knishio-deploy ALL=(root) NOPASSWD: /usr/local/bin/knishio bundle upgrade /var/lib/knishio-deploy/incoming/bundle.tar.gz",
                "knishio-deploy ALL=(root) NOPASSWD: /usr/local/bin/knishio bundle upgrade --check /var/lib/knishio-deploy/incoming/bundle.tar.gz",
                "knishio-deploy ALL=(root) NOPASSWD: /usr/local/bin/knishio bundle upgrade --rollback",
            ]
        );
        assert_eq!(s.lines().filter(|l| !l.starts_with('#')).count(), 3);
        // Root never runs anything from a bundle.
        assert!(!s.contains("ALL=(root) NOPASSWD: /opt/"), "{s}");

        let s = sudoers_content(Some("forge"));
        assert!(!s.contains('*'));
        assert!(s.ends_with(
            "forge ALL=(knishio-pg) NOPASSWD: /opt/knishio/current/pgsql/bin/psql, /opt/knishio/current/pgsql/bin/pg_dump\n"
        ));
        assert_eq!(s.lines().filter(|l| !l.starts_with('#')).count(), 4);
    }

    #[test]
    fn units_render_without_placeholders() {
        let o = opts(&["--system", "--cors", "https://a.example", "--alert-cmd", "curl -fsS \"https://x/%h\"", "--ping-url", "https://hc.example/p"]);
        let units = render_units(&state(DbKind::Bundled), &o).unwrap();
        let names: Vec<&str> = units.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "knishio-postgres.service",
                "knishio-validator.service",
                "knishio-migrate.service",
                "knishio-health.service",
                "knishio-health.timer",
                "knishio-backup.service",
                "knishio-backup.timer",
            ]
        );
        for (name, text) in &units {
            assert!(text.starts_with(&format!("{MANAGED_MARKER}\n")), "{name}");
            assert!(!text.contains("{{"), "{name}");
        }
        let get = |n: &str| units.iter().find(|(name, _)| name == n).map(|(_, t)| t.as_str()).unwrap();
        let v = get("knishio-validator.service");
        assert!(v.contains("\nExecStart=/opt/knishio/current/bin/knishio-validator\n"));
        assert!(v.contains("\nEnvironmentFile=/etc/knishio/knishio.env\n"));
        assert!(v.contains("\nAfter=network-online.target knishio-postgres.service\n"));
        assert!(v.contains("\nWants=network-online.target knishio-postgres.service\n"));
        assert!(v.contains("\nReadWritePaths=/var/lib/knishio\n"));
        assert!(v.contains("\nTimeoutStopSec=45s\n"));
        assert!(v.contains("\nSystemCallFilter=@system-service\n"));
        let m = get("knishio-migrate.service");
        assert!(m.contains("\nExecStart=/opt/knishio/current/bin/knishio-validator --migrate-only\n"));
        assert!(m.contains("\nEnvironmentFile=/etc/knishio/migrator.env\n"));
        assert!(m.contains("\nUser=knishio-migrate\n"));
        assert!(!m.lines().any(|l| l.trim() == "[Install]"), "the migrate unit never runs at boot");
        let p = get("knishio-postgres.service");
        assert!(p.contains("\nUser=knishio-pg\n"));
        assert!(p.contains("\nExecStart=/opt/knishio/current/pgsql/bin/pg_ctl start -D /var/lib/knishio-pg/data -w -t 120 -s\n"));
        let h = get("knishio-health.service");
        assert!(h.contains("\nEnvironment=URL=http://127.0.0.1:8080/readyz\n"));
        assert!(h.contains("\nEnvironment=\"ALERT_CMD=curl -fsS \\\"https://x/%%h\\\"\"\n"), "{h}");
        assert!(h.contains("\nEnvironment=\"PING_URL=https://hc.example/p\"\nExecStart=/usr/local/bin/health-monitor.sh --once\n"));
        assert!(get("knishio-backup.service").contains("\nExecStart=/usr/local/bin/knishio bundle backup --prune\n"));
        assert!(get("knishio-backup.timer").contains("\nOnCalendar=*-*-* 03:17:00 UTC\nPersistent=true\n"));

        // External database: no cluster unit, no dependency on it.
        let mut st = state(DbKind::External);
        st.validator_bin = "knishio-validator-kcore".into();
        let units = render_units(&st, &opts(&["--system", "--cors", "https://a.example"])).unwrap();
        assert!(units.iter().all(|(n, _)| n != "knishio-postgres.service"));
        let v = &units.iter().find(|(n, _)| n == "knishio-validator.service").unwrap().1;
        assert!(!v.contains("knishio-postgres"));
        assert!(v.contains("\nExecStart=/opt/knishio/current/bin/knishio-validator-kcore\n"));
        let h = &units.iter().find(|(n, _)| n == "knishio-health.service").unwrap().1;
        assert!(h.contains("Environment=STATE_DIR=/var/lib/knishio\nExecStart="), "no alert lines: {h}");

        // A multi-line alert command would inject unit lines: refused.
        let bad = opts(&["--system", "--cors", "x", "--alert-cmd", "a\nExecStartPre=/bin/sh"]);
        assert!(render_units(&state(DbKind::Bundled), &bad).is_err());
    }

    #[test]
    fn deploy_key_is_a_single_plain_key() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOMqqnkVzrm0SdG6UOoqKLsabgH5C9okWi0dh2l9GKJl ci@bitbucket";
        assert_eq!(parse_deploy_key(&format!("# comment\n{key}\n")).unwrap(), key);
        assert_eq!(
            authorized_keys_content(key),
            format!("restrict,command=\"/usr/local/bin/knishio bundle receive\" {key}\n")
        );
        assert!(parse_deploy_key("").is_err());
        assert!(parse_deploy_key(&format!("{key}\n{key}\n")).is_err());
        assert!(parse_deploy_key(&format!("command=\"/bin/sh\" {key}")).is_err());
        assert!(parse_deploy_key("ssh-ed25519").is_err());
        assert!(parse_deploy_key("ssh-ed25519 AAAA\"x").is_err());
    }

    #[test]
    fn account_names() {
        assert!(valid_account_name("forge"));
        assert!(valid_account_name("knishio-deploy"));
        for bad in ["", "Forge", "-x", "a b", "a,b", "root ALL", "x\n"] {
            assert!(!valid_account_name(bad), "{bad:?}");
        }
    }
}
