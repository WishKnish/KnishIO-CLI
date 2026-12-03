//! Health check endpoints via HTTP.

use anyhow::Result;
use colored::Colorize;
use serde_json::Value;

use crate::output;

fn client(insecure_tls: bool) -> Result<reqwest::Client> {
    crate::http::client(insecure_tls, crate::http::DEFAULT_TIMEOUT)
}

async fn get_endpoint(
    base: &str,
    path: &str,
    insecure_tls: bool,
) -> Result<(u16, String)> {
    let url = format!("{}{}", base, path);
    let resp = client(insecure_tls)?
        .get(&url)
        .send()
        .await
        .map_err(|e| {
            let err_str = format!("{:?}", e).to_lowercase();
            if err_str.contains("certificate")
                || err_str.contains("ssl")
                || err_str.contains("tls")
                || err_str.contains("verify")
                || err_str.contains("handshake")
            {
                anyhow::anyhow!(
                    "TLS certificate error: {}\n\
                     Hint: pass --insecure, set insecure_tls = true in knishio.toml, or export KNISHIO_INSECURE_TLS=true for self-signed certs",
                    e
                )
            } else {
                anyhow::anyhow!("Connection failed: {} — is the validator running?", e)
            }
        })?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    Ok((status, body))
}

pub async fn healthz(base: &str, insecure_tls: bool) -> Result<()> {
    let (status, body) = get_endpoint(base, "/healthz", insecure_tls).await?;
    if status == 200 {
        output::success(&format!("Healthy ({})", base));
    } else {
        output::error(&format!("Unhealthy — HTTP {} : {}", status, body));
    }
    Ok(())
}

/// Richer health probe: hits `/health` (not `/healthz`) which includes
/// DB connectivity + latency, cache stats, and the validator version.
/// Used when `knishio health --full` is invoked.
pub async fn health_full(cfg: &crate::config::ValidatorConfig) -> Result<()> {
    let resp = crate::http::ops_get(cfg, "/health", crate::http::DEFAULT_TIMEOUT).await?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();

    if status != 200 {
        output::error(&format!(
            "Unhealthy — {} : {}",
            crate::http::ops_status_hint(status, "/health"),
            body.trim()
        ));
        return Ok(());
    }
    let base = cfg.ops_base_url();

    let json: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            output::error("Could not parse /health response as JSON");
            println!("{}", body);
            return Ok(());
        }
    };

    let overall = json
        .get("status")
        .and_then(|s| s.as_str())
        .unwrap_or("unknown");
    let version = json
        .get("version")
        .and_then(|s| s.as_str())
        .unwrap_or("?");

    if overall == "healthy" {
        output::success(&format!("Healthy ({}) · v{}", base, version));
    } else {
        output::error(&format!("Status: {} ({}) · v{}", overall, base, version));
    }

    output::header("Database");
    if let Some(db) = json.get("database") {
        let status = db.get("status").and_then(|s| s.as_str()).unwrap_or("?");
        let latency = db.get("latency_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        let status_label = if status == "connected" {
            status.green().to_string()
        } else {
            status.yellow().to_string()
        };
        println!("  status        {}", status_label);
        println!("  latency       {} ms", latency);
    } else {
        println!("  {}", "(no database section in response)".dimmed());
    }

    output::header("Query-embedding cache");
    if let Some(cache) = json.get("cache") {
        let entries = cache.get("entries").and_then(|v| v.as_u64()).unwrap_or(0);
        let hit_ratio = cache
            .get("hit_ratio")
            .and_then(|v| v.as_str())
            .unwrap_or("0.00");
        println!("  entries       {}", entries);
        println!("  hit ratio     {}", hit_ratio);
    } else {
        println!("  {}", "(no cache section in response)".dimmed());
    }

    Ok(())
}

