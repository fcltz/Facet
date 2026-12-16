use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use crate::error::{AppError, AppResult, ErrorCode};
use crate::models::jobs::{JobKind, JobProgressEvent};

const THROTTLE: Duration = Duration::from_millis(150);

pub type JobProgressEmit = Arc<dyn Fn(JobProgressEvent) + Send + Sync>;

/// Cooperative cancellation token shared across async and blocking tasks for a job.
#[derive(Clone, Debug)]
pub struct JobCancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl JobCancelToken {
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            notify: Arc::new(Notify::new()),
        }
    }

    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn check(&self) -> AppResult<()> {
        if self.is_cancelled() {
            Err(AppError::new(ErrorCode::Cancelled, "Operação cancelada"))
        } else {
            Ok(())
        }
    }

    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        self.notify.notified().await;
    }
}

impl Default for JobCancelToken {
    fn default() -> Self {
        Self::new()
    }
}

struct ProgressState {
    last_emit: Option<Instant>,
    pending: Option<JobProgressEvent>,
}

/// Context passed to a running heavy job for progress reporting and cancellation checks.
#[derive(Clone)]
pub struct JobContext {
    pub job_id: String,
    pub kind: JobKind,
    token: JobCancelToken,
    emit: JobProgressEmit,
    state: Arc<Mutex<ProgressState>>,
}

impl JobContext {
    pub fn noop(job_id: impl Into<String>, kind: JobKind) -> Self {
        Self {
            job_id: job_id.into(),
            kind,
            token: JobCancelToken::new(),
            emit: Arc::new(|_| {}),
            state: Arc::new(Mutex::new(ProgressState {
                last_emit: None,
                pending: None,
            })),
        }
    }

    pub fn with_token(
        job_id: impl Into<String>,
        kind: JobKind,
        token: JobCancelToken,
        emit: JobProgressEmit,
    ) -> Self {
        Self {
            job_id: job_id.into(),
            kind,
            token,
            emit,
            state: Arc::new(Mutex::new(ProgressState {
                last_emit: None,
                pending: None,
            })),
        }
    }

    pub fn token(&self) -> &JobCancelToken {
        &self.token
    }

    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    pub fn check_cancelled(&self) -> AppResult<()> {
        self.token.check()
    }

    /// Records progress and emits throttled `JobProgressEvent` updates (every 150 ms).
    pub fn progress(&self, phase: &str, done: usize, total: usize, label: Option<&str>) {
        let event = JobProgressEvent {
            job_id: self.job_id.clone(),
            kind: self.kind,
            phase: phase.to_string(),
            done,
            total,
            label: label.map(ToOwned::to_owned),
        };
        let to_emit = {
            let mut guard = match self.state.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let now = Instant::now();
            let should_emit = match guard.last_emit {
                None => true,
                Some(prev) => now.duration_since(prev) >= THROTTLE,
            };
            if should_emit {
                guard.last_emit = Some(now);
                guard.pending = None;
                Some(event)
            } else {
                guard.pending = Some(event);
                None
            }
        };
        if let Some(ev) = to_emit {
            (self.emit)(ev);
        }
    }

    /// Flushes any pending throttled progress event immediately.
    pub fn flush(&self) {
        let pending = {
            let mut guard = match self.state.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.last_emit = Some(Instant::now());
            guard.pending.take()
        };
        if let Some(ev) = pending {
            (self.emit)(ev);
        }
    }
}

struct ActiveJob {
    id: String,
    kind: JobKind,
    token: JobCancelToken,
}

struct ActiveJobGuard {
    current: Arc<Mutex<Option<ActiveJob>>>,
    ctx: JobContext,
}

impl Drop for ActiveJobGuard {
    fn drop(&mut self) {
        self.ctx.flush();
        if let Ok(mut guard) = self.current.lock() {
            if guard.as_ref().is_some_and(|j| j.id == self.ctx.job_id) {
                *guard = None;
            }
        }
    }
}

