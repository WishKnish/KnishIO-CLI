//! `knishio bundle` commands that run offline: the deploy client without
//! `--execute`, the forced-command refusal of `receive`, and `inspect` on a
//! missing file.

use std::path::PathBuf;
use std::process::Command;

fn knishio() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_knishio"));
    // Keep a developer's knishio.toml / environment out of the test.
    c.current_dir(env!("CARGO_TARGET_TMPDIR"))
        .env_remove("KNISHIO_URL")
        .env_remove("SSH_ORIGINAL_COMMAND");
    c
}

fn tmpdir(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("bundle-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn bundle_deploy_without_execute_prints_the_command() {
    let dir = tmpdir("deploy");
    let tarball = dir.join("x.tar.gz");
    std::fs::write(&tarball, b"abc").unwrap();
    let out = knishio()
        .args(["bundle", "deploy", "--host", "h"])
        .arg(&tarball)
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // SHAKE256 of b"abc" (hashlib.shake_256(b"abc").hexdigest(32)).
    let want = format!(
        "ssh -o BatchMode=yes -o ConnectTimeout=10 h 'upgrade 483366601360a8771c6863080cc4114d8db44530f8f1e1ee4f94ea37e78b5739' < {}",
        tarball.display()
    );
    assert!(stdout.lines().any(|l| l == want), "stdout: {stdout}");

    let out = knishio().args(["bundle", "deploy", "--host", "h", "--rollback"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l == "ssh -o BatchMode=yes -o ConnectTimeout=10 h 'rollback'"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn bundle_receive_refuses_unknown_command_with_exit_2() {
    for cmd in ["upgrade xyz", "upgrade 483366601360a8771c6863080cc4114d8db44530f8f1e1ee4f94ea37e78b5739; id", "sh"] {
        let out = knishio()
            .args(["bundle", "receive"])
            .env("SSH_ORIGINAL_COMMAND", cmd)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{cmd:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("RECEIVE-REFUSED unknown command"),
            "{cmd:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // No SSH_ORIGINAL_COMMAND at all: refused the same way.
    let out = knishio().args(["bundle", "receive"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn bundle_inspect_missing_file_exits_1() {
    let missing = tmpdir("inspect").join("nope.tar.gz");
    let out = knishio().args(["bundle", "inspect"]).arg(&missing).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("bundle tarball not found"), "stderr: {stderr}");
}

fn shake256(bytes: &[u8]) -> String {
    use shake::{ExtendableOutput, Update, XofReader};
    let mut h = shake::Shake256::default();
    h.update(bytes);
    let mut out = [0u8; 32];
    h.finalize_xof().read(&mut out);
    hex::encode(out)
}

/// A tarball built the way deploy/bundle/build.sh builds one, unpacked by the
/// system `tar` and verified by `inspect`; one changed byte makes it fail.
#[test]
fn bundle_inspect_verifies_a_tarball() {
    let dir = tmpdir("inspect-ok");
    let id = "1.0.0-0123456789ab";
    let top = dir.join("stage").join(format!("knishio-bundle-{id}"));
    std::fs::create_dir_all(top.join("bin")).unwrap();
    std::fs::create_dir_all(top.join("pgsql/lib")).unwrap();
    let files: [(&str, &[u8]); 3] = [
        ("bin/knishio-validator", b"validator"),
        ("bin/knishio", b"cli"),
        ("pgsql/lib/libpq.so.5.19", b"libpq"),
    ];
    for (p, b) in files {
        std::fs::write(top.join(p), b).unwrap();
    }
    std::os::unix::fs::symlink("libpq.so.5.19", top.join("pgsql/lib/libpq.so.5")).unwrap();
    let arch = String::from_utf8(Command::new("uname").arg("-m").output().unwrap().stdout).unwrap();
    let manifest = serde_json::json!({
        "bundleFormat": 1, "releaseId": id, "arch": arch.trim(), "glibcFloor": "2.17",
        "validator": {"version": "1.0.0", "commit": "0123456789ab0123456789ab0123456789abcdef", "treeClean": true, "shake256": shake256(b"validator")},
        "cli": {"version": "0.2.12", "commit": "4b56b206bfa364caf893373bfae380d5f9756975", "treeClean": true, "shake256": shake256(b"cli")},
        "postgres": {"version": "19.0", "major": "19", "sha256": "a89f"},
        "pgvector": {"version": "0.8.7", "commit": "f37c"},
        "sbom": false,
        "symlinks": {"pgsql/lib/libpq.so.5": "libpq.so.5.19"}
    });
    let manifest = serde_json::to_vec_pretty(&manifest).unwrap();
    std::fs::write(top.join("manifest.json"), &manifest).unwrap();
    let mut listed: Vec<(&str, &[u8])> = files.to_vec();
    listed.push(("manifest.json", &manifest));
    listed.sort();
    let sums: String = listed.iter().map(|(p, b)| format!("{}  {p}\n", shake256(b))).collect();
    std::fs::write(top.join("SHAKE256SUMS"), sums).unwrap();

    let pack = |name: &str| {
        let tarball = dir.join(name);
        let ok = Command::new("tar")
            .arg("-C")
            .arg(dir.join("stage"))
            .arg("-czf")
            .arg(&tarball)
            .arg(format!("knishio-bundle-{id}"))
            .status()
            .unwrap()
            .success();
        assert!(ok);
        tarball
    };
    let good = pack("good.tar.gz");
    let out = knishio().args(["bundle", "inspect"]).arg(&good).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.lines().any(|l| l == format!("INSPECT-OK {id}")), "{stdout}");

    std::fs::write(top.join("bin/knishio"), b"clI").unwrap();
    let bad = pack("bad.tar.gz");
    let out = knishio().args(["bundle", "inspect"]).arg(&bad).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("digest mismatch: bin/knishio"));
    std::fs::remove_dir_all(&dir).unwrap();
}
