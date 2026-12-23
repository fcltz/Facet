use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{watch, Semaphore};

use crate::error::{AppError, AppErrorPayload, AppResult, ErrorCode};
use crate::logger::Logger;
use crate::models::proxy::{ProxyCheckOutcome, ProxyCheckStatus};

use super::forwarder::{ForwarderOptions, ProxyForwarder, UpstreamProxy};
use super::geoip::{
    is_fatal_proxy_error, parse_trace, region_name, request_via_local_proxy, GeoIpClient,
    GeoResult, DEFAULT_TRACE_URL,
};
use super::parser::redact_secrets;
use super::real_ip::RealIpProbe;

pub const MAX_PARALLEL_CHECKS: usize = 8;
const DEFAULT_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
}

impl CancelToken {
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
        }
    }

    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.rx.borrow()
    }

    pub async fn cancelled(&self) {
        let mut rx = self.rx.clone();
        loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

pub struct CheckLimiter {
    semaphore: Arc<Semaphore>,
}

impl CheckLimiter {
    pub fn new(max_parallel: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(max_parallel.max(1))),
        }
    }

    pub fn default_limiter() -> Self {
        Self::new(MAX_PARALLEL_CHECKS)
    }

    pub async fn run<F, Fut, T>(
        &self,
        cancel: Option<&CancelToken>,
        task: F,
    ) -> AppResult<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(AppError::new(ErrorCode::Cancelled, "Verificação cancelada"));
        }

        let permit = match cancel {
            Some(token) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        return Err(AppError::new(ErrorCode::Cancelled, "Verificação cancelada"));
                    }
                    res = self.semaphore.acquire() => {
                        res.map_err(|_| AppError::new(ErrorCode::Cancelled, "Limiter fechado"))?
                    }
                }
            }
            None => self
                .semaphore
                .acquire()
                .await
                .map_err(|_| AppError::new(ErrorCode::Cancelled, "Limiter fechado"))?,
        };

        if cancel.is_some_and(CancelToken::is_cancelled) {
            drop(permit);
            return Err(AppError::new(ErrorCode::Cancelled, "Verificação cancelada"));
        }

        let output = match cancel {
            Some(token) => {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => {
                        drop(permit);
                        return Err(AppError::new(ErrorCode::Cancelled, "Verificação cancelada"));
                    }
                    res = task() => res,
                }
            }
            None => task().await,
        };
        drop(permit);
        Ok(output)
    }
}

impl Default for CheckLimiter {
    fn default() -> Self {
        Self::default_limiter()
    }
}

pub fn real_ip_error(ip: &str) -> AppError {
    AppError::with_details(
        ErrorCode::ProxyRealIp,
        format!(
            "O proxy está saindo pelo IP real desta conexão ({ip}): os sites veriam o seu IP verdadeiro"
        ),
        serde_json::json!({ "ip": ip, "reason": "realIp" }),
    )
}

/// Returns `Some(error)` when a check outcome must block launching a browser profile
/// (fatal proxy failure or real IP leak). Target-only or Geo-IP-only errors do not block launch.
pub fn launch_blocker(outcome: &ProxyCheckOutcome) -> Option<AppError> {
    let payload = outcome.error.as_ref()?;
    let err = AppError::from_payload(payload.clone());
    if err.code == ErrorCode::ProxyRealIp || is_fatal_proxy_error(&err) {
        Some(err)
    } else {
        None
    }
}

fn to_payload(error: &AppError, secrets: &[&str]) -> AppErrorPayload {
    let mut payload = error.to_payload();
    payload.message = redact_secrets(&payload.message, secrets);
    payload
}

#[derive(Clone)]
pub struct CheckerOptions {
    pub geo: Arc<GeoIpClient>,
    pub trace_url: String,
    pub real_ip: Option<RealIpProbe>,
    pub check_timeout: Duration,
    pub accept_invalid_certs: bool,
    pub logger: Logger,
}

impl CheckerOptions {
    pub fn new(geo: Arc<GeoIpClient>, logger: Logger) -> Self {
        Self {
            geo,
            trace_url: DEFAULT_TRACE_URL.to_string(),
            real_ip: None,
            check_timeout: DEFAULT_CHECK_TIMEOUT,
            accept_invalid_certs: false,
            logger,
        }
    }

    pub fn with_trace_url(mut self, url: impl Into<String>) -> Self {
        self.trace_url = url.into();
        self
    }

