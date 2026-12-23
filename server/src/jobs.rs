//! Operations that can take long (copying, moving, deleting) run as jobs.
//! The request that starts one doesn't wait for its end, so a proxy that
//! gives up on slow answers can't hide what became of it. The client asks
//! for its state and can cancel it. Jobs are kept in memory: a restart ends
//! them.

use narwhal_shared::{Job as Status, OpReport};
use std::{
    collections::HashMap,
    io,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
        Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

/// How long the outcome of a finished job can be asked for.
const KEEP: Duration = Duration::from_secs(600);

/// What a running operation reports to, and what tells it to stop.
#[derive(Default)]
pub struct Task {
    stop: AtomicBool,
    items: AtomicU32,
    entries: AtomicU64,
    bytes: AtomicU64,
}

impl Task {
    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Relaxed)
    }

    /// An error once the operation has to stop.
    pub fn check(&self) -> io::Result<()> {
        if self.stopped() {
            Err(io::Error::other("Cancelled"))
        } else {
            Ok(())
        }
    }

    /// One of the items the client named is done.
    pub fn item_done(&self) {
        self.items.fetch_add(1, Relaxed);
    }

    /// A file or folder, at any depth, is done.
    pub fn entry_done(&self) {
        self.entries.fetch_add(1, Relaxed);
    }

    pub fn copied(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Relaxed);
    }
}

pub struct Job {
    pub id: String,
    /// How many items the client named.
    items: u32,
    task: Task,
    /// The outcome, and when it was there.
    outcome: watch::Sender<Option<(Instant, OpReport)>>,
}

impl Job {
    pub fn status(&self) -> Status {
        // First: the numbers are final once there is an outcome.
        let report = self.outcome.borrow().as_ref().map(|(_, r)| r.clone());
        Status {
            id: self.id.clone(),
            items: self.items,
            items_done: self.task.items.load(Relaxed),
            entries: self.task.entries.load(Relaxed),
            bytes: self.task.bytes.load(Relaxed),
            report,
        }
    }

    /// Wait for the job to end, but no longer than `limit`.
    pub async fn wait(&self, limit: Duration) {
        let mut outcome = self.outcome.subscribe();
        let _ = tokio::time::timeout(limit, outcome.wait_for(Option::is_some)).await;
    }

    pub fn cancel(&self) {
        self.task.stop();
    }

    fn is_over(&self, since: Duration) -> bool {
        self.outcome.borrow().as_ref().is_some_and(|(at, _)| at.elapsed() >= since)
    }
}

pub struct Jobs {
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    /// Makes ids differ from those of the server's earlier runs.
    run: u128,
    next: AtomicU64,
    /// The server is shutting down.
    closing: AtomicBool,
}

impl Jobs {
    pub fn new() -> Self {
        Jobs {
            jobs: Mutex::default(),
            run: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()),
            next: AtomicU64::new(0),
            closing: AtomicBool::new(false),
        }
    }

    /// Run `work`, on `items` items, in the background. It also gets the
    /// job's id.
    pub fn start(&self, items: usize, work: impl FnOnce(&str, &Task) -> OpReport + Send + 'static) -> Arc<Job> {
        let job = Arc::new(Job {
            id: format!("{:x}-{}", self.run, self.next.fetch_add(1, Relaxed)),
            items: u32::try_from(items).unwrap_or(u32::MAX),
            task: Task::default(),
            outcome: watch::Sender::new(None),
        });
        {
            let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
            jobs.retain(|_, j| !j.is_over(KEEP));
            jobs.insert(job.id.clone(), job.clone());
        }
        // After it was added: either `close` stops it, or this does.
        if self.closing.load(Relaxed) {
            job.cancel();
        }
        let running = job.clone();
        tokio::spawn(async move {
            let j = running.clone();
            let report = tokio::task::spawn_blocking(move || work(&j.id, &j.task)).await.unwrap_or_else(|e| {
                tracing::error!(job = running.id, "ended unexpectedly: {e}");
                OpReport { errors: vec!["It ended unexpectedly".into()], ..Default::default() }
            });
            running.outcome.send_replace(Some((Instant::now(), report)));
        });
        job
    }

    pub fn get(&self, id: &str) -> Option<Arc<Job>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner).get(id).cloned()
    }

    /// Cancel everything, also what is started from now on: the server is
    /// shutting down. Cancelled copies still remove what they have made.
    pub fn close(&self) {
        let jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        self.closing.store(true, Relaxed);
        for job in jobs.values() {
            job.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LONG: Duration = Duration::from_secs(10);

    /// Goes on until it is cancelled.
    fn endless(_: &str, task: &Task) -> OpReport {
        task.entry_done();
        while !task.stopped() {
            std::thread::sleep(Duration::from_millis(1));
        }
        OpReport { cancelled: true, ..Default::default() }
    }

    #[tokio::test]
    async fn jobs_report_and_can_be_cancelled() {
        let jobs = Jobs::new();
        let job = jobs.start(2, endless);
        job.wait(Duration::from_millis(20)).await;
        let s = jobs.get(&job.id).unwrap().status();
        assert_eq!((s.items, s.items_done, s.report), (2, 0, None));
        job.cancel();
        job.wait(LONG).await;
        let s = job.status();
        assert!(s.report.unwrap().cancelled && s.entries == 1);
        assert!(jobs.get("other").is_none());
    }

    #[tokio::test]
    async fn a_job_that_panics_ends() {
        let job = Jobs::new().start(1, |_, _| panic!("on purpose"));
        job.wait(LONG).await;
        assert_eq!(job.status().report.unwrap().errors.len(), 1);
    }

    #[tokio::test]
    async fn closing_ends_every_job() {
        let jobs = Jobs::new();
        let before = jobs.start(1, endless);
        jobs.close();
        let after = jobs.start(1, endless);
        for job in [before, after] {
            job.wait(LONG).await;
            assert!(job.status().report.is_some());
        }
    }

    #[tokio::test]
    async fn outcomes_are_forgotten_after_a_while() {
        let jobs = Jobs::new();
        let job = jobs.start(1, |_, _| OpReport::default());
        job.wait(LONG).await;
        assert!(job.is_over(Duration::ZERO) && !job.is_over(KEEP));
        job.outcome.send_replace(Instant::now().checked_sub(KEEP).map(|at| (at, OpReport::default())));
        jobs.start(1, |_, _| OpReport::default());
        assert!(jobs.get(&job.id).is_none());
    }
}
