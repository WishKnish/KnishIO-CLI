//! `knishio bundle receive`: the forced command of the CI deploy key.
//!
//! Runs as `knishio-deploy` from `authorized_keys`
//! (`restrict,command="/usr/local/bin/knishio bundle receive"`). The client's
//! command arrives in `SSH_ORIGINAL_COMMAND` and must be exactly one of
//! `upgrade <hash>`, `check <hash>`, `rollback`, `status`; the bundle arrives on
//! stdin. The only privileged step is the pinned sudo grant for
//! `/usr/local/bin/knishio bundle upgrade …` on the fixed incoming path.

use anyhow::{Context, Result};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use super::run;

/// Where the received bundle lands (the sudoers grant names this exact path).
pub const INCOMING_DIR: &str = "/var/lib/knishio-deploy/incoming";
pub const INCOMING_TARBALL: &str = "/var/lib/knishio-deploy/incoming/bundle.tar.gz";
/// The admin CLI root runs (never a bundle's own copy).
pub const ADMIN_CLI: &str = "/usr/local/bin/knishio";
/// Largest bundle accepted on stdin.
pub const MAX_BUNDLE_BYTES: u64 = 1 << 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiveCmd {
    Upgrade(String),
    Check(String),
    Rollback,
    Status,
}

fn is_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Accept exactly `upgrade <64 lowercase hex>`, `check <64 lowercase hex>`,
/// `rollback` or `status`; nothing else (no extra words or whitespace).
pub fn parse_receive_command(s: &str) -> Result<ReceiveCmd, ()> {
    match s {
        "rollback" => return Ok(ReceiveCmd::Rollback),
        "status" => return Ok(ReceiveCmd::Status),
        _ => {}
    }
    let (verb, arg) = s.split_once(' ').ok_or(())?;
    if !is_digest(arg) {
        return Err(());
    }
    match verb {
        "upgrade" => Ok(ReceiveCmd::Upgrade(arg.to_string())),
        "check" => Ok(ReceiveCmd::Check(arg.to_string())),
        _ => Err(()),
    }
}

/// Print a refusal and exit with `code`.
fn refuse(reason: &str, code: i32) -> ! {
    eprintln!("RECEIVE-REFUSED {reason}");
    std::process::exit(code)
}

/// Copy stdin into `part` (at most [`MAX_BUNDLE_BYTES`]); returns its SHAKE256,
/// or `None` when the input is larger than the limit.
fn receive_stdin(part: &Path) -> Result<Option<String>> {
    use shake::{ExtendableOutput, Update, XofReader};
    let _ = std::fs::remove_file(part);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(part)
        .with_context(|| format!("cannot create {}", part.display()))?;
    let mut input = std::io::stdin().lock().take(MAX_BUNDLE_BYTES + 1);
    let mut hasher = shake::Shake256::default();
    let mut buf = vec![0u8; 1 << 20];
    let mut total: u64 = 0;
    loop {
        let n = input.read(&mut buf).context("cannot read the bundle from stdin")?;
        if n == 0 {
            break;
        }
        total += n as u64;
        if total > MAX_BUNDLE_BYTES {
            return Ok(None);
        }
        hasher.update(&buf[..n]);
        out.write_all(&buf[..n]).context("cannot write the received bundle")?;
    }
    out.sync_all()?;
    let mut digest = [0u8; 32];
    hasher.finalize_xof().read(&mut digest);
    Ok(Some(hex::encode(digest)))
}

/// `sudo -n /usr/local/bin/knishio bundle upgrade <args>`; exits with its code.
async fn sudo_upgrade(args: &[&str]) -> Result<()> {
    let status = tokio::process::Command::new("sudo")
        .args(["-n", ADMIN_CLI, "bundle", "upgrade"])
        .args(args)
        .stdin(std::process::Stdio::null())
        .status()
        .await
        .context("cannot run sudo")?;
    std::process::exit(status.code().unwrap_or(1))
}

fn ensure_incoming() -> Result<()> {
    let dir = Path::new(INCOMING_DIR);
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.file_type().is_dir() => {}
        Ok(_) => anyhow::bail!("{INCOMING_DIR} is not a directory"),
        Err(_) => std::fs::DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("cannot create {INCOMING_DIR}"))?,
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("cannot set the mode of {INCOMING_DIR}"))
}

/// `knishio bundle receive`.
pub async fn receive() -> Result<()> {
    let raw = std::env::var("SSH_ORIGINAL_COMMAND").unwrap_or_default();
    let Ok(cmd) = parse_receive_command(&raw) else {
        refuse("unknown command", 2)
    };
    let (hash, check) = match cmd {
        ReceiveCmd::Status => return run::status(false).await,
        ReceiveCmd::Rollback => return sudo_upgrade(&["--rollback"]).await,
        ReceiveCmd::Upgrade(h) => (h, false),
        ReceiveCmd::Check(h) => (h, true),
    };
    ensure_incoming()?;
    let part = Path::new(INCOMING_DIR).join("bundle.tar.gz.part");
    match receive_stdin(&part)? {
        None => {
            let _ = std::fs::remove_file(&part);
            refuse("bundle larger than 1 GiB", 1)
        }
        Some(got) if got != hash => {
            let _ = std::fs::remove_file(&part);
            refuse("hash mismatch", 1)
        }
        Some(_) => {}
    }
    std::fs::rename(&part, INCOMING_TARBALL).with_context(|| format!("cannot create {INCOMING_TARBALL}"))?;
    if check {
        sudo_upgrade(&["--check", INCOMING_TARBALL]).await
    } else {
        sudo_upgrade(&[INCOMING_TARBALL]).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receive_command_parser() {
        let h = "0123456789abcdef".repeat(4);
        assert_eq!(parse_receive_command(&format!("upgrade {h}")), Ok(ReceiveCmd::Upgrade(h.clone())));
        assert_eq!(parse_receive_command(&format!("check {h}")), Ok(ReceiveCmd::Check(h.clone())));
        assert_eq!(parse_receive_command("rollback"), Ok(ReceiveCmd::Rollback));
        assert_eq!(parse_receive_command("status"), Ok(ReceiveCmd::Status));
        for bad in [
            String::new(),
            "upgrade".to_string(),
            "upgrade xyz".to_string(),
            format!("upgrade {}", h.to_uppercase()),
            format!("upgrade {h} extra"),
            format!("upgrade {h}; id"),
            format!("upgrade {h}\nid"),
            format!("upgrade  {h}"),
            format!(" upgrade {h}"),
            format!("upgrade {h} "),
            format!("upgrade {}", &h[..63]),
            format!("upgrade {h}0"),
            format!("install {h}"),
            format!("rollback {h}"),
            "rollback now".to_string(),
            "status --json".to_string(),
            "status;id".to_string(),
            "$(id)".to_string(),
            "STATUS".to_string(),
        ] {
            assert_eq!(parse_receive_command(&bad), Err(()), "{bad:?}");
        }
    }
}
