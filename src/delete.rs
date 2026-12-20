//! Independent, explicitly confirmed branch deletion. Never changes HEAD, worktree files,
//! unrelated references or the existing merge/push execution paths. Local deletion keeps
//! Git's expected-old-OID compare-and-delete at the actual ref mutation boundary.
use crate::db::{Db, now_secs};
use crate::error::{GfmError, Result, redact};
use crate::git::{GitRunner, base_args, is_full_branch_ref, is_oid};
use crate::identity;
use crate::model::{CleanupState, LocalOutcome, RemoteEffect, RemoteObservation, TxPhase};
use crate::process::{
    RunOutcome, RunSpec, STD_TIMEOUT_FETCH, STD_TIMEOUT_LOCAL, STD_TIMEOUT_LSREMOTE,
    STD_TIMEOUT_PUSH, run_managed,
};
use crate::tx::{TxEngine, WriteIntent};
use rusqlite::params;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

static SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteScope {
    Local,
    Remote,
}
#[derive(Debug, Clone)]
pub struct DeleteProject {
    pub id: i64,
    pub name: String,
    pub path: PathBuf,
    pub repo_key: String,
}
#[derive(Debug, Clone)]
pub struct BranchCandidate {
    pub name: String,
    pub project_count: usize,
}
#[derive(Debug, Clone)]
pub struct DeleteTarget {
    pub project: DeleteProject,
    pub scope: DeleteScope,
    pub branch: String,
    pub remote: String,
    pub expected_old: String,
    pub endpoint: Option<String>,
    pub eligible: bool,
    pub reason: String,
    pub baseline_oid: Option<String>,
    pub identity_generation: i64,
    pub boot_id: String,
}
#[derive(Debug, Clone)]
pub struct DeleteResult {
    pub project_id: i64,
    pub project_name: String,
    pub status: String,
    pub detail: String,
}
pub struct DeleteEngine<'a> {
    pub db: &'a Db,
    pub git: &'a GitRunner,
    pub boot_id: &'a str,
    pub logs_dir: PathBuf,
}

fn cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::SeqCst) {
        Err(GfmError::Cancelled)
    } else {
        Ok(())
    }
}
fn state_error(detail: impl Into<String>) -> GfmError {
    GfmError::RepoState {
        code: "E_DELETE_BLOCKED",
        detail: detail.into(),
    }
}
fn complete(out: &RunOutcome) -> bool {
    out.code == Some(0) && !out.truncated && !out.timed_out && !out.cancelled && !out.killed_by_job
}

/// Build Git's compare-and-delete command from the ref and OID frozen at preflight.
/// Keeping the expected value in the mutation closes the final query-to-write race.
fn local_delete_args(full_ref: &str, expected_old: &str) -> Result<Vec<String>> {
    if !is_full_branch_ref(full_ref) || !is_oid(expected_old) {
        return Err(GfmError::Invariant(
            "local delete compare-and-delete arguments invalid",
        ));
    }
    Ok(["update-ref", "--no-deref", "-d", full_ref, expected_old]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect())
}

