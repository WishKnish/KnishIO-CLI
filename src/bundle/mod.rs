//! `knishio bundle` — the self-contained validator bundle (validator + this CLI +
//! relocatable PostgreSQL + pgvector) and its lifecycle.
//!
//! Two modes: *system* (root, systemd, `/opt/knishio/releases/<id>`, upgrades)
//! and *user* (one unprivileged account running the unpacked bundle; evaluation
//! and the bench kit). Paths per mode live in [`layout`].

pub mod backup;
pub mod deploy;
pub mod init;
pub mod layout;
pub mod pg;
pub mod proc;
pub mod receive;
pub mod release;
pub mod run;
pub mod state;
pub mod system;
pub mod upgrade;

use anyhow::Result;
use clap::Subcommand;
use std::path::PathBuf;

use crate::config::Config;

#[derive(Subcommand, Debug)]
pub enum BundleCommands {
    /// Install: lay out files, provision (or check) the database, run the
    /// migrations as the schema owner, start the validator.
    Init(Box<init::InitOpts>),

    /// Start PostgreSQL (bundled) and the validator; wait for readiness.
    Start {
        /// User mode: extra environment layer (later lines win; managed keys refused).
        #[arg(long, value_name = "FILE")]
        env_file: Option<PathBuf>,

        /// User mode: validator binary inside <release>/bin/ (a bare file name).
        #[arg(long, value_name = "NAME")]
        validator_bin: Option<String>,

        /// Seconds to wait for /readyz.
        #[arg(long, default_value_t = 180)]
        ready_timeout: u64,
    },

    /// Stop the validator, then PostgreSQL (bundled).
    Stop {
        /// Seconds between SIGTERM and SIGKILL (user mode).
        #[arg(long, default_value_t = 50)]
        grace: u64,
    },

    /// Mode, release, process states and /readyz. Exit 0 only when ready.
    Status {
        /// Print one JSON object.
        #[arg(long)]
        json: bool,
    },

    /// Admin psql on the bundle's database: `knishio bundle psql -- <psql args>`.
    Psql {
        /// Arguments passed to psql after the connection arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "PSQL_ARGS")]
        args: Vec<String>,
    },

    /// pg_dump -Fc into the backups directory, verified with pg_restore --list.
    Backup {
        /// Keep the 7 newest dumps and every dump younger than 14 days; delete the rest.
        #[arg(long)]
        prune: bool,

        /// Write the dump here instead of the backups directory.
        #[arg(short = 'o', long = "output", value_name = "FILE")]
        output: Option<PathBuf>,
    },

    /// Replace the database with a dump (bundled database only; needs --yes).
    Restore {
        /// Dump written by `knishio bundle backup`.
        dump: PathBuf,
    },

    /// Verify a bundle tarball and print its manifest (no privileges needed).
    Inspect {
        tarball: PathBuf,
    },

    /// System mode, root: install a new release (or roll back to the previous one).
    Upgrade {
        /// Verify and pre-flight only; change nothing.
        #[arg(long, conflicts_with = "rollback")]
        check: bool,

        /// Skip the pre-upgrade database backup.
        #[arg(long, conflicts_with = "rollback")]
        skip_backup: bool,

        /// Switch back to the previous release.
        #[arg(long)]
        rollback: bool,

        /// Bundle tarball.
        #[arg(required_unless_present = "rollback", conflicts_with = "rollback")]
        tarball: Option<PathBuf>,
    },

    /// SSH forced command of the deploy key (reads SSH_ORIGINAL_COMMAND and stdin).
    Receive,

    /// Send a bundle to a host's `knishio bundle receive` over ssh (needs --host).
    Deploy {
        /// Bundle tarball.
        #[arg(required_unless_present = "rollback", conflicts_with = "rollback")]
        tarball: Option<PathBuf>,

        /// Ask the host to verify and pre-flight only.
        #[arg(long, conflicts_with = "rollback")]
        check: bool,

        /// Ask the host to roll back to its previous release.
        #[arg(long)]
        rollback: bool,

        /// Run the ssh command (otherwise print it).
        #[arg(long)]
        execute: bool,
    },
}

/// Run one `knishio bundle` command. `host` is the global `--host` (or
/// `[deploy] host`); `yes` the global `--yes`.
pub async fn dispatch(cmd: BundleCommands, _cfg: &Config, host: Option<String>, yes: bool) -> Result<()> {
    match cmd {
        BundleCommands::Init(opts) => {
            if opts.system {
                system::init_system(&opts).await
            } else {
                init::init_user(&opts).await
            }
        }
        BundleCommands::Start { env_file, validator_bin, ready_timeout } => {
            run::start(env_file, validator_bin, ready_timeout).await
        }
        BundleCommands::Stop { grace } => run::stop(grace).await,
        BundleCommands::Status { json } => run::status(json).await,
        BundleCommands::Psql { args } => run::psql(args).await,
        BundleCommands::Backup { prune, output } => backup::backup(prune, output.as_deref()).await,
        BundleCommands::Restore { dump } => backup::restore(&dump, yes).await,
        BundleCommands::Inspect { tarball } => release::inspect(&tarball).await,
        BundleCommands::Upgrade { check, skip_backup, rollback, tarball } => {
            upgrade::upgrade(tarball.as_deref(), check, skip_backup, rollback).await
        }
        BundleCommands::Receive => receive::receive().await,
        BundleCommands::Deploy { tarball, check, rollback, execute } => {
            deploy::deploy(host.as_deref(), tarball.as_deref(), check, rollback, execute).await
        }
    }
}
