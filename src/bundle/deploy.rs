//! `knishio bundle deploy`: send a bundle to a host's `knishio bundle receive`.
//!
//! The deploy key on the host is restricted to that forced command, so the
//! whole protocol is one ssh call: the command (`upgrade <hash>`,
//! `check <hash>` or `rollback`) and the tarball on stdin. The remote output is
//! streamed and the remote exit code becomes this command's.

use anyhow::{Context, Result};
use std::path::Path;
use std::process::Stdio;

use super::release::{open_regular, shake256_file};

const SSH_OPTS: [&str; 4] = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];

/// `KNISHIO_SSH_BIN` (test seam, as for `knishio deploy`), else `ssh`.
fn ssh_bin() -> String {
    std::env::var("KNISHIO_SSH_BIN").unwrap_or_else(|_| "ssh".into())
}

/// The remote command for the forced-command protocol.
pub fn remote_command(digest: Option<&str>, check: bool) -> String {
    match digest {
        None => "rollback".to_string(),
        Some(d) if check => format!("check {d}"),
        Some(d) => format!("upgrade {d}"),
    }
}

/// `knishio bundle deploy --host <user@host> <tarball> [--check] | --rollback [--execute]`.
pub async fn deploy(
    host: Option<&str>,
    tarball: Option<&Path>,
    check: bool,
    rollback: bool,
    execute: bool,
) -> Result<()> {
    let host = host
        .filter(|h| !h.trim().is_empty())
        .context("`knishio bundle deploy` needs --host <user@host> (or [deploy] host)")?;
    if host.starts_with('-') {
        anyhow::bail!("--host {host:?} must not start with '-'");
    }
    let (remote, input) = if rollback {
        (remote_command(None, false), None)
    } else {
        let tarball = tarball.context("a bundle tarball is required (or --rollback)")?;
        let file = open_regular(tarball)?;
        let digest = shake256_file(tarball)?;
        (remote_command(Some(&digest), check), Some((tarball, file)))
    };

    if !execute {
        println!("# knishio bundle deploy — command (re-run with --execute to run it):");
        let mut line = format!("ssh {} {host} '{remote}'", SSH_OPTS.join(" "));
        if let Some((path, _)) = &input {
            line.push_str(&format!(" < {}", path.display()));
        }
        println!("{line}");
        return Ok(());
    }

    let stdin = match input {
        Some((_, file)) => Stdio::from(file),
        None => Stdio::null(),
    };
    let status = tokio::process::Command::new(ssh_bin())
        .args(SSH_OPTS)
        .arg(host)
        .arg(&remote)
        .stdin(stdin)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .context("failed to spawn ssh — is it installed?")?;
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => std::process::exit(code),
        None => anyhow::bail!("ssh was ended by a signal"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::receive::{parse_receive_command, ReceiveCmd};

    #[test]
    fn remote_command_is_what_receive_accepts() {
        let d = "ab".repeat(32);
        assert_eq!(parse_receive_command(&remote_command(Some(&d), false)), Ok(ReceiveCmd::Upgrade(d.clone())));
        assert_eq!(parse_receive_command(&remote_command(Some(&d), true)), Ok(ReceiveCmd::Check(d.clone())));
        assert_eq!(parse_receive_command(&remote_command(None, false)), Ok(ReceiveCmd::Rollback));
    }
}
