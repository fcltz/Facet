use std::collections::HashSet;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use futures_util::future::join_all;

use crate::logger::Logger;

use super::geoip::parse_trace;

pub const DEFAULT_REAL_IP_URLS: &[&str] = &[
    "https://1.1.1.1/cdn-cgi/trace",
    "https://[2606:4700:4700::1111]/cdn-cgi/trace",
];

const DEFAULT_TTL: Duration = Duration::from_secs(5 * 60);
const DEFAULT_FAILURE_TTL: Duration = Duration::from_secs(60);
const DEFAULT_CONFIRM_AFTER: Duration = Duration::from_secs(60);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_TRACE_BYTES: usize = 16 * 1024;

pub type TraceFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
pub type TraceFetcher = Arc<dyn Fn(String, Duration) -> TraceFuture + Send + Sync>;

/// Canonicalizes an IP address for comparison (IPv4, compressed lowercase IPv6,
/// and IPv4-mapped IPv6 converted to IPv4).
pub fn normalize_ip(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        return None;
    }
    let unwrapped = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    if let Ok(v4) = unwrapped.parse::<Ipv4Addr>() {
        return Some(v4.to_string());
    }
    if let Ok(v6) = unwrapped.parse::<Ipv6Addr>() {
        if let Some(mapped) = v6.to_ipv4_mapped() {
            return Some(mapped.to_string());
        }
        return Some(v6.to_string());
    }
    None
}

pub fn default_direct_fetcher() -> TraceFetcher {
    Arc::new(|url: String, timeout: Duration| {
        Box::pin(async move {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(timeout)
                .user_agent("Facet real IP check")
                .build()
                .map_err(|e| e.to_string())?;
            let resp = client
                .get(&url)
                .header("accept", "text/plain")
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            if status != 200 {
                return Err(format!("HTTP {status}"));
            }
            let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
            if bytes.len() > MAX_TRACE_BYTES {
                return Err("resposta grande demais".to_string());
            }
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })
    })
}

#[derive(Clone)]
pub struct RealIpOptions {
    pub urls: Vec<String>,
    pub ttl: Duration,
    pub failure_ttl: Duration,
    pub confirm_after: Duration,
    pub timeout: Duration,
    pub fetcher: Option<TraceFetcher>,
    pub logger: Logger,
}

impl Default for RealIpOptions {
    fn default() -> Self {
        Self {
            urls: DEFAULT_REAL_IP_URLS.iter().map(|s| (*s).to_string()).collect(),
            ttl: DEFAULT_TTL,
            failure_ttl: DEFAULT_FAILURE_TTL,
            confirm_after: DEFAULT_CONFIRM_AFTER,
            timeout: DEFAULT_TIMEOUT,
            fetcher: None,
            logger: Logger::silent(),
        }
    }
}

impl RealIpOptions {
    pub fn with_urls(urls: Vec<String>, logger: Logger) -> Self {
        Self {
            urls,
            logger,
            ..Self::default()
        }
    }
}

#[derive(Clone)]
struct Snapshot {
    ips: HashSet<String>,
    at: Instant,
    failed: bool,
}

struct RealIpInner {
    options: RealIpOptions,
    fetcher: TraceFetcher,
    snapshot: RwLock<Option<Snapshot>>,
    fetch_mutex: tokio::sync::Mutex<()>,
}

#[derive(Clone)]
pub struct RealIpProbe {
    inner: Arc<RealIpInner>,
}

impl RealIpProbe {
    pub fn new(options: RealIpOptions) -> Self {
        let fetcher = options
            .fetcher
            .clone()
            .unwrap_or_else(default_direct_fetcher);
        Self {
            inner: Arc::new(RealIpInner {
                options,
                fetcher,
                snapshot: RwLock::new(None),
                fetch_mutex: tokio::sync::Mutex::new(()),
            }),
        }
    }

    pub fn default_probe(logger: Logger) -> Self {
        Self::new(RealIpOptions {
            logger,
            ..RealIpOptions::default()
        })
    }

