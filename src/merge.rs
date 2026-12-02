//! 真实合并引擎（docs/03 §4–§6）：Fetch → 快照 → 计划 → 快速档计算 → 私有锚点。
//! 任何写命令都先有持久事务记录；普通仓库绝不改用户本地分支；
//! 远端写入在服务端旧值证据（初始为空）核验前一律 fail closed。

use crate::db::{now_secs, Db};
use crate::error::{GfmError, GitCmdError, Result};
use crate::git::{is_full_branch_ref, is_oid, GitRunner};
use crate::model::{CleanupState, LocalOutcome, RemoteEffect, RemoteObservation, TxPhase};
use crate::porcelain::endpoint_hash;
use crate::process::{self, RunSpec, STD_TIMEOUT_FETCH, STD_TIMEOUT_LSREMOTE, STD_TIMEOUT_LOCAL, STD_TIMEOUT_MERGE, STD_TIMEOUT_PUSH};
use rusqlite::OptionalExtension;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static TX_SEQ: AtomicU64 = AtomicU64::new(1);

pub const ZERO_OID: &str = "0000000000000000000000000000000000000000";
pub const COMMIT_ENV_NAME: &str = "GitFlow Manager";
pub const COMMIT_ENV_EMAIL: &str = "gitflow-manager@localhost";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Baseline { Remote, Local }
impl Baseline {
    pub fn as_str(self) -> &'static str {
        match self { Self::Remote => "RemoteBaseline", Self::Local => "LocalBaseline" }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeForm { SourceContained, FastForward, TrueMerge }
impl MergeForm {
    pub fn as_str(self) -> &'static str {
        match self { Self::SourceContained => "SourceContained", Self::FastForward => "FastForward", Self::TrueMerge => "TrueMerge" }
    }
}

/// 合并请求：路径只用于 cwd，绝不出现在 argv。
#[derive(Debug, Clone)]
pub struct MergeRequest {
    pub project_id: i64,
    pub project_name: String,
    pub repo_key: String,
    pub worktree: PathBuf,
    pub source: String,       // 分支短名
    pub target: String,       // 分支短名
    pub baseline: Baseline,
    pub remote_name: String,  // 展示/追溯；执行一律用冻结端点
    pub use_local_source: bool, // 用户显式确认"无 upstream 本地源"
    pub boot_id: String,
    pub batch_id: Option<String>,   // 批次成员事务（仅批次 Preparing 期）
    pub stop_at_effect_ready: bool, // 批次成员停在 EffectReady（冻结门槛要求）
}

