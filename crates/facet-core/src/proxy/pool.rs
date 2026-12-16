use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::error::AppResult;
use crate::logger::Logger;
use crate::models::events::{ProxyHealthEvent, RuntimeTrafficEvent};

use super::forwarder::{
    FailureCallback, ForwarderHealth, ForwarderOptions, ProxyForwarder, UpstreamProxy,
};

const DEFAULT_TRAFFIC_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_HEALTH_INTERVAL: Duration = Duration::from_secs(1);

pub type TrafficCallback = Arc<dyn Fn(RuntimeTrafficEvent) + Send + Sync>;
pub type HealthCallback = Arc<dyn Fn(ProxyHealthEvent) + Send + Sync>;

#[derive(Clone)]
pub struct ForwarderPoolOptions {
    pub logger: Logger,
    pub on_traffic: Option<TrafficCallback>,
    pub on_health: Option<HealthCallback>,
    pub traffic_interval: Duration,
    pub health_interval: Duration,
}

impl ForwarderPoolOptions {
    pub fn new(logger: Logger) -> Self {
        Self {
            logger,
            on_traffic: None,
            on_health: None,
            traffic_interval: DEFAULT_TRAFFIC_INTERVAL,
            health_interval: DEFAULT_HEALTH_INTERVAL,
        }
    }

    pub fn with_on_traffic(mut self, cb: TrafficCallback) -> Self {
        self.on_traffic = Some(cb);
        self
    }

    pub fn with_on_health(mut self, cb: HealthCallback) -> Self {
        self.on_health = Some(cb);
        self
    }

    pub fn with_traffic_interval(mut self, interval: Duration) -> Self {
        self.traffic_interval = interval;
        self
    }

    pub fn with_health_interval(mut self, interval: Duration) -> Self {
        self.health_interval = interval;
        self
    }
}

struct PoolEntry {
    proxy_id: String,
    forwarder: Arc<ProxyForwarder>,
}

pub struct ForwarderPool {
    entries: Arc<RwLock<HashMap<String, PoolEntry>>>,
    options: ForwarderPoolOptions,
    sampler_stop_tx: Mutex<Option<watch::Sender<bool>>>,
    sampler_handle: Mutex<Option<JoinHandle<()>>>,
}

