//! 有界并发调度器：全局 Git 预算、按仓库 FIFO 串行与协作式取消。

use crate::error::{GfmError, Result};
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

pub const DEFAULT_GIT_BUDGET: usize = 3;
pub const MAX_QUEUE_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobId(pub String);

/// 互斥键代表 Git common-dir 的仓库身份，而不是工作目录路径。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoKey(pub String);

/// 任务闭包必须定期检查取消令牌。
pub type JobTask = Box<dyn FnOnce(&AtomicBool) -> Result<String> + Send>;

pub struct Job {
    pub id: JobId,
    pub repo_key: Option<RepoKey>,
    pub task: JobTask,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("id", &self.id)
            .field("repo_key", &self.repo_key)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Completed { id: JobId, detail: String },
    Failed { id: JobId, error: String },
    Cancelled { id: JobId },
}

struct QueuedJob {
    job: Job,
    group: String,
    cancel: Arc<AtomicBool>,
}

struct ActiveJob {
    repo_key: Option<RepoKey>,
    group: String,
}

#[derive(Default)]
struct SchedState {
    queue: VecDeque<QueuedJob>,
    running_repos: HashSet<RepoKey>,
    active_by_worker: HashMap<usize, ActiveJob>,
    git_in_use: usize,
    pending_by_group: HashMap<String, usize>,
    shutting_down: bool,
}

pub struct Scheduler {
    state: Arc<(Mutex<SchedState>, Condvar)>,
    budget: usize,
    outcome_tx: mpsc::Sender<JobOutcome>,
    outcome_rx: Mutex<mpsc::Receiver<JobOutcome>>,
    done_rx: Mutex<mpsc::Receiver<usize>>,
    handles: Vec<Option<std::thread::JoinHandle<()>>>,
    cancel_groups: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

impl Scheduler {
    /// 创建 worker 池；全局 Git 进程预算限制为 2..=4。
    pub fn new(max_git_processes: usize, worker_count: usize) -> Result<Self> {
        let budget = max_git_processes.clamp(2, 4);
        let workers = worker_count.max(1).min(MAX_QUEUE_DEPTH);
        let (outcome_tx, outcome_rx) = mpsc::channel::<JobOutcome>();
        let (done_tx, done_rx) = mpsc::channel::<usize>();
        let state = Arc::new((Mutex::new(SchedState::default()), Condvar::new()));
        let cancel_groups = Arc::new(Mutex::new(HashMap::new()));
        let mut handles = Vec::with_capacity(workers);

        for worker_id in 0..workers {
            let state = state.clone();
            let outcomes = outcome_tx.clone();
            let done = done_tx.clone();
            handles.push(Some(std::thread::spawn(move || {
                Self::worker_loop(worker_id, state, budget, outcomes);
                let _ = done.send(worker_id);
            })));
        }

        Ok(Self {
            state,
            budget,
            outcome_tx,
            outcome_rx: Mutex::new(outcome_rx),
            done_rx: Mutex::new(done_rx),
            handles,
            cancel_groups,
        })
    }

    pub fn with_budget(max_git_processes: usize) -> Result<Self> {
        Self::new(max_git_processes, max_git_processes)
    }

    fn worker_loop(
        worker_id: usize,
        state: Arc<(Mutex<SchedState>, Condvar)>,
        budget: usize,
        outcomes: mpsc::Sender<JobOutcome>,
    ) {
        loop {
            let (lock, cv) = &*state;
            let mut guard = match lock.lock() {
                Ok(guard) => guard,
                Err(_) => return,
            };

            let queued = loop {
                if guard.shutting_down && guard.queue.is_empty() {
                    break None;
                }
                if guard.git_in_use < budget {
                    // Select the earliest runnable item. A busy repository may be skipped,
                    // while jobs for the same repository retain submission order.
                    let index = guard.queue.iter().position(|queued| {
                        queued
                            .job
                            .repo_key
                            .as_ref()
                            .map_or(true, |key| !guard.running_repos.contains(key))
                    });
                    if let Some(index) = index {
                        let queued = guard.queue.remove(index);
                        if let Some(key) = queued.as_ref().and_then(|q| q.job.repo_key.as_ref()) {
                            guard.running_repos.insert(key.clone());
                        }
                        if let Some(queued) = &queued {
                            guard.active_by_worker.insert(
                                worker_id,
                                ActiveJob {
                                    repo_key: queued.job.repo_key.clone(),
                                    group: queued.group.clone(),
                                },
                            );
                        }
                        guard.git_in_use += 1;
                        break queued;
                    }
                }
                guard = match cv.wait(guard) {
                    Ok(guard) => guard,
                    Err(_) => return,
                };
            };

            drop(guard);
            let Some(queued) = queued else { break };
            let outcome = Self::execute_queued(queued);

            if let Ok(mut guard) = lock.lock() {
                guard.git_in_use = guard.git_in_use.saturating_sub(1);
                if let Some(active) = guard.active_by_worker.remove(&worker_id) {
                    if let Some(key) = active.repo_key {
                        guard.running_repos.remove(&key);
                    }
                    if let Some(count) = guard.pending_by_group.get_mut(&active.group) {
                        *count = count.saturating_sub(1);
                        if *count == 0 {
                            guard.pending_by_group.remove(&active.group);
                        }
                    }
                }
                cv.notify_all();
            }
            // Receiving a terminal event also means the group is idle when this was its
            // last job, so a subsequent submission may safely renew a cancelled token.
            let _ = outcomes.send(outcome);
        }
    }

