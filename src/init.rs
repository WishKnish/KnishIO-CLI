//! `knishio init` — interactive first-time production setup.
//!
//! Generates:
//! - `knishio.toml` with production defaults
//! - `secrets/` directory with jwt_secret, db_password (bootstrap superuser),
//!   db_migrator_password, db_app_password, db_url (serving role),
//!   db_migration_url (schema owner) and validator_kem_secret
//! - `.env.production` from template
//! - Self-signed TLS certificates (optional)

use anyhow::{Context, Result};
use std::fs;
use std::path::Path;
use std::process::Stdio;
use tokio::process::Command;

use crate::output;

/// Characters used for generating database passwords (no shell-hostile chars).
const PASSWORD_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// Run the init workflow in the given project directory.
///
/// `force=true` regenerates `.env.production`, `knishio.toml`, and certs/
/// (when `generate_tls=true`) even if they exist. `secrets/` is always
/// preserved — for full regeneration, operator runs
/// `rm -rf secrets/ && knishio init --force`.
pub async fn run(
    project_dir: &Path,
    generate_tls: bool,
    cors_origins: Option<&str>,
    force: bool,
) -> Result<()> {
    let validator_dir = find_validator_dir(project_dir)?;

    output::info("Initializing KnishIO production deployment...");
    if force {
        output::info("  --force: regenerating config files (secrets/ preserved)");
    }

    // 1. Generate secrets (always preserved on re-run for safety)
    let secrets_dir = validator_dir.join("secrets");
    generate_secrets(&secrets_dir)?;

    // 2. Generate knishio.toml
    generate_config(&validator_dir, force)?;

    // 3. Generate .env.production
    generate_env(&validator_dir, cors_origins, force)?;

    // 4. Optionally generate TLS certs
    if generate_tls {
        generate_tls_certs(&validator_dir, force).await?;
    } else {
        let certs_dir = validator_dir.join("certs");
        if !certs_dir.join("server.pem").exists() {
            output::warn("No TLS certificates found in certs/");
            output::info("  Run: knishio init --tls   to generate self-signed certs");
            output::info("  Or place your own server.pem + server-key.pem in certs/");
        }
    }

    // 5. Ensure required directories exist
    fs::create_dir_all(validator_dir.join("backups"))
        .context("Failed to create backups directory")?;
    fs::create_dir_all(validator_dir.join("models"))
        .context("Failed to create models directory")?;

    // 6. Print next steps
    println!();
    output::success("Production setup complete!");
    println!();
    output::info("Next steps:");
    output::info("  1. Review .env.production — set CORS_ORIGINS to your domain");
    output::info("  2. knishio start --build -d");
    output::info("  3. knishio cell create YOUR_CELL_NAME");
    output::info("  4. knishio full   (verify everything is healthy)");
    println!();
    output::info("Files created:");
    output::info("  secrets/          — JWT + ML-KEM secrets, DB credentials");
    output::info("  knishio.toml      — CLI config (points to production compose)");
    output::info("  .env.production   — environment config");
    if generate_tls {
        output::info("  certs/            — self-signed TLS certificates");
    }

    Ok(())
}

/// Generate cryptographic secrets in the secrets directory.
///
/// A fresh directory gets every secret: `db_password` for the bootstrap superuser
/// `knishio` of the bundled Postgres, `db_migrator_password` and `db_app_password` for the
/// split roles the Postgres init scripts create, `db_url` (serving role `knishio_app`) and
/// `db_migration_url` (schema owner `knishio_migrator`, used only by the migrate step).
/// An existing directory keeps every file it has and only gains a missing
/// `validator_kem_secret` (installs made before the ML-KEM guard never received one, and
/// production refuses to boot without it). DB files are never backfilled: the passwords
/// already live in the database volume, so new files would not match it.
fn generate_secrets(secrets_dir: &Path) -> Result<()> {
    if secrets_dir.exists() {
        output::warn("secrets/ already exists — keeping existing secrets");
        output::info("  Delete secrets/ and re-run to regenerate all secrets");
        let kem_path = secrets_dir.join("validator_kem_secret");
        if !kem_path.exists() {
            write_secret(&kem_path, &generate_hex(64))?;
            output::success("Added missing secrets/validator_kem_secret (ML-KEM server identity)");
        }
        if !secrets_dir.join("db_migration_url").exists() {
            output::warn(
                "secrets/ predates the role split: follow the validator's BARE-METAL-DEPLOYMENT.md §13.2 before knishio start",
            );
        }
        return Ok(());
    }

    fs::create_dir_all(secrets_dir).context("Failed to create secrets directory")?;

    // JWT secret: 64-char hex
    write_secret(&secrets_dir.join("jwt_secret"), &generate_hex(64))?;

    // DB passwords: 32-char alphanumeric, one per role. `db_password` belongs to the
    // bootstrap superuser and is mounted only into the Postgres container.
    write_secret(&secrets_dir.join("db_password"), &generate_password(32))?;
    let migrator_password = generate_password(32);
    write_secret(&secrets_dir.join("db_migrator_password"), &migrator_password)?;
    let app_password = generate_password(32);
    write_secret(&secrets_dir.join("db_app_password"), &app_password)?;

    // DSNs: the validator serves as knishio_app; only the migrate step gets the owner's DSN.
    let db_url = format!("postgres://knishio_app:{}@postgres:5432/knishio", app_password);
    write_secret(&secrets_dir.join("db_url"), &db_url)?;
    let db_migration_url = format!(
        "postgres://knishio_migrator:{}@postgres:5432/knishio",
        migrator_password
    );
    write_secret(&secrets_dir.join("db_migration_url"), &db_migration_url)?;

    // ML-KEM server identity: 64-char hex, independent of the JWT secret
    write_secret(&secrets_dir.join("validator_kem_secret"), &generate_hex(64))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(secrets_dir, fs::Permissions::from_mode(0o700));
    }

    output::success("Generated secrets in secrets/");
    Ok(())
}

