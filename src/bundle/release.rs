//! Bundle tarballs: unpack untrusted input, verify it against its own manifest and
//! `SHAKE256SUMS` (U2/U3 of the upgrade contract), and copy a verified tree into
//! the release directory with fixed modes.
//!
//! Verification never follows a symlink: the tree is walked with
//! `symlink_metadata`, every listed file is opened only after `lstat` says it is
//! a regular file, and the opened descriptor must be the same inode. The copy
//! hashes the bytes it writes, so a file changed after verification is caught.

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use super::proc;

/// The only `bundleFormat` this CLI understands.
pub const BUNDLE_FORMAT: u64 = 1;
/// Upper bound for `manifest.json`.
pub const MANIFEST_MAX_BYTES: u64 = 1 << 20;
/// Name of the checksum list inside a bundle.
pub const SUMS_FILE: &str = "SHAKE256SUMS";
/// Prefix of the bundle's single top-level directory.
pub const TOP_PREFIX: &str = "knishio-bundle-";
/// Read size for streaming digests and copies.
const CHUNK: usize = 1 << 20;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Component {
    pub version: String,
    pub commit: String,
    #[serde(default)]
    pub tree_clean: bool,
    pub shake256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PostgresInfo {
    pub version: String,
    #[serde(deserialize_with = "string_or_number")]
    pub major: String,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PgvectorInfo {
    pub version: String,
    #[serde(default)]
    pub commit: Option<String>,
}

/// `manifest.json` of a bundle. Unknown fields are ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub bundle_format: u64,
    pub release_id: String,
    pub arch: String,
    pub glibc_floor: String,
    #[serde(default)]
    pub built_at: Option<String>,
    pub validator: Component,
    pub cli: Component,
    pub postgres: PostgresInfo,
    pub pgvector: PgvectorInfo,
    #[serde(default)]
    pub rustc: Option<String>,
    #[serde(default)]
    pub sbom: bool,
    /// Relative link path → target file name in the same directory.
    #[serde(default)]
    pub symlinks: BTreeMap<String, String>,
}

fn string_or_number<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<String, D::Error> {
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Ok(s),
        serde_json::Value::Number(n) => Ok(n.to_string()),
        other => Err(serde::de::Error::custom(format!("expected a string or number, got {other}"))),
    }
}

impl Manifest {
    /// Parse `manifest.json`, checking `bundleFormat` before anything else so a
    /// newer format is reported as such rather than as a missing field.
    pub fn parse(text: &str) -> Result<Self> {
        let value: serde_json::Value = serde_json::from_str(text).context("manifest.json is not valid JSON")?;
        match value.get("bundleFormat").and_then(serde_json::Value::as_u64) {
            Some(BUNDLE_FORMAT) => {}
            Some(n) => anyhow::bail!(
                "this admin CLI does not understand bundle format {n}; install a newer /usr/local/bin/knishio as root"
            ),
            None => anyhow::bail!("manifest.json has no numeric bundleFormat"),
        }
        serde_json::from_value(value).context("manifest.json does not match bundle format 1")
    }

    /// Read and parse `<release>/manifest.json`.
    pub fn load(release_root: &Path) -> Result<Self> {
        let path = release_root.join("manifest.json");
        let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }
}

/// What a bundle is checked against: `uname -m` and the glibc version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostFacts {
    pub arch: String,
    pub glibc: String,
}