/// Coordinates heavy background operations: enforces 1 active job at a time (`JobBusy`),
/// tracks cancellation per `job_id`, and emits `JobProgressEvent` updates.
pub struct JobRunner {
    current: Arc<Mutex<Option<ActiveJob>>>,
    emit: JobProgressEmit,
}

impl JobRunner {
    pub fn new(emit: JobProgressEmit) -> Self {
        Self {
            current: Arc::new(Mutex::new(None)),
            emit,
        }
    }

    pub fn noop() -> Self {
        Self::new(Arc::new(|_| {}))
    }

    pub fn busy(&self) -> Option<JobKind> {
        self.current
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|j| j.kind))
    }

    pub fn active_job_id(&self) -> Option<String> {
        self.current
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|j| j.id.clone()))
    }

    pub fn cancel(&self, job_id: &str) -> bool {
        if let Ok(guard) = self.current.lock() {
            if let Some(active) = guard.as_ref() {
                if active.id == job_id {
                    active.token.cancel();
                    return true;
                }
            }
        }
        false
    }

    pub async fn run<T, F, Fut>(&self, job_id: impl Into<String>, kind: JobKind, action: F) -> AppResult<T>
    where
        F: FnOnce(JobContext) -> Fut,
        Fut: std::future::Future<Output = AppResult<T>>,
    {
        let job_id = job_id.into();
        let token = JobCancelToken::new();
        {
            let mut guard = self
                .current
                .lock()
                .map_err(|_| AppError::internal("JobRunner mutex poisoned"))?;
            if let Some(active) = guard.as_ref() {
                return Err(AppError::with_details(
                    ErrorCode::JobBusy,
                    "Outra operação longa está em andamento",
                    serde_json::json!({ "kind": active.kind }),
                ));
            }
            *guard = Some(ActiveJob {
                id: job_id.clone(),
                kind,
                token: token.clone(),
            });
        }

        let ctx = JobContext::with_token(job_id, kind, token, self.emit.clone());
        let _guard = ActiveJobGuard {
            current: self.current.clone(),
            ctx: ctx.clone(),
        };
        action(ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn enforces_single_active_job_and_reports_busy() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let events_clone = events.clone();
        let runner = Arc::new(JobRunner::new(Arc::new(move |ev| {
            events_clone.lock().unwrap().push(ev);
        })));

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let r1 = runner.clone();
        let s1 = started.clone();
        let rel1 = release.clone();
        let h1 = tokio::spawn(async move {
            r1.run("job-1", JobKind::Backup, |ctx| async move {
                ctx.progress("init", 0, 2, Some("start"));
                s1.notify_one();
                rel1.notified().await;
                ctx.progress("done", 2, 2, None);
                Ok::<_, AppError>(42)
            })
            .await
        });

        started.notified().await;
        assert_eq!(runner.busy(), Some(JobKind::Backup));

        let err = runner
            .run("job-2", JobKind::Export, |_ctx| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::JobBusy);

        release.notify_one();
        assert_eq!(h1.await.unwrap().unwrap(), 42);
        assert_eq!(runner.busy(), None);

        let recorded = events.lock().unwrap();
        assert!(!recorded.is_empty());
        assert_eq!(recorded.last().unwrap().phase, "done");
        assert_eq!(recorded.last().unwrap().done, 2);
    }

    #[tokio::test]
    async fn cancels_active_job_by_id() {
        let runner = Arc::new(JobRunner::noop());
        let started = Arc::new(Notify::new());
        let count = Arc::new(AtomicUsize::new(0));

        let r1 = runner.clone();
        let s1 = started.clone();
        let c1 = count.clone();
        let handle = tokio::spawn(async move {
            r1.run("job-cancel", JobKind::Import, |ctx| async move {
                s1.notify_one();
                ctx.token().cancelled().await;
                c1.fetch_add(1, Ordering::SeqCst);
                ctx.check_cancelled()?;
                Ok(())
            })
            .await
        });

        started.notified().await;
        assert!(!runner.cancel("other-job"));
        assert!(runner.cancel("job-cancel"));

        let res = handle.await.unwrap();
        assert_eq!(res.unwrap_err().code, ErrorCode::Cancelled);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(runner.busy(), None);
    }
}
