//! `knishio bundle start|stop|status|psql`, readiness, and the local `Bundle`
//! database transport.

use anyhow::{Context, Result};
use serde_json::Value;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use super::init::{check_validator_bin, MANAGED_KEYS};
use super::layout::{Layout, Mode};
use super::pg::{self, admin_prefix, Caller, Pg, DB_NAME};
use super::proc;
use super::state::{BundleState, DbKind};
use crate::psql::PsqlTransport;

/// Lines of the validator log printed when it fails to start.
const LOG_TAIL_LINES: usize = 30;
/// Environment passed through to an interactive psql (terminal handling only).
const PSQL_PASSTHROUGH: &[&str] = &["TERM", "LANG", "LC_ALL", "LC_CTYPE", "PAGER", "PSQL_PAGER", "COLUMNS"];

/// Layout from detection (system state file, else the running bundle) and its state.
pub fn load() -> Result<(Layout, BundleState)> {
    let layout = Layout::detect(None)?;
    let state = BundleState::load(&layout.state_file)?;
    Ok((layout, state))
}

/// Ready means `status == "ready"`, `migrations.applied == migrations.expected`
/// and, when `expect_commit` is given, `commit` equal to it (HTTP 200 is checked
/// by the caller).
pub fn readiness_ok(body: &Value, expect_commit: Option<&str>) -> bool {
    if body.get("status").and_then(Value::as_str) != Some("ready") {
        return false;
    }
    let migrations = body.get("migrations");
    let count = |k: &str| migrations.and_then(|m| m.get(k)).and_then(Value::as_u64);
    match (count("applied"), count("expected")) {
        (Some(a), Some(e)) if a == e => {}
        _ => return false,
    }
    match expect_commit {
        None => true,
        Some(c) => body.get("commit").and_then(Value::as_str) == Some(c),
    }
}

/// `READY <version> migrations <a>/<e> release <id>`
pub fn ready_line(body: &Value, release: &str) -> String {
    let field = |v: Option<&Value>| match v {
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "?".to_string(),
    };
    let m = body.get("migrations");
    format!(
        "READY {} migrations {}/{} release {}",
        field(body.get("version")),
        field(m.and_then(|m| m.get("applied"))),
        field(m.and_then(|m| m.get("expected"))),
        release
    )
}

/// `http://<host>:<port>` for probing a listener bound to `host`.
pub fn base_url(host: &str, port: u16) -> String {
    let host = match host.trim() {
        "" | "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        h => h,
    };
    if host.contains(':') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

/// One `GET /readyz`: status code and JSON body, or `None` when nothing answers.
pub async fn fetch_readyz(host: &str, port: u16) -> Option<(u16, Value)> {
    let client = crate::http::client(false, Duration::from_secs(5)).ok()?;
    let resp = client.get(format!("{}/readyz", base_url(host, port))).send().await.ok()?;
    let code = resp.status().as_u16();
    let body = resp.json::<Value>().await.ok()?;
    Some((code, body))
}

fn warn_degraded(body: &Value) {
    if let Some(list) = body.get("degraded").and_then(Value::as_array).filter(|l| !l.is_empty()) {
        let names: Vec<String> = list
            .iter()
            .map(|v| v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()))
            .collect();
        eprintln!("WARN degraded: {}", names.join(", "));
    }
}