impl HostFacts {
    /// `uname -m` and `getconf GNU_LIBC_VERSION` (`glibc 2.39` → `2.39`).
    pub fn detect() -> Result<Self> {
        let run = |prog: &str, args: &[&str]| -> Result<String> {
            let out = std::process::Command::new(prog)
                .args(args)
                .env_clear()
                .env("PATH", proc::SAFE_PATH)
                .stderr(Stdio::null())
                .output()
                .with_context(|| format!("cannot run {prog}"))?;
            if !out.status.success() {
                anyhow::bail!("{prog} {} failed", args.join(" "));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let arch = run("uname", &["-m"])?;
        let glibc = run("getconf", &["GNU_LIBC_VERSION"])
            .ok()
            .and_then(|s| s.split_whitespace().nth(1).map(str::to_string))
            .context("cannot read the glibc version (getconf GNU_LIBC_VERSION): bundles need a Linux host with glibc")?;
        Ok(HostFacts { arch, glibc })
    }
}

/// `a.b[.c]` → comparable numbers; `None` when not numeric.
fn version_tuple(v: &str) -> Option<Vec<u64>> {
    v.trim().split('.').map(|p| p.parse::<u64>().ok()).collect()
}

/// Whether a release id is safe as a directory name.
pub fn release_id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !id.starts_with('.')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// A relative path with no empty, `.` or `..` component.
fn safe_relative(p: &str) -> bool {
    !p.is_empty()
        && !p.starts_with('/')
        && !p.chars().any(char::is_control)
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
}

/// Parse `SHAKE256SUMS`: one `<64 lowercase hex>  <relative path>` per line.
pub fn parse_sums(text: &str) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let body = text.strip_suffix('\n').unwrap_or(text);
    if body.is_empty() {
        anyhow::bail!("{SUMS_FILE} is empty");
    }
    for (n, line) in body.split('\n').enumerate() {
        let malformed = || anyhow::anyhow!("{SUMS_FILE} line {} is malformed", n + 1);
        let (digest, path) = line.split_once("  ").ok_or_else(malformed)?;
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Err(malformed());
        }
        if !safe_relative(path) {
            anyhow::bail!("unsafe path in {SUMS_FILE}: {path}");
        }
        if out.insert(path.to_string(), digest.to_string()).is_some() {
            anyhow::bail!("{SUMS_FILE} lists {path} twice");
        }
    }
    Ok(out)
}

/// Open `path` for reading only when it is a regular file that is not a symlink,
/// and the opened descriptor is the inode that was checked.
pub fn open_regular(path: &Path) -> Result<std::fs::File> {
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("cannot stat {}", path.display()))?;
    if !meta.file_type().is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    let file = std::fs::File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    let opened = file.metadata()?;
    if opened.dev() != meta.dev() || opened.ino() != meta.ino() || !opened.file_type().is_file() {
        anyhow::bail!("{} changed while it was being opened", path.display());
    }
    Ok(file)
}

fn shake256_reader(mut r: impl Read) -> Result<String> {
    use shake::{ExtendableOutput, Update, XofReader};
    let mut hasher = shake::Shake256::default();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let mut out = [0u8; 32];
    hasher.finalize_xof().read(&mut out);
    Ok(hex::encode(out))
}

/// SHAKE256 (32-byte output, hex) of a file, read in 1 MiB chunks: the
/// construction of Python's `hashlib.shake_256(...).hexdigest(32)`.
pub fn shake256_file(path: &Path) -> Result<String> {
    let file = std::fs::File::open(path).with_context(|| format!("failed to read {}", path.display()))?;
    shake256_reader(file).with_context(|| format!("failed to read {}", path.display()))
}

/// The tree under `top`, without following symlinks.
#[derive(Default)]
struct Tree {
    files: BTreeSet<String>,
    links: BTreeMap<String, String>,
    other: Vec<String>,
}

fn walk(root: &Path, rel: &str, tree: &mut Tree) -> Result<()> {
    let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
    for entry in std::fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let child = if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
        let ft = std::fs::symlink_metadata(entry.path())?.file_type();
        if ft.is_dir() {
            walk(root, &child, tree)?;
        } else if ft.is_file() {
            tree.files.insert(child);
        } else if ft.is_symlink() {
            let target = std::fs::read_link(entry.path())?;
            tree.links.insert(child, target.to_string_lossy().into_owned());
        } else {
            tree.other.push(child);
        }
    }
    Ok(())
}

/// The single `knishio-bundle-*` directory of an unpacked stage.
fn top_dir(stage: &Path) -> Result<PathBuf> {
    let entries: Vec<_> = std::fs::read_dir(stage)
        .with_context(|| format!("cannot read {}", stage.display()))?
        .collect::<std::io::Result<_>>()?;
    let single = match entries.as_slice() {
        [one] => one,
        _ => anyhow::bail!("the bundle must hold exactly one top-level {TOP_PREFIX}* directory"),
    };
    let name = single.file_name();
    let is_dir = std::fs::symlink_metadata(single.path())?.file_type().is_dir();
    if !is_dir || !name.to_string_lossy().starts_with(TOP_PREFIX) {
        anyhow::bail!("the bundle must hold exactly one top-level {TOP_PREFIX}* directory");
    }
    Ok(single.path())
}

