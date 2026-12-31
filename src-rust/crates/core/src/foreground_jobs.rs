//! Foreground jobs of the interactive session that Ctrl+B can move to the
//! background.
//!
//! A foreground job is work the main session's turn is waiting on: a
//! synchronous sub-agent the main model started, or a Bash command it runs
//! in the foreground. While such a job runs it holds a [`ForegroundGuard`];
//! [`ForegroundJobs::background_all`] (Ctrl+B in the TUI) signals every
//! current guard. The job reacts by handing its still-running work to a
//! spawned task and returning to the turn at once ("moved to background"),
//! so the model gets the prompt back while the work keeps running.
//!
//! Only work started at the main-session level registers (callers check
//! `agent_registry::current_agent_id()` is `None`), so Ctrl+B moves the
//! outermost job, never a command running inside a sub-agent.

use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

/// One registered job: its id, a label for the status line and its signal.
struct Job {
    id: u64,
    label: String,
    signal: Arc<Notify>,
}

/// The set of foreground jobs currently running.
#[derive(Default)]
pub struct ForegroundJobs {
    jobs: Mutex<Vec<Job>>,
    next_id: AtomicU64,
}

impl ForegroundJobs {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Register a foreground job; it stays registered until the guard is
    /// dropped (the job finished, failed, was cancelled or moved away).
    pub fn register(self: &Arc<Self>, label: impl Into<String>) -> ForegroundGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let signal = Arc::new(Notify::new());
        self.jobs.lock().push(Job {
            id,
            label: label.into(),
            signal: signal.clone(),
        });
        ForegroundGuard {
            id,
            signal,
            jobs: self.clone(),
        }
    }

    /// Ask every current foreground job to move to the background. Returns
    /// the labels of the jobs signalled (empty when nothing runs in the
    /// foreground). A job that is not waiting yet keeps the signal: its next
    /// [`ForegroundGuard::backgrounded`] resolves at once.
    pub fn background_all(&self) -> Vec<String> {
        let jobs = self.jobs.lock();
        for job in jobs.iter() {
            job.signal.notify_one();
        }
        jobs.iter().map(|job| job.label.clone()).collect()
    }

    /// Signal only the jobs whose label matches `pred`; returns their
    /// labels.
    pub fn background_where(&self, pred: impl Fn(&str) -> bool) -> Vec<String> {
        let jobs = self.jobs.lock();
        jobs.iter()
            .filter(|job| pred(&job.label))
            .map(|job| {
                job.signal.notify_one();
                job.label.clone()
            })
            .collect()
    }

    /// Labels of the jobs running in the foreground now, oldest first.
    pub fn labels(&self) -> Vec<String> {
        self.jobs.lock().iter().map(|job| job.label.clone()).collect()
    }

    /// `true` while at least one foreground job runs.
    pub fn is_busy(&self) -> bool {
        !self.jobs.lock().is_empty()
    }

    fn remove(&self, id: u64) {
        self.jobs.lock().retain(|job| job.id != id);
    }
}

/// Held by a running foreground job; dropping it unregisters the job.
pub struct ForegroundGuard {
    id: u64,
    signal: Arc<Notify>,
    jobs: Arc<ForegroundJobs>,
}

impl ForegroundGuard {
    /// Resolves when the user asked for this job to move to the background.
    pub async fn backgrounded(&self) {
        self.signal.notified().await;
    }
}

impl Drop for ForegroundGuard {
    fn drop(&mut self) {
        self.jobs.remove(self.id);
    }
}

static GLOBAL_FOREGROUND_JOBS: once_cell::sync::Lazy<Arc<ForegroundJobs>> =
    once_cell::sync::Lazy::new(ForegroundJobs::new);

/// The process-wide foreground job set (one interactive session per process).
pub fn global_foreground_jobs() -> Arc<ForegroundJobs> {
    GLOBAL_FOREGROUND_JOBS.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn background_all_signals_running_jobs_and_guards_unregister() {
        let jobs = ForegroundJobs::new();
        assert!(jobs.background_all().is_empty(), "nothing in the foreground");
        let agent = jobs.register("agent: explore");
        let bash = jobs.register("bash: cargo build");
        assert_eq!(jobs.labels(), ["agent: explore", "bash: cargo build"]);
        assert!(jobs.is_busy());

        // Signalled before anyone waits: the permit is kept.
        assert_eq!(jobs.background_all(), ["agent: explore", "bash: cargo build"]);
        tokio::time::timeout(Duration::from_secs(1), agent.backgrounded())
            .await
            .expect("signal kept until awaited");
        tokio::time::timeout(Duration::from_secs(1), bash.backgrounded())
            .await
            .expect("every job is signalled");

        drop(agent);
        assert_eq!(jobs.labels(), ["bash: cargo build"]);
        drop(bash);
        assert!(!jobs.is_busy());

        // Signalling by label leaves the other jobs alone.
        let one = jobs.register("one");
        let two = jobs.register("two");
        assert_eq!(jobs.background_where(|l| l == "two"), ["two"]);
        tokio::time::timeout(Duration::from_secs(1), two.backgrounded())
            .await
            .expect("matching job signalled");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), one.backgrounded())
                .await
                .is_err(),
            "other job not signalled"
        );
        drop((one, two));

        // A job registered after the signal is not affected by it.
        let later = jobs.register("later");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), later.backgrounded())
                .await
                .is_err()
        );
    }
}
