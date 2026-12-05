//! Where a bundle's files live, per mode (the modes table of the Drop 3B contract).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The system-mode state file; its existence selects system mode.
pub const SYSTEM_STATE_FILE: &str = "/etc/knishio/bundle.toml";
/// Root of the system-mode release tree.
pub const OPT_ROOT: &str = "/opt/knishio";
/// Environment variable naming the user-mode state directory.
pub const STATE_ENV: &str = "KNISHIO_BUNDLE_STATE";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// Root, systemd, upgrades.
    System,
    /// One unprivileged account, no systemd, no upgrades.
    User,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::System => "system",
            Mode::User => "user",
        }
    }
}

/// Every path of one installation. One field per row of the modes table.
#[derive(Debug, Clone)]
pub struct Layout {
    pub mode: Mode,
    /// Release tree: `/opt/knishio/current` (system) or the unpacked bundle (user).
    pub release_root: PathBuf,
    /// `/opt/knishio/releases` (system); the bundle's parent directory (user, unused).
    pub releases_dir: PathBuf,
    /// `/etc/knishio` (system) or the state directory `S` (user).
    pub state_dir: PathBuf,
    pub state_file: PathBuf,
    /// The validator environment file (`knishio.env`).
    pub env_file: PathBuf,
    /// Directory holding `jwt_secret`, `validator_kem_secret`, `db_url`.
    pub secrets_dir: PathBuf,
    pub migrator_env: PathBuf,
    pub pgdata: PathBuf,
    pub pg_socket_dir: PathBuf,
    pub pg_log_dir: PathBuf,
    /// Validator working directory.
    pub run_dir: PathBuf,
    /// User mode: `S/run/validator.pid`. System mode: none (systemd tracks it).
    pub pid_file: Option<PathBuf>,
    /// User mode: `S/log/validator.log`. System mode: none (journal).
    pub validator_log: Option<PathBuf>,
    pub backups_dir: PathBuf,
    /// The admin CLI: `/usr/local/bin/knishio` (system) or the bundle's `bin/knishio`.
    pub admin_cli: PathBuf,
}

impl Layout {
    pub fn system() -> Self {
        let etc = PathBuf::from("/etc/knishio");
        Layout {
            mode: Mode::System,
            release_root: Path::new(OPT_ROOT).join("current"),
            releases_dir: Path::new(OPT_ROOT).join("releases"),
            state_file: PathBuf::from(SYSTEM_STATE_FILE),
            env_file: etc.join("knishio.env"),
            secrets_dir: etc.clone(),
            migrator_env: etc.join("migrator.env"),
            state_dir: etc,
            pgdata: PathBuf::from("/var/lib/knishio-pg/data"),
            pg_socket_dir: PathBuf::from("/run/knishio-pg"),
            pg_log_dir: PathBuf::from("/var/log/knishio-pg"),
            run_dir: PathBuf::from("/var/lib/knishio"),
            pid_file: None,
            validator_log: None,
            backups_dir: PathBuf::from("/var/backups/knishio"),
            admin_cli: PathBuf::from("/usr/local/bin/knishio"),
        }
    }

    pub fn user(bundle_root: &Path, state_dir: &Path) -> Self {
        let s = state_dir.to_path_buf();
        let run = s.join("run");
        let log = s.join("log");
        Layout {
            mode: Mode::User,
            release_root: bundle_root.to_path_buf(),
            releases_dir: bundle_root.parent().unwrap_or(bundle_root).to_path_buf(),
            state_file: s.join("bundle.toml"),
            env_file: s.join("knishio.env"),
            secrets_dir: s.join("secrets"),
            migrator_env: s.join("migrator.env"),
            pgdata: s.join("pgdata"),
            pg_socket_dir: run.clone(),
            pg_log_dir: log.clone(),
            pid_file: Some(run.join("validator.pid")),
            validator_log: Some(log.join("validator.log")),
            run_dir: run,
            backups_dir: s.join("backups"),
            admin_cli: bundle_root.join("bin").join("knishio"),
            state_dir: s,
        }
    }

    /// The user layout of the bundle holding the running `knishio` binary.
    /// State directory: `state_dir_flag`, else `$KNISHIO_BUNDLE_STATE`, else `<root>/var`.
    pub fn user_from_exe(state_dir_flag: Option<&Path>) -> Result<Self> {
        let exe = std::env::current_exe().context("cannot locate the running knishio binary")?;
        let exe = exe
            .canonicalize()
            .with_context(|| format!("cannot resolve {}", exe.display()))?;
        let root = exe
            .parent()
            .and_then(Path::parent)
            .with_context(|| format!("{} is not inside a bundle's bin/", exe.display()))?
            .to_path_buf();
        if !root.join("pgsql").join("bin").is_dir() {
            anyhow::bail!(
                "this knishio ({}) is not inside an unpacked bundle: {} has no pgsql/bin. \
                 Run the bundle's own bin/knishio.",
                exe.display(),
                root.display()
            );
        }
        let state_dir = match state_dir_flag {
            Some(p) => absolute(p)?,
            None => match std::env::var_os(STATE_ENV).filter(|v| !v.is_empty()) {
                Some(v) => absolute(Path::new(&v))?,
                None => root.join("var"),
            },
        };
        Ok(Layout::user(&root, &state_dir))
    }

    /// System layout when [`SYSTEM_STATE_FILE`] exists and no `--state-dir` was given;
    /// otherwise the user layout of the running bundle.
    pub fn detect(state_dir_flag: Option<&Path>) -> Result<Self> {
        if state_dir_flag.is_none() && Path::new(SYSTEM_STATE_FILE).exists() {
            return Ok(Layout::system());
        }
        Layout::user_from_exe(state_dir_flag)
    }

    pub fn jwt_secret_file(&self) -> PathBuf {
        self.secrets_dir.join("jwt_secret")
    }

    pub fn kem_secret_file(&self) -> PathBuf {
        self.secrets_dir.join("validator_kem_secret")
    }

    pub fn db_url_file(&self) -> PathBuf {
        self.secrets_dir.join("db_url")
    }

    pub fn pg_bin_dir(&self) -> PathBuf {
        self.release_root.join("pgsql").join("bin")
    }

    pub fn pg_lib_dir(&self) -> PathBuf {
        self.release_root.join("pgsql").join("lib")
    }

    pub fn validator_path(&self, validator_bin: &str) -> PathBuf {
        self.release_root.join("bin").join(validator_bin)
    }

    /// `releaseId` from the release tree's `manifest.json`, or `-` when absent.
    pub fn release_id(&self) -> String {
        std::fs::read_to_string(self.release_root.join("manifest.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .and_then(|v| v.get("releaseId").and_then(|r| r.as_str()).map(str::to_string))
            .unwrap_or_else(|| "-".to_string())
    }
}

fn absolute(p: &Path) -> Result<PathBuf> {
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(p))
    }
}