/// U3: verify an unpacked bundle. `host` = `None` skips the arch and glibc checks
/// (used by `inspect` on a host without glibc). Returns the manifest and the
/// top-level directory.
pub fn verify_stage(stage: &Path, host: Option<&HostFacts>) -> Result<(Manifest, PathBuf)> {
    let top = top_dir(stage)?;

    let manifest_path = top.join("manifest.json");
    let file = open_regular(&manifest_path).context("the bundle has no manifest.json")?;
    let mut text = String::new();
    (&file)
        .take(MANIFEST_MAX_BYTES + 1)
        .read_to_string(&mut text)
        .context("manifest.json is not UTF-8")?;
    if text.len() as u64 > MANIFEST_MAX_BYTES {
        anyhow::bail!("manifest.json is larger than 1 MiB");
    }
    let manifest = Manifest::parse(&text)?;

    if let Some(host) = host {
        if manifest.arch != host.arch {
            anyhow::bail!("the bundle is built for {}; this host is {}", manifest.arch, host.arch);
        }
        let floor = version_tuple(&manifest.glibc_floor)
            .with_context(|| format!("glibcFloor {:?} is not a version", manifest.glibc_floor))?;
        let have = version_tuple(&host.glibc)
            .with_context(|| format!("host glibc {:?} is not a version", host.glibc))?;
        if floor > have {
            anyhow::bail!(
                "the bundle needs glibc {} or newer; this host has {}",
                manifest.glibc_floor,
                host.glibc
            );
        }
    }
    if !release_id_ok(&manifest.release_id) {
        anyhow::bail!("releaseId {:?} is not ^[0-9A-Za-z._-]{{1,64}}$", manifest.release_id);
    }
    let top_name = top.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if top_name != format!("{TOP_PREFIX}{}", manifest.release_id) {
        anyhow::bail!("top-level directory {top_name} does not match releaseId {}", manifest.release_id);
    }

    let sums_text = {
        let mut f = open_regular(&top.join(SUMS_FILE)).with_context(|| format!("the bundle has no {SUMS_FILE}"))?;
        let mut s = String::new();
        f.read_to_string(&mut s).with_context(|| format!("{SUMS_FILE} is not UTF-8"))?;
        s
    };
    let sums = parse_sums(&sums_text)?;

    let mut tree = Tree::default();
    walk(&top, "", &mut tree)?;
    if let Some(p) = tree.other.first() {
        anyhow::bail!("unlisted file in bundle: {p}");
    }
    for p in &tree.files {
        if p != SUMS_FILE && !sums.contains_key(p) {
            anyhow::bail!("unlisted file in bundle: {p}");
        }
    }
    for p in tree.links.keys() {
        if !manifest.symlinks.contains_key(p) {
            anyhow::bail!("unlisted file in bundle: {p}");
        }
    }
    for (link, target) in &manifest.symlinks {
        if !safe_relative(link) {
            anyhow::bail!("unsafe symlink path in manifest.json: {link}");
        }
        if target.is_empty() || target.contains('/') || target == "." || target == ".." {
            anyhow::bail!("symlink {link}: target {target:?} must be a file name in the same directory");
        }
        let sibling = match link.rsplit_once('/') {
            Some((dir, _)) => format!("{dir}/{target}"),
            None => target.clone(),
        };
        if !sums.contains_key(&sibling) {
            anyhow::bail!("symlink {link}: target {target} is not a listed file");
        }
        if tree.links.get(link) != Some(target) {
            anyhow::bail!("symlink {link} is missing from the bundle or points elsewhere");
        }
    }
    for (path, want) in &sums {
        if !tree.files.contains(path) {
            anyhow::bail!("listed file missing or not a regular file: {path}");
        }
        let got = shake256_reader(open_regular(&top.join(path))?)?;
        if &got != want {
            anyhow::bail!("digest mismatch: {path}");
        }
    }
    Ok((manifest, top))
}

/// Release-tree mode of a listed file.
fn release_mode(rel: &str) -> u32 {
    let dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
    if dir == "bin" || dir == "pgsql/bin" || rel == "share/health-monitor.sh" {
        0o755
    } else {
        0o644
    }
}

fn make_dir(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .mode(0o755)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("cannot set the mode of {}", path.display()))
}

/// Copy a verified bundle (`top`) into the new directory `dest`: every listed file
/// with the release-tree mode (hashing what is written), `SHAKE256SUMS`, and the
/// manifest's symlinks. `dest` must not exist; it is removed again on failure.
pub fn ingest(top: &Path, manifest: &Manifest, dest: &Path) -> Result<()> {
    make_dir(dest)?;
    let result = ingest_into(top, manifest, dest);
    if result.is_err() {
        let _ = std::fs::remove_dir_all(dest);
    }
    result
}