/// Poll `/readyz` every 2 s until [`readiness_ok`] or `timeout`. `exited` is asked
/// before each poll and returns why the validator died, if it did.
pub async fn wait_ready(
    host: &str,
    port: u16,
    timeout: Duration,
    expect_commit: Option<&str>,
    mut exited: impl FnMut() -> Option<String>,
) -> Result<Value> {
    let start = Instant::now();
    loop {
        if let Some(why) = exited() {
            anyhow::bail!("the validator exited during startup ({why})");
        }
        if let Some((200, body)) = fetch_readyz(host, port).await {
            if readiness_ok(&body, expect_commit) {
                warn_degraded(&body);
                return Ok(body);
            }
        }
        if start.elapsed() >= timeout {
            anyhow::bail!("not ready after {}s", timeout.as_secs());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

pub(crate) async fn systemctl(args: &[&str]) -> Result<()> {
    let status = proc::command(&proc::RunAs::Current, "systemctl", args)?
        .status()
        .await
        .context("cannot run systemctl")?;
    if !status.success() {
        anyhow::bail!("systemctl {} failed ({status})", args.join(" "));
    }
    Ok(())
}

async fn unit_active(unit: &str) -> bool {
    match proc::command(&proc::RunAs::Current, "systemctl", ["is-active", "--quiet", unit]) {
        Ok(mut c) => c.status().await.is_ok_and(|s| s.success()),
        Err(_) => false,
    }
}

async fn unit_main_pid(unit: &str) -> Option<u32> {
    let out = proc::command(&proc::RunAs::Current, "systemctl", ["show", "-p", "MainPID", "--value", unit])
        .ok()?
        .output()
        .await
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok().filter(|p| *p != 0)
}

/// The systemd units of a system-mode install, in start order.
fn system_units(state: &BundleState) -> Vec<&'static str> {
    match state.db {
        DbKind::Bundled => vec!["knishio-postgres", "knishio-validator"],
        DbKind::External => vec!["knishio-validator"],
    }
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Whether `pid` is alive and (where `/proc` exists) runs a binary from the
/// release's `bin/`, so a stale pid file never names someone else's process.
fn validator_pid_alive(pid: u32, layout: &Layout) -> bool {
    if !proc::pid_alive(pid) {
        return false;
    }
    match std::fs::read_link(format!("/proc/{pid}/exe")) {
        Ok(exe) => {
            let bin = layout.release_root.join("bin");
            let bin = bin.canonicalize().unwrap_or(bin);
            exe.starts_with(&bin)
        }
        Err(_) => !Path::new("/proc/self").exists(),
    }
}

fn print_log_tail(path: &Path) {
    if let Ok(text) = std::fs::read_to_string(path) {
        let lines: Vec<&str> = text.lines().collect();
        for line in &lines[lines.len().saturating_sub(LOG_TAIL_LINES)..] {
            eprintln!("{line}");
        }
    }
}

fn upsert(env: &mut Vec<(String, String)>, k: String, v: String) {
    match env.iter_mut().find(|(key, _)| *key == k) {
        Some(slot) => slot.1 = v,
        None => env.push((k, v)),
    }
}

/// `knishio bundle start`.
pub async fn start(env_file: Option<PathBuf>, validator_bin: Option<String>, ready_timeout: u64) -> Result<()> {
    let (layout, state) = load()?;
    let timeout = Duration::from_secs(ready_timeout);
    match layout.mode {
        Mode::User => start_user(&layout, state, env_file.as_deref(), validator_bin, timeout).await,
        Mode::System => {
            if env_file.is_some() || validator_bin.is_some() {
                anyhow::bail!(
                    "--env-file and --validator-bin are user-mode flags; system mode reads /etc/knishio/knishio.env"
                );
            }
            if !proc::is_root() {
                anyhow::bail!("system mode: run as root");
            }
            let mut args = vec!["start"];
            args.extend(system_units(&state));
            systemctl(&args).await?;
            let body = wait_ready(&state.http_host, state.http_port, timeout, None, || None).await?;
            println!("{}", ready_line(&body, &layout.release_id()));
            Ok(())
        }
    }
}

/// User-mode start: PostgreSQL (when stopped), then the validator detached in its
/// own process group with a cleared environment + `knishio.env` + the layer file.
pub async fn start_user(
    layout: &Layout,
    mut state: BundleState,
    env_file: Option<&Path>,
    validator_bin: Option<String>,
    timeout: Duration,
) -> Result<()> {
    let pid_file = layout.pid_file.clone().context("user layout without a pid file")?;
    let log_path = layout.validator_log.clone().context("user layout without a validator log")?;
    if let Some(b) = validator_bin {
        check_validator_bin(&b)?;
        state.validator_bin = b;
    }
    let validator = layout.validator_path(&state.validator_bin);
    if !validator.is_file() {
        anyhow::bail!("{} does not exist", validator.display());
    }
    if let Some(pid) = read_pid(&pid_file) {
        if validator_pid_alive(pid, layout) {
            anyhow::bail!("the validator is already running (pid {pid}); run `knishio bundle stop` first");
        }
    }

    let pg = Pg::new(layout, &state, &layout.release_root)?;
    if pg.is_bundled() && !pg.is_running().await {
        pg.start().await?;
    }

    let mut env = pg::read_env_file(&layout.env_file)?;
    if let Some(f) = env_file {
        for (k, v) in pg::read_env_file(f)? {
            if MANAGED_KEYS.contains(&k.as_str()) {
                anyhow::bail!("--env-file may not set {k}: knishio bundle manages it");
            }
            upsert(&mut env, k, v);
        }
    }
    let get = |k: &str| env.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    let host = get("SERVER_HOST").unwrap_or_else(|| state.http_host.clone());
    let port: u16 = match get("SERVER_PORT") {
        Some(p) => p.trim().parse().with_context(|| format!("SERVER_PORT={p:?} is not a port"))?,
        None => state.http_port,
    };
    let probe_ip: Option<std::net::IpAddr> = match host.trim() {
        "" | "0.0.0.0" => Some(std::net::Ipv4Addr::LOCALHOST.into()),
        "::" => Some(std::net::Ipv6Addr::LOCALHOST.into()),
        h => h.parse().ok(),
    };
    let in_use = probe_ip.is_some_and(|ip| {
        std::net::TcpStream::connect_timeout(&(ip, port).into(), Duration::from_secs(1)).is_ok()
    });
    if in_use {
        anyhow::bail!("{host}:{port} is already in use");
    }

    proc::ensure_dir(&layout.run_dir, 0o700, None)?;
    if let Some(dir) = log_path.parent() {
        proc::ensure_dir(dir, 0o700, None)?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    let mut cmd = std::process::Command::new(&validator);
    cmd.env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .current_dir(&layout.run_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("cannot share the log file")?)
        .stderr(log)
        .process_group(0);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("cannot start {}", validator.display()))?;
    let pid = child.id();
    proc::write_private(&pid_file, format!("{pid}\n").as_bytes(), 0o600)?;

    state.http_host = host.clone();
    state.http_port = port;
    state.save(&layout.state_file)?;

    let mut exited = false;
    let result = wait_ready(&host, port, timeout, None, || match child.try_wait() {
        Ok(Some(status)) => {
            exited = true;
            Some(status.to_string())
        }
        _ => None,
    })
    .await;
    match result {
        Ok(body) => {
            println!("{}", ready_line(&body, &layout.release_id()));
            Ok(())
        }
        Err(e) => {
            print_log_tail(&log_path);
            if exited {
                let _ = std::fs::remove_file(&pid_file);
                Err(e)
            } else {
                Err(e.context(format!(
                    "the validator is still running (pid {pid}); `knishio bundle stop` stops it"
                )))
            }
        }
    }
}

/// `knishio bundle stop`.
pub async fn stop(grace: u64) -> Result<()> {
    let (layout, state) = load()?;
    if layout.mode == Mode::System {
        if !proc::is_root() {
            anyhow::bail!("system mode: run as root");
        }
        let mut args = vec!["stop"];
        args.extend(system_units(&state).into_iter().rev());
        systemctl(&args).await?;
        crate::output::success("stopped");
        return Ok(());
    }
    let mut alive: Vec<String> = Vec::new();
    if let Some(pid_file) = &layout.pid_file {
        if let Some(pid) = read_pid(pid_file) {
            if validator_pid_alive(pid, &layout) && !proc::terminate(pid, Duration::from_secs(grace)).await? {
                alive.push(format!("validator (pid {pid})"));
            } else {
                let _ = std::fs::remove_file(pid_file);
            }
        }
    }
    let pg = Pg::new(&layout, &state, &layout.release_root)?;
    if pg.is_running().await {
        if let Err(e) = pg.stop().await {
            crate::output::warn(&format!("{e:#}"));
        }
        if pg.is_running().await {
            alive.push("postgres".to_string());
        }
    }
    if !alive.is_empty() {
        anyhow::bail!("still running: {}", alive.join(", "));
    }
    crate::output::success("stopped");
    Ok(())
}

/// `knishio bundle status`.
pub async fn status(json: bool) -> Result<()> {
    let (layout, state) = load()?;
    let release = layout.release_id();
    let (validator_running, validator_pid) = match layout.mode {
        Mode::System => (unit_active("knishio-validator").await, unit_main_pid("knishio-validator").await),
        Mode::User => match layout.pid_file.as_deref().and_then(read_pid) {
            Some(pid) if validator_pid_alive(pid, &layout) => (true, Some(pid)),
            _ => (false, None),
        },
    };
    let postgres_running = match (layout.mode, state.db) {
        (_, DbKind::External) => false,
        (Mode::System, DbKind::Bundled) => unit_active("knishio-postgres").await,
        (Mode::User, DbKind::Bundled) => Pg::new(&layout, &state, &layout.release_root)?.is_running().await,
    };
    let readyz = fetch_readyz(&state.http_host, state.http_port).await;
    let ready = matches!(&readyz, Some((200, body)) if readiness_ok(body, None));
    let body = readyz.as_ref().map(|(_, b)| b);
    let pick = |k: &str| body.and_then(|b| b.get(k)).cloned().unwrap_or(Value::Null);
    let migrations = body
        .and_then(|b| b.get("migrations"))
        .map(|m| {
            serde_json::json!({
                "applied": m.get("applied").cloned().unwrap_or(Value::Null),
                "expected": m.get("expected").cloned().unwrap_or(Value::Null),
            })
        })
        .unwrap_or(Value::Null);
    let degraded = body
        .and_then(|b| b.get("degraded"))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));

    if json {
        let out = serde_json::json!({
            "mode": layout.mode.as_str(),
            "release": release,
            "ready": ready,
            "version": pick("version"),
            "commit": pick("commit"),
            "migrations": migrations,
            "degraded": degraded,
            "validator": { "running": validator_running, "pid": validator_pid },
            "postgres": { "running": postgres_running },
        });
        println!("{out}");
    } else {
        println!("mode       {}", layout.mode.as_str());
        println!("release    {release}");
        match validator_pid {
            Some(pid) if validator_running => println!("validator  running (pid {pid})"),
            _ if validator_running => println!("validator  running"),
            _ => println!("validator  stopped"),
        }
        let pg_line = match (state.db, postgres_running) {
            (DbKind::External, _) => "external",
            (_, true) => "running",
            (_, false) => "stopped",
        };
        println!("postgres   {pg_line}");
        match body {
            Some(b) => {
                let status = b.get("status").and_then(Value::as_str).unwrap_or("?");
                println!(
                    "readyz     {status} — {} {} migrations {}/{}",
                    pick("version").as_str().unwrap_or("?"),
                    pick("commit").as_str().unwrap_or("?"),
                    migrations.get("applied").unwrap_or(&Value::Null),
                    migrations.get("expected").unwrap_or(&Value::Null),
                );
                if degraded.as_array().is_some_and(|d| !d.is_empty()) {
                    println!("degraded   {degraded}");
                }
            }
            None => println!("readyz     not answering on {}", base_url(&state.http_host, state.http_port)),
        }
    }
    if !ready {
        anyhow::bail!("the validator is not ready");
    }
    Ok(())
}

/// `knishio bundle psql -- <args>`: admin psql, connection arguments first.
pub async fn psql(args: Vec<String>) -> Result<()> {
    let (layout, state) = load()?;
    let pg = Pg::new(&layout, &state, &layout.release_root)?;
    let (mut cmd, pass) = if pg.is_bundled() {
        let argv = pg.admin_argv(DB_NAME)?;
        let mut cmd = tokio::process::Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .args(&args)
            .env_clear()
            .env("PATH", proc::SAFE_PATH)
            .env("LD_LIBRARY_PATH", layout.pg_lib_dir());
        (cmd, None)
    } else {
        pg.client("psql", DB_NAME, &args)?
    };
    for key in PSQL_PASSTHROUGH {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    let status = cmd.status().await.context("cannot run psql")?;
    drop(pass);
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => std::process::exit(code),
        None => anyhow::bail!("psql was ended by a signal"),
    }
}

/// The `Bundle` transport of this machine (for `cell`, `audit`, `backup`, …).
pub fn local_transport(db: &str) -> Result<PsqlTransport> {
    let (layout, state) = load()?;
    if state.db == DbKind::External {
        anyhow::bail!(
            "this bundle uses an external database: reach it with `knishio bundle psql`, \
             or KNISHIO_DB_TRANSPORT=direct and libpq settings"
        );
    }
    let caller = Caller::detect(layout.mode, &state.pg_os_user)?;
    Ok(PsqlTransport::Bundle {
        argv_prefix: admin_prefix(
            &caller,
            &layout.pg_bin_dir(),
            "psql",
            &layout.pg_socket_dir,
            state.pg_port,
            &state.pg_os_user,
        ),
        db: db.to_string(),
        host: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn readiness_requires_ready_status_equal_migrations_and_commit() {
        let c = "0123456789abcdef0123456789abcdef01234567";
        let ok = json!({"status":"ready","version":"0.10.4","commit":c,"migrations":{"applied":86,"expected":86},"degraded":[]});
        assert!(readiness_ok(&ok, None));
        assert!(readiness_ok(&ok, Some(c)));
        assert_eq!(ready_line(&ok, "0.10.4-0123456789ab"), "READY 0.10.4 migrations 86/86 release 0.10.4-0123456789ab");

        let mut not_ready = ok.clone();
        not_ready["status"] = json!("not_ready");
        assert!(!readiness_ok(&not_ready, None));

        let mut pending = ok.clone();
        pending["migrations"]["applied"] = json!(85);
        assert!(!readiness_ok(&pending, None));

        let mut no_counts = ok.clone();
        no_counts["migrations"] = json!({"is_current": false});
        assert!(!readiness_ok(&no_counts, None));

        // Another commit, or the same one built from a dirty tree, is not the release.
        assert!(!readiness_ok(&ok, Some("ffffffffffffffffffffffffffffffffffffffff")));
        assert!(!readiness_ok(&ok, Some(&format!("{c}-dirty"))));
        let mut no_commit = ok.clone();
        no_commit.as_object_mut().unwrap().remove("commit");
        assert!(!readiness_ok(&no_commit, Some(c)));

        // degraded does not fail readiness.
        let mut degraded = ok;
        degraded["degraded"] = json!(["write_stop"]);
        assert!(readiness_ok(&degraded, Some(c)));
    }

    #[test]
    fn probe_url_maps_wildcards_to_loopback() {
        assert_eq!(base_url("0.0.0.0", 8080), "http://127.0.0.1:8080");
        assert_eq!(base_url("::", 8080), "http://[::1]:8080");
        assert_eq!(base_url("127.0.0.1", 18080), "http://127.0.0.1:18080");
    }
}
