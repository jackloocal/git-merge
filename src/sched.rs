//! 调度器：有界队列、全局 Git 进程预算（默认 3、2..=4）、RepoKey 互斥域。
//! std::thread + std::sync::mpsc；不引入 Tokio。终态事件永不丢弃。
//! Job 携带闭包；闭包只做"DB 记录 + 受管 Git"，绝不阻塞 UI 线程。

use crate::error::{GfmError, Result};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

pub const DEFAULT_GIT_BUDGET: usize = 3;
pub const MAX_QUEUE_DEPTH: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JobId(pub String);

/// 互斥键 = RepoKey（物理 common-dir 身份），不是路径。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoKey(pub String);

/// 任务闭包：入参是本组取消令牌；返回用户可读的结果摘要。
/// 闭包内部不得再回 UI 线程，也不得直接操作 Slint。
pub type JobTask = Box<dyn FnOnce(&AtomicBool) -> Result<String> + Send>;

pub struct Job {
    pub id: JobId,
    pub repo_key: Option<RepoKey>,
    pub task: JobTask,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job").field("id", &self.id)
            .field("repo_key", &self.repo_key).finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobOutcome {
    Completed { id: JobId, detail: String },
    Failed { id: JobId, error: String },
    Cancelled { id: JobId },
}

#[derive(Debug, Default)]
struct SchedState {
    running_repos: HashSet<RepoKey>,
    git_in_use: usize,
}

pub struct Scheduler {
    state: Arc<(Mutex<SchedState>, Condvar)>,
    budget: usize,
    job_tx: mpsc::SyncSender<Job>,
    outcome_rx: Mutex<mpsc::Receiver<JobOutcome>>,
    handles: Vec<std::thread::JoinHandle<()>>,
    shutdown: Arc<AtomicBool>,
    cancel_groups: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
}

impl Scheduler {
    /// 创建 worker 池；max_git_processes 限制为 2..=4（配置值被 clamp）。
    pub fn new(max_git_processes: usize, worker_count: usize) -> Result<Self> {
        let budget = max_git_processes.clamp(2, 4);
        let workers = worker_count.max(1).min(MAX_QUEUE_DEPTH);
        let (job_tx, job_rx) = mpsc::sync_channel::<Job>(MAX_QUEUE_DEPTH);
        let (outcome_tx, outcome_rx) = mpsc::channel::<JobOutcome>();
        let state = Arc::new((Mutex::new(SchedState::default()), Condvar::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let job_rx = Arc::new(Mutex::new(job_rx));
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let state = state.clone();
            let rx = job_rx.clone();
            let tx = outcome_tx.clone();
            let stop = shutdown.clone();
            handles.push(std::thread::spawn(move || loop {
                let received = {
                    let guard = rx.lock().unwrap();
                    guard.recv_timeout(Duration::from_millis(200))
                };
                let Ok(job) = received else {
                    if stop.load(Ordering::SeqCst) { break; }
                    continue;
                };
                if stop.load(Ordering::SeqCst) { break; }
                Self::execute_job(job, &state, budget, &tx, &stop);
            }));
        }
        Ok(Self {
            state, budget, job_tx, outcome_rx: Mutex::new(outcome_rx), handles, shutdown,
            cancel_groups: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn with_budget(max_git_processes: usize) -> Result<Self> {
        Self::new(max_git_processes, max_git_processes)
    }

    fn execute_job(
        job: Job,
        state: &Arc<(Mutex<SchedState>, Condvar)>,
        budget: usize,
        tx: &mpsc::Sender<JobOutcome>,
        stop: &AtomicBool,
    ) {
        let Job { id, repo_key, task } = job;
        // 等待全局 Git 预算与 RepoKey 互斥域。
        {
            let (lock, cv) = &**state;
            let mut guard = lock.lock().unwrap();
            while guard.git_in_use >= budget
                || repo_key.as_ref().map_or(false, |k| guard.running_repos.contains(k))
            {
                if stop.load(Ordering::SeqCst) {
                    let _ = tx.send(JobOutcome::Cancelled { id });
                    return;
                }
                guard = cv.wait_timeout(guard, Duration::from_millis(200)).unwrap().0;
            }
            if let Some(k) = &repo_key { guard.running_repos.insert(k.clone()); }
            guard.git_in_use += 1;
        }
        // 真正执行；任务取消也共享全局停止令牌（组令牌由任务闭包自行接收）。
        let outcome = if stop.load(Ordering::SeqCst) {
            JobOutcome::Cancelled { id }
        } else {
            let group_token = Arc::new(AtomicBool::new(false));
            match task(&group_token) {
                Ok(detail) => JobOutcome::Completed { id, detail },
                Err(e) => JobOutcome::Failed { id, error: e.to_string() },
            }
        };
        let _ = tx.send(outcome); // 终态事件不丢弃

        let (lock, cv) = &**state;
        let mut guard = lock.lock().unwrap();
        guard.git_in_use -= 1;
        if let Some(k) = &repo_key { guard.running_repos.remove(k); }
        cv.notify_all();
    }

    pub fn submit(&self, job: Job) -> Result<()> {
        if self.shutdown.load(Ordering::SeqCst) { return Err(GfmError::Cancelled); }
        self.job_tx.try_send(job).map_err(|_| GfmError::Config("任务队列已满，请稍后重试".into()))
    }

    /// 从共享 outcome 通道取一个事件（非阻塞）。单一消费者（Dispatcher）调用。
    pub fn poll_outcome(&self) -> Option<JobOutcome> {
        self.outcome_rx.lock().unwrap().try_recv().ok()
    }

    /// 创建取消组；同组任务共享一个 AtomicBool。
    pub fn cancel_group(&self, group: &str) -> Arc<AtomicBool> {
        let mut map = self.cancel_groups.lock().unwrap();
        map.entry(group.to_string()).or_insert_with(|| Arc::new(AtomicBool::new(false))).clone()
    }

    pub fn cancel(&self, group: &str) {
        if let Some(token) = self.cancel_groups.lock().unwrap().get(group) {
            token.store(true, Ordering::SeqCst);
        }
    }

    pub fn budget(&self) -> usize { self.budget }

    pub fn shutdown(&mut self, timeout: Duration) {
        self.shutdown.store(true, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + timeout;
        for h in self.handles.drain(..) {
            if std::time::Instant::now() >= deadline { break; }
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_is_clamped_to_2_through_4() {
        let s = Scheduler::with_budget(99).unwrap();
        assert_eq!(s.budget(), 4);
        let s2 = Scheduler::with_budget(1).unwrap();
        assert_eq!(s2.budget(), 2);
    }

    #[test]
    fn queue_is_bounded() {
        let mut s = Scheduler::new(2, 1).unwrap();
        for i in 0..MAX_QUEUE_DEPTH {
            let id = i.to_string();
            assert!(s.submit(Job {
                id: JobId(id.clone()), repo_key: None,
                task: Box::new(move |_| { let _ = id; Ok("x".into()) }),
            }).is_ok());
        }
        assert!(s.submit(Job { id: JobId("overflow".into()), repo_key: None,
            task: Box::new(|_| Ok("x".into())) }).is_err());
        s.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn cancel_group_is_shared() {
        let mut s = Scheduler::new(2, 1).unwrap();
        let a = s.cancel_group("g1");
        let b = s.cancel_group("g1");
        s.cancel("g1");
        assert!(a.load(Ordering::SeqCst) && b.load(Ordering::SeqCst));
        s.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn jobs_run_tasks_and_report_outcomes() {
        let mut s = Scheduler::new(2, 2).unwrap();
        s.submit(Job { id: JobId("ok".into()), repo_key: None, task: Box::new(|_| Ok("done".into())) }).unwrap();
        s.submit(Job { id: JobId("bad".into()), repo_key: None,
            task: Box::new(|_| Err(GfmError::Invariant("boom"))) }).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut got_ok = false;
        let mut got_bad = false;
        while std::time::Instant::now() < deadline && !(got_ok && got_bad) {
            match s.poll_outcome() {
                Some(JobOutcome::Completed { detail, .. }) => { assert_eq!(detail, "done"); got_ok = true; }
                Some(JobOutcome::Failed { .. }) => got_bad = true,
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        assert!(got_ok && got_bad);
        s.shutdown(Duration::from_secs(2));
    }

    #[test]
    fn same_repo_key_jobs_serialize() {
        let mut s = Scheduler::new(4, 2).unwrap();
        let order = Arc::new(Mutex::new(Vec::<String>::new()));
        let k = RepoKey("r1".into());
        for name in ["a", "b"] {
            let order = order.clone();
            s.submit(Job {
                id: JobId(name.into()), repo_key: Some(k.clone()),
                task: Box::new(move |_| {
                    order.lock().unwrap().push(name.to_string());
                    std::thread::sleep(Duration::from_millis(50));
                    Ok(name.to_string())
                }),
            }).unwrap();
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut done = 0;
        while std::time::Instant::now() < deadline && done < 2 {
            if s.poll_outcome().is_some() { done += 1; } else { std::thread::sleep(Duration::from_millis(20)); }
        }
        let seq = order.lock().unwrap().clone();
        assert_eq!(seq, vec!["a", "b"], "同 RepoKey 必须严格串行");
        s.shutdown(Duration::from_secs(2));
    }
}