fn ingest_into(top: &Path, manifest: &Manifest, dest: &Path) -> Result<()> {
    let mut sums_text = String::new();
    open_regular(&top.join(SUMS_FILE))?.read_to_string(&mut sums_text)?;
    let sums = parse_sums(&sums_text)?;
    let ensure_parents = |rel: &str| -> Result<()> {
        let mut cur = dest.to_path_buf();
        if let Some((dirs, _)) = rel.rsplit_once('/') {
            for part in dirs.split('/') {
                cur.push(part);
                if !cur.exists() {
                    make_dir(&cur)?;
                }
            }
        }
        Ok(())
    };
    for (rel, want) in &sums {
        ensure_parents(rel)?;
        let got = copy_hashed(&top.join(rel), &dest.join(rel), release_mode(rel))?;
        if &got != want {
            anyhow::bail!("digest mismatch: {rel}");
        }
    }
    copy_hashed(&top.join(SUMS_FILE), &dest.join(SUMS_FILE), 0o644)?;
    for (link, target) in &manifest.symlinks {
        ensure_parents(link)?;
        std::os::unix::fs::symlink(target, dest.join(link))
            .with_context(|| format!("cannot create the symlink {link}"))?;
    }
    Ok(())
}

/// Copy `src` (a regular file, never followed through a symlink) to a new file
/// `dst` with `mode`; returns the SHAKE256 of the bytes written.
fn copy_hashed(src: &Path, dst: &Path, mode: u32) -> Result<String> {
    use shake::{ExtendableOutput, Update, XofReader};
    let mut input = open_regular(src)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(dst)
        .with_context(|| format!("cannot create {}", dst.display()))?;
    output.set_permissions(std::fs::Permissions::from_mode(mode))?;
    let mut hasher = shake::Shake256::default();
    let mut buf = vec![0u8; CHUNK];
    loop {
        let n = input.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        output.write_all(&buf[..n])?;
    }
    output.sync_all()?;
    let mut out = [0u8; 32];
    hasher.finalize_xof().read(&mut out);
    Ok(hex::encode(out))
}

/// A directory removed (recursively, without following symlinks) on drop.
pub struct TempDir {
    path: PathBuf,
    keep: bool,
}