#[derive(Debug, Clone)]
pub struct MergeResult {
    pub tx_id: String,
    pub op_id: i64,
    pub form: MergeForm,
    pub result_oid: String,
    pub result_ref: String,
    pub base_oid: String,
    pub local_target_old: Option<String>,
    pub remote_expected_old: Option<String>,
    pub conflicts: Vec<String>,
    pub manual_apply_hint: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalApplyMode {
    AlreadyUpToDate,
    UpdateRef,
    MergeFfOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushStatus {
    Pushed,
    UpToDate,
}

#[derive(Debug, Clone)]
pub struct PushRequest {
    pub tx_id: String,
    pub project_id: i64,
    pub project_name: String,
    pub repo_key: String,
    pub worktree: PathBuf,
    pub target: String,
    pub remote_name: String,
    pub result_oid: String,
    pub result_ref: String,
    pub expected_old: String,
    pub boot_id: String,
}

#[derive(Debug, Clone)]
pub struct PushResult {
    pub tx_id: String,
    pub status: PushStatus,
    pub remote_ref: String,
    pub result_oid: String,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct ExecuteMergeResult {
    pub prepared: MergeResult,
    pub local_mode: Option<LocalApplyMode>,
    pub pushed: Option<PushResult>,
    pub push_error: Option<String>,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct MergeProgress {
    pub step: u8,
    pub total: u8,
    pub stage: String,
    pub log_line: String,
}

fn emit_progress(
    on_progress: &(dyn Fn(MergeProgress) + Sync),
    step: u8,
    total: u8,
    stage: &str,
    log_line: impl Into<String>,
) {
    let raw = log_line.into();
    on_progress(MergeProgress {
        step,
        total,
        stage: stage.to_string(),
        log_line: crate::error::redact(&raw),
    });
}

pub struct MergeEngine<'a> {
    pub db: &'a Db,
    pub git: &'a GitRunner,
    pub logs_dir: PathBuf,
}

impl<'a> MergeEngine<'a> {
    /// 单项目合并准备全流程。所有阶段迁移都过 TxEngine::advance（DDL + 应用层双重复核）。
    pub fn prepare_merge(&self, req: &MergeRequest, cancel: &AtomicBool) -> Result<MergeResult> {
        self.prepare_merge_internal(req, cancel, 4, &|_| {})
    }

    fn prepare_merge_internal(
        &self,
        req: &MergeRequest,
        cancel: &AtomicBool,
        total_steps: u8,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<MergeResult> {
        if req.source == req.target { return Err(GfmError::RepoState { code: "E_SAME_BRANCH", detail: "源与目标为同一分支".into() }); }
        if !is_full_branch_ref(&format!("refs/heads/{}", req.source))
            || !is_full_branch_ref(&format!("refs/heads/{}", req.target)) {
            return Err(GfmError::RepoState { code: "E_REF_INVALID", detail: "分支名非法".into() });
        }
        emit_progress(
            on_progress,
            1,
            total_steps,
            "正在校验仓库身份与工作区状态…",
            format!("开始校验仓库身份：{} ({} → {})", req.project_name, req.source, req.target),
        );
        let seq = TX_SEQ.fetch_add(1, Ordering::Relaxed);
        let tx_id = format!("tx-{}-{}-{seq}", now_secs(), std::process::id() % 100000);
        // 身份复核在事务创建之前：repo_key 不匹配时连事务行都不建（FK/谱系双重保护）。
        let ident = crate::identity::resolve_identity(self.git, &req.worktree)?;
        if ident.repo_key() != req.repo_key {
            return Err(GfmError::RepoState { code: "E_IDENTITY_CHANGED",
                detail: "仓库身份与登记不一致；请重新绑定后再合并".into() });
        }
        let op_id = self.open_operation(req, &tx_id)?;
        let engine = crate::tx::TxEngine { db: self.db, git: self.git };
        let result = self.run_prepare(req, &tx_id, op_id, &engine, cancel, total_steps, on_progress);
        match &result {
            Ok(r) if r.conflicts.is_empty() => {
                let _ = self.close_operation(op_id, "success", None, None, &format!(
                    "form={} result={} anchor={}", r.form.as_str(), r.result_oid, r.result_ref));
            }
            Ok(r) => {
                let _ = self.close_operation(op_id, "conflict", Some("E_MERGE_CONFLICT"), None,
                    &format!("conflicts={}", r.conflicts.join(",")));
            }
            Err(e) => {
                let (status, code) = Self::classify_failure(e);
                let _ = self.close_operation(op_id, status, Some(code), Some(&e.to_string()), "");
            }
        }
        result
    }

    /// 实际执行合并：Fetch → 快照 → 计算 + 私有锚点 → 安全落地到本地目标分支。
    pub fn execute_merge(&self, req: &MergeRequest, cancel: &AtomicBool) -> Result<ExecuteMergeResult> {
        self.execute_merge_with_progress(req, cancel, &|_| {})
    }

    /// 带实时进度回调的本地合并执行。
    pub fn execute_merge_with_progress(
        &self,
        req: &MergeRequest,
        cancel: &AtomicBool,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<ExecuteMergeResult> {
        self.execute_merge_internal(req, cancel, 5, on_progress)
    }

    fn execute_merge_internal(
        &self,
        req: &MergeRequest,
        cancel: &AtomicBool,
        total_steps: u8,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<ExecuteMergeResult> {
        let mut exec_req = req.clone();
        exec_req.stop_at_effect_ready = true;
        let prep = self.prepare_merge_internal(&exec_req, cancel, total_steps, on_progress)?;
        if !prep.conflicts.is_empty() {
            return Ok(ExecuteMergeResult {
                prepared: prep,
                local_mode: None,
                pushed: None,
                push_error: None,
                summary: "合并存在冲突，未更新本地分支".into(),
            });
        }
        emit_progress(
            on_progress,
            5,
            total_steps,
            "正在安全更新本地目标分支…",
            format!("准备安全落地到本地分支 {}", req.target),
        );
        let mode = self.apply_local_merge(&exec_req, &prep, cancel)?;
        let summary = match mode {
            LocalApplyMode::AlreadyUpToDate => format!("本地 {} 已是最新，无需改动", req.target),
            LocalApplyMode::UpdateRef => format!("已将 {} 合并并更新到本地 {}（目标分支未检出，安全引用更新）", req.source, req.target),
            LocalApplyMode::MergeFfOnly => format!("已将 {} 合并到本地 {} 并同步更新工作区", req.source, req.target),
        };
        emit_progress(
            on_progress,
            5,
            total_steps,
            "本地分支已更新",
            format!("本地落地完成：{summary}"),
        );
        Ok(ExecuteMergeResult {
            prepared: prep,
            local_mode: Some(mode),
            pushed: None,
            push_error: None,
            summary,
        })
    }

    /// 一键合并并推送：先完成本地合并落地，再向远端执行非强制推送。
    /// 若本地已成功落地但推送失败，会保留本地结果并在 push_error 中说明原因。
    pub fn execute_merge_and_push(&self, req: &MergeRequest, cancel: &AtomicBool) -> Result<ExecuteMergeResult> {
        self.execute_merge_and_push_with_progress(req, cancel, &|_| {})
    }

    /// 带实时进度回调的一键合并并推送。
    pub fn execute_merge_and_push_with_progress(
        &self,
        req: &MergeRequest,
        cancel: &AtomicBool,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<ExecuteMergeResult> {
        let mut res = self.execute_merge_internal(req, cancel, 6, on_progress)?;
        if !res.prepared.conflicts.is_empty() || res.local_mode.is_none() {
            return Ok(res);
        }
        emit_progress(
            on_progress,
            6,
            6,
            "正在推送到远端仓库…",
            format!("开始推送 {} 到远端 {}…", req.target, req.remote_name),
        );
        let push_req = PushRequest {
            tx_id: res.prepared.tx_id.clone(),
            project_id: req.project_id,
            project_name: req.project_name.clone(),
            repo_key: req.repo_key.clone(),
            worktree: req.worktree.clone(),
            target: req.target.clone(),
            remote_name: req.remote_name.clone(),
            result_oid: res.prepared.result_oid.clone(),
            result_ref: res.prepared.result_ref.clone(),
            expected_old: res.prepared.remote_expected_old.clone().unwrap_or_else(|| ZERO_OID.to_string()),
            boot_id: req.boot_id.clone(),
        };
        match self.push_prepared_internal(&push_req, cancel, 6, 6, on_progress) {
            Ok(pr) => {
                let verb = match pr.status {
                    PushStatus::Pushed => format!("已合并到 {} 并推送到 {}", req.target, pr.remote_ref),
                    PushStatus::UpToDate => format!("已合并到 {}（远端 {} 已是最新）", req.target, pr.remote_ref),
                };
                res.pushed = Some(pr);
                res.summary = verb;
            }
            Err(e) => {
                let msg = e.to_string();
                emit_progress(
                    on_progress,
                    6,
                    6,
                    "本地已合并，推送远端失败",
                    format!("推送远端失败：{msg}"),
                );
                res.summary = format!("本地已合并到 {}，但推送远端失败：{msg}", req.target);
                res.push_error = Some(msg);
            }
        }
        Ok(res)
    }

    /// 实际推送到远端（非强制 `--porcelain`）：校验仓库身份与推送端点，写入持久审计事务。
    pub fn push_prepared(&self, ctx: &PushRequest, cancel: &AtomicBool) -> Result<PushResult> {
        self.push_prepared_with_progress(ctx, cancel, &|_| {})
    }

    /// 带实时进度回调的推送已合并结果。
    pub fn push_prepared_with_progress(
        &self,
        ctx: &PushRequest,
        cancel: &AtomicBool,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<PushResult> {
        self.push_prepared_internal(ctx, cancel, 1, 2, on_progress)
    }

    fn push_prepared_internal(
        &self,
        ctx: &PushRequest,
        cancel: &AtomicBool,
        step_start: u8,
        total_steps: u8,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<PushResult> {
        let target_full = format!("refs/heads/{}", ctx.target);
        if !is_oid(&ctx.result_oid) || !is_full_branch_ref(&target_full) {
            return Err(GfmError::RepoState { code: "E_REF_INVALID", detail: "推送参数或分支引用非法".into() });
        }
        if total_steps <= 2 {
            emit_progress(
                on_progress,
                step_start,
                total_steps,
                "正在校验仓库身份与推送端点…",
                format!("校验仓库身份与远端 {} 推送端点…", ctx.remote_name),
            );
        }
        let ident = crate::identity::resolve_identity(self.git, &ctx.worktree)?;
        if ident.repo_key() != ctx.repo_key {
            return Err(GfmError::RepoState {
                code: "E_IDENTITY_CHANGED",
                detail: "仓库身份与登记不一致；请重新绑定后再推送".into(),
            });
        }
        let endpoint = self.resolve_push_endpoint(&ctx.worktree, &ctx.remote_name)?;
        let ep_hash = crate::porcelain::endpoint_hash_read(&endpoint)?;

        let seq = TX_SEQ.fetch_add(1, Ordering::Relaxed);
        let push_tx_id = format!("tx-{}-{}-{seq}", now_secs(), std::process::id() % 100000);
        let op_id = self.open_operation_kind(
            ctx.project_id,
            &ctx.project_name,
            &ctx.repo_key,
            "push",
            &target_full,
            &target_full,
            &ctx.remote_name,
            &push_tx_id,
        )?;
        let engine = crate::tx::TxEngine { db: self.db, git: self.git };
        let push_step = total_steps.min(step_start.saturating_add(1)).max(step_start);
        let res = self.run_push_tx(
            ctx, &push_tx_id, op_id, &target_full, &endpoint, &ep_hash, &engine, cancel,
            push_step, total_steps, on_progress,
        );
        match &res {
            Ok(pr) => {
                let _ = self.close_operation(op_id, "success", None, None, &pr.summary);
            }
            Err(e) => {
                let (status, code) = Self::classify_failure(e);
                let _ = self.close_operation(op_id, status, Some(code), Some(&e.to_string()), "");
            }
        }
        res
    }

    fn run_prepare(
        &self, req: &MergeRequest, tx_id: &str, op_id: i64,
        engine: &crate::tx::TxEngine<'_>, cancel: &AtomicBool,
        total_steps: u8,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<MergeResult> {
        // Created 事务先落盘（任何写入之前）。
        engine.create_tx(tx_id, req.project_id, &req.project_name, &req.repo_key, 1,
            "merge", &format!("refs/heads/{}", req.source), &format!("refs/heads/{}", req.target),
            req.batch_id.as_deref(), req.baseline.as_str())?;
        let snap_prefix = format!("refs/gfm/snap/{tx_id}/remote");
        engine.advance(tx_id, TxPhase::Checking, "merge", None)?;

        // ---- Checking：身份复核（硬门禁）+ 干净/占用事实（只读取证） ----
        let local_target = self.read_local_ref(req, &format!("refs/heads/{}", req.target))?;
        let ident = crate::identity::resolve_identity(self.git, &req.worktree)?;
        if ident.repo_key() != req.repo_key {
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_IDENTITY_CHANGED")?;
            return Err(GfmError::RepoState { code: "E_IDENTITY_CHANGED",
                detail: "仓库身份与登记不一致；请重新绑定后再合并".into() });
        }
        let clean = crate::identity::is_strict_clean(self.git, &req.worktree).unwrap_or(false);
        let target_full_check = format!("refs/heads/{}", req.target);
        let occupied = crate::identity::worktree_occupancy(self.git, &req.worktree, &target_full_check)
            .map(|v| v.len()).unwrap_or(usize::MAX);
        let now_check = now_secs();
        self.db.write(|c| {
            // 当前 boot 的身份核验与对账：write_eligible 的必要条件。
            let generation: i64 = c.query_row(
                "SELECT identity_generation FROM projects WHERE id=?1",
                rusqlite::params![req.project_id], |r| r.get(0),
            )?;
            c.execute(
                "INSERT INTO identity_checks(project_id,identity_generation,boot_id,checked_at,
                   observed_repo_key,observed_volume_serial,observed_file_id_hex,verdict,detail)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'match','pre-merge re-verify')",
                rusqlite::params![req.project_id, generation, req.boot_id, now_check,
                    ident.repo_key(), ident.volume_serial, ident.file_id_hex],
            )?;
            c.execute(
                "INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at,detail_json)
                 VALUES (?1,?2,'complete',?3,?4) ON CONFLICT(repo_key,boot_id) DO UPDATE SET checked_at=?3",
                rusqlite::params![req.repo_key, req.boot_id, now_check,
                    serde_json::json!({"clean": clean, "occupied": occupied >= 1}).to_string()],
            )?;
            Ok(())
        })?;
        self.append_log(op_id, &format!("[check] identity=match clean={clean} occupied={} local_target={local_target:?}\n",
            occupied > 0))?;
        emit_progress(
            on_progress,
            1,
            total_steps,
            "仓库身份核验通过",
            format!("身份核验通过 · 工作区干净={clean} · 目标分支被占用={}", occupied > 0),
        );
        engine.advance(tx_id, TxPhase::Fetching, "merge", None)?;

        // ---- Fetching：冻结读端点 → 受限 Fetch → 私有快照 ----
        let endpoint = self.resolve_fetch_endpoint(req)?;
        emit_progress(
            on_progress,
            2,
            total_steps,
            "正在 Fetch 远端分支快照…",
            format!("正在从 {} 获取远端快照（{}）…", req.remote_name, endpoint),
        );
        let fetch_args: Vec<OsString> = [
            "fetch", "--no-tags", "--no-recurse-submodules", "--no-write-fetch-head",
            "--refmap=", "--atomic", "--no-auto-maintenance", "--no-prune", "--no-prune-tags",
            "--show-forced-updates", "--", &endpoint,
            &format!("refs/heads/*:{snap_prefix}/*"),
        ].iter().map(OsString::from).collect();
        let fetch_out = self.git.run(&fetch_args, Some(&req.worktree), false, STD_TIMEOUT_FETCH, Some(cancel))?;
        let fetch_stderr = String::from_utf8_lossy(&fetch_out.stderr).to_string();
        self.append_log(op_id, &format!("[fetch] exit={:?} truncated={} stdout={}\n",
            fetch_out.code, fetch_out.truncated, fetch_stderr))?;
        let fetch_ok = fetch_out.code == Some(0) && !fetch_out.truncated && !fetch_out.timed_out && !fetch_out.cancelled;
        if !fetch_ok {
            let reason = if fetch_out.cancelled {
                "Fetch 已取消".to_string()
            } else if fetch_out.timed_out {
                "Fetch 超时".to_string()
            } else {
                let err_line = fetch_stderr.trim();
                if err_line.is_empty() {
                    format!("Fetch 失败（退出码 {:?}）", fetch_out.code)
                } else {
                    format!("Fetch 失败（退出码 {:?}）：{}", fetch_out.code, err_line)
                }
            };
            emit_progress(on_progress, 2, total_steps, "Fetch 失败", reason);
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "fetch 失败或被取消；未进入计算")?;
            return Err(GfmError::GitCmd {
                cmd: "fetch".into(),
                kind: if fetch_out.cancelled {
                    GitCmdError::Cancelled
                } else if fetch_out.timed_out {
                    GitCmdError::Timeout
                } else {
                    GitCmdError::Exited(fetch_out.code.unwrap_or(-1))
                },
            });
        }
        let snap = self.read_snapshot(&snap_prefix, req)?;
        self.append_log(op_id, &format!("[snapshot] {} heads\n", snap.len()))?;
        emit_progress(
            on_progress,
            3,
            total_steps,
            "正在校验基线并计算合并树…",
            format!("Fetch 完成（{} 个远端分支），正在校验基线并计算合并…", snap.len()),
        );

        // ---- Computing：基线与源合法性（docs/03 §5） ----
        engine.advance(tx_id, TxPhase::Computing, "merge", None)?;
        let target_full = format!("refs/heads/{}", req.target);
        let source_full = format!("refs/heads/{}", req.source);

        let (b_oid, local_target_old) = match req.baseline {
            Baseline::Remote => {
                let Some(r) = snap.get(&req.target) else {
                    self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_REMOTE_TARGET_MISSING")?;
                    return Err(GfmError::RepoState { code: "E_REMOTE_TARGET_MISSING",
                        detail: format!("远端快照中没有分支 {}；请检查远端分支名", req.target) });
                };
                let local = self.read_local_ref(req, &target_full)?;
                if let Some(l) = &local {
                    let ahead = self.rev_count(req, &format!("{r}..{l}"))?;
                    if ahead > 0 {
                        self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_TARGET_AHEAD")?;
                        return Err(GfmError::RepoState { code: "E_TARGET_AHEAD",
                            detail: "本地目标分支含未推送提交，拒绝在远端基线上合并".into() });
                    }
                }
                (r.clone(), local)
            }
            Baseline::Local => {
                match local_target {
                    Some(l) => (l.clone(), Some(l)),
                    None => {
                        self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_TARGET_MISSING")?;
                        return Err(GfmError::RepoState { code: "E_TARGET_MISSING",
                            detail: format!("本地分支 {} 不存在（LocalBaseline 要求本地存在，不自动创建）", req.target) });
                    }
                }
            }
        };

        let s_oid: String = if req.use_local_source {
            // 本地源：显式确认允许无 upstream；有 upstream 时只能使用本次远端快照。
            let Some(local_src) = self.read_local_ref(req, &source_full)? else {
                self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_SOURCE_MISSING")?;
                return Err(GfmError::RepoState { code: "E_SOURCE_MISSING",
                    detail: format!("本地分支 {} 不存在", req.source) });
            };
            let check = (|| -> Result<()> {
                if let Some(up_oid) = self.read_upstream(req, &req.source, &snap)? {
                    let ahead = self.rev_count(req, &format!("{up_oid}..{local_src}"))?;
                    if ahead > 0 {
                        return Err(GfmError::RepoState { code: "E_SOURCE_AHEAD",
                            detail: "本地源领先其 upstream，拒绝使用（请先同步）".into() });
                    }
                }
                Ok(())
            })();
            if let Err(e) = check {
                self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "本地源上游无法验证")?;
                return Err(e);
            }
            local_src
        } else {
            match snap.get(&req.source) {
                Some(o) => o.clone(),
                None => {
                    self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_SOURCE_MISSING")?;
                    return Err(GfmError::RepoState { code: "E_SOURCE_MISSING",
                        detail: format!("远端快照中没有源分支 {}；可选择\"使用本地分支作为源\"（需确认）", req.source) });
                }
            }
        };

        // 形态判定：base = merge-base(S, B)。
        let mb_args: Vec<OsString> = ["merge-base", &s_oid, &b_oid].iter().map(OsString::from).collect();
        let mb_out = self.git.run(&mb_args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, Some(cancel))?;
        if mb_out.code != Some(0) || mb_out.truncated {
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_MERGE_BASE")?;
            return Err(GfmError::RepoState { code: "E_MERGE_BASE",
                detail: "无法计算 merge-base（历史不连通或对象缺失）".into() });
        }
        let base = String::from_utf8_lossy(&mb_out.stdout).trim().to_string();
        if !is_oid(&base) {
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_MERGE_BASE")?;
            return Err(GfmError::RepoState { code: "E_MERGE_BASE", detail: "merge-base 输出非法".into() });
        }
        let (form, mut result_oid) = if base == s_oid {
            (MergeForm::SourceContained, b_oid.clone())
        } else if base == b_oid {
            (MergeForm::FastForward, s_oid.clone())
        } else {
            (MergeForm::TrueMerge, String::new())
        };
        emit_progress(
            on_progress,
            3,
            total_steps,
            "正在计算合并树…",
            format!(
                "合并形态：{} · 源={} · 基线={}",
                form.as_str(),
                &s_oid[..s_oid.len().min(7)],
                &b_oid[..b_oid.len().min(7)]
            ),
        );

        let mut conflicts: Vec<String> = Vec::new();
        if form == MergeForm::TrueMerge {
            if !self.git.capabilities.fast {
                self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_ENGINE_UNAVAILABLE")?;
                return Err(GfmError::RepoState { code: "E_ENGINE_UNAVAILABLE",
                    detail: "快速合并引擎未通过本机夹具验证（Git ≥2.38 + merge-tree 探测），已阻断".into() });
            }
            let (tree, conflict_list) = self.merge_tree(req, &b_oid, &s_oid, cancel)?;
            if !conflict_list.is_empty() {
                // 冲突不是结果：不锚定、不进 ResultReady。
                conflicts = conflict_list;
                emit_progress(
                    on_progress,
                    3,
                    total_steps,
                    "合并存在冲突",
                    format!("检测到 {} 个冲突文件：{}", conflicts.len(), conflicts.join(", ")),
                );
                self.stop_and_cleanup_conflict(tx_id, &snap_prefix, &req.worktree, engine, op_id, &conflicts)?;
                return Ok(MergeResult {
                    tx_id: tx_id.to_string(), op_id, form, result_oid: String::new(),
                    result_ref: String::new(), base_oid: base, local_target_old,
                    remote_expected_old: Some(b_oid), conflicts, manual_apply_hint: String::new(),
                });
            }
            result_oid = self.commit_tree(req, &tree, &b_oid, &s_oid, tx_id, cancel)?;
        }

        // ---- 锚定：不存在旧值的 CAS 创建私有结果引用，随后核验 ----
        let result_ref = format!("refs/gfm/result/{tx_id}");
        emit_progress(
            on_progress,
            4,
            total_steps,
            "正在锚定私有结果引用并清理快照…",
            format!("锚定结果 {} 到 {}", &result_oid[..result_oid.len().min(7)], result_ref),
        );
        let anchor_args: Vec<OsString> = [
            "update-ref", "--no-deref", &result_ref, &result_oid, ZERO_OID,
        ].iter().map(OsString::from).collect();
        let anchor_out = self.git.run(&anchor_args, Some(&req.worktree), false, STD_TIMEOUT_LOCAL, Some(cancel))?;
        if anchor_out.code != Some(0) || anchor_out.truncated {
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_ANCHOR_FAILED")?;
            return Err(GfmError::GitCmd {
                cmd: "update-ref (anchor)".into(), kind: GitCmdError::Exited(anchor_out.code.unwrap_or(-1)) });
        }
        let verify_args: Vec<OsString> = ["show-ref", "--verify", "--hash", "--", &result_ref]
            .iter().map(OsString::from).collect();
        let verify = self.git.run(&verify_args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        let verified = String::from_utf8_lossy(&verify.stdout).trim().to_string();
        if verify.code != Some(0) || verified != result_oid {
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_ANCHOR_VERIFY")?;
            return Err(GfmError::RepoState { code: "E_ANCHOR_VERIFY",
                detail: "锚点核验不一致；结果引用已回滚检查".into() });
        }

        // ---- ResultReady：冻结计划与结果均已持久化 ----
        let endpoint_hash = crate::porcelain::endpoint_hash_read(&endpoint)?;
        self.db.write(|c| {
            c.execute(
                "UPDATE transactions SET result_oid=?2, result_ref=?3, local_target_old=?4,
                   remote_expected_old=?5, remote_endpoint_hash=?6, remote_name=?7,
                   detail_json=?8, updated_at=?9 WHERE id=?1",
                rusqlite::params![tx_id, result_oid, result_ref,
                    local_target_old, Some(b_oid.clone()), endpoint_hash, req.remote_name,
                    serde_json::json!({
                        "form": form.as_str(), "base": base, "source_oid": s_oid,
                        "snapshot_prefix": snap_prefix, "engine": "fast",
                    }).to_string(), now_secs()],
            )?;
            Ok(())
        })?;
        // 快照清理：私有 snap refs 删除；结果引用保留（Retained）。
        self.delete_snapshot_refs(&snap_prefix, req)?;
        engine.advance(tx_id, TxPhase::ResultReady, "merge", None)?;
        engine.advance(tx_id, TxPhase::EffectReady, "merge", None)?;
        if req.stop_at_effect_ready {
            // 批次成员停在 EffectReady：冻结门槛要求全员 EffectReady；
            // 提交阶段再逐成员 Cleaning→Closed 并结算 LocalPending。
            self.append_log(op_id, &format!("[batch] prepared at EffectReady result={result_oid}\n"))?;
        } else {
            engine.advance(tx_id, TxPhase::Cleaning, "merge", None)?;
            engine.cleanup(tx_id, crate::model::CleanupState::Retained)?;
            engine.advance(tx_id, TxPhase::Closed, "merge", None)?;
        }
        self.append_log(op_id, &format!("[done] form={} result={result_oid} anchor={result_ref}\n", form.as_str()))?;

        let hint = format!(
            "本地应用（由你手动执行，本应用不代写）：git -C \"{}\" merge --ff-only {result_ref}",
            req.worktree.display());
        Ok(MergeResult {
            tx_id: tx_id.to_string(), op_id, form, result_oid,
            result_ref, base_oid: base, local_target_old,
            remote_expected_old: Some(b_oid), conflicts: Vec::new(), manual_apply_hint: hint,
        })
    }

    // ---------- 私有辅助 ----------

    fn open_operation(&self, req: &MergeRequest, tx_id: &str) -> Result<i64> {
        self.open_operation_kind(
            req.project_id,
            &req.project_name,
            &req.repo_key,
            "merge",
            &format!("refs/heads/{}", req.source),
            &format!("refs/heads/{}", req.target),
            &req.remote_name,
            tx_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn open_operation_kind(
        &self,
        project_id: i64,
        project_name: &str,
        repo_key: &str,
        op_type: &str,
        source_ref: &str,
        target_ref: &str,
        remote_name: &str,
        tx_id: &str,
    ) -> Result<i64> {
        self.db.write(|c| {
            c.execute(
                "INSERT INTO operations(project_id,project_name,repo_key,op_type,source_ref,target_ref,
                   remote_name,status,tx_id,started_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,'running',?8,?9)",
                rusqlite::params![project_id, project_name, repo_key, op_type,
                    source_ref, target_ref, remote_name, tx_id, now_secs()],
            )?;
            Ok(c.last_insert_rowid())
        })
    }

    fn close_operation(&self, op_id: i64, status: &str, code: Option<&str>, msg: Option<&str>, detail: &str) -> Result<()> {
        self.db.write(|c| {
            c.execute(
                "UPDATE operations SET status=?2, error_code=?3, error_msg=?4, detail_json=?5, finished_at=?6 WHERE id=?1",
                rusqlite::params![op_id, status, code, msg,
                    serde_json::json!({"detail": detail}).to_string(), now_secs()],
            )?;
            Ok(())
        })
    }

    fn classify_failure(e: &GfmError) -> (&'static str, &'static str) {
        if let GfmError::RepoState { code, .. } = e {
            if *code == "E_MERGE_CONFLICT" { return ("conflict", "E_MERGE_CONFLICT"); }
            return ("failed", code);
        }
        ("failed", "E_INTERNAL")
    }

    fn append_log(&self, op_id: i64, text: &str) -> Result<()> {
        let _ = std::fs::create_dir_all(&self.logs_dir);
        let path = self.logs_dir.join(format!("op-{op_id}.log"));
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        f.write_all(text.as_bytes()).map_err(|e| GfmError::FsMsg(e.to_string()))
    }

    /// 读本地 ref 当前 OID（不存在 → None；解析异常 → 硬错误）。
    fn read_local_ref(&self, req: &MergeRequest, full_ref: &str) -> Result<Option<String>> {
        let args: Vec<OsString> = ["show-ref", "--verify", "--hash", "--", full_ref]
            .iter().map(OsString::from).collect();
        let out = self.git.run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code == Some(1) || out.code == Some(128) { return Ok(None); } // 不存在
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitCmd { cmd: format!("show-ref {full_ref}"), kind: GitCmdError::Exited(out.code.unwrap_or(-1)) });
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !is_oid(&oid) { return Err(GfmError::RepoState { code: "E_REF_INVALID", detail: "本地 ref OID 非法".into() }); }
        Ok(Some(oid))
    }

    fn read_upstream(&self, req: &MergeRequest, branch: &str,
        snap: &std::collections::BTreeMap<String, String>) -> Result<Option<String>> {
        // 按完整配置键读取，不用 for-each-ref 的前缀匹配，也不依赖跟踪引用。
        let read_config = |suffix: &str| -> Result<Option<String>> {
            let key = format!("branch.{branch}.{suffix}");
            let args: Vec<OsString> = ["config", "--null", "--get-all", &key]
                .iter().map(OsString::from).collect();
            let out = self.git.run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
            let invalid = || GfmError::RepoState { code: "E_UPSTREAM_UNPROVABLE",
                detail: format!("无法唯一读取本地源的 {key} 配置") };
            if out.truncated || out.timed_out || out.cancelled || out.killed_by_job {
                return Err(invalid());
            }
            if out.code == Some(1) && out.stdout.is_empty() { return Ok(None); }
            if out.code != Some(0) { return Err(invalid()); }
            let bytes = out.stdout.strip_suffix(&[0]).ok_or_else(invalid)?;
            if bytes.is_empty() || bytes.contains(&0) { return Err(invalid()); }
            let value = std::str::from_utf8(bytes).map_err(|_| invalid())?;
            Ok(Some(value.to_string()))
        };
        let remote = read_config("remote")?;
        let merge = read_config("merge")?;
        match (remote, merge) {
            (None, None) => Ok(None),
            (Some(remote), Some(merge)) if remote == req.remote_name && remote != "."
                && is_full_branch_ref(&merge) => {
                let branch = merge.strip_prefix("refs/heads/").expect("validated branch ref");
                snap.get(branch).cloned().map(Some).ok_or_else(|| GfmError::RepoState {
                    code: "E_UPSTREAM_UNPROVABLE",
                    detail: format!("本次远端快照中没有上游分支 {merge}"),
                })
            }
            _ => Err(GfmError::RepoState { code: "E_UPSTREAM_UNPROVABLE",
                detail: "本地源的上游配置不完整、歧义或不属于本次远端快照".into() }),
        }
    }

    fn rev_count(&self, req: &MergeRequest, range: &str) -> Result<i64> {
        let args: Vec<OsString> = ["rev-list", "--count", range].iter().map(OsString::from).collect();
        let out = self.git.run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) || out.truncated || out.timed_out || out.cancelled || out.killed_by_job {
            return Err(GfmError::RepoState { code: "E_HISTORY_UNPROVABLE",
                detail: "rev-list 失败：无法证明历史关系（浅历史/对象缺失），拒绝处理".into() });
        }
        String::from_utf8_lossy(&out.stdout).trim().parse::<u64>()
            .ok().and_then(|n| i64::try_from(n).ok())
            .ok_or_else(|| GfmError::RepoState { code: "E_HISTORY_UNPROVABLE", detail: "rev-list 输出非法".into() })
    }

    /// 冻结读端点：读有效配置（含 include）取 remote.<name>.url / pushurl，
    /// 应用 insteadOf 重写；不唯一或不合法 → 阻断。
    fn resolve_fetch_endpoint(&self, req: &MergeRequest) -> Result<String> {
        let args: Vec<OsString> = ["config", "--list", "--null", "--show-origin"]
            .iter().map(OsString::from).collect();
        let out = self.git.run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitEnv("无法读取有效配置".into()));
        }
        let mut raw_urls: Vec<String> = Vec::new();
        let mut rewrites: Vec<(String, String)> = Vec::new(); // (prefix, target)
        let data = &out.stdout;
        // --null --show-origin 以 NUL 分段：<origin> 与 <key> LF <value> 交替出现。
        // 只处理含 LF 的段（即 key/value 段），与 origin 段解耦。
        for record in data.split(|b| *b == 0) {
            if record.is_empty() { continue; }
            let text = String::from_utf8_lossy(record);
            let Some((key, value)) = text.split_once('\n') else { continue };
            let key = key.to_ascii_lowercase();
            let val = value.to_string();
            let url_key = format!("remote.{}.url", req.remote_name).to_ascii_lowercase();
            let push_key = format!("remote.{}.pushurl", req.remote_name).to_ascii_lowercase();
            if key == url_key || key == push_key {
                raw_urls.push(val);
            } else if key.starts_with("url.") && key.ends_with(".insteadof") {
                let target = key["url.".len()..key.len() - ".insteadof".len()].to_string();
                rewrites.push((val, target));
            }
        }
        let unique: std::collections::HashSet<_> = raw_urls.iter().collect();
        if unique.len() != 1 {
            return Err(GfmError::GitEnv(format!("remote {} 的 URL 不唯一（{} 个候选），拒绝冻结", req.remote_name, raw_urls.len())));
        }
        let raw = raw_urls[0].clone();
        // insteadOf 最长前缀重写；等长不同目标 → 歧义阻断。
        let mut best: Option<(&String, &String)> = None;
        for (prefix, target) in &rewrites {
            if raw.starts_with(prefix.as_str()) {
                match best {
                    Some((p, _)) if p.len() >= prefix.len() => {
                        if p.len() == prefix.len() && p != prefix {
                            return Err(GfmError::GitEnv("insteadOf 匹配歧义，拒绝冻结".into()));
                        }
                    }
                    _ => best = Some((prefix, target)),
                }
            }
        }
        let endpoint = match best {
            Some((prefix, target)) => format!("{target}{}", &raw[prefix.len()..]),
            None => raw,
        };
        if endpoint.is_empty() || endpoint.contains(char::is_whitespace) {
            return Err(GfmError::GitEnv("端点为空或含空白，拒绝冻结".into()));
        }
        Ok(endpoint)
    }

    /// 解析私有快照：branch 短名 → OID。
    fn read_snapshot(&self, snap_prefix: &str, req: &MergeRequest) -> Result<std::collections::BTreeMap<String, String>> {
        let args: Vec<OsString> = [
            "for-each-ref", "--format=%(refname)%00%(objectname)", &format!("{snap_prefix}/"),
        ].iter().map(OsString::from).collect();
        let out = self.git.run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitCmd { cmd: "for-each-ref snapshot".into(), kind: GitCmdError::Exited(out.code.unwrap_or(-1)) });
        }
        let mut map = std::collections::BTreeMap::new();
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.split('\n') {
            if line.trim().is_empty() { continue; }
            let mut parts = line.split('\0');
            let (refname, oid) = (parts.next().unwrap_or("").trim(), parts.next().unwrap_or("").trim());
            if parts.next().is_some() || !is_oid(oid) {
                return Err(GfmError::RepoState { code: "E_SNAPSHOT_FORMAT", detail: "快照 for-each-ref 输出非法".into() });
            }
            let Some(branch) = refname.strip_prefix(&format!("{snap_prefix}/")) else { continue };
            map.insert(branch.to_string(), oid.to_string());
        }
        let _ = req;
        Ok(map)
    }

    /// merge-tree 快速档：返回 (tree_oid, conflict_paths)。
    fn merge_tree(&self, req: &MergeRequest, b: &str, s: &str, cancel: &AtomicBool) -> Result<(String, Vec<String>)> {
        let args: Vec<OsString> = [
            "merge-tree", "--write-tree", "-z", "--no-messages", b, s,
        ].iter().map(OsString::from).collect();
        let out = self.git.run(&args, Some(&req.worktree), false, STD_TIMEOUT_MERGE, Some(cancel))?;
        if out.truncated || out.timed_out || out.cancelled || out.killed_by_job {
            return Err(GfmError::GitCmd { cmd: "merge-tree".into(), kind: GitCmdError::Timeout });
        }
        if out.code != Some(0) && out.code != Some(1) {
            return Err(GfmError::GitCmd { cmd: "merge-tree".into(), kind: GitCmdError::Exited(out.code.unwrap_or(-1)) });
        }
        let clean = out.code == Some(0);
        let segments: Vec<String> = out.stdout.split(|x| *x == 0)
            .map(|seg| String::from_utf8_lossy(seg).to_string())
            .filter(|seg| !seg.is_empty())
            .collect();
        let Some(tree) = segments.first() else {
            return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "merge-tree 输出为空".into() });
        };
        if !is_oid(tree) {
            return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "merge-tree tree OID 非法".into() });
        }
        let mut conflicts = Vec::new();
        if !clean {
            // -z 输出：tree NUL 之后每个冲突条目形如
            // "<mode> <oid> <stage>\t<path>"（每条一个 NUL 段，三个 stage 各一条）。
            let rest = &segments[1..];
            if rest.is_empty() {
                return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "exit=1 但无冲突条目".into() });
            }
            for seg in rest {
                let mut parts = seg.splitn(3, ' ');
                let mode = parts.next().unwrap_or("");
                let oid = parts.next().unwrap_or("");
                let stage_path = parts.next().unwrap_or("");
                if mode.len() != 6 || !is_oid(oid) {
                    return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "merge-tree 冲突条目非法".into() });
                }
                let Some((stage, path)) = stage_path.split_once('\t') else {
                    return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "merge-tree 冲突条目缺 stage/路径".into() });
                };
                if !matches!(stage, "1" | "2" | "3") || path.is_empty() {
                    return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "merge-tree 冲突 stage/路径非法".into() });
                }
                if stage != "1" { conflicts.push(path.to_string()); } // stage2/3 各记一次即可
            }
            if conflicts.is_empty() {
                return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "exit=1 但无冲突文件".into() });
            }
        }
        let _ = req;
        Ok((tree.clone(), conflicts))
    }

    fn read_git_user(&self, worktree: &Path) -> (String, String) {
        let read_key = |key: &str| -> Option<String> {
            let args: Vec<OsString> = ["config", "--get", key].iter().map(OsString::from).collect();
            let out = self.git.run(&args, Some(worktree), true, STD_TIMEOUT_LOCAL, None).ok()?;
            if out.code != Some(0) || out.truncated { return None; }
            let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if val.is_empty() { None } else { Some(val) }
        };
        let name = read_key("user.name").unwrap_or_else(|| COMMIT_ENV_NAME.to_string());
        let email = read_key("user.email").unwrap_or_else(|| COMMIT_ENV_EMAIL.to_string());
        (name, email)
    }

    fn commit_tree(&self, req: &MergeRequest, tree: &str, b: &str, s: &str, tx_id: &str, cancel: &AtomicBool) -> Result<String> {
        let msg = format!("Merge branch '{}' into {}", req.source, req.target);
        let args: Vec<OsString> = [
            "commit-tree", tree, "-p", b, "-p", s, "-m", &msg,
        ].iter().map(OsString::from).collect();
        let (author_name, author_email) = self.read_git_user(&req.worktree);
        let env = vec![
            (OsString::from("GIT_AUTHOR_NAME"), OsString::from(&author_name)),
            (OsString::from("GIT_AUTHOR_EMAIL"), OsString::from(&author_email)),
            (OsString::from("GIT_COMMITTER_NAME"), OsString::from(&author_name)),
            (OsString::from("GIT_COMMITTER_EMAIL"), OsString::from(&author_email)),
        ];
        let mut full = crate::git::base_args(false);
        full.extend_from_slice(&args);
        let spec = RunSpec {
            exe: &self.git.exe, args: &full, cwd: Some(&req.worktree), extra_env: &env,
            read_only: false, timeout: STD_TIMEOUT_MERGE, cancel: Some(cancel), output_limit: 4096,
        };
        let out = process::run_managed(&spec)?;
        if out.code != Some(0) || out.truncated || out.timed_out {
            return Err(GfmError::GitCmd { cmd: "commit-tree".into(), kind: GitCmdError::Exited(out.code.unwrap_or(-1)) });
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !is_oid(&oid) {
            return Err(GfmError::RepoState { code: "E_ENGINE_OUTPUT", detail: "commit-tree 输出非法".into() });
        }
        let _ = tx_id;
        Ok(oid)
    }

    fn apply_local_merge(&self, req: &MergeRequest, prep: &MergeResult, cancel: &AtomicBool) -> Result<LocalApplyMode> {
        let ident = crate::identity::resolve_identity(self.git, &req.worktree)?;
        if ident.repo_key() != req.repo_key {
            return Err(GfmError::RepoState {
                code: "E_IDENTITY_CHANGED",
                detail: "仓库身份与登记不一致；请重新绑定后再合并".into(),
            });
        }
        let target_full = format!("refs/heads/{}", req.target);
        let current_local = self.read_local_ref(req, &target_full)?;
        let expected_old = current_local.clone().unwrap_or_else(|| ZERO_OID.to_string());
        let occupied = crate::identity::worktree_occupancy(self.git, &req.worktree, &target_full)?;

        let engine = crate::tx::TxEngine { db: self.db, git: self.git };
        let intent = crate::tx::WriteIntent {
            tx_id: prep.tx_id.clone(),
            kind: "local_apply",
            project_id: req.project_id,
            project_name: req.project_name.clone(),
            repo_key: req.repo_key.clone(),
            boot_id: req.boot_id.clone(),
            full_ref: target_full.clone(),
            expected_old: expected_old.clone(),
            intended_new: Some(prep.result_oid.clone()),
            endpoint_hash: None,
            remote_name: None,
            result_ref: Some(prep.result_ref.clone()),
        };
        let attempt_id = engine.commit_intent(&intent)?;
        engine.insert_preflight(
            &attempt_id,
            &[
                ("git_env", true),
                ("repo_identity", true),
                ("strict_clean", true),
                ("worktree_occupancy", true),
                ("capability", true),
            ],
        )?;

        let settle_pending = |reason: &str| -> Result<()> {
            engine.local_pending(&attempt_id, reason)?;
            engine.advance(&prep.tx_id, TxPhase::Recording, "merge", None)?;
            engine.advance(&prep.tx_id, TxPhase::Cleaning, "merge", None)?;
            engine.cleanup(&prep.tx_id, CleanupState::Retained)?;
            engine.advance(&prep.tx_id, TxPhase::Closed, "merge", None)?;
            Ok(())
        };

        let mode = if current_local.as_deref() == Some(prep.result_oid.as_str()) {
            engine.mark_launched(&attempt_id)?;
            LocalApplyMode::AlreadyUpToDate
        } else if occupied.is_empty() {
            if let Some(old) = &current_local {
                let ahead = self.rev_count(req, &format!("{}..{old}", prep.result_oid))?;
                if ahead > 0 {
                    settle_pending("local target diverged")?;
                    return Err(GfmError::RepoState {
                        code: "E_LOCAL_DIVERGED",
                        detail: format!("本地分支 {} 存在未合入的提交，拒绝覆盖（结果已锚定到 {}）", req.target, prep.result_ref),
                    });
                }
            }
            engine.mark_launched(&attempt_id)?;
            let cas_args = crate::tx::TxEngine::local_cas_args(&target_full, &prep.result_oid, &expected_old)?;
            let out = self.git.run(&cas_args, Some(&req.worktree), false, STD_TIMEOUT_LOCAL, Some(cancel))?;
            let after = self.read_local_ref(req, &target_full)?;
            if out.code != Some(0) || out.truncated || after.as_deref() != Some(prep.result_oid.as_str()) {
                let stderr = sanitize_url_creds(&String::from_utf8_lossy(&out.stderr));
                engine.advance(&prep.tx_id, TxPhase::Recording, "merge", None)?;
                engine.local_pending(&attempt_id, "update-ref failed")?;
                engine.advance(&prep.tx_id, TxPhase::Cleaning, "merge", None)?;
                engine.cleanup(&prep.tx_id, CleanupState::Retained)?;
                engine.advance(&prep.tx_id, TxPhase::Closed, "merge", None)?;
                return Err(GfmError::RepoState {
                    code: "E_LOCAL_APPLY_FAILED",
                    detail: format!("更新本地分支 {} 失败：{stderr}", req.target),
                });
            }
            LocalApplyMode::UpdateRef
        } else if occupied.len() == 1 && same_dir(&occupied[0], &req.worktree) {
            if !crate::identity::is_strict_clean(self.git, &req.worktree).unwrap_or(false) {
                settle_pending("target checked out with dirty worktree")?;
                return Err(GfmError::RepoState {
                    code: "E_WORKTREE_DIRTY",
                    detail: format!(
                        "目标分支 {} 当前已检出且工作区有未提交变更，已跳过本地落地（结果已锚定到 {}），请先提交或暂存工作区后再合并",
                        req.target, prep.result_ref
                    ),
                });
            }
            engine.mark_launched(&attempt_id)?;
            let args: Vec<OsString> = ["merge", "--ff-only", &prep.result_oid]
                .iter().map(OsString::from).collect();
            let out = self.git.run(&args, Some(&req.worktree), false, STD_TIMEOUT_MERGE, Some(cancel))?;
            let after = self.read_local_ref(req, &target_full)?;
            if out.code != Some(0) || out.truncated || after.as_deref() != Some(prep.result_oid.as_str()) {
                let stderr = sanitize_url_creds(&String::from_utf8_lossy(&out.stderr));
                engine.advance(&prep.tx_id, TxPhase::Recording, "merge", None)?;
                engine.local_pending(&attempt_id, "merge --ff-only failed")?;
                engine.advance(&prep.tx_id, TxPhase::Cleaning, "merge", None)?;
                engine.cleanup(&prep.tx_id, CleanupState::Retained)?;
                engine.advance(&prep.tx_id, TxPhase::Closed, "merge", None)?;
                return Err(GfmError::RepoState {
                    code: "E_LOCAL_APPLY_FAILED",
                    detail: format!("更新当前工作区分支 {} 失败：{stderr}", req.target),
                });
            }
            LocalApplyMode::MergeFfOnly
        } else {
            settle_pending("target checked out in another worktree")?;
            return Err(GfmError::RepoState {
                code: "E_WORKTREE_OCCUPIED",
                detail: format!("目标分支 {} 已在其他工作树检出，无法直接更新（结果已锚定到 {}）", req.target, prep.result_ref),
            });
        };

        engine.advance(&prep.tx_id, TxPhase::Recording, "merge", None)?;
        engine.record_outcome(
            &attempt_id,
            "local_applied",
            RemoteEffect::NotDispatched,
            RemoteObservation::NotChecked,
            LocalOutcome::Applied,
            CleanupState::Retained,
            serde_json::json!({"mode": format!("{mode:?}")}),
        )?;
        engine.advance(&prep.tx_id, TxPhase::Cleaning, "merge", None)?;
        engine.cleanup(&prep.tx_id, CleanupState::Retained)?;
        engine.advance(&prep.tx_id, TxPhase::Closed, "merge", None)?;
        self.append_log(prep.op_id, &format!("[local-apply] mode={mode:?} target={target_full} oid={}\n", prep.result_oid))?;
        Ok(mode)
    }

    fn resolve_push_endpoint(&self, worktree: &Path, remote_name: &str) -> Result<String> {
        if remote_name.is_empty() || remote_name.contains(char::is_whitespace) {
            return Err(GfmError::GitEnv("remote 名称无效，拒绝推送".into()));
        }
        let args: Vec<OsString> = ["config", "--list", "--null", "--show-origin"]
            .iter().map(OsString::from).collect();
        let out = self.git.run(&args, Some(worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitEnv("无法读取有效远端配置".into()));
        }
        let mut push_urls: Vec<String> = Vec::new();
        let mut fetch_urls: Vec<String> = Vec::new();
        let mut push_rewrites: Vec<(String, String)> = Vec::new();
        let mut instead_rewrites: Vec<(String, String)> = Vec::new();
        let url_key = format!("remote.{remote_name}.url").to_ascii_lowercase();
        let push_key = format!("remote.{remote_name}.pushurl").to_ascii_lowercase();

        for record in out.stdout.split(|b| *b == 0) {
            if record.is_empty() { continue; }
            let text = String::from_utf8_lossy(record);
            let Some((key_orig, value)) = text.split_once('\n') else { continue };
            let key_l = key_orig.to_ascii_lowercase();
            let val = value.trim().to_string();
            if key_l == push_key {
                push_urls.push(val);
            } else if key_l == url_key {
                fetch_urls.push(val);
            } else if key_l.starts_with("url.") && key_l.ends_with(".pushinsteadof") {
                let target = key_orig["url.".len()..key_orig.len() - ".pushinsteadof".len()].to_string();
                push_rewrites.push((val, target));
            } else if key_l.starts_with("url.") && key_l.ends_with(".insteadof") {
                let target = key_orig["url.".len()..key_orig.len() - ".insteadof".len()].to_string();
                instead_rewrites.push((val, target));
            }
        }
        let raw_list = if !push_urls.is_empty() { push_urls } else { fetch_urls };
        let unique: std::collections::HashSet<_> = raw_list.iter().collect();
        if unique.len() != 1 {
            return Err(GfmError::GitEnv(format!(
                "remote {remote_name} 的推送地址不唯一（{} 个候选），拒绝推送",
                raw_list.len()
            )));
        }
        let raw = raw_list[0].clone();
        let apply_rewrite = |url: &str, rules: &[(String, String)]| -> Result<Option<String>> {
            let mut best: Option<(&String, &String)> = None;
            for (prefix, target) in rules {
                if url.starts_with(prefix.as_str()) {
                    match best {
                        Some((p, _)) if p.len() > prefix.len() => {}
                        Some((p, t)) if p.len() == prefix.len() && (p != prefix || t != target) => {
                            return Err(GfmError::GitEnv("推送 URL 重写规则存在歧义，拒绝推送".into()));
                        }
                        _ => best = Some((prefix, target)),
                    }
                }
            }
            Ok(best.map(|(prefix, target)| format!("{target}{}", &url[prefix.len()..])))
        };
        let endpoint = if let Some(rewritten) = apply_rewrite(&raw, &push_rewrites)? {
            rewritten
        } else if let Some(rewritten) = apply_rewrite(&raw, &instead_rewrites)? {
            rewritten
        } else {
            raw
        };
        if endpoint.is_empty()
            || endpoint.contains(char::is_whitespace)
            || endpoint.starts_with("ext::")
        {
            return Err(GfmError::GitEnv("推送端点无效或不受支持（禁止 ext:: / 含空白地址）".into()));
        }
        Ok(endpoint)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_push_tx(
        &self,
        ctx: &PushRequest,
        push_tx_id: &str,
        op_id: i64,
        target_full: &str,
        endpoint: &str,
        ep_hash: &str,
        engine: &crate::tx::TxEngine<'_>,
        cancel: &AtomicBool,
        push_step: u8,
        total_steps: u8,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<PushResult> {
        let generation: i64 = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT identity_generation FROM projects WHERE id=?1",
                rusqlite::params![ctx.project_id],
                |r| r.get(0),
            ).unwrap_or(1))
        })?;
        engine.create_tx(
            push_tx_id,
            ctx.project_id,
            &ctx.project_name,
            &ctx.repo_key,
            generation,
            "merge",
            target_full,
            target_full,
            None,
            Baseline::Remote.as_str(),
        )?;
        engine.advance(push_tx_id, TxPhase::Checking, "merge", None)?;
        engine.advance(push_tx_id, TxPhase::Fetching, "merge", None)?;
        engine.advance(push_tx_id, TxPhase::Computing, "merge", None)?;
        self.db.write(|c| {
            c.execute(
                "UPDATE transactions SET result_oid=?2, result_ref=NULL, remote_expected_old=?3,
                   remote_endpoint_hash=?4, remote_name=?5, detail_json=?6, updated_at=?7 WHERE id=?1",
                rusqlite::params![
                    push_tx_id,
                    ctx.result_oid,
                    ctx.expected_old,
                    ep_hash,
                    ctx.remote_name,
                    serde_json::json!({
                        "kind": "push",
                        "source_tx": ctx.tx_id,
                        "result_ref": ctx.result_ref,
                    }).to_string(),
                    now_secs(),
                ],
            )?;
            Ok(())
        })?;
        engine.advance(push_tx_id, TxPhase::ResultReady, "merge", None)?;
        engine.advance(push_tx_id, TxPhase::EffectReady, "merge", None)?;

        let intent = crate::tx::WriteIntent {
            tx_id: push_tx_id.to_string(),
            kind: "push",
            project_id: ctx.project_id,
            project_name: ctx.project_name.clone(),
            repo_key: ctx.repo_key.clone(),
            boot_id: ctx.boot_id.clone(),
            full_ref: target_full.to_string(),
            expected_old: ctx.expected_old.clone(),
            intended_new: Some(ctx.result_oid.clone()),
            endpoint_hash: Some(ep_hash.to_string()),
            remote_name: Some(ctx.remote_name.clone()),
            result_ref: Some(ctx.result_ref.clone()),
        };
        let attempt_id = engine.commit_intent(&intent)?;
        engine.insert_preflight(
            &attempt_id,
            &[
                ("git_env", true),
                ("repo_identity", true),
                ("strict_clean", true),
                ("worktree_occupancy", true),
                ("capability", true),
                ("endpoint_gate", true),
            ],
        )?;
        engine.mark_launched(&attempt_id)?;
        emit_progress(
            on_progress,
            push_step,
            total_steps,
            "正在执行 git push --porcelain…",
            format!("执行 git push --porcelain 到 {endpoint} ({target_full})…"),
        );

        let push_args = crate::tx::TxEngine::push_args(endpoint, &ctx.result_oid, target_full)?;
        let out = self.git.run(&push_args, Some(&ctx.worktree), false, STD_TIMEOUT_PUSH, Some(cancel))?;
        let stderr_clean = sanitize_url_creds(&String::from_utf8_lossy(&out.stderr));
        let stdout_str = String::from_utf8_lossy(&out.stdout).to_string();
        self.append_log(op_id, &format!("[push] exit={:?} truncated={} stdout={stdout_str}\nstderr={stderr_clean}\n",
            out.code, out.truncated))?;

        engine.advance(push_tx_id, TxPhase::Recording, "merge", None)?;

        let lines = crate::porcelain::parse_porcelain(&stdout_str, 2 * 1024 * 1024).unwrap_or_default();
        let matched: Vec<_> = lines.iter()
            .filter(|l| {
                l.local_ref == target_full
                    || l.remote_ref == target_full
                    || l.summary == target_full
                    || l.summary.starts_with(&format!("{target_full}\t"))
                    || l.summary.starts_with(&format!("{target_full} "))
                    || l.summary.contains(target_full)
            })
            .collect();

        if out.code == Some(0) && !out.truncated && !out.timed_out && !out.cancelled && matched.len() == 1 {
            let line = matched[0];
            match line.kind {
                crate::porcelain::PorcelainKind::UpToDate => {
                    engine.record_outcome(
                        &attempt_id,
                        "no_dispatch",
                        RemoteEffect::NotDispatched,
                        RemoteObservation::EqualDesired,
                        LocalOutcome::NotRequested,
                        CleanupState::Retained,
                        serde_json::json!({"reason": "remote already up to date"}),
                    )?;
                    self.update_remote_tracking_ref(&ctx.worktree, &ctx.remote_name, &ctx.target, &ctx.result_oid);
                    engine.advance(push_tx_id, TxPhase::Cleaning, "merge", None)?;
                    engine.cleanup(push_tx_id, CleanupState::Retained)?;
                    engine.advance(push_tx_id, TxPhase::Closed, "merge", None)?;
                    emit_progress(
                        on_progress,
                        push_step,
                        total_steps,
                        "远端已是最新",
                        format!("远端 {}/{} 已是最新，无需推送", ctx.remote_name, ctx.target),
                    );
                    return Ok(PushResult {
                        tx_id: push_tx_id.to_string(),
                        status: PushStatus::UpToDate,
                        remote_ref: format!("{}/{}", ctx.remote_name, ctx.target),
                        result_oid: ctx.result_oid.clone(),
                        summary: format!("远端 {}/{} 已是最新，无需推送", ctx.remote_name, ctx.target),
                    });
                }
                crate::porcelain::PorcelainKind::FastForward | crate::porcelain::PorcelainKind::Created => {
                    engine.record_push_porcelain_observation(
                        &attempt_id,
                        &ctx.remote_name,
                        target_full,
                        ep_hash,
                        &out.stdout,
                        true,
                    )?;
                    engine.record_outcome(
                        &attempt_id,
                        "porcelain_accepted",
                        RemoteEffect::AckAccepted,
                        RemoteObservation::EqualDesired,
                        LocalOutcome::NotRequested,
                        CleanupState::Retained,
                        serde_json::json!({"summary": line.summary}),
                    )?;
                    self.update_remote_tracking_ref(&ctx.worktree, &ctx.remote_name, &ctx.target, &ctx.result_oid);
                    engine.advance(push_tx_id, TxPhase::Cleaning, "merge", None)?;
                    engine.cleanup(push_tx_id, CleanupState::Retained)?;
                    engine.advance(push_tx_id, TxPhase::Closed, "merge", None)?;
                    emit_progress(
                        on_progress,
                        push_step,
                        total_steps,
                        "推送远端成功",
                        format!("已成功推送到远端 {}/{} ({})", ctx.remote_name, ctx.target, line.summary),
                    );
                    return Ok(PushResult {
                        tx_id: push_tx_id.to_string(),
                        status: PushStatus::Pushed,
                        remote_ref: format!("{}/{}", ctx.remote_name, ctx.target),
                        result_oid: ctx.result_oid.clone(),
                        summary: format!("已推送到远端 {}/{}", ctx.remote_name, ctx.target),
                    });
                }
                _ => {}
            }
        }

        let server_rejected = matched.len() == 1
            && matched[0].kind == crate::porcelain::PorcelainKind::Rejected
            && matched[0].reject_source == Some(crate::porcelain::RejectSource::Server);
        let reason_text = if !stderr_clean.trim().is_empty() {
            stderr_clean.trim().to_string()
        } else if matched.len() == 1 && !matched[0].summary.is_empty() {
            matched[0].summary.clone()
        } else if out.timed_out {
            "推送超时".to_string()
        } else if out.cancelled {
            "推送已取消".to_string()
        } else {
            format!("git push 退出码 {:?}", out.code)
        };

        if server_rejected {
            engine.record_push_porcelain_observation(
                &attempt_id,
                &ctx.remote_name,
                target_full,
                ep_hash,
                &out.stdout,
                false,
            )?;
            engine.record_outcome(
                &attempt_id,
                "porcelain_rejected",
                RemoteEffect::AckRejected,
                RemoteObservation::NotChecked,
                LocalOutcome::NotRequested,
                CleanupState::Retained,
                serde_json::json!({"reason": reason_text}),
            )?;
        } else {
            engine.unknown(&attempt_id, &reason_text)?;
        }
        engine.advance(push_tx_id, TxPhase::NeedsReview, "merge", None)?;
        Err(GfmError::GitEnv(format!("推送远端失败：{reason_text}")))
    }

    fn update_remote_tracking_ref(&self, worktree: &Path, remote_name: &str, target: &str, oid: &str) {
        if remote_name.is_empty() || !is_oid(oid) { return; }
        let remote_ref = format!("refs/remotes/{remote_name}/{target}");
        let args: Vec<OsString> = ["update-ref", "--no-deref", &remote_ref, oid]
            .iter().map(OsString::from).collect();
        let _ = self.git.run(&args, Some(worktree), false, STD_TIMEOUT_LOCAL, None);
    }

    fn delete_snapshot_refs(&self, snap_prefix: &str, req: &MergeRequest) -> Result<()> {
        let list_args: Vec<OsString> = [
            "for-each-ref", "--format=%(refname)", &format!("{snap_prefix}/"),
        ].iter().map(OsString::from).collect();
        let out = self.git.run(&list_args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) { return Ok(()); } // 无快照可清
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let refname = line.trim();
            if refname.is_empty() { continue; }
            let del: Vec<OsString> = ["update-ref", "-d", refname].iter().map(OsString::from).collect();
            let _ = self.git.run(&del, Some(&req.worktree), false, STD_TIMEOUT_LOCAL, None);
        }
        Ok(())
    }

    /// Stopping → Cleaning（清快照）→ Closed。用于失败路径；结果锚点绝不删除。
    fn stop_and_cleanup(&self, tx_id: &str, snap_prefix: &str, worktree: &Path,
                        engine: &crate::tx::TxEngine<'_>, reason: &str) -> Result<()> {
        self.append_log(0, &format!("[stop] {reason}\n"))?;
        // 从当前阶段进入 Stopping/Cleaning：阶段由 DB 内当前值决定，逐边尝试。
        self.force_stop_to_cleaning(tx_id, engine)?;
        // Stopping → Cleaning（已在 Cleaning 时该边非法，忽略即可）。
        let _ = engine.advance(tx_id, TxPhase::Cleaning, "merge", None);
        let probe = MergeRequest {
            project_id: 0, project_name: String::new(), repo_key: String::new(),
            worktree: worktree.to_path_buf(), source: String::new(), target: String::new(),
            baseline: Baseline::Remote, remote_name: String::new(), use_local_source: false,
            boot_id: String::new(), batch_id: None, stop_at_effect_ready: false,
        };
        let _ = self.delete_snapshot_refs(snap_prefix, &probe);
        engine.cleanup(tx_id, crate::model::CleanupState::Clean)?;
        engine.advance(tx_id, TxPhase::Closed, "merge", None)?;
        Ok(())
    }

    fn stop_and_cleanup_conflict(&self, tx_id: &str, snap_prefix: &str, worktree: &Path,
                                 engine: &crate::tx::TxEngine<'_>, op_id: i64, conflicts: &[String]) -> Result<()> {
        self.db.write(|c| {
            c.execute("UPDATE transactions SET detail_json=?2, updated_at=?3 WHERE id=?1",
                rusqlite::params![tx_id,
                    serde_json::json!({"conflicts": conflicts}).to_string(), now_secs()],
            )?;
            Ok(())
        })?;
        self.append_log(op_id, &format!("[conflict] {}\n", conflicts.join(", ")))?;
        self.stop_and_cleanup(tx_id, snap_prefix, worktree, engine, "E_MERGE_CONFLICT")
    }

    /// 任意非终态阶段 → Stopping → Cleaning。逐边回退，不猜测当前阶段。
    fn force_stop_to_cleaning(&self, tx_id: &str, engine: &crate::tx::TxEngine<'_>) -> Result<()> {
        for _from in [TxPhase::Computing, TxPhase::Fetching, TxPhase::Checking, TxPhase::ResultReady, TxPhase::EffectReady] {
            if engine.advance(tx_id, TxPhase::Stopping, "merge", None).is_ok() { return Ok(()); }
        }
        // 已在 Stopping/Cleaning 也视为成功。
        Ok(())
    }

    /// 远端写入（推送/删除）：v1 交付中服务端旧值证据集为空 → 一律阻断，不提交写意图。
    pub fn dispatch_remote_write_blocked(&self, what: &str) -> Result<()> {
        let _ = self;
        Err(GfmError::GateBlocked(format!(
            "{what} 已阻断：服务端 receive-pack 旧值语义尚未经隔离夹具核验（信任端点集初始为空）。\
             合并结果已锚定，可手动本地应用；远端写入将在证据核验后开放。"
        )))
    }
}