    pub fn with_real_ip(mut self, probe: RealIpProbe) -> Self {
        self.real_ip = Some(probe);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.check_timeout = timeout;
        self
    }
}

pub struct ProxyChecker {
    options: CheckerOptions,
}

impl ProxyChecker {
    pub fn new(options: CheckerOptions) -> Self {
        Self { options }
    }

    /// Full check using an ephemeral local forwarder for `proxy`.
    pub async fn check(
        &self,
        proxy: &UpstreamProxy,
        cancel: Option<&CancelToken>,
    ) -> ProxyCheckOutcome {
        let secret_owned = proxy.redacted_secrets();
        let secrets: Vec<&str> = secret_owned.iter().map(String::as_str).collect();

        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Self::offline(
                &AppError::new(ErrorCode::Cancelled, "Verificação cancelada"),
                &secrets,
            );
        }

        let forwarder = match ProxyForwarder::open(ForwarderOptions::new(
            proxy.clone(),
            self.options.logger.clone(),
        ))
        .await
        {
            Ok(fwd) => fwd,
            Err(err) => return Self::offline(&err, &secrets),
        };

        let outcome = self
            .check_port_internal(forwarder.port(), cancel, &secrets, Some(&forwarder))
            .await;
        forwarder.close().await;
        outcome
    }

    /// Checks an already-running local forwarder port (e.g., an active browser profile's forwarder).
    pub async fn check_port(
        &self,
        port: u16,
        cancel: Option<&CancelToken>,
        secrets: &[&str],
    ) -> ProxyCheckOutcome {
        self.check_port_internal(port, cancel, secrets, None).await
    }

    async fn check_port_internal(
        &self,
        port: u16,
        cancel: Option<&CancelToken>,
        secrets: &[&str],
        forwarder: Option<&ProxyForwarder>,
    ) -> ProxyCheckOutcome {
        if let Some(probe) = &self.options.real_ip {
            probe.warm();
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Self::offline(
                &AppError::new(ErrorCode::Cancelled, "Verificação cancelada"),
                secrets,
            );
        }

        let trace_fut = self.run_trace(port);
        let (trace_res, geo_res) = if !self.options.geo.has_cached_entries() {
            // No cached geo entries yet: run trace and Geo-IP lookup concurrently.
            let geo_fut = self.options.geo.lookup(port, None);
            let (t, g) = tokio::join!(trace_fut, geo_fut);
            (t, Some(g))
        } else {
            let t = trace_fut.await;
            (t, None)
        };

        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Self::offline(
                &AppError::new(ErrorCode::Cancelled, "Verificação cancelada"),
                secrets,
            );
        }

        let mut exit_ip: Option<String> = None;
        let mut trace_country: Option<String> = None;
        let mut latency_ms: Option<i64> = None;
        let mut trace_error: Option<AppError> = None;

        match trace_res {
            Ok((ip, country, ms)) => {
                exit_ip = ip;
                trace_country = country;
                latency_ms = Some(ms);
            }
            Err(err) => {
                let classified = Self::enrich_with_forwarder_health(err, forwarder);
                if is_fatal_proxy_error(&classified) {
                    return Self::offline(&classified, secrets);
                }
                trace_error = Some(classified);
            }
        }

        let geo_outcome = match geo_res {
            Some(res) => res,
            None => self.options.geo.lookup(port, exit_ip.as_deref()).await,
        };

        let mut geo: Option<GeoResult> = None;
        let mut geo_error: Option<AppError> = None;

        match geo_outcome {
            Ok(outcome) => {
                if latency_ms.is_none() {
                    latency_ms = outcome.tunnel_ms;
                }
                geo = Some(outcome.geo);
            }
            Err(err) => {
                let classified = Self::enrich_with_forwarder_health(err, forwarder);
                if exit_ip.is_none() {
                    let chosen = if is_fatal_proxy_error(&classified) {
                        classified
                    } else {
                        trace_error.unwrap_or(classified)
                    };
                    return Self::offline(&chosen, secrets);
                }
                if classified.code == ErrorCode::Cancelled || is_fatal_proxy_error(&classified) {
                    return Self::offline(&classified, secrets);
                }
                geo_error = Some(if classified.code == ErrorCode::GeoipFailed {
                    classified
                } else {
                    AppError::new(
                        ErrorCode::GeoipFailed,
                        format!("Geolocalização indisponível: {}", classified.message),
                    )
                });
            }
        }

        if exit_ip.is_none() && geo.as_ref().and_then(|g| g.ip.as_ref()).is_none() {
            if let Some(err) = trace_error {
                return Self::offline(&err, secrets);
            }
        }

        let geo_ref = geo.as_ref();
        let country_code = geo_ref
            .and_then(|g| g.country_code.clone())
            .or(trace_country);
        let country_name = geo_ref
            .and_then(|g| g.country_name.clone())
            .or_else(|| country_code.as_deref().and_then(region_name).map(str::to_string));
        let region = geo_ref.and_then(|g| g.region.clone());
        let city = geo_ref.and_then(|g| g.city.clone());
        let timezone = geo_ref.and_then(|g| g.timezone.clone());
        let latitude = geo_ref.and_then(|g| g.latitude);
        let longitude = geo_ref.and_then(|g| g.longitude);

        let geo_ip = geo_ref.and_then(|g| g.ip.clone());
        if let Some(leaked) = self
            .leaked_ip(&[exit_ip.as_deref(), geo_ip.as_deref()])
            .await
        {
            return ProxyCheckOutcome {
                status: ProxyCheckStatus::Offline,
                latency_ms: None,
                exit_ip: Some(leaked.clone()),
                country_code,
                country_name,
                region,
                city,
                timezone,
                latitude,
                longitude,
                error: Some(to_payload(&real_ip_error(&leaked), secrets)),
                checked_at: Utc::now().timestamp_millis(),
            };
        }

        ProxyCheckOutcome {
            status: ProxyCheckStatus::Online,
            latency_ms,
            exit_ip: geo_ip.or(exit_ip),
            country_code,
            country_name,
            region,
            city,
            timezone,
            latitude,
            longitude,
            error: geo_error.as_ref().map(|e| to_payload(e, secrets)),
            checked_at: Utc::now().timestamp_millis(),
        }
    }

    async fn run_trace(
        &self,
        port: u16,
    ) -> Result<(Option<String>, Option<String>, i64), AppError> {
        let (status, body, elapsed_ms) = request_via_local_proxy(
            port,
            &self.options.trace_url,
            self.options.check_timeout,
            self.options.accept_invalid_certs,
        )
        .await?;
        if status != 200 {
            return Err(AppError::new(
                ErrorCode::ProxyUnreachable,
                format!("Destino de teste respondeu HTTP {status}"),
            ));
        }
        let parsed = parse_trace(&body);
        Ok((parsed.ip, parsed.country_code, elapsed_ms))
    }

    async fn leaked_ip(&self, candidates: &[Option<&str>]) -> Option<String> {
        let probe = self.options.real_ip.as_ref()?;
        let mut seen = HashSet::new();
        for ip in candidates.iter().flatten() {
            if !seen.insert(*ip) {
                continue;
            }
            if probe.is_real_ip(Some(ip)).await {
                return Some((*ip).to_string());
            }
        }
        None
    }

    fn enrich_with_forwarder_health(
        err: AppError,
        forwarder: Option<&ProxyForwarder>,
    ) -> AppError {
        if err.code == ErrorCode::ProxyAuthFailed {
            return err;
        }
        let Some(fwd) = forwarder else {
            return err;
        };
        let health = fwd.health();
        if let Some(last) = health.last_error {
            let lower = last.to_ascii_lowercase();
            if lower.contains("recusou o usuário ou a senha") || lower.contains("http 407") {
                return AppError::with_details(
                    ErrorCode::ProxyAuthFailed,
                    last,
                    serde_json::json!({ "proxyStatus": 407 }),
                );
            }
            if lower.contains("recusou o túnel") {
                return AppError::with_details(
                    ErrorCode::ProxyUnreachable,
                    last,
                    serde_json::json!({ "proxyStatus": 594 }),
                );
            }
        }
        err
    }

    fn offline(error: &AppError, secrets: &[&str]) -> ProxyCheckOutcome {
        ProxyCheckOutcome {
            status: ProxyCheckStatus::Offline,
            latency_ms: None,
            exit_ip: None,
            country_code: None,
            country_name: None,
            region: None,
            city: None,
            timezone: None,
            latitude: None,
            longitude: None,
            error: Some(to_payload(error, secrets)),
            checked_at: Utc::now().timestamp_millis(),
        }
    }
}
