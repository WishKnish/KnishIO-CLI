//! Shared HTTP client construction + readiness polling.
//!
//! Every module that talks to the validator over HTTP builds its client here
//! so the TLS posture (`insecure_tls` → `danger_accept_invalid_certs`) and
//! timeout policy live in exactly one place.

use anyhow::{Context, Result};
use std::time::Duration;
use tokio::time::sleep;

/// Default request timeout for one-shot queries.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Shorter timeout for status/introspection endpoints.
pub const SHORT_TIMEOUT: Duration = Duration::from_secs(10);

/// Build an HTTP client with optional TLS verification skip.
pub fn client(insecure_tls: bool, timeout: Duration) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder().timeout(timeout);
    if insecure_tls {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().context("Failed to build HTTP client")
}

/// Like [`client`], but never follows redirects. Needed by checks that assert
/// on a redirect itself (e.g. verify's http→https 301 check) — the default
/// policy would follow it and mask the status.
pub fn client_no_redirect(insecure_tls: bool, timeout: Duration) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none());
    if insecure_tls {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.build().context("Failed to build HTTP client")
}

/// Send an HTTP GET to one of the 8 operational endpoints (`/metrics`, `/config`,
/// `/db-check`, `/p2p/status`, `/osmosis/status`, `/ai/status`, `/schema`, `/health`)
/// using `cfg.ops_base_url()` and attaching `Authorization: Bearer <ops_token>` ONLY
/// when `cfg.ops_token` is configured.
pub async fn ops_get(
    cfg: &crate::config::ValidatorConfig,
    path: &str,
    timeout: Duration,
) -> Result<reqwest::Response> {
    let url = format!("{}{}", cfg.ops_base_url(), path);
    let c = client(cfg.insecure_tls, timeout)?;
    let mut req = c.get(&url);
    if let Some(tok) = cfg.ops_token.as_deref().filter(|s| !s.trim().is_empty()) {
        if sends_token_in_clear(&url) {
            eprintln!(
                "warning: sending the ops bearer token over plain http to a non-loopback host ({})",
                cfg.ops_base_url()
            );
        }
        req = req.bearer_auth(tok);
    }
    req.send()
        .await
        .with_context(|| format!("Failed to GET {path} from {} — is the validator ops listener reachable?", cfg.ops_base_url()))
}

/// True when `url` is `http://` to a host that is not loopback (`localhost`,
/// `*.localhost`, `127.0.0.0/8`, `::1`, or IPv4-mapped `::ffff:127.0.0.0/8`),
/// i.e. a bearer token would cross the network in clear.
fn sends_token_in_clear(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    let host = parsed.host_str().unwrap_or("");
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<std::net::IpAddr>() {
        Ok(ip) => !ip.to_canonical().is_loopback(),
        Err(_) => {
            let trimmed = bare.trim_end_matches('.');
            !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case("localhost")
                && !trimmed
                    .to_ascii_lowercase()
                    .ends_with(".localhost")
        }
    }
}

/// Actionable operator hint when an operational endpoint returns 401/403/404.
pub fn ops_status_hint(status: u16, path: &str) -> String {
    match status {
        401 | 403 => format!(
            "{path} returned HTTP {status} — operational endpoint requires bearer auth; pass --ops-token / KNISHIO_OPS_TOKEN (or target OPS_BIND_ADDR via --ops-url / KNISHIO_OPS_URL)"
        ),
        404 => format!(
            "{path} returned HTTP {status} — operational endpoints are likely isolated on OPS_BIND_ADDR (or blocked at the edge); pass --ops-url / KNISHIO_OPS_URL (e.g. http://127.0.0.1:9090)"
        ),
        _ => format!("{path} returned HTTP {status}"),
    }
}

/// Poll `{base_url}/readyz` until it returns HTTP 200 or `timeout` elapses.
/// Returns `true` on ready. The validator returns 503 while migrations are
/// pending, so a plain success-status check is the correct readiness gate.
pub async fn wait_for_ready(
    base_url: &str,
    insecure_tls: bool,
    timeout: Duration,
    interval: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    let url = format!("{}/readyz", base_url.trim_end_matches('/'));
    while tokio::time::Instant::now() < deadline {
        if let Ok(c) = client(insecure_tls, SHORT_TIMEOUT) {
            if let Ok(resp) = c.get(&url).send().await {
                if resp.status().is_success() {
                    return true;
                }
            }
        }
        sleep(interval).await;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_token_in_clear_recognizes_loopback_variants() {
        assert!(!sends_token_in_clear("http://127.0.0.1:9090/health"));
        assert!(!sends_token_in_clear("http://[::1]:9090/health"));
        assert!(!sends_token_in_clear("http://[::ffff:127.0.0.1]:9090/health"));
        assert!(!sends_token_in_clear("http://localhost:9090/health"));
        assert!(!sends_token_in_clear("http://localhost.:9090/health"));
        assert!(!sends_token_in_clear("http://ops.localhost:9090/health"));
        assert!(!sends_token_in_clear("https://ops.example.com/health"));

        assert!(sends_token_in_clear("http://10.0.0.5:9090/health"));
        assert!(sends_token_in_clear("http://ops.example.com:9090/health"));
        assert!(sends_token_in_clear("http://[::ffff:10.0.0.5]:9090/health"));
    }
}