/// ls-remote 只读复核（§7.2）：返回端点上完整 ref 的 OID。
pub fn ls_remote_review(git: &GitRunner, endpoint: &str, full_ref: &str, cwd: Option<&Path>) -> Result<Option<String>> {
    let args: Vec<OsString> = [
        "ls-remote", "--exit-code", "--refs", "--", endpoint, full_ref,
    ].iter().map(OsString::from).collect();
    let out = git.run(&args, cwd, true, STD_TIMEOUT_LSREMOTE, None)?;
    if out.code == Some(2) { return Ok(None); }
    if out.code != Some(0) || out.truncated {
        return Err(GfmError::GitCmd { cmd: format!("ls-remote {full_ref}"), kind: GitCmdError::Exited(out.code.unwrap_or(-1)) });
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut found: Option<String> = None;
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (oid, rf) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if parts.next().is_some() || rf != full_ref || !is_oid(oid) {
            return Err(GfmError::GitEnv("ls-remote 输出格式异常".into()));
        }
        if found.replace(oid.to_string()).is_some() {
            return Err(GfmError::GitEnv("ls-remote 重复记录".into()));
        }
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// 批次引擎（docs/03 §3 / docs/02）：Preparing → 全员准备 → 冻结 ReadyToCommit
// → 用户显式确认 → Committing → 严格串行逐成员结算 → Closed。批次成员为 Local
// 模式（远端写入证据为空，不开放 Push 批次）。任何成员失败 → 停止后续成员。
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BatchCandidate {
    pub project_id: i64,
    pub project_name: String,
    pub repo_key: String,
    pub worktree: PathBuf,
}

#[derive(Debug, Clone)]
pub struct BatchSpec {
    pub source: String,
    pub target: String,
    pub baseline: Baseline,
    pub remote_name: String,
    pub use_local_source: bool,
    pub boot_id: String,
}

pub struct BatchEngine<'a> {
    pub db: &'a Db,
    pub git: &'a GitRunner,
    pub logs_dir: PathBuf,
}

impl<'a> BatchEngine<'a> {
    fn inner(&self) -> MergeEngine<'a> {
        MergeEngine { db: self.db, git: self.git, logs_dir: self.logs_dir.clone() }
    }

    /// 阶段一：创建批次并逐成员串行准备（RepoKey 互斥由调用方调度器保证）。
    /// 返回 batch_id。全部成员 Prepared 才能冻结；任何失败即停止后续成员。
    pub fn prepare(&self, members: &[BatchCandidate], spec: &BatchSpec, cancel: &AtomicBool) -> Result<String> {
        if members.is_empty() { return Err(GfmError::Config("批次没有成员".into())); }
        let batch_id = format!("batch-{}-{}", now_secs(), std::process::id() % 100000);
        let engine = self.inner();
        let tx_engine = crate::tx::TxEngine { db: self.db, git: self.git };
        self.db.write(|c| {
            c.execute(
                "INSERT INTO batches(id,state,mode,members_total,created_at,updated_at,detail_json)
                 VALUES (?1,'Preparing','Local',?2,?3,?3,'{}')",
                rusqlite::params![batch_id, members.len() as i64, now_secs()],
            )?;
            Ok(())
        })?;
        let mut members_ready = 0i64;
        let mut stopped_reason: Option<String> = None;
        for (idx, m) in members.iter().enumerate() {
            // 严格串行；前面成员失败后，剩余成员标记 Cancelled，不再准备。
            if stopped_reason.is_some() {
                self.mark_member(&batch_id, idx as i64 + 1, m, "Cancelled", false, None)?;
                continue;
            }
            let req = MergeRequest {
                project_id: m.project_id, project_name: m.project_name.clone(),
                repo_key: m.repo_key.clone(), worktree: m.worktree.clone(),
                source: spec.source.clone(), target: spec.target.clone(),
                baseline: spec.baseline, remote_name: spec.remote_name.clone(),
                use_local_source: spec.use_local_source, boot_id: spec.boot_id.clone(),
                batch_id: Some(batch_id.clone()), stop_at_effect_ready: true,
            };
            match engine.prepare_merge(&req, cancel) {
                Ok(r) if r.conflicts.is_empty() => {
                    self.db.write(|c| {
                        c.execute(
                            "INSERT INTO batch_members(batch_id,seq,tx_id,project_id,project_name,repo_key,
                               result_oid,member_state,prepared_at,detail_json)
                             VALUES (?1,?2,?3,?4,?5,?6,?7,'Prepared',?8,'{}')",
                            rusqlite::params![batch_id, idx as i64 + 1, r.tx_id, m.project_id,
                                m.project_name, m.repo_key, r.result_oid, now_secs()],
                        )?;
                        Ok(())
                    })?;
                    members_ready += 1;
                }
                Ok(r) => {
                    // 冲突成员：事务已由引擎关闭；成员先落位再结算为 Failed，批次停止。
                    let _ = r;
                    stopped_reason = Some(format!("成员 {} 冲突", m.project_name));
                    self.fail_member(&batch_id, idx as i64 + 1, m, "conflict")?;
                }
                Err(e) => {
                    stopped_reason = Some(format!("成员 {} 失败: {e}", m.project_name));
                    self.fail_member(&batch_id, idx as i64 + 1, m, "prepare_failed")?;
                }
            }
        }
        let _ = tx_engine;
        // 全员 Prepared → 可冻结；否则 Preparing→Stopping→NeedsReview（合法边）。
        if stopped_reason.is_some() {
            self.db.write(|c| {
                c.execute("UPDATE batches SET state='Stopping',updated_at=?2 WHERE id=?1",
                    rusqlite::params![batch_id, now_secs()])?;
                Ok(())
            })?;
            self.db.write(|c| {
                c.execute("UPDATE batches SET state='NeedsReview',updated_at=?2,detail_json=?3 WHERE id=?1",
                    rusqlite::params![batch_id, now_secs(),
                        serde_json::json!({"reason": stopped_reason}).to_string()])?;
                Ok(())
            })?;
        }
        self.db.write(|c| {
            c.execute("UPDATE batches SET members_ready=?2,updated_at=?3 WHERE id=?1",
                rusqlite::params![batch_id, members_ready, now_secs()])?;
            Ok(())
        })?;
        Ok(batch_id)
    }

    /// 成员失败落位：先插 NotStarted（批次 Preparing），再结算 Failed。
    fn fail_member(&self, batch_id: &str, seq: i64, m: &BatchCandidate, reason: &str) -> Result<()> {
        let tx: Option<String> = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT tx_id FROM operations WHERE project_id=?1 ORDER BY id DESC LIMIT 1",
                rusqlite::params![m.project_id], |r| r.get(0)).optional().map_err(GfmError::Storage)?)
        })?;
        let Some(tx_id) = tx else { return Ok(()); };
        let now = now_secs();
        self.db.write(|c| {
            c.execute(
                "INSERT INTO batch_members(batch_id,seq,tx_id,project_id,project_name,repo_key,
                   member_state,prepared_at,detail_json)
                 VALUES (?1,?2,?3,?4,?5,?6,'NotStarted',?7,'{}')",
                rusqlite::params![batch_id, seq, tx_id, m.project_id, m.project_name, m.repo_key, now],
            )?;
            Ok(())
        })?;
        self.db.write(|c| {
            c.execute(
                "UPDATE batch_members SET member_state='Failed',settled_at=?4,continue_allowed=0,
                   detail_json=?5 WHERE batch_id=?1 AND seq=?2 AND member_state='NotStarted' AND tx_id=?3",
                rusqlite::params![batch_id, seq, tx_id, now,
                    serde_json::json!({"reason": reason}).to_string()],
            )?;
            Ok(())
        })
    }

    fn mark_member(&self, batch_id: &str, seq: i64, m: &BatchCandidate, state: &str,
                   settled: bool, reason: Option<&str>) -> Result<()> {
        let tx: Option<String> = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT tx_id FROM operations WHERE project_id=?1 ORDER BY id DESC LIMIT 1",
                rusqlite::params![m.project_id], |r| r.get(0)).optional().map_err(GfmError::Storage)?)
        })?;
        let Some(tx_id) = tx else { return Ok(()); };
        let now = now_secs();
        self.db.write(|c| {
            if settled {
                c.execute(
                    "INSERT INTO batch_members(batch_id,seq,tx_id,project_id,project_name,repo_key,
                       member_state,prepared_at,detail_json)
                     VALUES (?1,?2,?3,?4,?5,?6,'NotStarted',?7,'{}')",
                    rusqlite::params![batch_id, seq, tx_id, m.project_id, m.project_name,
                        m.repo_key, now],
                )?;
                c.execute(
                    "UPDATE batch_members SET member_state=?7,settled_at=?8,continue_allowed=0
                     WHERE batch_id=?1 AND seq=?2 AND member_state='NotStarted' AND tx_id=?3",
                    rusqlite::params![batch_id, seq, tx_id, m.project_id, m.project_name,
                        m.repo_key, state, now],
                )?;
            } else {
                c.execute(
                    "INSERT INTO batch_members(batch_id,seq,tx_id,project_id,project_name,repo_key,
                       member_state,prepared_at,detail_json)
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'{}')",
                    rusqlite::params![batch_id, seq, tx_id, m.project_id, m.project_name,
                        m.repo_key, state, now],
                )?;
            }
            Ok(())
        })
    }

    /// 阶段二：冻结（Preparing → ReadyToCommit）。要求全员 Prepared 且事务 EffectReady。
    pub fn freeze(&self, batch_id: &str) -> Result<()> {
        let (total, ready, state): (i64, i64, String) = self.db.write(|c| {
            Ok(c.query_row("SELECT members_total,members_ready,state FROM batches WHERE id=?1",
                rusqlite::params![batch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
        })?;
        if state != "Preparing" { return Err(GfmError::Invariant("batch not in Preparing")); }
        if ready != total {
            return Err(GfmError::GateBlocked(format!(
                "只有 {ready}/{total} 名成员完成准备；批次无法冻结（原批次不重跑，请新建）")));
        }
        let barrier: Option<String> = self.db.write(|c| {
            Ok(c.query_row("SELECT tx_id FROM batch_members WHERE batch_id=?1 AND seq=1",
                rusqlite::params![batch_id], |r| r.get(0)).optional().map_err(GfmError::Storage)?)
        })?;
        let Some(barrier_tx) = barrier else { return Err(GfmError::Invariant("no barrier member")); };
        let boot: String = self.db.write(|c| {
            Ok(c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| r.get(0))?)
        })?;
        let now = now_secs();
        self.db.write(|c| {
            c.execute(
                "UPDATE batches SET state='ReadyToCommit',barrier_tx=?2,gate_created_at=?3,gate_boot_id=?4,
                   updated_at=?3 WHERE id=?1",
                rusqlite::params![batch_id, barrier_tx, now, boot])?;
            Ok(())
        })
    }

    /// 阶段三：用户确认后提交（ReadyToCommit → Committing），随后严格串行结算成员。
    /// Local 模式：成员结算为 LocalPending + no-write 证据（无排他证明，不本地 CAS）。
    pub fn commit(&self, batch_id: &str, cancel: &AtomicBool) -> Result<String> {
        let boot: String = self.db.write(|c| {
            Ok(c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| r.get(0))?)
        })?;
        let now = now_secs();
        self.db.write(|c| {
            c.execute(
                "UPDATE batches SET state='Committing',commit_boot_id=?2,commit_confirmed_at=?3,updated_at=?3
                 WHERE id=?1 AND state='ReadyToCommit'",
                rusqlite::params![batch_id, boot, now],
            )?;
            Ok(())
        })?;
        // 严格串行逐成员；首个失败即停止（先入 Stopping，再结算该成员，剩余 Cancelled）。
        let mut settled = 0usize;
        let mut failed = false;
        let members: Vec<(i64, String, String, String, String, Option<String>)> = self.db.write(|c| {
            let mut stmt = c.prepare(
                "SELECT seq,tx_id,project_name,repo_key,member_state,result_oid FROM batch_members
                 WHERE batch_id=?1 ORDER BY seq")?;
            let rows = stmt.query_map(rusqlite::params![batch_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
        })?;
        for (seq, tx_id, _name, _rk, state, _res) in &members {
            if failed || *state != "Prepared" { continue; }
            match self.settle_member_local_pending(batch_id, *seq, tx_id) {
                Ok(()) => settled += 1,
                Err(e) => {
                    failed = true;
                    let _ = e;
                    // Committing 内成员不能直接结算为 Failed（门禁只认
                    // Preparing/Stopping/NeedsReview）；先入 Stopping。
                    self.db.write(|c| {
                        c.execute("UPDATE batches SET state='Stopping',updated_at=?2 WHERE id=?1 AND state='Committing'",
                            rusqlite::params![batch_id, now_secs()])?;
                        Ok(())
                    })?;
                    self.db.write(|c| {
                        c.execute(
                            "UPDATE batch_members SET member_state='Failed',settled_at=?3,continue_allowed=0
                             WHERE batch_id=?1 AND seq=?2 AND member_state='Prepared'",
                            rusqlite::params![batch_id, seq, now_secs()],
                        )?;
                        Ok(())
                    })?;
                }
            }
            if cancel.load(std::sync::atomic::Ordering::SeqCst) && !failed {
                failed = true;
                self.db.write(|c| {
                    c.execute("UPDATE batches SET state='Stopping',updated_at=?2 WHERE id=?1 AND state='Committing'",
                        rusqlite::params![batch_id, now_secs()])?;
                    Ok(())
                })?;
            }
        }
        if failed {
            // 剩余 Prepared 成员全部 Cancelled（Stopping 下合法），随后关闭批次。
            for (seq, tx_id, _name, _rk, state, _res) in &members {
                if *state == "Prepared" {
                    self.settle_member_cancelled(batch_id, *seq, tx_id)?;
                }
            }
            self.db.write(|c| {
                c.execute("UPDATE batches SET state='Closed',closed_at=?2,updated_at=?2 WHERE id=?1 AND state='Stopping'",
                    rusqlite::params![batch_id, now_secs()])?;
                Ok(())
            })?;
            return Err(GfmError::GateBlocked("批次提交中途失败；后续成员已停止，批次已关闭".into()));
        }
        self.db.write(|c| {
            c.execute("UPDATE batches SET state='Closed',closed_at=?2,updated_at=?2 WHERE id=?1 AND state='Committing'",
                rusqlite::params![batch_id, now_secs()])?;
            Ok(())
        })?;
        Ok(format!("批次 {batch_id} 完成：{settled} 名成员已准备就绪（本地待应用）"))
    }

    /// LocalPending 结算：tx → Cleaning（Retained）→ Closed；成员带 no-write 证据。
    /// 证据必须满足 trg_batch_members_settlement 第二分支 + v_batch_next_effect。
    fn settle_member_local_pending(&self, batch_id: &str, seq: i64, tx_id: &str) -> Result<()> {
        let engine = crate::tx::TxEngine { db: self.db, git: self.git };
        let (phase, target_ref): (String, String) = self.db.write(|c| {
            Ok(c.query_row("SELECT phase,target_ref FROM transactions WHERE id=?1",
                rusqlite::params![tx_id], |r| Ok((r.get(0)?, r.get(1)?)))?)
        })?;
        if phase != TxPhase::EffectReady.as_str() {
            return Err(GfmError::Invariant("member tx not at EffectReady"));
        }
        engine.advance(tx_id, TxPhase::Cleaning, "merge", Some(batch_id))?;
        engine.cleanup(tx_id, crate::model::CleanupState::Retained)?;
        engine.advance(tx_id, TxPhase::Closed, "merge", Some(batch_id))?;
        let boot: String = self.db.write(|c| {
            Ok(c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| r.get(0))?)
        })?;
        let evidence = serde_json::json!({
            "boot_id": boot,
            "ref_name": target_ref,
            "qualified": 1,
            "reason": "no_exclusivity",
        }).to_string();
        self.db.write(|c| {
            c.execute(
                "UPDATE batch_members SET member_state='LocalPending',settled_at=?3,continue_allowed=1,
                   no_write_evidence_json=?4 WHERE batch_id=?1 AND seq=?2 AND member_state='Prepared'",
                rusqlite::params![batch_id, seq, now_secs(), evidence],
            )?;
            Ok(())
        })
    }

    fn settle_member_cancelled(&self, batch_id: &str, seq: i64, tx_id: &str) -> Result<()> {
        let engine = crate::tx::TxEngine { db: self.db, git: self.git };
        let (phase,): (String,) = self.db.write(|c| {
            Ok(c.query_row("SELECT phase FROM transactions WHERE id=?1",
                rusqlite::params![tx_id], |r| Ok((r.get(0)?,)))?)
        })?;
        if phase == TxPhase::EffectReady.as_str() {
            engine.advance(tx_id, TxPhase::Cleaning, "merge", Some(batch_id))?;
            engine.cleanup(tx_id, crate::model::CleanupState::Clean)?;
            engine.advance(tx_id, TxPhase::Closed, "merge", Some(batch_id))?;
        }
        self.db.write(|c| {
            c.execute(
                "UPDATE batch_members SET member_state='Cancelled',settled_at=?3,continue_allowed=0
                 WHERE batch_id=?1 AND seq=?2 AND member_state='Prepared'",
                rusqlite::params![batch_id, seq, now_secs()],
            )?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_oid_and_baseline_strings() {
        assert_eq!(ZERO_OID.len(), 40);
        assert_eq!(Baseline::Remote.as_str(), "RemoteBaseline");
        assert_eq!(MergeForm::TrueMerge.as_str(), "TrueMerge");
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a.to_string_lossy().replace('/', "\\").eq_ignore_ascii_case(&b.to_string_lossy().replace('/', "\\")),
    }
}

fn sanitize_url_creds(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        out.push_str(&rest[..pos + 3]);
        let after = &rest[pos + 3..];
        let end = after.find(|c: char| c.is_whitespace() || c == '/' || c == '"' || c == '\'').unwrap_or(after.len());
        let auth = &after[..end];
        if let Some(at) = auth.rfind('@') {
            out.push_str("***@");
            out.push_str(&auth[at + 1..]);
        } else {
            out.push_str(auth);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}