/// Write one secret file and restrict it to the owner (best-effort on non-Unix).
fn write_secret(path: &Path, value: &str) -> Result<()> {
    fs::write(path, value).with_context(|| format!("Failed to write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Generate knishio.toml pointing to the production compose file.
fn generate_config(validator_dir: &Path, force: bool) -> Result<()> {
    let config_path = validator_dir.join("knishio.toml");

    if config_path.exists() && !force {
        output::warn("knishio.toml already exists — skipping (use --force to regenerate)");
        return Ok(());
    }

    let content = r#"# KnishIO CLI configuration — generated by `knishio init`

[validator]
url = "https://localhost:8080"
ops_url = "http://127.0.0.1:9090"   # ops listener (OPS_BIND_ADDR), published on host loopback by docker-compose.production.yml
insecure_tls = true   # Set to false once you have real TLS certificates

[docker]
profile = "production"   # start/stop/etc use docker-compose.production.yml as the base
postgres_container = "knishio-postgres"
validator_container = "knishio-validator"

[database]
user = "knishio"
name = "knishio"
"#;

    fs::write(&config_path, content).context("Failed to write knishio.toml")?;
    output::success("Generated knishio.toml");
    Ok(())
}

/// Generate .env.production from the example template.
fn generate_env(validator_dir: &Path, cors_origins: Option<&str>, force: bool) -> Result<()> {
    let env_path = validator_dir.join(".env.production");

    if env_path.exists() && !force {
        output::warn(".env.production already exists — skipping (use --force to regenerate)");
        return Ok(());
    }

    let origins = cors_origins.unwrap_or("https://your-app.example.com");

    let content = format!(
        r#"# KnishIO Validator — Production Environment
# Generated by `knishio init`
#
# Secrets are in ./secrets/ (injected via Docker _FILE convention).
# Do NOT put passwords in this file.

# Allowed CORS origins (comma-separated, no wildcard)
CORS_ORIGINS={origins}

# Host port for the validator
VALIDATOR_PORT=8080

# ── AI Pipeline (Embedding + Generation) ─────────────────────────
# Set EMBEDDING_ENABLED=true and/or GENERATION_ENABLED=true to opt in.
# When enabled WITHOUT EMBEDDING_BASE_URL/EMBEDDING_MODEL, the validator
# auto-probes Docker Model Runner (localhost:12434) and ollama
# (localhost:11434) at startup, picks the smallest matching model, and
# fills the gaps. Explicit overrides are respected (auto-config only
# fills missing values).
#
# QA-020 caveat: enabling embedding adds ~150ms per molecule INSERT
# (synchronous embedding in the INSERT path; Round-20 async work is
# tracked separately). For high-throughput workloads, weigh the cost.
EMBEDDING_ENABLED=false
GENERATION_ENABLED=false
"#
    );

    fs::write(&env_path, content).context("Failed to write .env.production")?;
    output::success("Generated .env.production");
    Ok(())
}

/// Generate self-signed TLS certificates using openssl.
async fn generate_tls_certs(validator_dir: &Path, force: bool) -> Result<()> {
    let certs_dir = validator_dir.join("certs");

    if certs_dir.join("server.pem").exists()
        && certs_dir.join("server-key.pem").exists()
        && !force
    {
        output::warn(
            "TLS certificates already exist in certs/ — skipping (use --force to regenerate)",
        );
        return Ok(());
    }

    fs::create_dir_all(&certs_dir).context("Failed to create certs directory")?;

    output::info("Generating self-signed TLS certificate (valid 365 days)...");

    let status = Command::new("openssl")
        .args([
            "req",
            "-x509",
            "-newkey",
            "rsa:4096",
            "-keyout",
        ])
        .arg(certs_dir.join("server-key.pem"))
        .args(["-out"])
        .arg(certs_dir.join("server.pem"))
        .args([
            "-days",
            "365",
            "-nodes",
            "-subj",
            "/CN=knishio-validator",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("Failed to run openssl — is it installed?")?;

    if status.success() {
        output::success("Generated self-signed TLS certificate in certs/");
    } else {
        output::error("openssl certificate generation failed");
        output::info("  Install openssl and re-run, or place certificates manually");
    }

    Ok(())
}

/// Find the validator directory from the current working directory.
fn find_validator_dir(start: &Path) -> Result<std::path::PathBuf> {
    // If we're already in the validator dir
    if start.join("Dockerfile").exists() && start.join("migrations").is_dir() {
        return Ok(start.to_path_buf());
    }

    // Try common relative paths
    let candidates = [
        start.join("knishio-validator-rust"),
        start.join("servers").join("knishio-validator-rust"),
    ];

    for candidate in &candidates {
        if candidate.join("Dockerfile").exists() {
            return Ok(candidate.to_path_buf());
        }
    }

    // Walk up
    let mut dir = start.to_path_buf();
    loop {
        let candidate = dir.join("servers").join("knishio-validator-rust");
        if candidate.join("Dockerfile").exists() {
            return Ok(candidate);
        }
        if !dir.pop() {
            break;
        }
    }

    anyhow::bail!(
        "Could not find the knishio-validator-rust directory.\n\
         Run this command from inside the KnishIO project tree."
    )
}

/// Generate a hex string of the given length.
fn generate_hex(len: usize) -> String {
    (0..len)
        .map(|_| format!("{:x}", rand::random::<u8>() % 16))
        .collect()
}

/// Generate a random password using alphanumeric characters.
fn generate_password(len: usize) -> String {
    (0..len)
        .map(|_| {
            let idx = rand::random_range(0..PASSWORD_CHARS.len());
            PASSWORD_CHARS[idx] as char
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("knishio-init-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn read(dir: &Path, name: &str) -> String {
        fs::read_to_string(dir.join(name)).unwrap()
    }

    fn assert_hex64(s: &str) {
        assert_eq!(s.len(), 64, "expected 64 chars, got {s:?}");
        assert!(s.chars().all(|c| c.is_ascii_hexdigit()), "not hex: {s:?}");
    }

    #[test]
    fn fresh_dir_generates_split_role_secrets() {
        let secrets = tmpdir("fresh").join("secrets");
        generate_secrets(&secrets).unwrap();

        let kem = read(&secrets, "validator_kem_secret");
        let jwt = read(&secrets, "jwt_secret");
        assert_hex64(&kem);
        assert_hex64(&jwt);
        assert_ne!(kem, jwt, "ML-KEM identity must be independent of the JWT secret");

        let superuser = read(&secrets, "db_password");
        let migrator = read(&secrets, "db_migrator_password");
        let app = read(&secrets, "db_app_password");
        assert!(superuser != migrator && superuser != app && migrator != app, "one password per role");
        let db_url = read(&secrets, "db_url");
        assert!(db_url.starts_with("postgres://knishio_app:"), "{db_url}");
        assert!(db_url.contains(&app));
        assert!(!db_url.contains(&superuser), "the serving DSN must not carry the superuser password");
        let migration_url = read(&secrets, "db_migration_url");
        assert!(migration_url.starts_with("postgres://knishio_migrator:"), "{migration_url}");
        assert!(migration_url.contains(&migrator));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(secrets.join("validator_kem_secret")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn existing_dir_backfills_only_kem_secret() {
        let secrets = tmpdir("backfill").join("secrets");
        fs::create_dir_all(&secrets).unwrap();
        fs::write(secrets.join("jwt_secret"), "keep-jwt").unwrap();
        fs::write(secrets.join("db_password"), "keep-pw").unwrap();
        fs::write(secrets.join("db_url"), "keep-url").unwrap();

        generate_secrets(&secrets).unwrap();
        assert_eq!(read(&secrets, "jwt_secret"), "keep-jwt");
        assert_eq!(read(&secrets, "db_password"), "keep-pw");
        assert_eq!(read(&secrets, "db_url"), "keep-url");
        assert_hex64(&read(&secrets, "validator_kem_secret"));
        // A pre-split directory is reported, never half-upgraded: new role passwords would
        // not match the roles in the existing database volume.
        assert!(!secrets.join("db_migration_url").exists());
        assert!(!secrets.join("db_app_password").exists());

        fs::write(secrets.join("validator_kem_secret"), "keep-kem").unwrap();
        generate_secrets(&secrets).unwrap();
        assert_eq!(read(&secrets, "validator_kem_secret"), "keep-kem");
    }

    #[test]
    fn init_writes_ops_url() {
        let dir = tmpdir("opsurl");
        generate_config(&dir, false).unwrap();
        let parsed: toml::Value = toml::from_str(&read(&dir, "knishio.toml")).unwrap();
        assert_eq!(
            parsed["validator"]["ops_url"].as_str(),
            Some("http://127.0.0.1:9090")
        );
    }
}