impl DeleteEngine<'_> {
    fn run(
        &self,
        project: &DeleteProject,
        args: &[&str],
        read_only: bool,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<RunOutcome> {
        cancelled(cancel)?;
        let mut argv = base_args(read_only);
        argv.extend(args.iter().map(OsString::from));
        run_managed(&RunSpec {
            exe: &self.git.exe,
            args: &argv,
            cwd: Some(&project.path),
            extra_env: &[],
            read_only,
            timeout,
            cancel: Some(cancel),
            output_limit: 2 * 1024 * 1024,
        })
    }
    fn text(
        &self,
        project: &DeleteProject,
        args: &[&str],
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<String> {
        let out = self.run(project, args, true, timeout, cancel)?;
        if out.cancelled {
            return Err(GfmError::Cancelled);
        }
        if !complete(&out) {
            return Err(state_error(format!(
                "Git 查询失败：{}",
                redact(&String::from_utf8_lossy(&out.stderr))
            )));
        }
        String::from_utf8(out.stdout).map_err(|_| state_error("Git 输出编码异常"))
    }
    fn verify_project(&self, p: &DeleteProject) -> Result<i64> {
        let (key, path, generation, active, boot): (String, String, i64, bool, String) = self.db.write(|c| {
            Ok(c.query_row("SELECT COALESCE(repo_key,''),path_display,identity_generation,archived_at IS NULL AND valid_status=1,(SELECT value FROM meta WHERE key='boot_id') FROM projects WHERE id=?1", [p.id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?)
        })?;
        if !active
            || boot != self.boot_id
            || key != p.repo_key
            || self.boot_id.is_empty()
            || self.boot_id == "unborn"
        {
            return Err(state_error("项目已归档、身份变更或预检所属启动已失效"));
        }
        let registered = crate::service::normalize_windows_path(std::path::Path::new(&path))?;
        let requested = crate::service::normalize_windows_path(&p.path)?;
        if registered != requested {
            return Err(state_error("项目路径已变化，请重新选择"));
        }
        let observed = identity::resolve_identity(self.git, &p.path)?;
        if !observed.is_strong() || observed.repo_key() != key {
            return Err(state_error("仓库物理身份已变化，请重新绑定"));
        }
        Ok(generation)
    }
    pub fn remotes(&self, project: &DeleteProject) -> Result<Vec<String>> {
        self.verify_project(project)?;
        let text = self.text(
            project,
            &["remote"],
            STD_TIMEOUT_LOCAL,
            &AtomicBool::new(false),
        )?;
        let mut names: Vec<String> = text
            .lines()
            .filter(|n| !n.is_empty())
            .map(String::from)
            .collect();
        names.sort();
        names.dedup();
        Ok(names)
    }
    fn endpoint(&self, p: &DeleteProject, remote: &str, cancel: &AtomicBool) -> Result<String> {
        if remote.is_empty()
            || remote.starts_with('-')
            || remote.chars().any(char::is_whitespace)
            || remote.chars().any(char::is_control)
        {
            return Err(state_error("请选择有效的远端名称"));
        }
        let text = self.text(
            p,
            &["remote", "get-url", "--push", "--all", "--", remote],
            STD_TIMEOUT_LOCAL,
            cancel,
        )?;
        let urls: BTreeSet<_> = text.lines().filter(|s| !s.is_empty()).collect();
        if urls.len() != 1 {
            return Err(state_error("远端推送地址不唯一，无法确定删除目标"));
        }
        let raw_endpoint = (*urls.first().unwrap()).to_string();
        let endpoint = if raw_endpoint.contains("://")
            || crate::porcelain::scp_endpoint_parts(&raw_endpoint).is_some()
        {
            let scheme = raw_endpoint
                .split_once("://")
                .map(|(s, _)| s.to_ascii_lowercase());
            if scheme
                .as_deref()
                .map(|s| !matches!(s, "http" | "https" | "ssh" | "git" | "file"))
                .unwrap_or(false)
            {
                return Err(state_error("不支持的远端传输协议"));
            }
            raw_endpoint.clone()
        } else {
            // A bare remote-name alias must never be interpreted differently by ls-remote
            // and push. Existing relative filesystem paths are materialized as absolute paths.
            let path = PathBuf::from(&raw_endpoint);
            let resolved = if path.is_absolute() {
                path
            } else {
                p.path.join(path)
            };
            if !resolved.is_dir() {
                return Err(state_error(
                    "远端地址不是明确的 URL 或存在的本地仓库路径，拒绝别名重定向",
                ));
            }
            crate::service::normalize_windows_path(&resolved)?
        };
        if endpoint.starts_with('-')
            || endpoint.to_ascii_lowercase().starts_with("ext::")
            || endpoint.chars().any(char::is_control)
        {
            return Err(state_error("远端地址无效或使用了不支持的 ext 传输"));
        }
        // get-url has already expanded URL rewrite rules. Reject any second expansion
        // (especially pushInsteadOf) so the exact read and write endpoint stay identical.
        let config = self.text(
            p,
            &["config", "--null", "--list"],
            STD_TIMEOUT_LOCAL,
            cancel,
        )?;
        for entry in config.split('\0') {
            let Some((key, prefix)) = entry.split_once('\n') else {
                continue;
            };
            let key = key.to_ascii_lowercase();
            if key.starts_with("url.")
                && (key.ends_with(".insteadof") || key.ends_with(".pushinsteadof"))
                && (endpoint.starts_with(prefix) || raw_endpoint.starts_with(prefix))
            {
                return Err(state_error(
                    "远端 URL 存在二次重写，无法证明查询和删除指向同一仓库",
                ));
            }
        }
        Ok(endpoint)
    }
    fn remote_refs(
        &self,
        p: &DeleteProject,
        endpoint: &str,
        cancel: &AtomicBool,
    ) -> Result<BTreeMap<String, String>> {
        let text = self.text(
            p,
            &["ls-remote", "--heads", "--refs", "--", endpoint],
            STD_TIMEOUT_LSREMOTE,
            cancel,
        )?;
        let mut refs = BTreeMap::new();
        for line in text.lines() {
            let (oid, full) = line
                .split_once('\t')
                .ok_or_else(|| state_error("远端分支列表格式异常"))?;
            if !is_oid(oid)
                || oid.bytes().all(|b| b == b'0')
                || !is_full_branch_ref(full)
                || refs.insert(full[11..].into(), oid.into()).is_some()
            {
                return Err(state_error("远端分支列表包含非法或重复引用"));
            }
        }
        Ok(refs)
    }
    fn local_refs(
        &self,
        p: &DeleteProject,
        cancel: &AtomicBool,
    ) -> Result<BTreeMap<String, String>> {
        let text = self.text(
            p,
            &[
                "for-each-ref",
                "--format=%(refname)%00%(objectname)%00%(symref)",
                "refs/heads/",
            ],
            STD_TIMEOUT_LOCAL,
            cancel,
        )?;
        let mut refs = BTreeMap::new();
        for line in text.lines() {
            let parts: Vec<_> = line.split('\0').collect();
            if parts.len() != 3 || !is_full_branch_ref(parts[0]) || !is_oid(parts[1]) {
                return Err(state_error("本地分支列表格式异常"));
            }
            if refs
                .keys()
                .any(|existing: &String| existing.eq_ignore_ascii_case(&parts[0][11..]))
            {
                return Err(state_error("本地分支包含大小写冲突，无法唯一确定引用"));
            }
            if parts[2].is_empty() {
                refs.insert(parts[0][11..].into(), parts[1].into());
            }
        }
        Ok(refs)
    }
    /// This is the last Git query before dispatch. A missing, duplicate or different
    /// reference never authorizes deletion, even when the earlier preflight passed.
    fn verify_frozen_ref(&self, target: &DeleteTarget, cancel: &AtomicBool) -> Result<()> {
        if self.verify_project(&target.project)? != target.identity_generation {
            return Err(state_error("删除派发前项目身份代次已变化"));
        }
        let full = format!("refs/heads/{}", target.branch);
        let observed = match target.scope {
            DeleteScope::Local => self
                .local_refs(&target.project, cancel)?
                .remove(&target.branch),
            DeleteScope::Remote => {
                let endpoint = target
                    .endpoint
                    .as_deref()
                    .ok_or_else(|| state_error("远端端点缺失"))?;
                let text = self.text(
                    &target.project,
                    &["ls-remote", "--heads", "--refs", "--", endpoint, &full],
                    STD_TIMEOUT_LSREMOTE,
                    cancel,
                )?;
                let mut found = None;
                for line in text.lines() {
                    let (oid, observed_ref) = line
                        .split_once('\t')
                        .ok_or_else(|| state_error("删除前的远端引用查询格式异常"))?;
                    if observed_ref != full
                        || !is_oid(oid)
                        || oid.bytes().all(|b| b == b'0')
                        || found.replace(oid.to_string()).is_some()
                    {
                        return Err(state_error("删除前的远端引用查询包含意外或重复引用"));
                    }
                }
                found
            }
        };
        if observed.as_deref() != Some(target.expected_old.as_str()) {
            return Err(state_error("删除前目标分支已变化或消失，请重新预检"));
        }
        Ok(())
    }
    pub fn candidates(
        &self,
        projects: &[DeleteProject],
        scope: DeleteScope,
        remote: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<BranchCandidate>> {
        let mut counts = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for p in projects {
            cancelled(cancel)?;
            if !seen.insert(p.repo_key.clone()) {
                continue;
            }
            self.verify_project(p)
                .map_err(|e| state_error(format!("{}：{e}", p.name)))?;
            if scope == DeleteScope::Remote && !self.remotes(p)?.iter().any(|name| name == remote) {
                continue;
            }
            let refs = match scope {
                DeleteScope::Local => self.local_refs(p, cancel),
                DeleteScope::Remote => self
                    .endpoint(p, remote, cancel)
                    .and_then(|ep| self.remote_refs(p, &ep, cancel)),
            }
            .map_err(|e| state_error(format!("{}：{e}", p.name)))?;
            for name in refs.keys() {
                *counts.entry(name.clone()).or_insert(0) += 1;
            }
        }
        Ok(counts
            .into_iter()
            .map(|(name, project_count)| BranchCandidate {
                name,
                project_count,
            })
            .collect())
    }
    fn check(&self, target: &mut DeleteTarget, cancel: &AtomicBool) -> Result<()> {
        cancelled(cancel)?;
        let p = &target.project;
        let full = format!("refs/heads/{}", target.branch);
        if !is_full_branch_ref(&full) {
            return Err(state_error("非法分支名称"));
        }
        self.text(p, &["check-ref-format", &full], STD_TIMEOUT_LOCAL, cancel)?;
        target.identity_generation = self.verify_project(p)?;
        if matches!(
            target.branch.to_ascii_lowercase().as_str(),
            "main" | "master" | "develop"
        ) {
            return Err(state_error("保护分支不允许批量删除"));
        }
        let current = self.text(
            p,
            &["symbolic-ref", "--quiet", "HEAD"],
            STD_TIMEOUT_LOCAL,
            cancel,
        )?;
        if current.trim().eq_ignore_ascii_case(&full) {
            return Err(state_error("当前检出分支不允许删除"));
        }
        if !identity::is_strict_clean(self.git, &p.path)? {
            return Err(state_error("工作区有未提交或未跟踪内容，请先提交或 stash"));
        }
        // Both scopes inventory Worktrees; only local deletion is blocked by occupancy.
        let occupancy = identity::worktree_occupancy(self.git, &p.path, &full)?;
        match target.scope {
            DeleteScope::Local => {
                if !occupancy.is_empty() {
                    return Err(state_error("分支已在某个 Worktree 检出"));
                }
                target.expected_old = self
                    .local_refs(p, cancel)?
                    .remove(&target.branch)
                    .ok_or_else(|| state_error("本地分支不存在或是符号引用"))?;
                let head = self
                    .text(
                        p,
                        &["rev-parse", "--verify", "HEAD^{commit}"],
                        STD_TIMEOUT_LOCAL,
                        cancel,
                    )?
                    .trim()
                    .to_string();
                if !is_oid(&head) {
                    return Err(state_error("无法解析当前 HEAD 提交"));
                }
                let kind = self.text(
                    p,
                    &["cat-file", "-t", &target.expected_old],
                    STD_TIMEOUT_LOCAL,
                    cancel,
                )?;
                if kind.trim() != "commit" {
                    return Err(state_error("目标对象不是提交"));
                }
                let ancestor = self.run(
                    p,
                    &["merge-base", "--is-ancestor", &target.expected_old, &head],
                    true,
                    STD_TIMEOUT_LOCAL,
                    cancel,
                )?;
                if !complete(&ancestor) {
                    return Err(state_error("分支尚未合并进当前 HEAD，或无法证明合并关系"));
                }
                target.baseline_oid = Some(head);
            }
            DeleteScope::Remote => {
                let endpoint = self.endpoint(p, &target.remote, cancel)?;
                let head = self.text(
                    p,
                    &["ls-remote", "--symref", "--", &endpoint, "HEAD"],
                    STD_TIMEOUT_LSREMOTE,
                    cancel,
                )?;
                if head.lines().any(|l| {
                    l.strip_prefix("ref: ")
                        .and_then(|s| s.split_once('\t'))
                        .map(|(r, s)| r.eq_ignore_ascii_case(&full) && s == "HEAD")
                        .unwrap_or(false)
                }) {
                    return Err(state_error("远端默认分支不允许删除"));
                }
                target.expected_old = self
                    .remote_refs(p, &endpoint, cancel)?
                    .remove(&target.branch)
                    .ok_or_else(|| state_error("远端分支不存在"))?;
                let kind = self.run(
                    p,
                    &["cat-file", "-t", &target.expected_old],
                    true,
                    STD_TIMEOUT_LOCAL,
                    cancel,
                )?;
                if !complete(&kind) {
                    // Fetch only the frozen object, without updating user refs or FETCH_HEAD.
                    let fetched = self.run(
                        p,
                        &[
                            "fetch",
                            "--no-tags",
                            "--no-recurse-submodules",
                            "--no-write-fetch-head",
                            "--refmap=",
                            "--no-auto-maintenance",
                            "--no-prune",
                            "--",
                            &endpoint,
                            &target.expected_old,
                        ],
                        false,
                        STD_TIMEOUT_FETCH,
                        cancel,
                    )?;
                    if !complete(&fetched) {
                        return Err(state_error("无法获取并核验远端分支提交对象"));
                    }
                }
                if self
                    .text(
                        p,
                        &["cat-file", "-t", &target.expected_old],
                        STD_TIMEOUT_LOCAL,
                        cancel,
                    )?
                    .trim()
                    != "commit"
                {
                    return Err(state_error("远端分支对象不是提交"));
                }
                target.endpoint = Some(endpoint);
            }
        }
        cancelled(cancel)?;
        target.eligible = true;
        target.reason = "预检通过，等待确认删除".into();
        Ok(())
    }
    pub fn preflight(
        &self,
        projects: &[DeleteProject],
        scope: DeleteScope,
        remote: &str,
        branch: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<DeleteTarget>> {
        if !is_full_branch_ref(&format!("refs/heads/{branch}")) {
            return Err(state_error("请选择真实分支列表中的有效分支"));
        }
        let mut targets = Vec::new();
        let mut seen = BTreeSet::new();
        for p in projects {
            cancelled(cancel)?;
            if !seen.insert(p.repo_key.clone()) {
                continue;
            }
            let mut target = DeleteTarget {
                project: p.clone(),
                scope,
                branch: branch.into(),
                remote: remote.into(),
                expected_old: String::new(),
                endpoint: None,
                eligible: false,
                reason: String::new(),
                baseline_oid: None,
                identity_generation: 0,
                boot_id: self.boot_id.into(),
            };
            if let Err(e) = self.check(&mut target, cancel) {
                if matches!(e, GfmError::Cancelled) {
                    return Err(e);
                }
                target.eligible = false;
                target.reason = redact(&e.to_string());
            }
            targets.push(target);
        }
        Ok(targets)
    }
    fn result(
        &self,
        target: &DeleteTarget,
        status: &str,
        detail: impl Into<String>,
    ) -> DeleteResult {
        DeleteResult {
            project_id: target.project.id,
            project_name: target.project.name.clone(),
            status: status.into(),
            detail: redact(&detail.into()),
        }
    }
    fn open_operation(&self, target: &DeleteTarget) -> Result<i64> {
        self.db.write(|c| { c.execute("INSERT INTO operations(project_id,project_name,repo_key,op_type,target_ref,remote_name,status,detail_json,started_at) VALUES (?1,?2,?3,?4,?5,?6,'running',?7,?8)",params![target.project.id,target.project.name,target.project.repo_key,if target.scope==DeleteScope::Local{"branch_delete"}else{"remote_branch_delete"},format!("refs/heads/{}",target.branch),target.remote,serde_json::json!({"expected_old":target.expected_old,"scope":format!("{:?}",target.scope)}).to_string(),now_secs()])?; Ok(c.last_insert_rowid()) })
    }
    fn finish_operation(&self, op: i64, result: &DeleteResult) -> Result<()> {
        let status = match result.status.as_str() {
            "success" => "success",
            "cancelled" => "cancelled",
            "unknown" => "needs_review",
            _ => "failed",
        };
        self.db.write(|c| { c.execute("UPDATE operations SET status=?2,error_msg=CASE WHEN ?2='success' THEN NULL ELSE ?3 END,detail_json=?4,log_relpath=?5,finished_at=?6 WHERE id=?1",params![op,status,result.detail,serde_json::json!({"summary":result.detail}).to_string(),format!("logs/op-{op}.log"),now_secs()])?; Ok(()) })?;
        std::fs::create_dir_all(&self.logs_dir)?;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.logs_dir.join(format!("op-{op}.log")))?;
        writeln!(f, "[delete] {} {}", result.status, result.detail)?;
        Ok(())
    }
    /// Commit the exact acknowledgement, its hash and the projected result together.
    /// A disk/constraint failure must not leave an accepted observation without its
    /// final outcome (or let cleanup imply that the result was safely recorded).
    fn record_remote_ack(
        &self,
        attempt: &str,
        intent: &WriteIntent,
        out: &RunOutcome,
        accepted: bool,
    ) -> Result<()> {
        let endpoint_hash = intent.endpoint_hash.as_deref().ok_or(GfmError::Invariant(
            "delete acknowledgement has no endpoint",
        ))?;
        let remote = intent
            .remote_name
            .as_deref()
            .ok_or(GfmError::Invariant("delete acknowledgement has no remote"))?;
        let hash = format!("{:x}", Sha256::digest(&out.stdout));
        let evidence = if accepted {
            "porcelain_accepted"
        } else {
            "porcelain_rejected"
        };
        let effect = if accepted {
            RemoteEffect::AckAccepted
        } else {
            RemoteEffect::AckRejected
        };
        let detail = serde_json::json!({
            "deleted_ref": intent.full_ref,
            "expected_old": intent.expected_old,
            "reason": redact(&String::from_utf8_lossy(&out.stderr)),
        })
        .to_string();
        self.db.write(|c| {
            let txid: String = c.query_row(
                "SELECT tx_id FROM attempts WHERE id=?1 AND tx_id=?2",
                params![attempt, intent.tx_id],
                |r| r.get(0),
            )?;
            c.execute(
                "INSERT INTO remote_observations(attempt_id,observed_at,remote_name,ref_name,
                   endpoint_hash,observation,source,raw_sha256,porcelain_result)
                 VALUES (?1,?2,?3,?4,?5,'NotChecked','push_porcelain',?6,?7)",
                params![
                    attempt,
                    now_secs(),
                    remote,
                    intent.full_ref,
                    endpoint_hash,
                    hash,
                    if accepted { "accepted" } else { "rejected" }
                ],
            )?;
            c.execute(
                "INSERT INTO attempt_outcomes(attempt_id,revision,effect_evidence,remote_effect,
                   local_outcome,cleanup_state,detail_json,recorded_at,is_final)
                 VALUES (?1,1,?2,?3,'NotRequested','Clean',?4,?5,1)",
                params![attempt, evidence, effect.as_str(), detail, now_secs()],
            )?;
            c.execute(
                "UPDATE transactions SET remote_effect=?2,remote_observation='NotChecked',
                   local_outcome='NotRequested',cleanup_state='Clean',updated_at=?3 WHERE id=?1",
                params![txid, effect.as_str(), now_secs()],
            )?;
            Ok(())
        })
    }
    pub fn execute(&self, target: &DeleteTarget, cancel: &AtomicBool) -> Result<DeleteResult> {
        let op = self.open_operation(target)?;
        let mut dispatched = None;
        let mut result = match self.execute_inner(target, cancel, op, &mut dispatched) {
            Ok(r) => r,
            Err(e) if dispatched.is_some() => {
                let (txid, attempt) = dispatched.as_ref().unwrap();
                let final_evidence:Option<String>=self.db.write(|c| {use rusqlite::OptionalExtension;Ok(c.query_row("SELECT effect_evidence FROM attempt_outcomes WHERE attempt_id=?1 AND is_final=1",[attempt],|r|r.get(0)).optional()?) }).unwrap_or(None);
                let known = match final_evidence.as_deref() {
                    Some("local_applied" | "porcelain_accepted") => Some("success"),
                    Some("porcelain_rejected") => Some("failed"),
                    Some("no_dispatch") => Some("failed"),
                    _ => None,
                };
                let tx = TxEngine {
                    db: self.db,
                    git: self.git,
                };
                if known.is_none() && final_evidence.is_none() {
                    if target.scope == DeleteScope::Remote {
                        let _ = tx.unknown(attempt, "storage failure after dispatch; do not retry");
                    } else {
                        let _ = tx.local_pending(
                            attempt,
                            "storage failure after dispatch; inspect local ref without retry",
                        );
                    }
                }
                let _ = tx.advance(txid, TxPhase::NeedsReview, "delete", None);
                self.result(
                    target,
                    known.unwrap_or("unknown"),
                    format!(
                        "删除已派发；记录或清理发生异常，请核对操作历史及引用，勿自动重试：{e}"
                    ),
                )
            }
            Err(GfmError::Cancelled) => self.result(target, "cancelled", "已取消，未派发删除"),
            Err(e) => self.result(target, "failed", e.to_string()),
        };
        if let Err(e) = self.finish_operation(op, &result) {
            let warning = redact(&format!("结果日志写入失败：{e}"));
            crate::diag::warn("delete", &warning);
            result.detail.push_str(&format!("；{warning}"));
        }
        Ok(result)
    }
    fn execute_inner(
        &self,
        target: &DeleteTarget,
        cancel: &AtomicBool,
        op: i64,
        dispatched: &mut Option<(String, String)>,
    ) -> Result<DeleteResult> {
        cancelled(cancel)?;
        if !target.eligible || target.boot_id != self.boot_id {
            return Err(state_error("预检未通过或已过期，请重新预检"));
        }
        let mut fresh = target.clone();
        fresh.eligible = false;
        self.check(&mut fresh, cancel)?;
        if fresh.expected_old != target.expected_old
            || fresh.endpoint != target.endpoint
            || fresh.identity_generation != target.identity_generation
            || fresh.baseline_oid != target.baseline_oid
        {
            return Err(state_error(
                "预检后分支、端点或基线发生变化，已阻止删除，请重新预检",
            ));
        }
        let p = &target.project;
        let full = format!("refs/heads/{}", target.branch);
        let ident = identity::resolve_identity(self.git, &p.path)?;
        if ident.repo_key() != p.repo_key {
            return Err(state_error("仓库身份变化"));
        }
        self.db.write(|c| {
            c.execute("INSERT INTO identity_checks(project_id,identity_generation,boot_id,checked_at,observed_repo_key,observed_volume_serial,observed_file_id_hex,verdict,detail) VALUES (?1,?2,?3,?4,?5,?6,?7,'match','pre-delete re-verify')",params![p.id,target.identity_generation,self.boot_id,now_secs(),p.repo_key,ident.volume_serial,ident.file_id_hex])?;
            c.execute("INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at,detail_json) VALUES (?1,?2,'complete',?3,'{}') ON CONFLICT(repo_key,boot_id) DO UPDATE SET state='complete',checked_at=excluded.checked_at",params![p.repo_key,self.boot_id,now_secs()])?; Ok(())
        })?;
        let txid = format!(
            "delete-{}-{}-{}",
            now_secs(),
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        );
        let tx = TxEngine {
            db: self.db,
            git: self.git,
        };
        let kind = if target.scope == DeleteScope::Local {
            "delete_local"
        } else {
            "delete_remote"
        };
        tx.create_tx(
            &txid,
            p.id,
            &p.name,
            &p.repo_key,
            target.identity_generation,
            kind,
            &full,
            &full,
            None,
            if target.scope == DeleteScope::Local {
                "LocalBaseline"
            } else {
                "RemoteBaseline"
            },
        )?;
        let endpoint_hash = target
            .endpoint
            .as_ref()
            .map(|ep| format!("{:x}", Sha256::digest(ep.as_bytes())));
        self.db.write(|c| {
            c.execute("UPDATE operations SET tx_id=?2 WHERE id=?1",params![op,txid])?;
            c.execute("UPDATE transactions SET op_id=?2,local_target_old=?3,remote_expected_old=?4,remote_endpoint_hash=?5,remote_name=?6 WHERE id=?1",params![txid,op,if target.scope==DeleteScope::Local{Some(&target.expected_old)}else{None},if target.scope==DeleteScope::Remote{Some(&target.expected_old)}else{None},endpoint_hash,target.remote])?;Ok(())
        })?;
        tx.advance(&txid, TxPhase::Checking, kind, None)?;
        tx.advance(&txid, TxPhase::EffectReady, kind, None)?;
        let intent = WriteIntent {
            tx_id: txid.clone(),
            kind,
            project_id: p.id,
            project_name: p.name.clone(),
            repo_key: p.repo_key.clone(),
            boot_id: self.boot_id.into(),
            full_ref: full.clone(),
            expected_old: target.expected_old.clone(),
            intended_new: None,
            endpoint_hash: endpoint_hash.clone(),
            remote_name: if target.scope == DeleteScope::Remote {
                Some(target.remote.clone())
            } else {
                None
            },
            result_ref: None,
        };
        let attempt = tx.commit_intent(&intent)?;
        // check() above performed each of these checks, including strict clean and occupancy.
        let mut checks = vec![
            ("git_env", true),
            ("repo_identity", true),
            ("strict_clean", true),
            ("worktree_occupancy", true),
            ("capability", true),
        ];
        if target.scope == DeleteScope::Remote {
            checks.push(("endpoint_gate", true));
        }
        tx.insert_preflight(&attempt, &checks)?;
        // Recheck the full identity, worktree and eligibility state after persisting
        // intent. The frozen reference itself is checked again after launch admission,
        // immediately before the process starts.
        let final_guard = (|| -> Result<()> {
            let mut final_target = target.clone();
            final_target.eligible = false;
            self.check(&mut final_target, cancel)?;
            if final_target.expected_old != target.expected_old
                || final_target.endpoint != target.endpoint
                || final_target.identity_generation != target.identity_generation
                || final_target.baseline_oid != target.baseline_oid
            {
                return Err(state_error("写入意图保存期间目标已变化，删除未派发"));
            }
            Ok(())
        })();
        if let Err(error) = final_guard {
            let stopped = matches!(error, GfmError::Cancelled);
            let reason = redact(&error.to_string());
            tx.record_outcome(
                &attempt,
                "no_dispatch",
                RemoteEffect::NotDispatched,
                RemoteObservation::NotChecked,
                LocalOutcome::NotRequested,
                CleanupState::Clean,
                serde_json::json!({"reason":reason}),
            )?;
            tx.advance(&txid, TxPhase::Recording, kind, None)?;
            tx.advance(&txid, TxPhase::Cleaning, kind, None)?;
            tx.cleanup(&txid, CleanupState::Clean)?;
            tx.advance(&txid, TxPhase::Closed, kind, None)?;
            return Ok(self.result(
                target,
                if stopped { "cancelled" } else { "failed" },
                format!("删除未派发：{reason}"),
            ));
        }
        tx.mark_launched(&attempt)?;
        *dispatched = Some((txid.clone(), attempt.clone()));
        if let Err(error) = self.verify_frozen_ref(target, cancel) {
            let stopped = matches!(error, GfmError::Cancelled);
            let reason = redact(&error.to_string());
            tx.record_outcome(
                &attempt,
                "no_dispatch",
                RemoteEffect::NotDispatched,
                RemoteObservation::NotChecked,
                LocalOutcome::NotRequested,
                CleanupState::Clean,
                serde_json::json!({"reason":reason}),
            )?;
            tx.advance(&txid, TxPhase::Recording, kind, None)?;
            tx.advance(&txid, TxPhase::Cleaning, kind, None)?;
            tx.cleanup(&txid, CleanupState::Clean)?;
            tx.advance(&txid, TxPhase::Closed, kind, None)?;
            return Ok(self.result(
                target,
                if stopped { "cancelled" } else { "failed" },
                format!("删除未派发：{reason}"),
            ));
        }
        let run = match target.scope {
            DeleteScope::Local => {
                let args = local_delete_args(&full, &target.expected_old)?;
                let args: Vec<_> = args.iter().map(String::as_str).collect();
                self.run(p, &args, false, STD_TIMEOUT_LOCAL, cancel)
            }
            DeleteScope::Remote => self.run(
                p,
                &[
                    "-c",
                    "push.followTags=false",
                    "-c",
                    &format!("remote.{}.mirror=false", target.remote),
                    "push",
                    "--porcelain",
                    "--no-follow-tags",
                    "--no-recurse-submodules",
                    &format!("--force-with-lease={full}:{}", target.expected_old),
                    "--",
                    target
                        .endpoint
                        .as_deref()
                        .ok_or_else(|| state_error("远端端点缺失"))?,
                    &format!(":{full}"),
                ],
                false,
                STD_TIMEOUT_PUSH,
                cancel,
            ),
        };
        tx.advance(&txid, TxPhase::Recording, kind, None)?;
        let (status, detail) = match target.scope {
            DeleteScope::Local => {
                let absent = self
                    .local_refs(p, &AtomicBool::new(false))
                    .map(|refs| !refs.contains_key(&target.branch))
                    .unwrap_or(false);
                match run {
                    Ok(out) if complete(&out) && absent => {
                        tx.record_outcome(&attempt,"local_applied",RemoteEffect::NotDispatched,RemoteObservation::NotChecked,LocalOutcome::Applied,CleanupState::Clean,serde_json::json!({"deleted_ref":full,"expected_old":target.expected_old}))?;
                        ("success", format!("已删除本地分支 {}", target.branch))
                    }
                    Ok(out) => {
                        let uncertain =
                            out.truncated || out.timed_out || out.cancelled || out.killed_by_job;
                        let detail = redact(&String::from_utf8_lossy(&out.stderr));
                        tx.local_pending(
                            &attempt,
                            "local delete did not provide a complete verified success",
                        )?;
                        (
                            if uncertain { "unknown" } else { "failed" },
                            format!("本地删除未确认完成，请检查引用：{detail}"),
                        )
                    }
                    Err(e) => {
                        tx.local_pending(
                            &attempt,
                            "local delete launch failed or could not be confirmed",
                        )?;
                        ("unknown", e.to_string())
                    }
                }
            }
            DeleteScope::Remote => match run {
                Ok(out) => {
                    let class = classify_delete(
                        &out,
                        &full,
                        target
                            .endpoint
                            .as_deref()
                            .ok_or_else(|| state_error("远端端点缺失"))?,
                    );
                    let detail = redact(&String::from_utf8_lossy(&out.stderr));
                    match class {
                        Some(true) => {
                            self.record_remote_ack(&attempt, &intent, &out, true)?;
                            (
                                "success",
                                format!(
                                    "已删除远端 {}/{}（本地分支及跟踪引用保留不变）",
                                    target.remote, target.branch
                                ),
                            )
                        }
                        Some(false) => {
                            self.record_remote_ack(&attempt, &intent, &out, false)?;
                            ("failed", format!("远端拒绝删除：{detail}"))
                        }
                        None => {
                            tx.unknown(&attempt,"remote delete had no complete exact server acknowledgement; do not retry automatically")?;
                            (
                                "unknown",
                                format!(
                                    "远端删除结果未确认，请只读核对后重新预检，勿直接重试。{detail}"
                                ),
                            )
                        }
                    }
                }
                Err(e) => {
                    tx.unknown(
                        &attempt,
                        "remote delete launch or communication could not be confirmed",
                    )?;
                    ("unknown", e.to_string())
                }
            },
        };
        if status == "unknown" {
            tx.advance(&txid, TxPhase::NeedsReview, kind, None)?;
        } else {
            tx.advance(&txid, TxPhase::Cleaning, kind, None)?;
            tx.cleanup(&txid, CleanupState::Clean)?;
            tx.advance(&txid, TxPhase::Closed, kind, None)?;
        }
        Ok(self.result(target, status, detail))
    }
}

/// Actual `--porcelain` status is <flag> TAB <from>:<to> TAB <summary>.
/// An exact single deletion acknowledgement is required; later ls-remote is never ACK.
fn classify_delete(out: &RunOutcome, full: &str, endpoint: &str) -> Option<bool> {
    if out.truncated || out.timed_out || out.cancelled || out.killed_by_job {
        return None;
    }
    let text = std::str::from_utf8(&out.stdout).ok()?;
    if !text.ends_with('\n')
        || text.contains('\0')
        || !is_full_branch_ref(full)
        || endpoint.is_empty()
    {
        return None;
    }
    let mut status = None;
    let mut header_seen = false;
    let mut done_seen = false;
    // Git removes URL/SCP login information from its display header. Preserve
    // the host and path, binding the report to this attempt's frozen endpoint.
    let display_endpoint = if let Some((scheme, rest)) = endpoint.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        format!(
            "{scheme}://{}{}",
            authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host),
            &rest[authority_end..]
        )
    } else if !endpoint.contains('\\') && endpoint.contains(':') {
        endpoint
            .rsplit_once('@')
            .map_or(endpoint, |(_, rest)| rest)
            .to_string()
    } else {
        endpoint.to_string()
    };
    for raw in text.split_terminator('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.is_empty() || line.chars().any(|c| c.is_control() && c != '\t') {
            return None;
        }
        if let Some(reported_endpoint) = line.strip_prefix("To ") {
            if header_seen
                || status.is_some()
                || done_seen
                || reported_endpoint.is_empty()
                || reported_endpoint.contains('\t')
                || (reported_endpoint != endpoint && reported_endpoint != display_endpoint)
            {
                return None;
            }
            header_seen = true;
            continue;
        }
        if line == "Done" {
            if status.is_none() || done_seen {
                return None;
            }
            done_seen = true;
            continue;
        }
        if status.is_some() || done_seen {
            return None;
        }
        let parts: Vec<_> = line.split('\t').collect();
        if parts.len() != 3 || parts[0].len() != 1 {
            return None;
        }
        let (from, to) = parts[1].split_once(':')?;
        if !from.is_empty() || to != full {
            return None;
        }
        status = Some((parts[0], parts[2]));
    }
    if !header_seen || !done_seen {
        return None;
    }
    // Git redacts credentials in its human-readable `To` line. Compare that exact
    // display value with the endpoint frozen into this attempt.
    match status? {
        ("-", "[deleted]") if out.code == Some(0) => Some(true),
        ("!", summary)
            if out.code.is_some_and(|code| code != 0)
                && summary
                    .strip_prefix("[remote rejected] ")
                    .is_some_and(|reason| !reason.is_empty()) =>
        {
            Some(false)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = "refs/heads/feature/old";

    fn classify(out: &RunOutcome, full: &str) -> Option<bool> {
        classify_delete(out, full, "test-remote")
    }

    fn report(statuses: &str) -> String {
        format!("To test-remote\n{statuses}Done\n")
    }

    fn output(stdout: impl Into<Vec<u8>>, code: Option<i32>) -> RunOutcome {
        RunOutcome {
            code,
            stdout: stdout.into(),
            stderr: Vec::new(),
            truncated: false,
            timed_out: false,
            cancelled: false,
            killed_by_job: false,
            elapsed: Duration::ZERO,
        }
    }

    #[test]
    fn local_delete_mutation_keeps_the_frozen_oid_compare() {
        struct TempRepo(PathBuf);
        impl Drop for TempRepo {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("gfm-delete-cas-{}-{stamp}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let _cleanup = TempRepo(root.clone());
        let work = root.join("work");
        let exe = crate::git::locate_git("").unwrap();

        let run_git = |args: &[&str], expected_code: i32| {
            let args: Vec<_> = base_args(false)
                .into_iter()
                .chain(args.iter().map(OsString::from))
                .collect();
            let outcome = run_managed(&RunSpec {
                exe: &exe,
                args: &args,
                cwd: Some(&work),
                extra_env: &[],
                read_only: false,
                timeout: STD_TIMEOUT_LOCAL,
                cancel: None,
                output_limit: 64 * 1024,
            })
            .unwrap();
            assert_eq!(
                outcome.code,
                Some(expected_code),
                "{args:?}: {}",
                String::from_utf8_lossy(&outcome.stderr)
            );
            outcome
        };

        let init_args = ["init", "-b", "main", work.to_str().unwrap()];
        let args: Vec<_> = base_args(false)
            .into_iter()
            .chain(init_args.iter().map(OsString::from))
            .collect();
        let init = run_managed(&RunSpec {
            exe: &exe,
            args: &args,
            cwd: Some(&root),
            extra_env: &[],
            read_only: false,
            timeout: STD_TIMEOUT_LOCAL,
            cancel: None,
            output_limit: 64 * 1024,
        })
        .unwrap();
        assert_eq!(
            init.code,
            Some(0),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        for (key, value) in [
            ("user.name", "Delete Test"),
            ("user.email", "delete@example.test"),
        ] {
            run_git(&["config", key, value], 0);
        }
        std::fs::write(work.join("base.txt"), "base\n").unwrap();
        run_git(&["add", "base.txt"], 0);
        run_git(&["commit", "-m", "base"], 0);
        run_git(&["branch", "feature/old"], 0);
        let frozen = String::from_utf8(run_git(&["rev-parse", "refs/heads/feature/old"], 0).stdout)
            .unwrap()
            .trim()
            .to_string();
        std::fs::write(work.join("next.txt"), "next\n").unwrap();
        run_git(&["add", "next.txt"], 0);
        run_git(&["commit", "-m", "next"], 0);
        let moved = String::from_utf8(run_git(&["rev-parse", "refs/heads/main"], 0).stdout)
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(frozen, moved);
        // Simulate the external writer winning after preflight: this replacement is
        // still merged into HEAD, so a name-only `branch -d` could remove it.
        run_git(
            &["update-ref", "refs/heads/feature/old", &moved, &frozen],
            0,
        );

        let args = local_delete_args("refs/heads/feature/old", &frozen).unwrap();
        let args: Vec<_> = base_args(false)
            .into_iter()
            .chain(args.iter().map(OsString::from))
            .collect();
        let outcome = run_managed(&RunSpec {
            exe: &exe,
            args: &args,
            cwd: Some(&work),
            extra_env: &[],
            read_only: false,
            timeout: STD_TIMEOUT_LOCAL,
            cancel: None,
            output_limit: 64 * 1024,
        })
        .unwrap();
        assert_ne!(
            outcome.code,
            Some(0),
            "stale frozen OID must reject deletion"
        );
        assert_eq!(
            String::from_utf8(run_git(&["rev-parse", "refs/heads/feature/old"], 0).stdout)
                .unwrap()
                .trim(),
            moved,
            "the newer merged branch value must survive the compare-and-delete"
        );
    }

    #[test]
    fn exact_complete_delete_ack_and_server_rejection_are_distinct() {
        let accepted = format!("To test-remote\n-\t:{FULL}\t[deleted]\nDone\n");
        assert_eq!(
            classify(&output(accepted.clone(), Some(0)), FULL),
            Some(true)
        );
        assert_eq!(classify(&output(accepted, Some(1)), FULL), None);
        let rejected = format!(
            "To test-remote\r\n!\t:{FULL}\t[remote rejected] (deletion prohibited)\r\nDone\r\n"
        );
        assert_eq!(
            classify(&output(rejected.clone(), Some(1)), FULL),
            Some(false)
        );
        assert_eq!(classify(&output(rejected, Some(0)), FULL), None);
    }

    #[test]
    fn unexpected_or_additional_statuses_never_acknowledge_delete() {
        let valid_status = format!("-\t:{FULL}\t[deleted]\n");
        for text in [
            report(&format!("-\t:{FULL}\t[up to date]\n")),
            report(&format!("-\t:{FULL}\t\n")),
            report(&format!("*\t:{FULL}\t[new branch]\n")),
            report(&format!("+\t:{FULL}\tforced update\n")),
            report(&format!("=\t:{FULL}\t[up to date]\n")),
            report(&format!(" \t:{FULL}\told..new\n")),
            report(&format!("-\trefs/heads/source:{FULL}\t[deleted]\n")),
            report("-\t:refs/heads/another\t[deleted]\n"),
            report(&format!("{valid_status}{valid_status}")),
            report(&format!(
                "{valid_status}*\t:refs/heads/another\t[new branch]\n"
            )),
            format!("To first\nTo second\n{valid_status}Done\n"),
            format!("To test-remote\nDone\n{valid_status}"),
            format!("To test-remote\n{valid_status}Done\nDone\n"),
            format!("To test-remote\n{valid_status}Done\nTo late\n"),
            format!("To test-remote\nunexpected output\n{valid_status}Done\n"),
            format!("To test-remote\n{valid_status}\nDone\n"),
            format!("To \n{valid_status}Done\n"),
            format!("To bad\tendpoint\n{valid_status}Done\n"),
            format!("-\t:{FULL}\t[deleted]\0\n"),
            format!("-\t:{FULL}\t[deleted]"),
        ] {
            assert_eq!(
                classify(&output(text.clone(), Some(0)), FULL),
                None,
                "accepted {text:?}"
            );
        }
        for summary in [
            "[rejected] (stale info)",
            "[remote failure]",
            "[remote rejected]forged",
        ] {
            let text = report(&format!("!\t:{FULL}\t{summary}\n"));
            assert_eq!(classify(&output(text, Some(1)), FULL), None);
        }
        let mismatch = format!("To unexpected\n{valid_status}Done\n");
        assert_eq!(classify(&output(mismatch, Some(0)), FULL), None);
        let credential = format!("To https://example.test/repo.git\n-\t:{FULL}\t[deleted]\nDone\n");
        assert_eq!(
            classify_delete(
                &output(credential, Some(0)),
                FULL,
                "https://user:pw@example.test/repo.git",
            ),
            Some(true)
        );
    }

    #[test]
    fn incomplete_process_or_invalid_utf8_never_acknowledges_delete() {
        let valid = report(&format!("-\t:{FULL}\t[deleted]\n")).into_bytes();
        let mut malformed = valid.clone();
        malformed.extend_from_slice(&[0xff, b'\n']);
        assert_eq!(classify(&output(malformed, Some(0)), FULL), None);
        assert_eq!(classify(&output(valid.clone(), None), FULL), None);
        for index in 0..4 {
            let mut out = output(valid.clone(), Some(0));
            match index {
                0 => out.truncated = true,
                1 => out.timed_out = true,
                2 => out.cancelled = true,
                _ => out.killed_by_job = true,
            }
            assert_eq!(classify(&out, FULL), None);
        }
    }
}
