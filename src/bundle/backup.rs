//! `knishio bundle backup` and `knishio bundle restore`.
//!
//! A dump is `pg_dump -Fc` streamed into a 0600 file this process opened (root in
//! system mode, so the dump user never needs access to the backups directory),
//! checked with `pg_restore --list` (it must name at least one TABLE), then
//! renamed to `knishio-<UTC stamp>.dump` beside a `.shake256` sidecar.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::layout::{Layout, Mode};
use super::pg::{Pg, DB_NAME};
use super::proc::{self, RunAs};
use super::release::{open_regular, shake256_file};
use super::run;
use super::state::BundleState;

/// Dumps kept by `--prune` regardless of age.
pub const KEEP_NEWEST: usize = 7;
/// Dumps younger than this are always kept; `.sql` files older are deleted.
pub const KEEP_AGE: Duration = Duration::from_secs(14 * 24 * 3600);

/// `YYYYmmddTHHMMSSZ` of a UNIX time (UTC, proleptic Gregorian).
pub fn utc_stamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// Names to delete under `--prune`, from `(file name, modification time)` of the
/// backups directory: every `knishio-*.dump` that is neither among the
/// [`KEEP_NEWEST`] newest nor younger than [`KEEP_AGE`] (with its `.shake256`
/// sidecar when present), and every `knishio-*.sql` older than [`KEEP_AGE`].
pub fn prune_selection(entries: &[(String, SystemTime)], now: SystemTime) -> Vec<String> {
    let old = |t: &SystemTime| now.duration_since(*t).is_ok_and(|age| age > KEEP_AGE);
    let mut dumps: Vec<&(String, SystemTime)> = entries
        .iter()
        .filter(|(n, _)| n.starts_with("knishio-") && n.ends_with(".dump"))
        .collect();
    // Newest first; the name (a UTC stamp) breaks ties.
    dumps.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0)));
    let mut out = Vec::new();
    for (name, time) in dumps.into_iter().skip(KEEP_NEWEST) {
        if old(time) {
            out.push(name.clone());
            let sidecar = format!("{name}.shake256");
            if entries.iter().any(|(n, _)| *n == sidecar) {
                out.push(sidecar);
            }
        }
    }
    for (name, time) in entries {
        if name.starts_with("knishio-") && name.ends_with(".sql") && old(time) {
            out.push(name.clone());
        }
    }
    out.sort();
    out
}

fn require_root(layout: &Layout) -> Result<()> {
    if layout.mode == Mode::System && !proc::is_root() {
        anyhow::bail!("system mode: run as root");
    }
    Ok(())
}

/// `pg_restore --list` of a dump fed on stdin; the dump must name a TABLE.
pub async fn check_dump(layout: &Layout, release_root: &Path, dump: &Path) -> Result<()> {
    let file = open_regular(dump)?;
    let run_as = match layout.mode {
        Mode::System => RunAs::User("nobody".to_string()),
        Mode::User => RunAs::Current,
    };
    let out = proc::command(&run_as, release_root.join("pgsql").join("bin").join("pg_restore"), ["--list"])?
        .env("LD_LIBRARY_PATH", release_root.join("pgsql").join("lib"))
        .current_dir("/")
        .stdin(Stdio::from(file))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("cannot run pg_restore --list")?;
    if !out.status.success() {
        anyhow::bail!(
            "pg_restore --list refused {}: {}",
            dump.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let toc = String::from_utf8_lossy(&out.stdout);
    if !toc.lines().any(|l| !l.starts_with(';') && l.contains(" TABLE ")) {
        anyhow::bail!("{} holds no TABLE entry", dump.display());
    }
    Ok(())
}

/// Dump the database with `release_root`'s `pg_dump` into `output` (a file
/// name) or a new `knishio-<stamp>.dump` in the backups directory. Returns the
/// path and its SHAKE256.
pub async fn backup_now(
    layout: &Layout,
    state: &BundleState,
    release_root: &Path,
    output: Option<&Path>,
) -> Result<(PathBuf, String)> {
    let target = match output {
        Some(p) => p.to_path_buf(),
        None => {
            let owner = if layout.mode == Mode::System { Some((0, 0)) } else { None };
            if std::fs::symlink_metadata(&layout.backups_dir).is_ok_and(|m| m.file_type().is_symlink()) {
                anyhow::bail!("refusing symlink backups directory: {}", layout.backups_dir.display());
            }
            proc::ensure_dir(&layout.backups_dir, 0o700, owner)?;
            let secs = SystemTime::now().duration_since(UNIX_EPOCH).context("clock before 1970")?.as_secs();
            layout.backups_dir.join(format!("knishio-{}.dump", utc_stamp(secs)))
        }
    };
    if target.exists() {
        anyhow::bail!("refusing to overwrite {}", target.display());
    }
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    let part = dir.join(format!(".knishio-{}.part", proc::random_hex(8)));
    let pg = Pg::new(layout, state, release_root)?;
    let result = async {
        pg.dump_to(&part).await?;
        check_dump(layout, release_root, &part).await?;
        let digest = shake256_file(&part)?;
        std::fs::rename(&part, &target)
            .with_context(|| format!("cannot rename {} to {}", part.display(), target.display()))?;
        let sidecar = PathBuf::from(format!("{}.shake256", target.display()));
        proc::write_private(&sidecar, format!("{digest}\n").as_bytes(), 0o600)?;
        Ok::<_, anyhow::Error>(digest)
    }
    .await;
    match result {
        Ok(digest) => Ok((target, digest)),
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            Err(e.context("backup failed"))
        }
    }
}

/// Delete what [`prune_selection`] picks in the backups directory.
fn prune(dir: &Path) -> Result<()> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let meta = std::fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_file() {
            entries.push((entry.file_name().to_string_lossy().into_owned(), meta.modified()?));
        }
    }
    for name in prune_selection(&entries, SystemTime::now()) {
        let path = dir.join(&name);
        std::fs::remove_file(&path).with_context(|| format!("cannot delete {}", path.display()))?;
        println!("pruned {}", path.display());
    }
    Ok(())
}