pub async fn readyz(base: &str, full: bool, insecure_tls: bool) -> Result<()> {
    let (status, body) = get_endpoint(base, "/readyz", insecure_tls).await?;
    if status == 200 {
        output::success("Ready");
    } else {
        output::error(&format!("Not ready — HTTP {}", status));
    }
    if full {
        if let Ok(json) = serde_json::from_str::<Value>(&body) {
            println!("{}", serde_json::to_string_pretty(&json).unwrap_or(body));
        } else {
            println!("{}", body);
        }
    }
    Ok(())
}

pub async fn db_check(cfg: &crate::config::ValidatorConfig) -> Result<()> {
    let resp = crate::http::ops_get(cfg, "/db-check", crate::http::DEFAULT_TIMEOUT).await?;
    let status = resp.status().as_u16();
    let body = resp.text().await.unwrap_or_default();
    db_check_report(status, &body)
}

/// 401/403/404 mean the ops path is not reachable here. Any other status
/// (notably 503, which the validator returns with the full report when the
/// schema is inconsistent or migrations are pending) carries the body to render.
fn db_check_report(status: u16, body: &str) -> Result<()> {
    if matches!(status, 401 | 403 | 404) {
        anyhow::bail!(
            "{}: {}",
            crate::http::ops_status_hint(status, "/db-check"),
            body.trim()
        );
    }
    if render_db_check(body) {
        Ok(())
    } else {
        anyhow::bail!("database check failed (HTTP {status}); see the report above")
    }
}

/// Render a `/db-check` body. Returns `true` only when the body parses and
/// reports a consistent schema with current migrations.
fn render_db_check(body: &str) -> bool {
    let Ok(json) = serde_json::from_str::<Value>(body) else {
        println!("{}", body);
        return false;
    };
    {
        let is_consistent = json
            .get("consistency")
            .and_then(|c| c.get("is_consistent"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let mut ok = is_consistent;

        if is_consistent {
            output::success("Database consistency check passed");
        } else {
            output::error("Database consistency check FAILED");
        }

        if let Some(migrations) = json.get("migrations") {
            let applied = migrations
                .get("applied_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let expected = migrations
                .get("expected_count")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let is_current = migrations
                .get("is_current")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            ok = ok && is_current;

            output::header("Migrations");
            println!("  Applied: {} / {} expected", applied, expected);
            if is_current {
                println!("  {}", "Up to date".green());
            } else {
                println!("  {}", "Migrations pending!".yellow());
            }

            if let Some(failed) = migrations.get("failed_migrations").and_then(|v| v.as_array()) {
                if !failed.is_empty() {
                    output::header("Failed Migrations");
                    for m in failed {
                        println!("  {} {}", "•".red(), m.as_str().unwrap_or("unknown"));
                    }
                }
            }
        }

        if let Some(consistency) = json.get("consistency") {
            let mut issues: Vec<String> = Vec::new();

            if let Some(tables) = consistency.get("missing_tables").and_then(|v| v.as_array()) {
                for t in tables {
                    issues.push(format!("Missing table: {}", t.as_str().unwrap_or("?")));
                }
            }
            if let Some(triggers) = consistency.get("missing_triggers").and_then(|v| v.as_array())
            {
                for t in triggers {
                    issues.push(format!("Missing trigger: {}", t.as_str().unwrap_or("?")));
                }
            }

            if !issues.is_empty() {
                output::header("Issues");
                for issue in &issues {
                    println!("  {} {}", "•".red(), issue);
                }
            }
        }
        ok
    }
}

#[cfg(test)]
mod db_check_tests {
    use super::*;

    #[test]
    fn db_check_renders_503_body() {
        let pending = r#"{"consistency":{"is_consistent":true},"migrations":{"applied_count":83,"expected_count":84,"is_current":false}}"#;
        let err = db_check_report(503, pending).unwrap_err().to_string();
        assert!(err.contains("see the report above"), "{err}");
        assert!(!err.contains("is_current"), "raw body must not replace the report: {err}");
        let current = r#"{"consistency":{"is_consistent":true},"migrations":{"applied_count":84,"expected_count":84,"is_current":true}}"#;
        assert!(db_check_report(200, current).is_ok());
        assert!(db_check_report(404, current).is_err());
    }
}
