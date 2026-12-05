//! `bundle.toml`: what `knishio bundle init` decided, read by every later command.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

use super::layout::Mode;
use super::proc;

/// The only `format` this CLI writes and reads.
pub const STATE_FORMAT: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DbKind {
    /// The bundle's own PostgreSQL cluster.
    Bundled,
    /// An operator-provided PostgreSQL (`--db-url-file` + `--migration-url-file`).
    External,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleState {
    pub format: u32,
    pub mode: Mode,
    pub db: DbKind,
    pub http_host: String,
    pub http_port: u16,
    pub pg_port: u16,
    pub validator_bin: String,
    pub pg_os_user: String,
}

impl BundleState {
    pub fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
                "no bundle state at {}: run `knishio bundle init` first",
                path.display()
            ),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        let state: BundleState =
            toml::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))?;
        if state.format != STATE_FORMAT {
            anyhow::bail!(
                "{} has format {}; this knishio understands format {}",
                path.display(),
                state.format,
                STATE_FORMAT
            );
        }
        Ok(state)
    }

    /// Write to a temporary name, then rename. System mode: root 0644; user mode: 0600.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string(self).context("cannot serialise bundle state")?;
        let mode = match self.mode {
            Mode::System => 0o644,
            Mode::User => 0o600,
        };
        proc::write_private(path, text.as_bytes(), mode)
    }
}