impl TempDir {
    pub fn new(path: PathBuf) -> Self {
        TempDir { path, keep: false }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keep the directory (it was renamed into place).
    pub fn keep(&mut self) {
        self.keep = true;
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

/// Open the tarball for reading: a regular file, not a symlink.
fn open_tarball(tarball: &Path) -> Result<std::fs::File> {
    match std::fs::symlink_metadata(tarball) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("bundle tarball not found: {}", tarball.display())
        }
        Err(e) => Err(e).with_context(|| format!("cannot stat {}", tarball.display())),
        Ok(m) if !m.file_type().is_file() => anyhow::bail!(
            "refusing {}: the bundle tarball must be a regular file, not a symlink or directory",
            tarball.display()
        ),
        Ok(_) => open_regular(tarball),
    }
}

/// U2: unpack `tarball` into the new directory `stage` with the system `tar`, the
/// tarball on stdin. `as_nobody` (root): `stage` is created owned by `nobody`
/// (0700), `tar` runs as `nobody` through `setpriv` with a cleared environment,
/// and the stage is handed back to root (0700) afterwards. Otherwise `tar` runs as
/// the current user into a 0700 stage.
pub async fn extract_untrusted(tarball: &Path, stage: &Path, as_nobody: bool) -> Result<()> {
    let input = open_tarball(tarball)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(stage)
        .with_context(|| format!("cannot create {}", stage.display()))?;
    let tar_args: Vec<String> = [
        "-xzf",
        "-",
        "-C",
        &stage.to_string_lossy(),
        "--no-same-owner",
        "--no-same-permissions",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut cmd = if as_nobody {
        let (uid, gid) = proc::lookup_user("nobody")?;
        std::os::unix::fs::chown(stage, Some(uid), Some(gid))
            .with_context(|| format!("cannot hand {} to nobody", stage.display()))?;
        let mut c = tokio::process::Command::new("setpriv");
        c.args([
            format!("--reuid={uid}"),
            format!("--regid={gid}"),
            "--clear-groups".to_string(),
            "--no-new-privs".to_string(),
            "tar".to_string(),
        ]);
        c.args(&tar_args).env_clear().env("PATH", proc::SAFE_PATH);
        c
    } else {
        proc::command(&proc::RunAs::Current, "tar", &tar_args)?
    };
    let out = cmd
        .current_dir("/")
        .stdin(Stdio::from(input))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .context("cannot run tar")?;
    if as_nobody {
        // From here on nobody cannot reach the tree it unpacked.
        std::os::unix::fs::chown(stage, Some(0), Some(0))
            .with_context(|| format!("cannot take {} back from nobody", stage.display()))?;
        std::fs::set_permissions(stage, std::fs::Permissions::from_mode(0o700))?;
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = err.trim().lines().take(5).collect();
        anyhow::bail!("cannot unpack {} ({}): {}", tarball.display(), out.status, tail.join(" / "));
    }
    Ok(())
}

/// `knishio bundle inspect <tarball>`: unpack into a private temporary directory,
/// verify, print a summary. Needs no privileges.
pub async fn inspect(tarball: &Path) -> Result<()> {
    let tmp = TempDir::new(std::env::temp_dir().join(format!("knishio-inspect-{}", proc::random_hex(8))));
    extract_untrusted(tarball, tmp.path(), false).await?;
    let host = match HostFacts::detect() {
        Ok(h) => Some(h),
        Err(e) => {
            println!("NOTE: host checks skipped ({e:#})");
            None
        }
    };
    let (m, top) = verify_stage(tmp.path(), host.as_ref())?;
    let files = parse_sums(&std::fs::read_to_string(top.join(SUMS_FILE))?)?.len();
    println!("bundle     {} (format {})", m.release_id, m.bundle_format);
    println!("arch       {} (glibc {} or newer)", m.arch, m.glibc_floor);
    println!(
        "validator  {} {}{}",
        m.validator.version,
        m.validator.commit,
        if m.validator.tree_clean { "" } else { " (tree not clean)" }
    );
    println!(
        "cli        {} {}{}",
        m.cli.version,
        m.cli.commit,
        if m.cli.tree_clean { "" } else { " (tree not clean)" }
    );
    println!(
        "postgres   {} (source sha256 {}; pgvector {} {})",
        m.postgres.version,
        m.postgres.sha256.as_deref().unwrap_or("-"),
        m.pgvector.version,
        m.pgvector.commit.as_deref().unwrap_or("-")
    );
    if let Some(r) = &m.rustc {
        println!("rustc      {r}");
    }
    if let Some(b) = &m.built_at {
        println!("built      {b}");
    }
    println!("sbom       {}", if m.sbom { "shipped" } else { "not shipped" });
    println!("files      {files} listed, {} symlinks", m.symlinks.len());
    println!("INSPECT-OK {}", m.release_id);
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub const ID: &str = "0.10.4-0123456789ab";

    /// A unique scratch directory under the system temp dir.
    pub fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("knishio-bundle-test-{name}-{}-{}", std::process::id(), proc::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    pub fn host() -> HostFacts {
        HostFacts { arch: "x86_64".into(), glibc: "2.39".into() }
    }

    pub fn shake(bytes: &[u8]) -> String {
        shake256_reader(bytes).unwrap()
    }

    /// Rewrite `SHAKE256SUMS` over every regular file of `top` (except itself).
    pub fn write_sums(top: &Path) {
        let mut tree = Tree::default();
        walk(top, "", &mut tree).unwrap();
        let mut out = String::new();
        for p in tree.files.iter().filter(|p| *p != SUMS_FILE) {
            out.push_str(&format!("{}  {p}\n", shake(&std::fs::read(top.join(p)).unwrap())));
        }
        std::fs::write(top.join(SUMS_FILE), out).unwrap();
    }

    pub fn manifest_value() -> serde_json::Value {
        json!({
            "bundleFormat": 1,
            "releaseId": ID,
            "arch": "x86_64",
            "glibcFloor": "2.35",
            "builtAt": "2026-12-04T00:00:00Z",
            "validator": {"version": "0.10.4", "commit": "0123456789ab0123456789ab0123456789abcdef", "treeClean": true, "shake256": shake(b"validator")},
            "cli": {"version": "0.2.12", "commit": "4b56b206bfa364caf893373bfae380d5f9756975", "treeClean": true, "shake256": shake(b"cli")},
            "postgres": {"version": "19.0", "major": "19", "sha256": "a89f"},
            "pgvector": {"version": "0.8.7", "commit": "f37c"},
            "rustc": "rustc 1.94.1",
            "sbom": false,
            "symlinks": {"pgsql/lib/libpq.so.5": "libpq.so.5.19"},
            "futureField": {"ignored": true}
        })
    }

    pub fn write_manifest(top: &Path, v: &serde_json::Value) {
        std::fs::write(top.join("manifest.json"), serde_json::to_string_pretty(v).unwrap()).unwrap();
        write_sums(top);
    }

    /// A valid unpacked bundle; returns (stage, top).
    pub fn fixture(name: &str) -> (PathBuf, PathBuf) {
        let stage = scratch(name);
        let top = stage.join(format!("{TOP_PREFIX}{ID}"));
        for d in ["bin", "pgsql/bin", "pgsql/lib", "share/rollback", "share/postgres-init"] {
            std::fs::create_dir_all(top.join(d)).unwrap();
        }
        std::fs::write(top.join("bin/knishio-validator"), b"validator").unwrap();
        std::fs::write(top.join("bin/knishio"), b"cli").unwrap();
        std::fs::write(top.join("pgsql/bin/psql"), b"psql").unwrap();
        std::fs::write(top.join("pgsql/lib/libpq.so.5.19"), b"libpq").unwrap();
        std::os::unix::fs::symlink("libpq.so.5.19", top.join("pgsql/lib/libpq.so.5")).unwrap();
        std::fs::write(top.join("share/rollback/20261204000001_x.down.sql"), b"BEGIN; COMMIT;").unwrap();
        std::fs::write(top.join("share/postgres-init/20-grants.sql"), b"-- grants").unwrap();
        std::fs::write(top.join("share/health-monitor.sh"), b"#!/bin/sh\n").unwrap();
        write_manifest(&top, &manifest_value());
        (stage, top)
    }

    fn err_of(stage: &Path) -> String {
        format!("{:#}", verify_stage(stage, Some(&host())).unwrap_err())
    }

    #[test]
    fn verify_stage_accepts_valid_bundle() {
        let (stage, top) = fixture("valid");
        let (m, found) = verify_stage(&stage, Some(&host())).unwrap();
        assert_eq!(m.release_id, ID);
        assert_eq!(m.postgres.major, "19");
        assert_eq!(found, top);
        // The numeric form of postgres.major is accepted too.
        let mut v = manifest_value();
        v["postgres"]["major"] = json!(19);
        write_manifest(&top, &v);
        assert_eq!(verify_stage(&stage, Some(&host())).unwrap().0.postgres.major, "19");

        // ingest: fixed modes, symlinks recreated, sums and manifest copied.
        let dest = stage.join("release");
        ingest(&top, &m, &dest).unwrap();
        let mode = |p: &str| std::fs::metadata(dest.join(p)).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode("bin/knishio-validator"), 0o755);
        assert_eq!(mode("pgsql/bin/psql"), 0o755);
        assert_eq!(mode("share/health-monitor.sh"), 0o755);
        assert_eq!(mode("pgsql/lib/libpq.so.5.19"), 0o644);
        assert_eq!(mode("manifest.json"), 0o644);
        assert_eq!(mode(SUMS_FILE), 0o644);
        assert_eq!(mode("pgsql/lib"), 0o755);
        assert_eq!(std::fs::read_link(dest.join("pgsql/lib/libpq.so.5")).unwrap(), Path::new("libpq.so.5.19"));
        assert_eq!(std::fs::read(dest.join("bin/knishio")).unwrap(), b"cli");
        assert!(ingest(&top, &m, &dest).is_err(), "an existing destination is refused");
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn verify_stage_rejects_hash_mismatch() {
        let (stage, top) = fixture("hash");
        std::fs::write(top.join("bin/knishio"), b"cli!").unwrap();
        assert_eq!(err_of(&stage), "digest mismatch: bin/knishio");
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn verify_stage_rejects_unlisted_file() {
        let (stage, top) = fixture("unlisted");
        std::fs::write(top.join("bin/extra"), b"x").unwrap();
        assert_eq!(err_of(&stage), "unlisted file in bundle: bin/extra");
        std::fs::remove_file(top.join("bin/extra")).unwrap();
        // An unlisted symlink is refused too.
        std::os::unix::fs::symlink("knishio", top.join("bin/alias")).unwrap();
        assert_eq!(err_of(&stage), "unlisted file in bundle: bin/alias");
        std::fs::remove_file(top.join("bin/alias")).unwrap();
        // A second top-level entry is refused.
        std::fs::write(stage.join("stray"), b"x").unwrap();
        assert!(err_of(&stage).contains("exactly one top-level"));
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn verify_stage_rejects_path_traversal() {
        let (stage, top) = fixture("traversal");
        let sums = std::fs::read_to_string(top.join(SUMS_FILE)).unwrap();
        for bad in ["../outside", "/etc/passwd", "bin/../bin/knishio", "bin//knishio", "./bin/knishio"] {
            std::fs::write(top.join(SUMS_FILE), format!("{sums}{}  {bad}\n", shake(b"x"))).unwrap();
            assert_eq!(err_of(&stage), format!("unsafe path in {SUMS_FILE}: {bad}"), "{bad}");
        }
        // Malformed lines: uppercase hex, one space, short digest.
        let line = format!("{}  bin/knishio", shake(b"cli").to_uppercase());
        std::fs::write(top.join(SUMS_FILE), format!("{line}\n")).unwrap();
        assert!(err_of(&stage).contains("line 1 is malformed"));
        std::fs::write(top.join(SUMS_FILE), format!("{} bin/knishio\n", shake(b"cli"))).unwrap();
        assert!(err_of(&stage).contains("line 1 is malformed"));
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn verify_stage_rejects_symlink_target_with_slash() {
        let (stage, top) = fixture("symlink");
        std::fs::remove_file(top.join("pgsql/lib/libpq.so.5")).unwrap();
        std::os::unix::fs::symlink("../lib/libpq.so.5.19", top.join("pgsql/lib/libpq.so.5")).unwrap();
        let mut v = manifest_value();
        v["symlinks"] = json!({"pgsql/lib/libpq.so.5": "../lib/libpq.so.5.19"});
        write_manifest(&top, &v);
        assert!(err_of(&stage).contains("must be a file name in the same directory"), "{}", err_of(&stage));
        // A target that is not a listed file is refused as well.
        v["symlinks"] = json!({"pgsql/lib/libpq.so.5": "libmissing.so"});
        write_manifest(&top, &v);
        assert!(err_of(&stage).contains("is not a listed file"), "{}", err_of(&stage));
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn verify_stage_rejects_unknown_format() {
        let (stage, top) = fixture("format");
        let mut v = manifest_value();
        v["bundleFormat"] = json!(2);
        write_manifest(&top, &v);
        assert_eq!(
            err_of(&stage),
            "this admin CLI does not understand bundle format 2; install a newer /usr/local/bin/knishio as root"
        );
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn verify_stage_rejects_wrong_arch() {
        let (stage, top) = fixture("arch");
        let mut v = manifest_value();
        v["arch"] = json!("aarch64");
        write_manifest(&top, &v);
        assert_eq!(err_of(&stage), "the bundle is built for aarch64; this host is x86_64");
        // inspect without host facts does not check the architecture.
        assert!(verify_stage(&stage, None).is_ok());
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn verify_stage_rejects_newer_glibc_floor() {
        let (stage, top) = fixture("glibc");
        let mut v = manifest_value();
        v["glibcFloor"] = json!("2.40");
        write_manifest(&top, &v);
        assert_eq!(err_of(&stage), "the bundle needs glibc 2.40 or newer; this host has 2.39");
        // Numeric, not lexical: 2.4 is older than 2.39.
        v["glibcFloor"] = json!("2.4");
        write_manifest(&top, &v);
        assert!(verify_stage(&stage, Some(&host())).is_ok());
        std::fs::remove_dir_all(&stage).unwrap();
    }

    #[test]
    fn release_id_and_digest_helpers() {
        assert!(release_id_ok(ID));
        for bad in ["", ".", "..", ".hidden", "a/b", "a b", &"x".repeat(65)] {
            assert!(!release_id_ok(bad), "{bad:?}");
        }
        // hashlib.shake_256(b"abc").hexdigest(32)
        let dir = scratch("digest");
        std::fs::write(dir.join("abc"), b"abc").unwrap();
        assert_eq!(
            shake256_file(&dir.join("abc")).unwrap(),
            "483366601360a8771c6863080cc4114d8db44530f8f1e1ee4f94ea37e78b5739"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
