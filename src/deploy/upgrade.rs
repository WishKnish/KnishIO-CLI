//! `knishio deploy upgrade` — drive the server's upgrade.sh over ssh.
//!
//! The server script owns the safety sequence (pg_dump backup → binary swap
//! with .bak → restart → /readyz gate → AUTO-ROLLBACK on timeout); this
//! command is a thin, preflighted trigger. All three drill paths (upgrade,
//! --rollback, auto-rollback on a broken binary) were validated live on
//! testnet.knish.io.

use anyhow::Result;

use super::ssh::SshHost;
use super::{SUDO_UPGRADE, pinned_build_binary, sudoers_content, user_of};
use crate::output;

pub async fn upgrade(
    host: &str,
    binary: Option<&str>,
    rollback: bool,
    execute: bool,
    readyz_url: Option<&str>,
) -> Result<()> {
    let upgrade_invocation = if rollback {
        format!("{} --rollback", SUDO_UPGRADE)
    } else {
        let bin = binary.unwrap_or("$HOME/.cargo-target/knishio-validator/release/knishio-validator");
        format!("{} {}", SUDO_UPGRADE, bin)
    };
    let remote_cmd = format!("sudo -n {}", upgrade_invocation);

    if !execute {
        println!("# knishio deploy upgrade — command (re-run with --execute to run it):");
        println!("ssh {} '{}'", host, remote_cmd);
        return Ok(());
    }

    let h = SshHost(host.to_string());

    // Preflight: sudoers pins exact upgrade.sh arguments (PROD-009 H-1), so
    // `sudo -n -l` must check the exact command+args we are about to invoke.
    if !h.has_sudo_grant(&upgrade_invocation).await {
        let user = user_of(host);
        if let Some(custom_bin) = binary {
            output::error(&format!(
                "{} has no NOPASSWD grant for `{} {}` — the default sudoers drop-in pins \
                 only `{}` (and `--rollback`) to prevent arbitrary-binary root swaps. \
                 Use the default build path or run upgrade.sh interactively as root:",
                host,
                SUDO_UPGRADE,
                custom_bin,
                pinned_build_binary(user)
            ));
        } else {
            output::error(&format!(
                "{} has no NOPASSWD grant for `{}` — `deploy bootstrap` installs it. \
                 Expected /etc/sudoers.d/knishio-deploy content:",
                host, upgrade_invocation
            ));
        }
        eprintln!("{}", sudoers_content(user));
        anyhow::bail!("sudo preflight failed on {}", host);
    }

    output::info(&format!("Running on {}: {}", host, remote_cmd));
    let ok = h.run_streaming(&remote_cmd).await?;
    if !ok {
        anyhow::bail!(
            "remote upgrade.sh exited non-zero — it auto-rolls-back on a failed \
             readiness gate; inspect `journalctl -u knishio-validator` on the server"
        );
    }

    // Belt-and-suspenders: independently confirm readiness from here when a
    // public URL is known (upgrade.sh already gated on the loopback /readyz).
    if let Some(url) = readyz_url {
        let ready = crate::http::wait_for_ready(
            url,
            false,
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(3),
        )
        .await;
        if ready {
            output::success(&format!("{}/readyz confirms ready", url.trim_end_matches('/')));
        } else {
            output::warn(&format!(
                "upgrade.sh reported success but {}/readyz is not confirming from here \
                 (edge/network issue?)",
                url.trim_end_matches('/')
            ));
        }
    }
    Ok(())
}