    pub fn disabled() -> Self {
        Self::new(RealIpOptions {
            urls: Vec::new(),
            ..RealIpOptions::default()
        })
    }

    pub fn enabled(&self) -> bool {
        !self.inner.options.urls.is_empty()
    }

    fn fresh_snapshot(&self, max_age: Duration) -> Option<Snapshot> {
        let guard = self.inner.snapshot.read().expect("snapshot lock poisoned");
        let snap = guard.as_ref()?;
        let limit = if snap.failed {
            max_age.min(self.inner.options.failure_ttl)
        } else {
            max_age
        };
        if snap.at.elapsed() < limit {
            Some(snap.clone())
        } else {
            None
        }
    }

    /// Returns the public IP(s) of this machine without using any proxy.
    /// Empty set means discovery is disabled or unavailable.
    pub async fn current(&self, max_age: Option<Duration>) -> HashSet<String> {
        if !self.enabled() {
            return HashSet::new();
        }
        let max_age = max_age.unwrap_or(self.inner.options.ttl);
        if max_age > Duration::ZERO {
            if let Some(snap) = self.fresh_snapshot(max_age) {
                return snap.ips;
            }
        }

        let _lock = self.inner.fetch_mutex.lock().await;
        if max_age > Duration::ZERO {
            if let Some(snap) = self.fresh_snapshot(max_age) {
                return snap.ips;
            }
        }

        let snap = self.fetch_all().await;
        snap.ips
    }

    /// Starts a background refresh if the cached snapshot is missing or stale.
    pub fn warm(&self) {
        if !self.enabled() {
            return;
        }
        if self.fresh_snapshot(self.inner.options.ttl).is_some() {
            return;
        }
        let probe = self.clone();
        tokio::spawn(async move {
            let _ = probe.current(None).await;
        });
    }

    /// Checks whether `ip` matches the real direct IP of this connection.
    /// Re-confirms if the cached snapshot is older than `confirm_after`.
    pub async fn is_real_ip(&self, ip: Option<&str>) -> bool {
        let Some(key) = normalize_ip(ip) else {
            return false;
        };
        if !self.enabled() {
            return false;
        }
        let ips = self.current(None).await;
        if !ips.contains(&key) {
            return false;
        }
        let needs_confirm = {
            let guard = self.inner.snapshot.read().expect("snapshot lock poisoned");
            guard
                .as_ref()
                .is_some_and(|s| s.at.elapsed() > self.inner.options.confirm_after)
        };
        if !needs_confirm {
            return true;
        }
        self.current(Some(Duration::ZERO)).await.contains(&key)
    }

    async fn fetch_all(&self) -> Snapshot {
        let timeout = self.inner.options.timeout;
        let futures = self
            .inner
            .options
            .urls
            .iter()
            .map(|url| (self.inner.fetcher)(url.clone(), timeout));
        let results = join_all(futures).await;

        let mut ips = HashSet::new();
        let mut errors = Vec::new();
        for (url, res) in self.inner.options.urls.iter().zip(results) {
            match res {
                Err(err) => errors.push(format!("{url}: {err}")),
                Ok(body) => {
                    let parsed = parse_trace(&body);
                    if let Some(ip) = normalize_ip(parsed.ip.as_deref()) {
                        ips.insert(ip);
                    } else {
                        errors.push(format!("{url}: resposta sem IP"));
                    }
                }
            }
        }

        if ips.is_empty() && !errors.is_empty() {
            self.inner.options.logger.warn(format!(
                "IP real desta conexão indisponível; os proxies não são comparados com ele até a próxima tentativa ({})",
                errors.join("; ")
            ));
        }

        let snap = Snapshot {
            failed: ips.is_empty(),
            ips,
            at: Instant::now(),
        };
        {
            let mut guard = self.inner.snapshot.write().expect("snapshot lock poisoned");
            *guard = Some(snap.clone());
        }
        snap
    }
}