impl ForwarderPool {
    pub fn new(options: ForwarderPoolOptions) -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
            options,
            sampler_stop_tx: Mutex::new(None),
            sampler_handle: Mutex::new(None),
        }
    }

    pub fn with_logger(logger: Logger) -> Self {
        Self::new(ForwarderPoolOptions::new(logger))
    }

    /// Opens (or reopens) the local forwarder for `profile_id` and returns its listening port.
    pub async fn open(
        &self,
        profile_id: impl Into<String>,
        proxy_id: impl Into<String>,
        upstream: UpstreamProxy,
        preferred_port: Option<u16>,
    ) -> AppResult<u16> {
        let profile_id = profile_id.into();
        let proxy_id = proxy_id.into();

        self.close(&profile_id).await;

        let on_failure: Option<FailureCallback> = self.options.on_health.as_ref().map(|on_health| {
            let entries = Arc::clone(&self.entries);
            let profile_id_clone = profile_id.clone();
            let on_health = Arc::clone(on_health);
            let interval = self.options.health_interval;
            let scheduled = Arc::new(AtomicBool::new(false));
            Arc::new(move |_health: ForwarderHealth| {
                if scheduled
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_err()
                {
                    return;
                }
                let entries = Arc::clone(&entries);
                let pid = profile_id_clone.clone();
                let on_health = Arc::clone(&on_health);
                let scheduled = Arc::clone(&scheduled);
                tokio::spawn(async move {
                    tokio::time::sleep(interval).await;
                    scheduled.store(false, Ordering::Release);
                    let current = {
                        let guard = entries.read().expect("pool lock poisoned");
                        guard.get(&pid).map(|e| Arc::clone(&e.forwarder))
                    };
                    if let Some(fwd) = current {
                        let h = fwd.health();
                        on_health(ProxyHealthEvent {
                            profile_id: pid,
                            failures: h.failures,
                            last_error: h.last_error,
                            at: h.last_error_at.unwrap_or_else(|| Utc::now().timestamp_millis()),
                        });
                    }
                });
            }) as FailureCallback
        });

        let mut opts = ForwarderOptions::new(upstream, self.options.logger.clone()).with_port(preferred_port);
        if let Some(cb) = on_failure {
            opts = opts.with_on_failure(cb);
        }

        let forwarder = Arc::new(ProxyForwarder::open(opts).await?);
        let port = forwarder.port();

        {
            let mut guard = self.entries.write().expect("pool lock poisoned");
            guard.insert(
                profile_id,
                PoolEntry {
                    proxy_id,
                    forwarder,
                },
            );
        }

        self.ensure_sampler();
        Ok(port)
    }

    pub fn port(&self, profile_id: &str) -> Option<u16> {
        let guard = self.entries.read().expect("pool lock poisoned");
        guard.get(profile_id).map(|e| e.forwarder.port())
    }

    pub fn forwarder(&self, profile_id: &str) -> Option<Arc<ProxyForwarder>> {
        let guard = self.entries.read().expect("pool lock poisoned");
        guard.get(profile_id).map(|e| Arc::clone(&e.forwarder))
    }

    pub fn health(&self, profile_id: &str) -> Option<ForwarderHealth> {
        let guard = self.entries.read().expect("pool lock poisoned");
        guard.get(profile_id).map(|e| e.forwarder.health())
    }

    pub fn profiles_using(&self, proxy_id: &str) -> Vec<String> {
        let guard = self.entries.read().expect("pool lock poisoned");
        guard
            .iter()
            .filter_map(|(profile_id, entry)| {
                if entry.proxy_id == proxy_id {
                    Some(profile_id.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Immediately closes active tunnels for all profiles using `proxy_id` and returns those profile IDs.
    pub fn close_connections_for_proxy(&self, proxy_id: &str) -> Vec<String> {
        let targets: Vec<(String, Arc<ProxyForwarder>)> = {
            let guard = self.entries.read().expect("pool lock poisoned");
            guard
                .iter()
                .filter_map(|(profile_id, entry)| {
                    if entry.proxy_id == proxy_id {
                        Some((profile_id.clone(), Arc::clone(&entry.forwarder)))
                    } else {
                        None
                    }
                })
                .collect()
        };
        let mut affected = Vec::with_capacity(targets.len());
        for (profile_id, fwd) in targets {
            fwd.close_connections();
            affected.push(profile_id);
        }
        affected
    }

    pub async fn close(&self, profile_id: &str) {
        let removed = {
            let mut guard = self.entries.write().expect("pool lock poisoned");
            guard.remove(profile_id)
        };
        if let Some(entry) = removed {
            entry.forwarder.close().await;
        }
        let is_empty = self.entries.read().expect("pool lock poisoned").is_empty();
        if is_empty {
            self.stop_sampler();
        }
    }

    pub async fn close_all(&self) {
        let removed: Vec<PoolEntry> = {
            let mut guard = self.entries.write().expect("pool lock poisoned");
            guard.drain().map(|(_, entry)| entry).collect()
        };
        self.stop_sampler();
        for entry in removed {
            entry.forwarder.close().await;
        }
    }

    fn ensure_sampler(&self) {
        let Some(on_traffic) = self.options.on_traffic.clone() else {
            return;
        };
        let mut stop_guard = self.sampler_stop_tx.lock().expect("sampler lock poisoned");
        if stop_guard.is_some() {
            return;
        }
        let (stop_tx, mut stop_rx) = watch::channel(false);
        *stop_guard = Some(stop_tx);
        drop(stop_guard);

        let entries = Arc::clone(&self.entries);
        let interval = self.options.traffic_interval;
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate initial tick so first sample arrives after `interval`.
            ticker.tick().await;
            loop {
                tokio::select! {
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        let snapshot: Vec<(String, Arc<ProxyForwarder>)> = {
                            let guard = entries.read().expect("pool lock poisoned");
                            guard
                                .iter()
                                .map(|(id, entry)| (id.clone(), Arc::clone(&entry.forwarder)))
                                .collect()
                        };
                        for (profile_id, fwd) in snapshot {
                            let sample = fwd.sample();
                            on_traffic(RuntimeTrafficEvent {
                                profile_id,
                                bytes_per_second: sample.bytes_per_second,
                                total: sample.total,
                                at: sample.at,
                            });
                        }
                    }
                }
            }
        });

        let mut handle_guard = self.sampler_handle.lock().expect("sampler handle lock poisoned");
        *handle_guard = Some(handle);
    }

    fn stop_sampler(&self) {
        if let Some(tx) = self
            .sampler_stop_tx
            .lock()
            .expect("sampler lock poisoned")
            .take()
        {
            let _ = tx.send(true);
        }
        if let Some(handle) = self
            .sampler_handle
            .lock()
            .expect("sampler handle lock poisoned")
            .take()
        {
            handle.abort();
        }
    }
}

impl Drop for ForwarderPool {
    fn drop(&mut self) {
        self.stop_sampler();
    }
}
