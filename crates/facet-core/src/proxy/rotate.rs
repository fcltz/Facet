use std::time::Duration;

use crate::error::{AppError, AppResult, ErrorCode};
use crate::models::proxy::{ProxyCheckOutcome, ProxyCheckStatus, ProxyRotateResult, ProxySummary};

use super::checker::{CancelToken, ProxyChecker};
use super::forwarder::UpstreamProxy;
use super::pool::ForwarderPool;

const DEFAULT_ATTEMPTS: usize = 5;
const DEFAULT_DELAY: Duration = Duration::from_secs(3);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone)]
pub struct RotateOptions {
    pub proxy_id: String,
    pub change_ip_url: String,
    pub previous_ip: Option<String>,
    pub upstream: UpstreamProxy,
    pub attempts: usize,
    pub delay: Duration,
    pub timeout: Duration,
}

impl RotateOptions {
    pub fn new(
        proxy_id: impl Into<String>,
        change_ip_url: impl Into<String>,
        previous_ip: Option<String>,
        upstream: UpstreamProxy,
    ) -> Self {
        Self {
            proxy_id: proxy_id.into(),
            change_ip_url: change_ip_url.into(),
            previous_ip,
            upstream,
            attempts: DEFAULT_ATTEMPTS,
            delay: DEFAULT_DELAY,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RotateOutcome {
    pub outcome: ProxyCheckOutcome,
    pub previous_ip: Option<String>,
    pub current_ip: Option<String>,
    pub changed: bool,
    pub running_profile_ids: Vec<String>,
}

/// Calls the provider's IP-rotation URL directly, closes active tunnels in `ForwarderPool`,
/// and re-checks the proxy until the exit IP changes (or attempts are exhausted).
pub async fn rotate_ip(
    checker: &ProxyChecker,
    pool: Option<&ForwarderPool>,
    options: RotateOptions,
    cancel: Option<&CancelToken>,
) -> AppResult<RotateOutcome> {
    let url = options.change_ip_url.trim();
    if url.is_empty() {
        return Err(AppError::new(
            ErrorCode::ProxyRotateFailed,
            "Este proxy não tem URL de troca de IP",
        ));
    }

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(options.timeout)
        .user_agent("Facet")
        .build()
        .map_err(|e| {
            AppError::new(
                ErrorCode::ProxyRotateFailed,
                format!("Erro ao inicializar cliente HTTP: {e}"),
            )
        })?;

    let resp = client.get(url).send().await.map_err(|err| {
        if err.is_timeout() {
            AppError::new(
                ErrorCode::ProxyRotateFailed,
                "A URL de troca de IP não respondeu a tempo",
            )
        } else {
            AppError::new(
                ErrorCode::ProxyRotateFailed,
                "Não foi possível chamar a URL de troca de IP",
            )
        }
    })?;

    let status = resp.status();
    if !status.is_success() {
        return Err(AppError::new(
            ErrorCode::ProxyRotateFailed,
            format!("A URL de troca de IP respondeu HTTP {}", status.as_u16()),
        ));
    }

    // Close active connections in the pool so open browser profiles use the rotated IP.
    let running_profile_ids = pool
        .map(|p| p.close_connections_for_proxy(&options.proxy_id))
        .unwrap_or_default();

    let attempts = options.attempts.max(1);
    let mut outcome = checker.check(&options.upstream, cancel).await;
    for _ in 1..attempts {
        if outcome.status == ProxyCheckStatus::Online
            && outcome.exit_ip.is_some()
            && outcome.exit_ip != options.previous_ip
        {
            break;
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            break;
        }
        tokio::time::sleep(options.delay).await;
        outcome = checker.check(&options.upstream, cancel).await;
    }

    let current_ip = outcome.exit_ip.clone();
    let changed = outcome.status == ProxyCheckStatus::Online
        && current_ip.is_some()
        && current_ip != options.previous_ip;

    Ok(RotateOutcome {
        outcome,
        previous_ip: options.previous_ip,
        current_ip,
        changed,
        running_profile_ids,
    })
}

/// Builds a `ProxyRotateResult` from the pre-rotation `ProxySummary`, the newly persisted
/// `ProxySummary` (from `ProxyRepository::save_check`), and the `RotateOutcome`.
pub fn build_rotate_result(
    before: &ProxySummary,
    saved: ProxySummary,
    rotate: RotateOutcome,
) -> ProxyRotateResult {
    let country_changed = matches!(
        (&before.country_code, &saved.country_code),
        (Some(prev), Some(curr)) if prev != curr
    );
    let fingerprint_changed = before.country_code != saved.country_code
        || before.timezone != saved.timezone
        || before.latitude != saved.latitude
        || before.longitude != saved.longitude;

    ProxyRotateResult {
        proxy: saved,
        previous_ip: rotate.previous_ip,
        current_ip: rotate.current_ip,
        changed: rotate.changed,
        country_changed,
        fingerprint_changed,
        running_profile_ids: rotate.running_profile_ids,
    }
}