    fn execute_queued(queued: QueuedJob) -> JobOutcome {
        let QueuedJob { job, cancel, .. } = queued;
        let id = job.id.clone();
        if cancel.load(Ordering::SeqCst) {
            return JobOutcome::Cancelled { id };
        }
        match catch_unwind(AssertUnwindSafe(|| (job.task)(&cancel))) {
            Ok(Ok(detail)) => JobOutcome::Completed { id, detail },
            Ok(Err(GfmError::Cancelled)) => JobOutcome::Cancelled { id },
            Ok(Err(error)) => JobOutcome::Failed {
                id,
                error: error.to_string(),
            },
            Err(_) => JobOutcome::Failed {
                id,
                error: "任务执行发生 panic；调度器已回收仓库互斥与进程预算".into(),
            },
        }
    }

    pub fn submit(&self, job: Job) -> Result<()> {
        self.submit_group("default", job)
    }

    /// 将任务加入显式取消组。普通 `submit` 使用 `default` 组，应用关闭时会取消它。
    pub fn submit_group(&self, group: &str, job: Job) -> Result<()> {
        let (lock, cv) = &*self.state;
        let mut guard = lock
            .lock()
            .map_err(|_| GfmError::Invariant("scheduler mutex poisoned"))?;
        if guard.shutting_down {
            return Err(GfmError::Cancelled);
        }
        if guard.queue.len() >= MAX_QUEUE_DEPTH {
            return Err(GfmError::Config("任务队列已满，请稍后重试".into()));
        }

        let pending = guard.pending_by_group.get(group).copied().unwrap_or(0);
        let mut groups = self
            .cancel_groups
            .lock()
            .map_err(|_| GfmError::Invariant("cancel group mutex poisoned"))?;
        let token = groups
            .entry(group.to_string())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)));
        // Cancellation applies to the entire queued/running batch. Renew only once all its
        // jobs settle, so a newly queued job cannot escape an active cancellation request.
        if pending == 0 && token.load(Ordering::SeqCst) {
            *token = Arc::new(AtomicBool::new(false));
        }
        let cancel = token.clone();
        guard
            .pending_by_group
            .insert(group.to_string(), pending + 1);
        guard.queue.push_back(QueuedJob {
            job,
            group: group.to_string(),
            cancel,
        });
        cv.notify_one();
        Ok(())
    }

    /// 从共享 outcome 通道取一个事件（非阻塞）。单一消费者（Dispatcher）调用。
    pub fn poll_outcome(&self) -> Option<JobOutcome> {
        self.outcome_rx.lock().ok()?.try_recv().ok()
    }

    /// 创建或取得组令牌。提交给该组的任务会共享该令牌。
    pub fn cancel_group(&self, group: &str) -> Arc<AtomicBool> {
        let (lock, _) = &*self.state;
        let guard = match lock.lock() {
            Ok(guard) => guard,
            Err(_) => return Arc::new(AtomicBool::new(true)),
        };
        let pending = guard.pending_by_group.get(group).copied().unwrap_or(0);
        let mut groups = match self.cancel_groups.lock() {
            Ok(groups) => groups,
            Err(_) => return Arc::new(AtomicBool::new(true)),
        };
        let token = groups
            .entry(group.to_string())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)));
        if pending == 0 && token.load(Ordering::SeqCst) {
            *token = Arc::new(AtomicBool::new(false));
        }
        token.clone()
    }

    pub fn cancel(&self, group: &str) {
        if let Ok(groups) = self.cancel_groups.lock() {
            if let Some(token) = groups.get(group) {
                token.store(true, Ordering::SeqCst);
            }
        }
        let (_, cv) = &*self.state;
        cv.notify_all();
    }

    pub fn budget(&self) -> usize {
        self.budget
    }

    /// 合作式取消后排空队列并报告终态；等待 worker 的时间不会超过 timeout。
    /// Rust 不能强制终止任意闭包，生产任务收到令牌后会停止受管 Git Job Object。
    pub fn shutdown(&mut self, timeout: Duration) {
        let (lock, cv) = &*self.state;
        let queued = if let Ok(mut guard) = lock.lock() {
            guard.shutting_down = true;
            if let Ok(groups) = self.cancel_groups.lock() {
                for token in groups.values() {
                    token.store(true, Ordering::SeqCst);
                }
            }
            let queued = guard.queue.drain(..).collect::<Vec<_>>();
            for item in &queued {
                if let Some(count) = guard.pending_by_group.get_mut(&item.group) {
                    *count = count.saturating_sub(1);
                    if *count == 0 {
                        guard.pending_by_group.remove(&item.group);
                    }
                }
            }
            cv.notify_all();
            queued
        } else {
            Vec::new()
        };

        for item in queued {
            let _ = self
                .outcome_tx
                .send(JobOutcome::Cancelled { id: item.job.id });
        }

        let deadline = Instant::now() + timeout;
        let mut remaining = self
            .handles
            .iter()
            .filter(|handle| handle.is_some())
            .count();
        while remaining > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let event = self.done_rx.lock().ok().and_then(|rx| {
                rx.recv_timeout(deadline.saturating_duration_since(now))
                    .ok()
            });
            let Some(worker_id) = event else { break };
            if let Some(handle_slot) = self.handles.get_mut(worker_id) {
                if let Some(handle) = handle_slot.take() {
                    let _ = handle.join(); // worker 已发送 done，join 不会等待实际任务。
                    remaining -= 1;
                }
            }
        }
        // Detach only after the deadline; never block the caller past its shutdown budget.
        for handle in &mut self.handles {
            handle.take();
        }
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        if self.handles.iter().any(Option::is_some) {
            self.shutdown(Duration::from_secs(2));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_outcomes(s: &Scheduler, expected: usize, timeout: Duration) -> Vec<JobOutcome> {
        let deadline = Instant::now() + timeout;
        let mut outcomes = Vec::new();
        while Instant::now() < deadline && outcomes.len() < expected {
            if let Some(outcome) = s.poll_outcome() {
                outcomes.push(outcome);
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        outcomes
    }

    #[test]
    fn budget_is_clamped_to_2_through_4() {
        let mut scheduler = Scheduler::with_budget(99).unwrap();
        assert_eq!(scheduler.budget(), 4);
        let other = Scheduler::with_budget(1).unwrap();
        assert_eq!(other.budget(), 2);
        drop(other);
        scheduler.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn queue_is_bounded() {
        let mut scheduler = Scheduler::new(2, 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        scheduler
            .submit(Job {
                id: JobId("hold-worker".into()),
                repo_key: None,
                task: Box::new(move |_| {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    Ok(String::new())
                }),
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        for i in 0..MAX_QUEUE_DEPTH {
            let id = i.to_string();
            scheduler
                .submit(Job {
                    id: JobId(id.clone()),
                    repo_key: None,
                    task: Box::new(move |_| {
                        let _ = id;
                        Ok("x".into())
                    }),
                })
                .unwrap();
        }
        assert!(
            scheduler
                .submit(Job {
                    id: JobId("overflow".into()),
                    repo_key: None,
                    task: Box::new(|_| Ok("x".into()))
                })
                .is_err()
        );
        release_tx.send(()).unwrap();
        scheduler.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn cancel_default_stops_active_job_and_next_idle_batch_works() {
        let mut scheduler = Scheduler::new(2, 1).unwrap();
        let external = scheduler.cancel_group("default");
        let started = Arc::new(AtomicBool::new(false));
        let marker = started.clone();
        scheduler
            .submit(Job {
                id: JobId("cancel-me".into()),
                repo_key: None,
                task: Box::new(move |cancel| {
                    marker.store(true, Ordering::SeqCst);
                    while !cancel.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(GfmError::Cancelled)
                }),
            })
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        scheduler.cancel("default");
        assert!(external.load(Ordering::SeqCst));
        assert_eq!(
            wait_outcomes(&scheduler, 1, Duration::from_secs(2)),
            vec![JobOutcome::Cancelled {
                id: JobId("cancel-me".into())
            }]
        );

        let ran = Arc::new(AtomicBool::new(false));
        let marker = ran.clone();
        scheduler
            .submit(Job {
                id: JobId("next-batch".into()),
                repo_key: None,
                task: Box::new(move |_| {
                    marker.store(true, Ordering::SeqCst);
                    Ok("ok".into())
                }),
            })
            .unwrap();
        assert_eq!(
            wait_outcomes(&scheduler, 1, Duration::from_secs(2)),
            vec![JobOutcome::Completed {
                id: JobId("next-batch".into()),
                detail: "ok".into()
            }]
        );
        assert!(ran.load(Ordering::SeqCst));
        scheduler.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn shutdown_reports_cancelled_for_running_and_queued_jobs() {
        let mut scheduler = Scheduler::new(2, 1).unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let marker = started.clone();
        scheduler
            .submit(Job {
                id: JobId("running".into()),
                repo_key: None,
                task: Box::new(move |cancel| {
                    marker.store(true, Ordering::SeqCst);
                    while !cancel.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(GfmError::Cancelled)
                }),
            })
            .unwrap();
        for id in ["queued-1", "queued-2", "queued-3"] {
            scheduler
                .submit(Job {
                    id: JobId(id.into()),
                    repo_key: None,
                    task: Box::new(|_| Ok("should not run".into())),
                })
                .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        let before = Instant::now();
        scheduler.shutdown(Duration::from_secs(1));
        assert!(before.elapsed() < Duration::from_secs(2));
        let outcomes = wait_outcomes(&scheduler, 4, Duration::from_millis(100));
        assert_eq!(outcomes.len(), 4);
        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, JobOutcome::Cancelled { .. }))
        );
    }

    #[test]
    fn shutdown_timeout_does_not_join_an_uncooperative_task() {
        let mut scheduler = Scheduler::new(2, 1).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        scheduler
            .submit(Job {
                id: JobId("uncooperative".into()),
                repo_key: None,
                task: Box::new(move |_| {
                    started_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    finished_tx.send(()).unwrap();
                    Ok("finished".into())
                }),
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let before = Instant::now();
        scheduler.shutdown(Duration::from_millis(30));
        assert!(before.elapsed() < Duration::from_millis(500));
        assert!(
            scheduler
                .submit(Job {
                    id: JobId("too-late".into()),
                    repo_key: None,
                    task: Box::new(|_| Ok(String::new()))
                })
                .is_err()
        );
        release_tx.send(()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    }

    #[test]
    fn drop_cancels_active_task_and_stops_idle_workers() {
        let scheduler = Scheduler::new(2, 2).unwrap();
        let state = Arc::downgrade(&scheduler.state);
        let (started_tx, started_rx) = mpsc::channel();
        let (stopped_tx, stopped_rx) = mpsc::channel();
        scheduler
            .submit(Job {
                id: JobId("drop-me".into()),
                repo_key: None,
                task: Box::new(move |cancel| {
                    started_tx.send(()).unwrap();
                    while !cancel.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    stopped_tx.send(()).unwrap();
                    Err(GfmError::Cancelled)
                }),
            })
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        drop(scheduler);
        stopped_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            state.upgrade().is_none(),
            "worker threads must release the scheduler state"
        );
    }

    #[test]
    fn panic_does_not_leak_repo_lock_or_worker() {
        let mut scheduler = Scheduler::new(2, 1).unwrap();
        let key = RepoKey("r".into());
        scheduler
            .submit(Job {
                id: JobId("panic".into()),
                repo_key: Some(key.clone()),
                task: Box::new(|_| panic!("injected")),
            })
            .unwrap();
        scheduler
            .submit(Job {
                id: JobId("after-panic".into()),
                repo_key: Some(key),
                task: Box::new(|_| Ok("done".into())),
            })
            .unwrap();
        let outcomes = wait_outcomes(&scheduler, 2, Duration::from_secs(2));
        assert!(matches!(&outcomes[0], JobOutcome::Failed { id, .. } if id.0 == "panic"));
        assert_eq!(
            outcomes[1],
            JobOutcome::Completed {
                id: JobId("after-panic".into()),
                detail: "done".into()
            }
        );
        scheduler.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn same_repo_jobs_preserve_submit_order_across_workers() {
        let mut scheduler = Scheduler::new(4, 4).unwrap();
        let order = Arc::new(Mutex::new(Vec::<usize>::new()));
        let key = RepoKey("r1".into());
        for n in 0..24 {
            let order = order.clone();
            scheduler
                .submit(Job {
                    id: JobId(format!("job-{n}")),
                    repo_key: Some(key.clone()),
                    task: Box::new(move |_| {
                        order.lock().unwrap().push(n);
                        std::thread::sleep(Duration::from_millis(2));
                        Ok(n.to_string())
                    }),
                })
                .unwrap();
        }
        assert_eq!(
            wait_outcomes(&scheduler, 24, Duration::from_secs(3)).len(),
            24
        );
        assert_eq!(*order.lock().unwrap(), (0..24).collect::<Vec<_>>());
        scheduler.shutdown(Duration::from_secs(2));
    }
}
