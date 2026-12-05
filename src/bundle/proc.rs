//! Process helpers for `knishio bundle`: run a program as another OS user, check
//! and stop processes, write files without a readable window.
//!
//! Everything here shells out to standard tools (`setpriv`, `getent`, `id`,
//! `kill`) instead of calling libc, so the crate stays free of `unsafe` and new
//! dependencies. Linux-only facts (`/proc`) have a portable fallback so the CLI
//! still builds and degrades with a clear error on macOS.

use anyhow::{Context, Result};
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::process::Command;

/// `PATH` given to every spawned program (the environment is cleared first).
pub const SAFE_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

/// Which OS account a spawned program runs as.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunAs {
    /// The account running this CLI.
    Current,
    /// Another account, reached through `setpriv` (needs root).
    User(String),
}

/// `(uid, gid)` of an account, from `getent passwd`.
pub fn lookup_user(name: &str) -> Result<(u32, u32)> {
    let line = getent("passwd", name)?;
    let fields: Vec<&str> = line.split(':').collect();
    if fields.len() < 4 {
        anyhow::bail!("getent passwd {name}: unexpected output");
    }
    let uid = fields[2].parse().with_context(|| format!("getent passwd {name}: bad uid"))?;
    let gid = fields[3].parse().with_context(|| format!("getent passwd {name}: bad gid"))?;
    Ok((uid, gid))
}

/// gid of a group, from `getent group`.
pub fn lookup_group(name: &str) -> Result<u32> {
    let line = getent("group", name)?;
    line.split(':')
        .nth(2)
        .and_then(|g| g.parse().ok())
        .with_context(|| format!("getent group {name}: unexpected output"))
}

fn getent(db: &str, key: &str) -> Result<String> {
    let out = std::process::Command::new("getent")
        .args([db, key])
        .env_clear()
        .env("PATH", SAFE_PATH)
        .output()
        .with_context(|| format!("cannot run getent {db} (system mode needs a Linux host)"))?;
    if !out.status.success() {
        anyhow::bail!("no {db} entry named {key}");
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// The `setpriv` argv that drops to `uid`/`gid` with the account's groups.
pub fn setpriv_prefix(uid: u32, gid: u32) -> Vec<String> {
    vec![
        "setpriv".to_string(),
        format!("--reuid={uid}"),
        format!("--regid={gid}"),
        "--init-groups".to_string(),
        "--no-new-privs".to_string(),
        "--".to_string(),
    ]
}

/// Effective uid of this process: the `Uid:` line of `/proc/self/status`, else `id -u`.
pub fn current_uid() -> Result<u32> {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        if let Some(uid) = status
            .lines()
            .find_map(|l| l.strip_prefix("Uid:"))
            .and_then(|rest| rest.split_whitespace().nth(1))
            .and_then(|v| v.parse().ok())
        {
            return Ok(uid);
        }
    }
    let out = std::process::Command::new("id")
        .arg("-u")
        .output()
        .context("cannot run id -u")?;
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .context("id -u printed no number")
}

/// Login name of the account running this CLI (`id -un`).
pub fn current_user_name() -> Result<String> {
    let out = std::process::Command::new("id")
        .arg("-un")
        .output()
        .context("cannot run id -un")?;
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || name.is_empty() {
        anyhow::bail!("id -un printed no user name");
    }
    Ok(name)
}

pub fn is_root() -> bool {
    current_uid().is_ok_and(|u| u == 0)
}

/// A command with a cleared environment (`PATH` = [`SAFE_PATH`]), run as `run_as`.
///
/// `RunAs::User` naming the current account runs directly; any other account
/// goes through `setpriv` and needs root.
pub fn command<I, S>(run_as: &RunAs, program: impl AsRef<OsStr>, args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = match run_as {
        RunAs::Current => Command::new(program),
        RunAs::User(name) => {
            let (uid, gid) = lookup_user(name)?;
            if current_uid()? == uid {
                Command::new(program)
            } else {
                if !is_root() {
                    anyhow::bail!("running a program as {name} needs root");
                }
                let prefix = setpriv_prefix(uid, gid);
                let mut c = Command::new(&prefix[0]);
                c.args(&prefix[1..]).arg(program);
                c
            }
        }
    };
    cmd.args(args).env_clear().env("PATH", SAFE_PATH);
    Ok(cmd)
}

/// Whether `pid` names a live (non-zombie) process.
pub fn pid_alive(pid: u32) -> bool {
    if Path::new("/proc/self/stat").exists() {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        // Field 3 follows the parenthesised command name, which may contain spaces.
        let state = stat
            .rfind(')')
            .and_then(|i| stat[i + 1..].split_whitespace().next())
            .unwrap_or("");
        return !matches!(state, "Z" | "X" | "");
    }
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

async fn send_signal(signal: &str, pid: u32) {
    let _ = Command::new("/bin/kill")
        .args([signal, &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

/// SIGTERM, wait up to `grace`, then SIGKILL and wait up to 5 s.
/// Returns `true` when the process is gone.
pub async fn terminate(pid: u32, grace: Duration) -> Result<bool> {
    if !pid_alive(pid) {
        return Ok(true);
    }
    send_signal("-TERM", pid).await;
    if wait_gone(pid, grace).await {
        return Ok(true);
    }
    send_signal("-KILL", pid).await;
    Ok(wait_gone(pid, Duration::from_secs(5)).await)
}

async fn wait_gone(pid: u32, limit: Duration) -> bool {
    let start = Instant::now();
    loop {
        if !pid_alive(pid) {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// [`write_private_owned`] without an ownership change.
pub fn write_private(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    write_private_owned(path, bytes, mode, None)
}

/// Write `bytes` to a temporary file created with `mode` in the same directory,
/// set `owner` (uid, gid), then rename it over `path`. The file never exists
/// with wider permissions than `mode`.
pub fn write_private_owned(path: &Path, bytes: &[u8], mode: u32, owner: Option<(u32, u32)>) -> Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .with_context(|| format!("{} has no file name", path.display()))?
        .to_string_lossy();
    let tmp = dir.join(format!(".{name}.tmp-{}", random_hex(6)));
    let result = (|| -> Result<()> {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)
            .with_context(|| format!("cannot create {}", tmp.display()))?;
        // The umask can only remove bits; set the exact mode explicitly.
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
        if let Some((uid, gid)) = owner {
            std::os::unix::fs::fchown(&f, Some(uid), Some(gid))
                .with_context(|| format!("cannot set the owner of {}", tmp.display()))?;
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("cannot rename {} to {}", tmp.display(), path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Create `path` (and parents) and set its mode and, when given, owner.
pub fn ensure_dir(path: &Path, mode: u32, owner: Option<(u32, u32)>) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("cannot set the mode of {}", path.display()))?;
    if let Some((uid, gid)) = owner {
        std::os::unix::fs::chown(path, Some(uid), Some(gid))
            .with_context(|| format!("cannot set the owner of {}", path.display()))?;
    }
    Ok(())
}

/// `n` random bytes as lowercase hex (thread RNG, a CSPRNG).
pub fn random_hex(n: usize) -> String {
    let bytes: Vec<u8> = (0..n).map(|_| rand::random::<u8>()).collect();
    hex::encode(bytes)
}