/// `knishio bundle backup [--prune] [-o FILE]`.
pub async fn backup(prune_old: bool, output: Option<&Path>) -> Result<()> {
    let (layout, state) = run::load()?;
    require_root(&layout)?;
    let (path, digest) = backup_now(&layout, &state, &layout.release_root, output).await?;
    println!("BACKUP-OK {} {digest}", path.display());
    if prune_old {
        prune(&layout.backups_dir)?;
    }
    Ok(())
}

/// The digest recorded in `<dump>.shake256`, when that file exists.
fn sidecar_digest(dump: &Path) -> Result<Option<String>> {
    let sidecar = PathBuf::from(format!("{}.shake256", dump.display()));
    match std::fs::read_to_string(&sidecar) {
        Ok(text) => Ok(text.split_whitespace().next().map(str::to_string)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", sidecar.display())),
    }
}

/// `knishio bundle restore <dump> --yes` (bundled database only).
pub async fn restore(dump: &Path, yes: bool) -> Result<()> {
    let (layout, state) = run::load()?;
    require_root(&layout)?;
    let pg = Pg::new(&layout, &state, &layout.release_root)?;
    if !pg.is_bundled() {
        anyhow::bail!(
            "restore needs the bundled database; restore an external database with its provider's tools"
        );
    }
    if !yes {
        anyhow::bail!(
            "restore drops the database {DB_NAME} and replaces it with {}; re-run with --yes",
            dump.display()
        );
    }
    if let Some(want) = sidecar_digest(dump)? {
        let got = shake256_file(dump)?;
        if got != want {
            anyhow::bail!("{} does not match its .shake256 sidecar; nothing was changed", dump.display());
        }
    }
    check_dump(&layout, &layout.release_root, dump)
        .await
        .context("nothing was changed")?;

    // Stop the validator; the cluster keeps (or starts) running.
    match layout.mode {
        Mode::System => run::systemctl(&["stop", "knishio-validator"]).await?,
        Mode::User => {
            run::stop(50).await?;
            pg.start().await?;
        }
    }
    println!(">> Replacing database {DB_NAME} with {}", dump.display());
    pg.admin_sql(
        "postgres",
        &format!("DROP DATABASE IF EXISTS {DB_NAME} WITH (FORCE);\nCREATE DATABASE {DB_NAME};\n"),
        &[],
    )
    .await
    .context("recreating the database failed")?;
    pg.restore_from(dump).await?;
    pg.apply_grants().await?;

    let timeout = Duration::from_secs(180);
    match layout.mode {
        Mode::System => {
            run::systemctl(&["reset-failed", "knishio-validator"]).await.ok();
            run::systemctl(&["start", "knishio-validator"]).await?;
            let body = run::wait_ready(&state.http_host, state.http_port, timeout, None, || None).await?;
            println!("{}", run::ready_line(&body, &layout.release_id()));
            Ok(())
        }
        Mode::User => run::start_user(&layout, state, None, None, timeout).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prune_keeps_newest_seven_and_recent() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let day = Duration::from_secs(86_400);
        let mut entries: Vec<(String, SystemTime)> = Vec::new();
        // Ten dumps, one per day, 20..29 days old; each with a sidecar.
        for i in 0..10u64 {
            let t = now - day * (20 + i as u32);
            let name = format!("knishio-2027010{i}T000000Z.dump");
            entries.push((format!("{name}.shake256"), t));
            entries.push((name, t));
        }
        // Two recent dumps (younger than 14 days) are always kept.
        entries.push(("knishio-recent-a.dump".into(), now - day));
        entries.push(("knishio-recent-b.dump".into(), now - day * 13));
        // Old and new .sql files from the legacy upgrade path; foreign files.
        entries.push(("knishio-20260101T000000Z.sql".into(), now - day * 30));
        entries.push(("knishio-20261201T000000Z.sql".into(), now - day * 3));
        entries.push(("notes.txt".into(), now - day * 400));
        entries.push(("other-1.dump".into(), now - day * 400));

        let deleted = prune_selection(&entries, now);
        // 12 dumps: the 7 newest (2 recent + 5 youngest old ones) stay, 5 go.
        let mut expect: Vec<String> = Vec::new();
        for i in 5..10u64 {
            let name = format!("knishio-2027010{i}T000000Z.dump");
            expect.push(format!("{name}.shake256"));
            expect.push(name);
        }
        expect.push("knishio-20260101T000000Z.sql".into());
        expect.sort();
        assert_eq!(deleted, expect);

        // Fewer than 8 dumps: nothing old is deleted, however old.
        let few: Vec<(String, SystemTime)> =
            (0..7).map(|i| (format!("knishio-{i}.dump"), now - day * 365)).collect();
        assert!(prune_selection(&few, now).is_empty());
        // Many young dumps: all kept.
        let young: Vec<(String, SystemTime)> = (0..20).map(|i| (format!("knishio-{i:02}.dump"), now - day)).collect();
        assert!(prune_selection(&young, now).is_empty());
    }

    #[test]
    fn utc_stamp_format() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        // 2026-12-04T05:06:07Z
        assert_eq!(utc_stamp(1_796_360_767), "20261204T050607Z");
        // Leap day 2028-02-29T23:59:59Z
        assert_eq!(utc_stamp(1_835_481_599), "20280229T235959Z");
    }
}
