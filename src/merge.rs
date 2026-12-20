//! 合并引擎：Fetch → 私有快照与结果锚点 → 本地应用 → 可选远端推送。
//! 写入前持久化意图，分别记录本地、远端和清理结果。

use crate::db::{Db, now_secs};
use crate::error::{GfmError, GitCmdError, Result};
use crate::git::{GitRunner, is_full_branch_ref, is_oid};
use crate::model::{CleanupState, LocalOutcome, RemoteEffect, RemoteObservation, TxPhase};
use crate::process::{
    self, RunSpec, STD_TIMEOUT_FETCH, STD_TIMEOUT_LOCAL, STD_TIMEOUT_LSREMOTE, STD_TIMEOUT_MERGE,
    STD_TIMEOUT_PUSH,
};
use rusqlite::OptionalExtension;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static TX_SEQ: AtomicU64 = AtomicU64::new(1);
static BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

pub const ZERO_OID: &str = "0000000000000000000000000000000000000000";
pub const COMMIT_ENV_NAME: &str = "GitFlow Manager";
pub const COMMIT_ENV_EMAIL: &str = "gitflow-manager@localhost";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Baseline {
    Remote,
    Local,
}
impl Baseline {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Remote => "RemoteBaseline",
            Self::Local => "LocalBaseline",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeForm {
    SourceContained,
    FastForward,
    TrueMerge,
}
impl MergeForm {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SourceContained => "SourceContained",
            Self::FastForward => "FastForward",
            Self::TrueMerge => "TrueMerge",
        }
    }
}

/// 合并请求：路径只用于 cwd，绝不出现在 argv。
#[derive(Debug, Clone)]
pub struct MergeRequest {
    pub project_id: i64,
    pub project_name: String,
    pub repo_key: String,
    pub worktree: PathBuf,
    pub source: String, // 分支短名
    pub target: String, // 分支短名
    pub baseline: Baseline,
    pub remote_name: String,    // 展示/追溯；执行一律用冻结端点
    pub use_local_source: bool, // 用户显式确认"无 upstream 本地源"
    pub boot_id: String,
    pub batch_id: Option<String>, // 批次成员事务（仅批次 Preparing 期）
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
    pub push_unknown: bool,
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
        if req.source == req.target {
            return Err(GfmError::RepoState {
                code: "E_SAME_BRANCH",
                detail: "源与目标为同一分支".into(),
            });
        }
        if !is_full_branch_ref(&format!("refs/heads/{}", req.source))
            || !is_full_branch_ref(&format!("refs/heads/{}", req.target))
        {
            return Err(GfmError::RepoState {
                code: "E_REF_INVALID",
                detail: "分支名非法".into(),
            });
        }
        emit_progress(
            on_progress,
            1,
            total_steps,
            "正在校验仓库身份与工作区状态…",
            format!(
                "开始校验仓库身份：{} ({} → {})",
                req.project_name, req.source, req.target
            ),
        );
        let seq = TX_SEQ.fetch_add(1, Ordering::Relaxed);
        let tx_id = format!("tx-{}-{}-{seq}", now_secs(), std::process::id() % 100000);
        // 身份复核在事务创建之前：repo_key 不匹配时连事务行都不建（FK/谱系双重保护）。
        let ident = crate::identity::resolve_identity(self.git, &req.worktree)?;
        if ident.repo_key() != req.repo_key {
            return Err(GfmError::RepoState {
                code: "E_IDENTITY_CHANGED",
                detail: "仓库身份与登记不一致；请重新绑定后再合并".into(),
            });
        }
        let op_id = self.open_operation(req, &tx_id)?;
        let engine = crate::tx::TxEngine {
            db: self.db,
            git: self.git,
        };
        let identity_generation: i64 = self.db.write(|c| Ok(c.query_row(
            "SELECT identity_generation FROM projects WHERE id=?1 AND archived_at IS NULL AND repo_key=?2",
            rusqlite::params![req.project_id,req.repo_key], |r| r.get(0),
        )?))?;
        if let Err(error) = engine.create_tx(
            &tx_id,
            req.project_id,
            &req.project_name,
            &req.repo_key,
            identity_generation,
            "merge",
            &format!("refs/heads/{}", req.source),
            &format!("refs/heads/{}", req.target),
            req.batch_id.as_deref(),
            req.baseline.as_str(),
        ) {
            let _ = self.close_operation(
                op_id,
                "failed",
                Some("E_TX_CREATE"),
                Some(&error.to_string()),
                "",
            );
            return Err(error);
        }
        let result = self.run_prepare(
            req,
            &tx_id,
            op_id,
            &engine,
            cancel,
            total_steps,
            on_progress,
        );
        match &result {
            Ok(r) if r.conflicts.is_empty() => {
                let _ = self.close_operation(
                    op_id,
                    "success",
                    None,
                    None,
                    &format!(
                        "form={} result={} anchor={}",
                        r.form.as_str(),
                        r.result_oid,
                        r.result_ref
                    ),
                );
            }
            Ok(r) => {
                let _ = self.close_operation(
                    op_id,
                    "conflict",
                    Some("E_MERGE_CONFLICT"),
                    None,
                    &format!("conflicts={}", r.conflicts.join(",")),
                );
            }
            Err(e) => {
                let snap_prefix = format!("refs/gfm/snap/{tx_id}/remote");
                let _ = self.delete_snapshot_refs(&snap_prefix, req);
                self.recover_effect_error(&tx_id, false, &e.to_string());
                let (status, code) = Self::classify_failure(e);
                let _ = self.close_operation(op_id, status, Some(code), Some(&e.to_string()), "");
            }
        }
        result
    }

    /// 实际执行合并：Fetch → 快照 → 计算 + 私有锚点 → 安全落地到本地目标分支。
    pub fn execute_merge(
        &self,
        req: &MergeRequest,
        cancel: &AtomicBool,
    ) -> Result<ExecuteMergeResult> {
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
                push_unknown: false,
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
        let mode = match self.apply_local_merge(&exec_req, &prep, cancel, total_steps, on_progress)
        {
            Ok(mode) => mode,
            Err(error) => {
                self.recover_effect_error(&prep.tx_id, false, &error.to_string());
                let _ = self.close_operation(
                    prep.op_id,
                    "failed",
                    Some("E_LOCAL_APPLY_FAILED"),
                    Some(&error.to_string()),
                    "结果锚点保留，可核验本地待应用状态",
                );
                return Err(error);
            }
        };
        let summary = match mode {
            LocalApplyMode::AlreadyUpToDate => format!("本地 {} 已是最新，无需改动", req.target),
            LocalApplyMode::UpdateRef => format!(
                "已将 {} 合并并更新到本地 {}（目标分支未检出，安全引用更新）",
                req.source, req.target
            ),
            LocalApplyMode::MergeFfOnly => format!(
                "已将 {} 合并到本地 {} 并同步更新工作区",
                req.source, req.target
            ),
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
            push_unknown: false,
            summary,
        })
    }

    /// 一键合并并推送：先完成本地合并落地，再使用精确旧值 lease 推送快进结果。
    /// 若本地已成功落地但推送失败，会保留本地结果并在 push_error 中说明原因。
    pub fn execute_merge_and_push(
        &self,
        req: &MergeRequest,
        cancel: &AtomicBool,
    ) -> Result<ExecuteMergeResult> {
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
            expected_old: res
                .prepared
                .remote_expected_old
                .clone()
                .unwrap_or_else(|| ZERO_OID.to_string()),
            boot_id: req.boot_id.clone(),
        };
        match self.push_prepared_internal(&push_req, cancel, 6, 6, on_progress) {
            Ok(pr) => {
                let verb = match pr.status {
                    PushStatus::Pushed => {
                        format!("已合并到 {} 并推送到 {}", req.target, pr.remote_ref)
                    }
                    PushStatus::UpToDate => {
                        format!("已合并到 {}（远端 {} 已是最新）", req.target, pr.remote_ref)
                    }
                };
                res.pushed = Some(pr);
                res.summary = verb;
            }
            Err(e) => {
                let msg = e.to_string();
                res.push_unknown = matches!(e, GfmError::EffectUnknown)
                    || self.source_push_unknown(&res.prepared.tx_id);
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

    /// Whether a push attempt for this prepared result has an unknown remote effect.
    /// Callers must show read-only review and must not offer a retry.
    pub fn source_push_unknown(&self, source_tx_id: &str) -> bool {
        self.db.write(|c| Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM transactions t WHERE t.kind='merge' AND json_extract(t.detail_json,'$.kind')='push' AND json_extract(t.detail_json,'$.source_tx')=?1 AND (t.remote_effect='Unknown' OR EXISTS(SELECT 1 FROM attempts a WHERE a.tx_id=t.id AND a.launch_state='launched' AND NOT EXISTS(SELECT 1 FROM attempt_outcomes o WHERE o.attempt_id=a.id AND o.is_final=1))))",
            [source_tx_id], |r| r.get::<_, bool>(0),
        )?)).unwrap_or(true)
    }

    /// 推送已准备的快进结果：校验仓库身份与端点，绑定精确旧值 lease 和持久审计事务。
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
        if !is_oid(&ctx.result_oid)
            || !is_oid(&ctx.expected_old)
            || !is_full_branch_ref(&target_full)
        {
            return Err(GfmError::RepoState {
                code: "E_REF_INVALID",
                detail: "推送参数或分支引用非法".into(),
            });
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
        self.validate_push_source(ctx, &format!("refs/heads/{}", ctx.target))?;
        let seq = TX_SEQ.fetch_add(1, Ordering::Relaxed);
        let push_tx_id = format!("tx-{}-{}-{seq}", now_secs(), std::process::id() % 100000);
        let op_id = self.reserve_push(ctx, &push_tx_id, &target_full, &ep_hash)?;
        let engine = crate::tx::TxEngine {
            db: self.db,
            git: self.git,
        };
        let push_step = total_steps
            .min(step_start.saturating_add(1))
            .max(step_start);
        emit_progress(
            on_progress,
            step_start,
            total_steps,
            "已锁定本次推送，正在复核…",
            "推送预约已保存，正在复核冻结的合并结果…",
        );
        let mut res = self.run_push_tx(
            ctx,
            &push_tx_id,
            op_id,
            &target_full,
            &endpoint,
            &ep_hash,
            &engine,
            cancel,
            push_step,
            total_steps,
            on_progress,
        );
        if let Err(error) = &res {
            self.recover_effect_error(&push_tx_id, true, &error.to_string());
            let settled: Option<(String, String)> = self
                .db
                .write(|c| {
                    Ok(c.query_row(
                        "SELECT remote_effect,remote_observation FROM transactions WHERE id=?1",
                        [&push_tx_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?)
                })
                .unwrap_or(None);
            match settled
                .as_ref()
                .map(|(effect, observation)| (effect.as_str(), observation.as_str()))
            {
                Some(("AckAccepted", _)) => {
                    res = Ok(PushResult {
                        tx_id: push_tx_id.clone(),
                        status: PushStatus::Pushed,
                        remote_ref: format!("{}/{}", ctx.remote_name, ctx.target),
                        result_oid: ctx.result_oid.clone(),
                        summary: "远端已确认推送成功；附加记录或清理需要核验".into(),
                    })
                }
                Some(("NotDispatched", "EqualDesired")) => {
                    res = Ok(PushResult {
                        tx_id: push_tx_id.clone(),
                        status: PushStatus::UpToDate,
                        remote_ref: format!("{}/{}", ctx.remote_name, ctx.target),
                        result_oid: ctx.result_oid.clone(),
                        summary: "远端已是最新；附加记录或清理需要核验".into(),
                    })
                }
                Some(("Unknown", _)) => res = Err(GfmError::EffectUnknown),
                _ => {}
            }
            if res.is_err() && self.remote_effect_is_unknown(&push_tx_id) {
                res = Err(GfmError::EffectUnknown);
            }
        }
        match &res {
            Ok(pr) => {
                let _ = self.close_operation(op_id, "success", None, None, &pr.summary);
            }
            Err(e) => {
                let (status, code) = if self.remote_effect_is_unknown(&push_tx_id) {
                    ("needs_review", "E_EFFECT_UNKNOWN")
                } else {
                    Self::classify_failure(e)
                };
                let _ = self.close_operation(op_id, status, Some(code), Some(&e.to_string()), "");
            }
        }
        res
    }

    /// Persist the source-result reservation and operation atomically. UI scheduling
    /// alone cannot protect callers of the public API or another application process.
    /// An unfinished reservation stays blocking even if its later cleanup fails.
    fn reserve_push(
        &self,
        ctx: &PushRequest,
        push_tx_id: &str,
        target_full: &str,
        ep_hash: &str,
    ) -> Result<i64> {
        self.db.write(|c| {
            let (unknown, completed, active): (bool, bool, bool) = c.query_row(
                "SELECT COALESCE(MAX(t.remote_effect='Unknown' OR EXISTS(
                     SELECT 1 FROM attempts a WHERE a.tx_id=t.id AND a.launch_state='launched'
                     AND NOT EXISTS(SELECT 1 FROM attempt_outcomes o WHERE o.attempt_id=a.id AND o.is_final=1))),0),
                   COALESCE(MAX(t.remote_effect='AckAccepted' OR
                     (t.remote_effect='NotDispatched' AND t.remote_observation='EqualDesired')),0),
                   COALESCE(MAX(NOT (
                     (t.phase='Closed' AND t.cleanup_state IN ('Clean','Retained')
                      AND t.remote_effect='NotDispatched' AND t.remote_observation='NotChecked'
                      AND (NOT EXISTS(SELECT 1 FROM attempts a WHERE a.tx_id=t.id) OR EXISTS(
                        SELECT 1 FROM attempts a JOIN attempt_outcomes o ON o.attempt_id=a.id
                        WHERE a.tx_id=t.id AND a.attempt_no=t.attempt_no AND a.kind='push'
                          AND o.is_final=1 AND o.effect_evidence='no_dispatch'
                          AND o.remote_effect='NotDispatched')))
                     OR
                     (t.phase='NeedsReview' AND t.remote_effect='AckRejected'
                     AND t.cleanup_state IN ('Clean','Retained') AND EXISTS(
                       SELECT 1 FROM attempts a JOIN attempt_outcomes o ON o.attempt_id=a.id
                       WHERE a.tx_id=t.id AND a.attempt_no=t.attempt_no
                       AND o.is_final=1 AND o.effect_evidence='porcelain_rejected'
                       AND o.remote_effect='AckRejected')))),0)
                 FROM transactions t WHERE t.kind='merge'
                   AND json_extract(t.detail_json,'$.kind')='push'
                   AND json_extract(t.detail_json,'$.source_tx')=?1",
                [&ctx.tx_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if unknown {
                return Err(GfmError::EffectUnknown);
            }
            if completed {
                return Err(GfmError::RepoState {
                    code: "E_PUSH_ALREADY_COMPLETED",
                    detail: "该合并结果的远端推送已确认成功或已是最新，不能再次派发".into(),
                });
            }
            if active {
                return Err(GfmError::RepoState {
                    code: "E_PUSH_IN_PROGRESS",
                    detail: "该合并结果已有未完成的推送，请等待完成或先核验原事务".into(),
                });
            }
            let generation: i64 = c.query_row(
                "SELECT identity_generation FROM projects WHERE id=?1 AND repo_key=?2",
                rusqlite::params![ctx.project_id, ctx.repo_key],
                |r| r.get(0),
            )?;
            let now = now_secs();
            c.execute(
                "INSERT INTO transactions(id,project_id,project_identity_generation,repo_key,kind,
                   phase,baseline_kind,source_ref,target_ref,result_oid,remote_expected_old,
                   remote_endpoint_hash,remote_name,detail_json,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,'merge','Created','RemoteBaseline',?5,?5,?6,?7,?8,?9,?10,?11,?11)",
                rusqlite::params![
                    push_tx_id,
                    ctx.project_id,
                    generation,
                    ctx.repo_key,
                    target_full,
                    ctx.result_oid,
                    ctx.expected_old,
                    ep_hash,
                    ctx.remote_name,
                    serde_json::json!({
                        "kind": "push",
                        "source_tx": ctx.tx_id,
                        "result_ref": ctx.result_ref,
                    }).to_string(),
                    now,
                ],
            )?;
            c.execute(
                "INSERT INTO operations(project_id,project_name,repo_key,op_type,source_ref,target_ref,
                   remote_name,status,tx_id,started_at)
                 VALUES (?1,?2,?3,'push',?4,?4,?5,'running',?6,?7)",
                rusqlite::params![
                    ctx.project_id, ctx.project_name, ctx.repo_key, target_full,
                    ctx.remote_name, push_tx_id, now,
                ],
            )?;
            let op_id = c.last_insert_rowid();
            c.execute(
                "UPDATE transactions SET op_id=?2 WHERE id=?1",
                rusqlite::params![push_tx_id, op_id],
            )?;
            Ok(op_id)
        })
    }

    fn validate_push_source(&self, ctx: &PushRequest, target_full: &str) -> Result<()> {
        let frozen: Option<(i64, String, String, Option<String>, Option<String>, String, String, Option<String>)> = self.db.write(|c| {
            c.query_row(
                "SELECT project_id,repo_key,target_ref,result_oid,result_ref,phase,local_outcome,remote_expected_old FROM transactions WHERE id=?1 AND kind='merge'",
                [&ctx.tx_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?)),
            ).optional().map_err(Into::into)
        })?;
        let Some((
            project_id,
            repo_key,
            target_ref,
            result_oid,
            result_ref,
            phase,
            local_outcome,
            remote_old,
        )) = frozen
        else {
            return Err(GfmError::RepoState {
                code: "E_PUSH_SOURCE_MISSING",
                detail: "找不到已完成的合并结果事务，拒绝推送".into(),
            });
        };
        let expected_old = remote_old.unwrap_or_else(|| ZERO_OID.to_string());
        if project_id != ctx.project_id
            || repo_key != ctx.repo_key
            || target_ref != target_full
            || result_oid.as_deref() != Some(ctx.result_oid.as_str())
            || result_ref.as_deref() != Some(ctx.result_ref.as_str())
            || expected_old != ctx.expected_old
            || phase != "Closed"
            || local_outcome != "Applied"
        {
            return Err(GfmError::RepoState {
                code: "E_PUSH_SOURCE_CHANGED",
                detail: "推送参数与已完成合并事务的冻结结果不一致".into(),
            });
        }
        let anchor_args: Vec<OsString> = ["show-ref", "--verify", "--hash", "--", &ctx.result_ref]
            .iter()
            .map(OsString::from)
            .collect();
        let anchor = self.git.run(
            &anchor_args,
            Some(&ctx.worktree),
            true,
            STD_TIMEOUT_LOCAL,
            None,
        )?;
        if anchor.code != Some(0)
            || anchor.truncated
            || anchor.timed_out
            || String::from_utf8_lossy(&anchor.stdout).trim() != ctx.result_oid
        {
            return Err(GfmError::RepoState {
                code: "E_RESULT_CHANGED",
                detail: "冻结的合并结果锚点已变化，拒绝推送".into(),
            });
        }
        Ok(())
    }

    fn run_prepare(
        &self,
        req: &MergeRequest,
        tx_id: &str,
        op_id: i64,
        engine: &crate::tx::TxEngine<'_>,
        cancel: &AtomicBool,
        total_steps: u8,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<MergeResult> {
        let snap_prefix = format!("refs/gfm/snap/{tx_id}/remote");
        engine.advance(tx_id, TxPhase::Checking, "merge", None)?;

        // ---- Checking：身份复核（硬门禁）+ 干净/占用事实（只读取证） ----
        let local_target = self.read_local_ref(req, &format!("refs/heads/{}", req.target))?;
        let ident = crate::identity::resolve_identity(self.git, &req.worktree)?;
        if ident.repo_key() != req.repo_key {
            self.stop_and_cleanup(
                tx_id,
                &snap_prefix,
                &req.worktree,
                engine,
                "E_IDENTITY_CHANGED",
            )?;
            return Err(GfmError::RepoState {
                code: "E_IDENTITY_CHANGED",
                detail: "仓库身份与登记不一致；请重新绑定后再合并".into(),
            });
        }
        let clean = crate::identity::is_strict_clean(self.git, &req.worktree).unwrap_or(false);
        let target_full_check = format!("refs/heads/{}", req.target);
        let occupied =
            crate::identity::worktree_occupancy(self.git, &req.worktree, &target_full_check)
                .map(|v| v.len())
                .unwrap_or(usize::MAX);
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
        self.append_log(
            op_id,
            &format!(
                "[check] identity=match clean={clean} occupied={} local_target={local_target:?}\n",
                occupied > 0
            ),
        )?;
        emit_progress(
            on_progress,
            1,
            total_steps,
            "仓库身份核验通过",
            format!(
                "身份核验通过 · 工作区干净={clean} · 目标分支被占用={}",
                occupied > 0
            ),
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
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            "--atomic",
            "--no-auto-maintenance",
            "--no-prune",
            "--no-prune-tags",
            "--show-forced-updates",
            "--",
            &endpoint,
            &format!("refs/heads/*:{snap_prefix}/*"),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let fetch_out = self.git.run(
            &fetch_args,
            Some(&req.worktree),
            false,
            STD_TIMEOUT_FETCH,
            Some(cancel),
        )?;
        let fetch_stderr = String::from_utf8_lossy(&fetch_out.stderr).to_string();
        self.append_log(
            op_id,
            &format!(
                "[fetch] exit={:?} truncated={} stdout={}\n",
                fetch_out.code, fetch_out.truncated, fetch_stderr
            ),
        )?;
        let fetch_ok = fetch_out.code == Some(0)
            && !fetch_out.truncated
            && !fetch_out.timed_out
            && !fetch_out.cancelled;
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
            self.stop_and_cleanup(
                tx_id,
                &snap_prefix,
                &req.worktree,
                engine,
                "fetch 失败或被取消；未进入计算",
            )?;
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
            format!(
                "Fetch 完成（{} 个远端分支），正在校验基线并计算合并…",
                snap.len()
            ),
        );

        // ---- Computing：基线与源合法性（docs/03 §5） ----
        engine.advance(tx_id, TxPhase::Computing, "merge", None)?;
        let target_full = format!("refs/heads/{}", req.target);
        let source_full = format!("refs/heads/{}", req.source);

        let (b_oid, local_target_old) = match req.baseline {
            Baseline::Remote => {
                let Some(r) = snap.get(&req.target) else {
                    self.stop_and_cleanup(
                        tx_id,
                        &snap_prefix,
                        &req.worktree,
                        engine,
                        "E_REMOTE_TARGET_MISSING",
                    )?;
                    return Err(GfmError::RepoState {
                        code: "E_REMOTE_TARGET_MISSING",
                        detail: format!("远端快照中没有分支 {}；请检查远端分支名", req.target),
                    });
                };
                let local = self.read_local_ref(req, &target_full)?;
                if let Some(l) = &local {
                    let ahead = self.rev_count(req, &format!("{r}..{l}"))?;
                    if ahead > 0 {
                        self.stop_and_cleanup(
                            tx_id,
                            &snap_prefix,
                            &req.worktree,
                            engine,
                            "E_TARGET_AHEAD",
                        )?;
                        return Err(GfmError::RepoState {
                            code: "E_TARGET_AHEAD",
                            detail: "本地目标分支含未推送提交，拒绝在远端基线上合并".into(),
                        });
                    }
                }
                (r.clone(), local)
            }
            Baseline::Local => match local_target {
                Some(l) => (l.clone(), Some(l)),
                None => {
                    self.stop_and_cleanup(
                        tx_id,
                        &snap_prefix,
                        &req.worktree,
                        engine,
                        "E_TARGET_MISSING",
                    )?;
                    return Err(GfmError::RepoState {
                        code: "E_TARGET_MISSING",
                        detail: format!(
                            "本地分支 {} 不存在（LocalBaseline 要求本地存在，不自动创建）",
                            req.target
                        ),
                    });
                }
            },
        };
        // The remote comparison belongs to the fetched remote target even when
        // the selected merge baseline is local and includes unpushed commits.
        let remote_expected_old = snap.get(&req.target).cloned();

        let s_oid: String = if req.use_local_source {
            // 本地源：显式确认允许无 upstream；有 upstream 时只能使用本次远端快照。
            let Some(local_src) = self.read_local_ref(req, &source_full)? else {
                self.stop_and_cleanup(
                    tx_id,
                    &snap_prefix,
                    &req.worktree,
                    engine,
                    "E_SOURCE_MISSING",
                )?;
                return Err(GfmError::RepoState {
                    code: "E_SOURCE_MISSING",
                    detail: format!("本地分支 {} 不存在", req.source),
                });
            };
            let check = (|| -> Result<()> {
                if let Some(up_oid) = self.read_upstream(req, &req.source, &snap)? {
                    let ahead = self.rev_count(req, &format!("{up_oid}..{local_src}"))?;
                    if ahead > 0 {
                        return Err(GfmError::RepoState {
                            code: "E_SOURCE_AHEAD",
                            detail: "本地源领先其 upstream，拒绝使用（请先同步）".into(),
                        });
                    }
                }
                Ok(())
            })();
            if let Err(e) = check {
                self.stop_and_cleanup(
                    tx_id,
                    &snap_prefix,
                    &req.worktree,
                    engine,
                    "本地源上游无法验证",
                )?;
                return Err(e);
            }
            local_src
        } else {
            match snap.get(&req.source) {
                Some(o) => o.clone(),
                None => {
                    self.stop_and_cleanup(
                        tx_id,
                        &snap_prefix,
                        &req.worktree,
                        engine,
                        "E_SOURCE_MISSING",
                    )?;
                    return Err(GfmError::RepoState {
                        code: "E_SOURCE_MISSING",
                        detail: format!(
                            "远端快照中没有源分支 {}；可选择\"使用本地分支作为源\"（需确认）",
                            req.source
                        ),
                    });
                }
            }
        };

        // 形态判定：base = merge-base(S, B)。
        let mb_args: Vec<OsString> = ["merge-base", &s_oid, &b_oid]
            .iter()
            .map(OsString::from)
            .collect();
        let mb_out = self.git.run(
            &mb_args,
            Some(&req.worktree),
            true,
            STD_TIMEOUT_LOCAL,
            Some(cancel),
        )?;
        if mb_out.code != Some(0) || mb_out.truncated {
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_MERGE_BASE")?;
            return Err(GfmError::RepoState {
                code: "E_MERGE_BASE",
                detail: "无法计算 merge-base（历史不连通或对象缺失）".into(),
            });
        }
        let base = String::from_utf8_lossy(&mb_out.stdout).trim().to_string();
        if !is_oid(&base) {
            self.stop_and_cleanup(tx_id, &snap_prefix, &req.worktree, engine, "E_MERGE_BASE")?;
            return Err(GfmError::RepoState {
                code: "E_MERGE_BASE",
                detail: "merge-base 输出非法".into(),
            });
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

        if form == MergeForm::TrueMerge {
            if !self.git.capabilities.fast {
                self.stop_and_cleanup(
                    tx_id,
                    &snap_prefix,
                    &req.worktree,
                    engine,
                    "E_ENGINE_UNAVAILABLE",
                )?;
                return Err(GfmError::RepoState {
                    code: "E_ENGINE_UNAVAILABLE",
                    detail: "快速合并引擎未通过本机夹具验证（Git ≥2.38 + merge-tree 探测），已阻断"
                        .into(),
                });
            }
            let (tree, conflict_list) = self.merge_tree(req, &b_oid, &s_oid, cancel)?;
            if !conflict_list.is_empty() {
                // 冲突不是结果：不锚定、不进 ResultReady。
                let conflicts = conflict_list;
                emit_progress(
                    on_progress,
                    3,
                    total_steps,
                    "合并存在冲突",
                    format!(
                        "检测到 {} 个冲突文件：{}",
                        conflicts.len(),
                        conflicts.join(", ")
                    ),
                );
                self.stop_and_cleanup_conflict(
                    tx_id,
                    &snap_prefix,
                    &req.worktree,
                    engine,
                    op_id,
                    &conflicts,
                )?;
                return Ok(MergeResult {
                    tx_id: tx_id.to_string(),
                    op_id,
                    form,
                    result_oid: String::new(),
                    result_ref: String::new(),
                    base_oid: base,
                    local_target_old,
                    remote_expected_old,
                    conflicts,
                    manual_apply_hint: String::new(),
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
            format!(
                "锚定结果 {} 到 {}",
                &result_oid[..result_oid.len().min(7)],
                result_ref
            ),
        );
        let anchor_args: Vec<OsString> = [
            "update-ref",
            "--no-deref",
            &result_ref,
            &result_oid,
            ZERO_OID,
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let anchor_out = self.git.run(
            &anchor_args,
            Some(&req.worktree),
            false,
            STD_TIMEOUT_LOCAL,
            Some(cancel),
        )?;
        if anchor_out.code != Some(0) || anchor_out.truncated {
            self.stop_and_cleanup(
                tx_id,
                &snap_prefix,
                &req.worktree,
                engine,
                "E_ANCHOR_FAILED",
            )?;
            return Err(GfmError::GitCmd {
                cmd: "update-ref (anchor)".into(),
                kind: GitCmdError::Exited(anchor_out.code.unwrap_or(-1)),
            });
        }
        let verify_args: Vec<OsString> = ["show-ref", "--verify", "--hash", "--", &result_ref]
            .iter()
            .map(OsString::from)
            .collect();
        let verify = self.git.run(
            &verify_args,
            Some(&req.worktree),
            true,
            STD_TIMEOUT_LOCAL,
            None,
        )?;
        let verified = String::from_utf8_lossy(&verify.stdout).trim().to_string();
        if verify.code != Some(0) || verified != result_oid {
            self.stop_and_cleanup(
                tx_id,
                &snap_prefix,
                &req.worktree,
                engine,
                "E_ANCHOR_VERIFY",
            )?;
            return Err(GfmError::RepoState {
                code: "E_ANCHOR_VERIFY",
                detail: "锚点核验不一致；结果引用已回滚检查".into(),
            });
        }

        // ---- ResultReady：冻结计划与结果均已持久化 ----
        let endpoint_hash = crate::porcelain::endpoint_hash_read(&endpoint)?;
        self.db.write(|c| {
            c.execute(
                "UPDATE transactions SET result_oid=?2, result_ref=?3, local_target_old=?4,
                   remote_expected_old=?5, remote_endpoint_hash=?6, remote_name=?7,
                   detail_json=?8, updated_at=?9 WHERE id=?1",
                rusqlite::params![
                    tx_id,
                    result_oid,
                    result_ref,
                    local_target_old,
                    remote_expected_old,
                    endpoint_hash,
                    req.remote_name,
                    serde_json::json!({
                        "form": form.as_str(), "base": base, "source_oid": s_oid,
                        "snapshot_prefix": snap_prefix, "engine": "fast",
                    })
                    .to_string(),
                    now_secs()
                ],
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
            self.append_log(
                op_id,
                &format!("[batch] prepared at EffectReady result={result_oid}\n"),
            )?;
        } else {
            engine.advance(tx_id, TxPhase::Cleaning, "merge", None)?;
            engine.cleanup(tx_id, crate::model::CleanupState::Retained)?;
            engine.advance(tx_id, TxPhase::Closed, "merge", None)?;
        }
        self.append_log(
            op_id,
            &format!(
                "[done] form={} result={result_oid} anchor={result_ref}\n",
                form.as_str()
            ),
        )?;

        let hint = format!(
            "需手动应用时，先核对工作区、目标分支与当前提交：git -C \"{}\" merge --ff-only {result_ref}",
            req.worktree.display()
        );
        Ok(MergeResult {
            tx_id: tx_id.to_string(),
            op_id,
            form,
            result_oid,
            result_ref,
            base_oid: base,
            local_target_old,
            remote_expected_old,
            conflicts: Vec::new(),
            manual_apply_hint: hint,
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

    fn close_operation(
        &self,
        op_id: i64,
        status: &str,
        code: Option<&str>,
        msg: Option<&str>,
        detail: &str,
    ) -> Result<()> {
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
            if *code == "E_MERGE_CONFLICT" {
                return ("conflict", "E_MERGE_CONFLICT");
            }
            return ("failed", code);
        }
        ("failed", "E_INTERNAL")
    }

    fn append_log(&self, op_id: i64, text: &str) -> Result<()> {
        // Operation state is durable in SQLite. A diagnostic file is supplemental and
        // cannot abort cleanup or turn an already completed Git write into a failure.
        let written = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(&self.logs_dir)?;
            let path = self.logs_dir.join(format!("op-{op_id}.log"));
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?;
            f.write_all(crate::error::redact(text).as_bytes())
        })();
        if let Err(error) = written {
            crate::diag::warn("merge", &format!("操作日志写入失败（op={op_id}）：{error}"));
        }
        Ok(())
    }

    /// After a durable intent exists, every error must leave an explicit outcome.
    /// A log/cleanup failure can never replace an already persisted acknowledgement.
    fn recover_effect_error(&self, tx_id: &str, remote: bool, reason: &str) {
        let state = self.db.write(|c| {
            let phase: Option<String> = c.query_row("SELECT phase FROM transactions WHERE id=?1", [tx_id], |r| r.get(0)).optional()?;
            let attempt: Option<(String, String, Option<String>)> = c.query_row(
                "SELECT a.id,a.launch_state,o.effect_evidence FROM attempts a LEFT JOIN attempt_outcomes o ON o.attempt_id=a.id AND o.is_final=1 WHERE a.tx_id=?1 AND a.kind<>'prepare' ORDER BY a.attempt_no DESC LIMIT 1",
                [tx_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
            ).optional()?;
            Ok((phase, attempt))
        });
        let Ok((Some(phase), attempt)) = state else {
            return;
        };
        if phase == "Closed" || phase == "NeedsReview" {
            return;
        }
        let engine = crate::tx::TxEngine {
            db: self.db,
            git: self.git,
        };
        let mut uncertain = false;
        if let Some((attempt, launch, evidence)) = attempt {
            match evidence.as_deref() {
                Some("dispatch_uncertain") => uncertain = true,
                Some(_) => {}
                None if remote && launch == "launched" => {
                    uncertain = true;
                    let _ = engine.unknown(&attempt, &crate::error::redact(reason));
                }
                None if remote => {
                    let _ = engine.not_dispatched(&attempt, &crate::error::redact(reason));
                }
                None => {
                    let _ = engine.local_pending(&attempt, &crate::error::redact(reason));
                }
            }
            if uncertain {
                let _ = engine.advance(tx_id, TxPhase::NeedsReview, "merge", None);
                return;
            }
            if phase != "Recording" && phase != "Cleaning" {
                let _ = engine.advance(tx_id, TxPhase::Recording, "merge", None);
            }
        } else {
            // Intent creation or an early preflight may have failed. No effect was sent.
            let _ = engine.advance(tx_id, TxPhase::Stopping, "merge", None);
            if !remote {
                let _ = self.db.write(|c| { c.execute(
                    "UPDATE transactions SET local_outcome='Pending',updated_at=?2 WHERE id=?1 AND result_ref IS NOT NULL AND local_outcome='NotRequested'",
                    rusqlite::params![tx_id,now_secs()],
                )?; Ok(()) });
            }
        }
        let _ = engine.advance(tx_id, TxPhase::Cleaning, "merge", None);
        let retained = self.db.write(|c| Ok(c.query_row("SELECT result_ref IS NOT NULL OR result_oid IS NOT NULL FROM transactions WHERE id=?1",[tx_id],|r|r.get::<_,bool>(0))?)).unwrap_or(true);
        let _ = engine.cleanup(
            tx_id,
            if retained {
                CleanupState::Retained
            } else {
                CleanupState::Clean
            },
        );
        let _ = engine.advance(tx_id, TxPhase::Closed, "merge", None);
    }

    fn remote_effect_is_unknown(&self, tx_id: &str) -> bool {
        self.db.write(|c| Ok(c.query_row("SELECT remote_effect='Unknown' OR EXISTS(SELECT 1 FROM attempts a WHERE a.tx_id=transactions.id AND a.launch_state='launched' AND NOT EXISTS(SELECT 1 FROM attempt_outcomes o WHERE o.attempt_id=a.id AND o.is_final=1)) FROM transactions WHERE id=?1", [tx_id], |r| r.get(0)).optional()?.unwrap_or(false))).unwrap_or(true)
    }

    /// 读本地 ref 当前 OID（不存在 → None；解析异常 → 硬错误）。
    fn read_local_ref(&self, req: &MergeRequest, full_ref: &str) -> Result<Option<String>> {
        let args: Vec<OsString> = ["show-ref", "--verify", "--hash", "--", full_ref]
            .iter()
            .map(OsString::from)
            .collect();
        let out = self
            .git
            .run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code == Some(1) || out.code == Some(128) {
            return Ok(None);
        } // 不存在
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitCmd {
                cmd: format!("show-ref {full_ref}"),
                kind: GitCmdError::Exited(out.code.unwrap_or(-1)),
            });
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !is_oid(&oid) {
            return Err(GfmError::RepoState {
                code: "E_REF_INVALID",
                detail: "本地 ref OID 非法".into(),
            });
        }
        Ok(Some(oid))
    }

    fn read_upstream(
        &self,
        req: &MergeRequest,
        branch: &str,
        snap: &std::collections::BTreeMap<String, String>,
    ) -> Result<Option<String>> {
        // 按完整配置键读取，不用 for-each-ref 的前缀匹配，也不依赖跟踪引用。
        let read_config = |suffix: &str| -> Result<Option<String>> {
            let key = format!("branch.{branch}.{suffix}");
            let args: Vec<OsString> = ["config", "--null", "--get-all", &key]
                .iter()
                .map(OsString::from)
                .collect();
            let out = self
                .git
                .run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
            let invalid = || GfmError::RepoState {
                code: "E_UPSTREAM_UNPROVABLE",
                detail: format!("无法唯一读取本地源的 {key} 配置"),
            };
            if out.truncated || out.timed_out || out.cancelled || out.killed_by_job {
                return Err(invalid());
            }
            if out.code == Some(1) && out.stdout.is_empty() {
                return Ok(None);
            }
            if out.code != Some(0) {
                return Err(invalid());
            }
            let bytes = out.stdout.strip_suffix(&[0]).ok_or_else(invalid)?;
            if bytes.is_empty() || bytes.contains(&0) {
                return Err(invalid());
            }
            let value = std::str::from_utf8(bytes).map_err(|_| invalid())?;
            Ok(Some(value.to_string()))
        };
        let remote = read_config("remote")?;
        let merge = read_config("merge")?;
        match (remote, merge) {
            (None, None) => Ok(None),
            (Some(remote), Some(merge))
                if remote == req.remote_name && remote != "." && is_full_branch_ref(&merge) =>
            {
                let branch = merge
                    .strip_prefix("refs/heads/")
                    .expect("validated branch ref");
                snap.get(branch)
                    .cloned()
                    .map(Some)
                    .ok_or_else(|| GfmError::RepoState {
                        code: "E_UPSTREAM_UNPROVABLE",
                        detail: format!("本次远端快照中没有上游分支 {merge}"),
                    })
            }
            _ => Err(GfmError::RepoState {
                code: "E_UPSTREAM_UNPROVABLE",
                detail: "本地源的上游配置不完整、歧义或不属于本次远端快照".into(),
            }),
        }
    }

    fn rev_count(&self, req: &MergeRequest, range: &str) -> Result<i64> {
        let args: Vec<OsString> = ["rev-list", "--count", range]
            .iter()
            .map(OsString::from)
            .collect();
        let out = self
            .git
            .run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0)
            || out.truncated
            || out.timed_out
            || out.cancelled
            || out.killed_by_job
        {
            return Err(GfmError::RepoState {
                code: "E_HISTORY_UNPROVABLE",
                detail: "rev-list 失败：无法证明历史关系（浅历史/对象缺失），拒绝处理".into(),
            });
        }
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .ok()
            .and_then(|n| i64::try_from(n).ok())
            .ok_or_else(|| GfmError::RepoState {
                code: "E_HISTORY_UNPROVABLE",
                detail: "rev-list 输出非法".into(),
            })
    }

    /// 冻结读端点：读有效配置（含 include）取 remote.<name>.url，
    /// 应用 insteadOf 重写；不唯一或不合法 → 阻断。
    fn resolve_fetch_endpoint(&self, req: &MergeRequest) -> Result<String> {
        let args: Vec<OsString> = ["config", "--list", "--null", "--show-origin"]
            .iter()
            .map(OsString::from)
            .collect();
        let out = self
            .git
            .run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitEnv("无法读取有效配置".into()));
        }
        let mut raw_urls: Vec<String> = Vec::new();
        let mut rewrites: Vec<(String, String)> = Vec::new(); // (prefix, target)
        let data = &out.stdout;
        // --null --show-origin 以 NUL 分段：<origin> 与 <key> LF <value> 交替出现。
        // 只处理含 LF 的段（即 key/value 段），与 origin 段解耦。
        for record in data.split(|b| *b == 0) {
            if record.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(record);
            let Some((key, value)) = text.split_once('\n') else {
                continue;
            };
            let key_l = key.to_ascii_lowercase();
            let val = value.to_string();
            // Git normalizes section/variable names but preserves the case-sensitive
            // subsection (remote name / URL prefix). Never lowercase that subsection.
            let url_key = format!("remote.{}.url", req.remote_name);
            if key == url_key {
                raw_urls.push(val);
            } else if key_l.starts_with("url.") && key_l.ends_with(".insteadof") {
                let target = key["url.".len()..key.len() - ".insteadof".len()].to_string();
                rewrites.push((val, target));
            }
        }
        let unique: std::collections::HashSet<_> = raw_urls.iter().collect();
        if unique.len() != 1 {
            return Err(GfmError::GitEnv(format!(
                "remote {} 的 URL 不唯一（{} 个候选），拒绝冻结",
                req.remote_name,
                raw_urls.len()
            )));
        }
        let raw = raw_urls[0].clone();
        // insteadOf 最长前缀重写；等长不同目标 → 歧义阻断。
        let mut best: Option<(&String, &String)> = None;
        for (prefix, target) in &rewrites {
            if raw.starts_with(prefix.as_str()) {
                match best {
                    Some((p, t)) if p.len() >= prefix.len() => {
                        if p.len() == prefix.len() && (p != prefix || t != target) {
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
        if endpoint.is_empty()
            || endpoint.starts_with('-')
            || endpoint.chars().any(char::is_control)
            || endpoint.to_ascii_lowercase().starts_with("ext::")
        {
            return Err(GfmError::GitEnv("读取端点为空或格式不受支持".into()));
        }
        let endpoint = if endpoint.contains("://")
            || crate::porcelain::scp_endpoint_parts(&endpoint).is_some()
        {
            if endpoint.chars().any(char::is_whitespace) {
                return Err(GfmError::GitEnv("读取 URL 含空白，拒绝冻结".into()));
            }
            endpoint
        } else {
            let path = PathBuf::from(&endpoint);
            let path = if path.is_absolute() {
                path
            } else {
                req.worktree.join(path)
            };
            if !path.is_dir() {
                return Err(GfmError::GitEnv(
                    "读取端点不是明确 URL 或存在的仓库路径，拒绝 remote 别名".into(),
                ));
            }
            crate::service::normalize_windows_path(&path)?
        };
        if rewrites
            .iter()
            .any(|(prefix, _)| endpoint.starts_with(prefix))
        {
            return Err(GfmError::GitEnv(
                "读取端点存在二次 URL 重写，拒绝冻结".into(),
            ));
        }
        Ok(endpoint)
    }

    /// 解析私有快照：branch 短名 → OID。
    fn read_snapshot(
        &self,
        snap_prefix: &str,
        req: &MergeRequest,
    ) -> Result<std::collections::BTreeMap<String, String>> {
        let args: Vec<OsString> = [
            "for-each-ref",
            "--format=%(refname)%00%(objectname)",
            &format!("{snap_prefix}/"),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let out = self
            .git
            .run(&args, Some(&req.worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitCmd {
                cmd: "for-each-ref snapshot".into(),
                kind: GitCmdError::Exited(out.code.unwrap_or(-1)),
            });
        }
        let mut map = std::collections::BTreeMap::new();
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.split('\n') {
            if line.trim().is_empty() {
                continue;
            }
            let mut parts = line.split('\0');
            let (refname, oid) = (
                parts.next().unwrap_or("").trim(),
                parts.next().unwrap_or("").trim(),
            );
            if parts.next().is_some() || !is_oid(oid) {
                return Err(GfmError::RepoState {
                    code: "E_SNAPSHOT_FORMAT",
                    detail: "快照 for-each-ref 输出非法".into(),
                });
            }
            let Some(branch) = refname.strip_prefix(&format!("{snap_prefix}/")) else {
                continue;
            };
            map.insert(branch.to_string(), oid.to_string());
        }
        let _ = req;
        Ok(map)
    }

    /// merge-tree 快速档：返回 (tree_oid, conflict_paths)。
    fn merge_tree(
        &self,
        req: &MergeRequest,
        b: &str,
        s: &str,
        cancel: &AtomicBool,
    ) -> Result<(String, Vec<String>)> {
        let args: Vec<OsString> = ["merge-tree", "--write-tree", "-z", "--no-messages", b, s]
            .iter()
            .map(OsString::from)
            .collect();
        let out = self.git.run(
            &args,
            Some(&req.worktree),
            false,
            STD_TIMEOUT_MERGE,
            Some(cancel),
        )?;
        if out.truncated || out.timed_out || out.cancelled || out.killed_by_job {
            return Err(GfmError::GitCmd {
                cmd: "merge-tree".into(),
                kind: GitCmdError::Timeout,
            });
        }
        if out.code != Some(0) && out.code != Some(1) {
            return Err(GfmError::GitCmd {
                cmd: "merge-tree".into(),
                kind: GitCmdError::Exited(out.code.unwrap_or(-1)),
            });
        }
        let clean = out.code == Some(0);
        let segments: Vec<String> = out
            .stdout
            .split(|x| *x == 0)
            .map(|seg| String::from_utf8_lossy(seg).to_string())
            .filter(|seg| !seg.is_empty())
            .collect();
        let Some(tree) = segments.first() else {
            return Err(GfmError::RepoState {
                code: "E_ENGINE_OUTPUT",
                detail: "merge-tree 输出为空".into(),
            });
        };
        if !is_oid(tree) {
            return Err(GfmError::RepoState {
                code: "E_ENGINE_OUTPUT",
                detail: "merge-tree tree OID 非法".into(),
            });
        }
        let mut conflicts = Vec::new();
        if !clean {
            // -z 输出：tree NUL 之后每个冲突条目形如
            // "<mode> <oid> <stage>\t<path>"（每条一个 NUL 段，三个 stage 各一条）。
            let rest = &segments[1..];
            if rest.is_empty() {
                return Err(GfmError::RepoState {
                    code: "E_ENGINE_OUTPUT",
                    detail: "exit=1 但无冲突条目".into(),
                });
            }
            for seg in rest {
                let mut parts = seg.splitn(3, ' ');
                let mode = parts.next().unwrap_or("");
                let oid = parts.next().unwrap_or("");
                let stage_path = parts.next().unwrap_or("");
                if mode.len() != 6 || !is_oid(oid) {
                    return Err(GfmError::RepoState {
                        code: "E_ENGINE_OUTPUT",
                        detail: "merge-tree 冲突条目非法".into(),
                    });
                }
                let Some((stage, path)) = stage_path.split_once('\t') else {
                    return Err(GfmError::RepoState {
                        code: "E_ENGINE_OUTPUT",
                        detail: "merge-tree 冲突条目缺 stage/路径".into(),
                    });
                };
                if !matches!(stage, "1" | "2" | "3") || path.is_empty() {
                    return Err(GfmError::RepoState {
                        code: "E_ENGINE_OUTPUT",
                        detail: "merge-tree 冲突 stage/路径非法".into(),
                    });
                }
                if stage != "1" {
                    conflicts.push(path.to_string());
                } // stage2/3 各记一次即可
            }
            if conflicts.is_empty() {
                return Err(GfmError::RepoState {
                    code: "E_ENGINE_OUTPUT",
                    detail: "exit=1 但无冲突文件".into(),
                });
            }
        }
        let _ = req;
        Ok((tree.clone(), conflicts))
    }

    fn read_git_user(&self, worktree: &Path) -> (String, String) {
        let read_key = |key: &str| -> Option<String> {
            let args: Vec<OsString> = ["config", "--get", key]
                .iter()
                .map(OsString::from)
                .collect();
            let out = self
                .git
                .run(&args, Some(worktree), true, STD_TIMEOUT_LOCAL, None)
                .ok()?;
            if out.code != Some(0) || out.truncated {
                return None;
            }
            let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if val.is_empty() { None } else { Some(val) }
        };
        let name = read_key("user.name").unwrap_or_else(|| COMMIT_ENV_NAME.to_string());
        let email = read_key("user.email").unwrap_or_else(|| COMMIT_ENV_EMAIL.to_string());
        (name, email)
    }

    fn commit_tree(
        &self,
        req: &MergeRequest,
        tree: &str,
        b: &str,
        s: &str,
        tx_id: &str,
        cancel: &AtomicBool,
    ) -> Result<String> {
        let msg = format!("Merge branch '{}' into {}", req.source, req.target);
        let args: Vec<OsString> = ["commit-tree", tree, "-p", b, "-p", s, "-m", &msg]
            .iter()
            .map(OsString::from)
            .collect();
        let (author_name, author_email) = self.read_git_user(&req.worktree);
        let env = vec![
            (
                OsString::from("GIT_AUTHOR_NAME"),
                OsString::from(&author_name),
            ),
            (
                OsString::from("GIT_AUTHOR_EMAIL"),
                OsString::from(&author_email),
            ),
            (
                OsString::from("GIT_COMMITTER_NAME"),
                OsString::from(&author_name),
            ),
            (
                OsString::from("GIT_COMMITTER_EMAIL"),
                OsString::from(&author_email),
            ),
        ];
        let mut full = crate::git::base_args(false);
        full.extend_from_slice(&args);
        let spec = RunSpec {
            exe: &self.git.exe,
            args: &full,
            cwd: Some(&req.worktree),
            extra_env: &env,
            read_only: false,
            timeout: STD_TIMEOUT_MERGE,
            cancel: Some(cancel),
            output_limit: 4096,
        };
        let out = process::run_managed(&spec)?;
        if out.code != Some(0) || out.truncated || out.timed_out {
            return Err(GfmError::GitCmd {
                cmd: "commit-tree".into(),
                kind: GitCmdError::Exited(out.code.unwrap_or(-1)),
            });
        }
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !is_oid(&oid) {
            return Err(GfmError::RepoState {
                code: "E_ENGINE_OUTPUT",
                detail: "commit-tree 输出非法".into(),
            });
        }
        let _ = tx_id;
        Ok(oid)
    }

    fn apply_local_merge(
        &self,
        req: &MergeRequest,
        prep: &MergeResult,
        cancel: &AtomicBool,
        total_steps: u8,
        on_progress: &(dyn Fn(MergeProgress) + Sync),
    ) -> Result<LocalApplyMode> {
        let target_full = format!("refs/heads/{}", req.target);
        // Preserve the target frozen during preparation, rather than silently adopting a
        // value changed by another tool between calculation and local application.
        let expected_old = prep
            .local_target_old
            .clone()
            .unwrap_or_else(|| ZERO_OID.to_string());

        let engine = crate::tx::TxEngine {
            db: self.db,
            git: self.git,
        };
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
        let ident = crate::identity::resolve_identity(self.git, &req.worktree)?;
        if ident.repo_key() != req.repo_key {
            return Err(GfmError::RepoState {
                code: "E_IDENTITY_CHANGED",
                detail: "仓库身份与登记不一致；结果保留，请重新绑定后核验".into(),
            });
        }
        let current_local = self.read_local_ref(req, &target_full)?;
        if current_local != prep.local_target_old {
            return Err(GfmError::RepoState {
                code: "E_LOCAL_CHANGED",
                detail: "准备后本地目标发生变化，已保留结果并停止应用".into(),
            });
        }
        let occupied = crate::identity::worktree_occupancy(self.git, &req.worktree, &target_full)?;
        if self.read_local_ref(req, &prep.result_ref)?.as_deref() != Some(prep.result_oid.as_str())
        {
            return Err(GfmError::RepoState {
                code: "E_RESULT_CHANGED",
                detail: "合并结果锚点变化，拒绝应用".into(),
            });
        }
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
                        detail: format!(
                            "本地分支 {} 存在未合入的提交，拒绝覆盖（结果已锚定到 {}）",
                            req.target, prep.result_ref
                        ),
                    });
                }
            }
            engine.mark_launched(&attempt_id)?;
            if cancel.load(Ordering::SeqCst) {
                return Err(GfmError::Cancelled);
            }
            if !crate::identity::worktree_occupancy(self.git, &req.worktree, &target_full)?
                .is_empty()
                || self.read_local_ref(req, &target_full)? != current_local
            {
                return Err(GfmError::RepoState {
                    code: "E_LOCAL_CHANGED",
                    detail: "派发前目标分支或 Worktree 占用发生变化，已停止应用".into(),
                });
            }
            let cas_args =
                crate::tx::TxEngine::local_cas_args(&target_full, &prep.result_oid, &expected_old)?;
            let out = self.git.run(
                &cas_args,
                Some(&req.worktree),
                false,
                STD_TIMEOUT_LOCAL,
                Some(cancel),
            )?;
            let after = self.read_local_ref(req, &target_full)?;
            if out.code != Some(0)
                || out.truncated
                || out.timed_out
                || out.cancelled
                || out.killed_by_job
                || after.as_deref() != Some(prep.result_oid.as_str())
            {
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
            emit_progress(
                on_progress,
                5,
                total_steps,
                "正在复核本地目标分支…",
                "最后核对当前分支、提交与工作区状态",
            );
            if cancel.load(Ordering::SeqCst) {
                return Err(GfmError::Cancelled);
            }
            if !crate::identity::is_strict_clean(self.git, &req.worktree)? {
                return Err(GfmError::RepoState {
                    code: "E_WORKTREE_DIRTY",
                    detail: "派发前工作区发生变化，已停止本地应用并保留结果".into(),
                });
            }
            // merge updates HEAD, not a named ref. Check HEAD again immediately before
            // the command so a checkout after occupancy discovery cannot merge elsewhere.
            let head_args: Vec<OsString> = ["symbolic-ref", "--quiet", "HEAD"]
                .iter()
                .map(OsString::from)
                .collect();
            let head = self.git.run(
                &head_args,
                Some(&req.worktree),
                true,
                STD_TIMEOUT_LOCAL,
                Some(cancel),
            )?;
            if head.code != Some(0)
                || head.truncated
                || head.timed_out
                || head.cancelled
                || head.killed_by_job
                || String::from_utf8_lossy(&head.stdout).trim() != target_full
                || self.read_local_ref(req, &target_full)? != current_local
            {
                return Err(GfmError::RepoState {
                    code: "E_HEAD_CHANGED",
                    detail: "当前检出分支或提交已变化，已停止本地应用并保留结果".into(),
                });
            }
            let args: Vec<OsString> = ["merge", "--ff-only", &prep.result_oid]
                .iter()
                .map(OsString::from)
                .collect();
            let out = self.git.run(
                &args,
                Some(&req.worktree),
                false,
                STD_TIMEOUT_MERGE,
                Some(cancel),
            )?;
            let after = self.read_local_ref(req, &target_full)?;
            if out.code != Some(0)
                || out.truncated
                || out.timed_out
                || out.cancelled
                || out.killed_by_job
                || after.as_deref() != Some(prep.result_oid.as_str())
            {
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
                detail: format!(
                    "目标分支 {} 已在其他工作树检出，无法直接更新（结果已锚定到 {}）",
                    req.target, prep.result_ref
                ),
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
        if let Err(error) = self.append_log(
            prep.op_id,
            &format!(
                "[local-apply] mode={mode:?} target={target_full} oid={}\n",
                prep.result_oid
            ),
        ) {
            crate::diag::warn("merge", &format!("本地应用已确认，日志写入失败：{error}"));
        }
        Ok(mode)
    }

    fn resolve_push_endpoint(&self, worktree: &Path, remote_name: &str) -> Result<String> {
        if remote_name.is_empty()
            || remote_name.starts_with('-')
            || remote_name.contains('=')
            || remote_name.contains(char::is_whitespace)
            || remote_name.chars().any(char::is_control)
        {
            return Err(GfmError::GitEnv("remote 名称无效，拒绝推送".into()));
        }
        let args: Vec<OsString> = ["config", "--list", "--null", "--show-origin"]
            .iter()
            .map(OsString::from)
            .collect();
        let out = self
            .git
            .run(&args, Some(worktree), true, STD_TIMEOUT_LOCAL, None)?;
        if out.code != Some(0) || out.truncated {
            return Err(GfmError::GitEnv("无法读取有效远端配置".into()));
        }
        let mut push_urls: Vec<String> = Vec::new();
        let mut fetch_urls: Vec<String> = Vec::new();
        let mut push_rewrites: Vec<(String, String)> = Vec::new();
        let mut instead_rewrites: Vec<(String, String)> = Vec::new();
        let url_key = format!("remote.{remote_name}.url");
        let push_key = format!("remote.{remote_name}.pushurl");

        for record in out.stdout.split(|b| *b == 0) {
            if record.is_empty() {
                continue;
            }
            let text = String::from_utf8_lossy(record);
            let Some((key_orig, value)) = text.split_once('\n') else {
                continue;
            };
            let key_l = key_orig.to_ascii_lowercase();
            let val = value.trim().to_string();
            if key_orig == push_key {
                push_urls.push(val);
            } else if key_orig == url_key {
                fetch_urls.push(val);
            } else if key_l.starts_with("url.") && key_l.ends_with(".pushinsteadof") {
                let target =
                    key_orig["url.".len()..key_orig.len() - ".pushinsteadof".len()].to_string();
                push_rewrites.push((val, target));
            } else if key_l.starts_with("url.") && key_l.ends_with(".insteadof") {
                let target =
                    key_orig["url.".len()..key_orig.len() - ".insteadof".len()].to_string();
                instead_rewrites.push((val, target));
            }
        }
        let has_pushurl = !push_urls.is_empty();
        let raw_list = if has_pushurl { push_urls } else { fetch_urls };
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
                            return Err(GfmError::GitEnv(
                                "推送 URL 重写规则存在歧义，拒绝推送".into(),
                            ));
                        }
                        _ => best = Some((prefix, target)),
                    }
                }
            }
            Ok(best.map(|(prefix, target)| format!("{target}{}", &url[prefix.len()..])))
        };
        let push_rewrite = if has_pushurl {
            None
        } else {
            apply_rewrite(&raw, &push_rewrites)?
        };
        let raw_endpoint = if let Some(rewritten) = push_rewrite {
            rewritten
        } else if let Some(rewritten) = apply_rewrite(&raw, &instead_rewrites)? {
            rewritten
        } else {
            raw.clone()
        };
        let endpoint = if raw_endpoint.contains("://")
            || crate::porcelain::scp_endpoint_parts(&raw_endpoint).is_some()
        {
            let scheme = raw_endpoint
                .split_once("://")
                .map(|(s, _)| s.to_ascii_lowercase());
            if raw_endpoint.chars().any(char::is_whitespace)
                || scheme
                    .as_deref()
                    .is_some_and(|s| !matches!(s, "http" | "https" | "ssh" | "git" | "file"))
            {
                return Err(GfmError::GitEnv("推送端点传输协议或格式不受支持".into()));
            }
            raw_endpoint.clone()
        } else {
            let path = PathBuf::from(&raw_endpoint);
            let path = if path.is_absolute() {
                path
            } else {
                worktree.join(path)
            };
            if !path.is_dir() {
                return Err(GfmError::GitEnv(
                    "推送端点不是明确 URL 或存在的本地仓库路径，拒绝 remote 别名".into(),
                ));
            }
            crate::service::normalize_windows_path(&path)?
        };
        if endpoint.is_empty()
            || endpoint.starts_with('-')
            || endpoint.chars().any(char::is_control)
            || endpoint.to_ascii_lowercase().starts_with("ext::")
        {
            return Err(GfmError::GitEnv("推送端点无效或使用不受支持的传输".into()));
        }
        if push_rewrites
            .iter()
            .chain(instead_rewrites.iter())
            .any(|(prefix, _)| endpoint.starts_with(prefix) || raw_endpoint.starts_with(prefix))
        {
            return Err(GfmError::GitEnv(
                "推送端点存在二次 URL 重写，无法冻结实际目标".into(),
            ));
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
        if cancel.load(Ordering::SeqCst) {
            return Err(GfmError::Cancelled);
        }
        // Compute the credential-free endpoint identity before crossing the launch
        // boundary; the porcelain `To` line must match this exact resolved pushurl.
        let expected_endpoint_identity = crate::porcelain::endpoint_identity_for(endpoint)?;
        if ctx.expected_old == ZERO_OID {
            return Err(GfmError::RepoState {
                code: "E_REMOTE_TARGET_MISSING",
                detail: "远端目标不存在；此推送入口只允许推进已有分支".into(),
            });
        }
        // An exact lease supplies the frozen old OID to receive-pack, but also permits
        // non-fast-forward updates. Prove ancestry first so the lease can never turn this
        // path into a history-rewriting push.
        let ancestor_args: Vec<OsString> = [
            "merge-base",
            "--is-ancestor",
            &ctx.expected_old,
            &ctx.result_oid,
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let ancestor = self.git.run(
            &ancestor_args,
            Some(&ctx.worktree),
            true,
            STD_TIMEOUT_LOCAL,
            Some(cancel),
        )?;
        if ancestor.code != Some(0)
            || ancestor.truncated
            || ancestor.timed_out
            || ancestor.cancelled
            || ancestor.killed_by_job
        {
            return Err(GfmError::RepoState {
                code: "E_PUSH_NOT_FAST_FORWARD",
                detail: "无法证明结果包含冻结的远端目标提交，拒绝推送".into(),
            });
        }
        let anchor_args: Vec<OsString> = ["show-ref", "--verify", "--hash", "--", &ctx.result_ref]
            .iter()
            .map(OsString::from)
            .collect();
        let anchor = self.git.run(
            &anchor_args,
            Some(&ctx.worktree),
            true,
            STD_TIMEOUT_LOCAL,
            Some(cancel),
        )?;
        if anchor.code != Some(0)
            || anchor.truncated
            || anchor.timed_out
            || anchor.cancelled
            || anchor.killed_by_job
            || String::from_utf8_lossy(&anchor.stdout).trim() != ctx.result_oid
        {
            return Err(GfmError::RepoState {
                code: "E_RESULT_CHANGED",
                detail: "冻结的合并结果锚点已变化，拒绝推送".into(),
            });
        }
        engine.advance(push_tx_id, TxPhase::Checking, "merge", None)?;
        engine.advance(push_tx_id, TxPhase::Fetching, "merge", None)?;
        engine.advance(push_tx_id, TxPhase::Computing, "merge", None)?;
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
        // Persistence may take time or trigger an external project change. Resolve the
        // identity and routing again before the launch boundary.
        if cancel.load(Ordering::SeqCst) {
            return Err(GfmError::Cancelled);
        }
        if crate::identity::resolve_identity(self.git, &ctx.worktree)?.repo_key() != ctx.repo_key
            || self.resolve_push_endpoint(&ctx.worktree, &ctx.remote_name)? != endpoint
        {
            return Err(GfmError::RepoState {
                code: "E_IDENTITY_CHANGED",
                detail: "意图保存期间仓库身份或推送端点发生变化，未派发".into(),
            });
        }
        engine.mark_launched(&attempt_id)?;
        emit_progress(
            on_progress,
            push_step,
            total_steps,
            "正在执行 git push --porcelain…",
            format!("执行 git push --porcelain 到 {endpoint} ({target_full})…"),
        );

        let push_args: Vec<OsString> = [
            "-c",
            "push.followTags=false",
            "-c",
            &format!("remote.{}.mirror=false", ctx.remote_name),
            "-c",
            "push.pushOption=",
            "push",
            "--porcelain",
            "--no-mirror",
            "--no-follow-tags",
            "--no-push-option",
            "--no-recurse-submodules",
            &format!("--force-with-lease={target_full}:{}", ctx.expected_old),
            "--",
            endpoint,
            &format!("{}:{target_full}", ctx.result_oid),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let out = self.git.run(
            &push_args,
            Some(&ctx.worktree),
            false,
            STD_TIMEOUT_PUSH,
            Some(cancel),
        )?;
        let stderr_clean = sanitize_url_creds(&String::from_utf8_lossy(&out.stderr));
        let stdout_str = String::from_utf8_lossy(&out.stdout).to_string();
        if let Err(error) = self.append_log(
            op_id,
            &crate::error::redact(&format!(
                "[push] exit={:?} truncated={} stdout={stdout_str}\nstderr={stderr_clean}\n",
                out.code, out.truncated
            )),
        ) {
            crate::diag::warn("push", &format!("推送回报已收到，日志写入失败：{error}"));
        }

        engine.advance(push_tx_id, TxPhase::Recording, "merge", None)?;

        let complete = !out.truncated && !out.timed_out && !out.cancelled && !out.killed_by_job;
        let expected = crate::porcelain::ExpectedContext {
            remote_name: &ctx.remote_name,
            full_ref: target_full,
            endpoint_hash: ep_hash,
            expected_endpoint_identity: &expected_endpoint_identity,
            operation: crate::porcelain::ExpectedOperation::Push,
            expected_old: &ctx.expected_old,
            intended_new: Some(&ctx.result_oid),
        };
        let classification = crate::porcelain::classify_output(
            &out.stdout,
            &expected,
            !complete,
            out.code == Some(0),
        )
        .unwrap_or(crate::porcelain::Classification {
            effect: RemoteEffect::Unknown,
            reason: "invalid-porcelain",
            matched: None,
        });
        let matched: Vec<_> = classification.matched.iter().collect();

        if out.code == Some(0) && complete && matched.len() == 1 {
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
                        summary: format!(
                            "远端 {}/{} 已是最新，无需推送",
                            ctx.remote_name, ctx.target
                        ),
                    });
                }
                crate::porcelain::PorcelainKind::FastForward
                    if classification.effect == RemoteEffect::AckAccepted =>
                {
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
                    engine.advance(push_tx_id, TxPhase::Cleaning, "merge", None)?;
                    engine.cleanup(push_tx_id, CleanupState::Retained)?;
                    engine.advance(push_tx_id, TxPhase::Closed, "merge", None)?;
                    emit_progress(
                        on_progress,
                        push_step,
                        total_steps,
                        "推送远端成功",
                        format!(
                            "已成功推送到远端 {}/{} ({})",
                            ctx.remote_name, ctx.target, line.summary
                        ),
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

        let server_rejected = complete && classification.effect == RemoteEffect::AckRejected;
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

    fn delete_snapshot_refs(&self, snap_prefix: &str, req: &MergeRequest) -> Result<()> {
        let list_args: Vec<OsString> = [
            "for-each-ref",
            "--format=%(refname)",
            &format!("{snap_prefix}/"),
        ]
        .iter()
        .map(OsString::from)
        .collect();
        let out = self.git.run(
            &list_args,
            Some(&req.worktree),
            true,
            STD_TIMEOUT_LOCAL,
            None,
        )?;
        if out.code != Some(0) {
            return Ok(());
        } // 无快照可清
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let refname = line.trim();
            if refname.is_empty() {
                continue;
            }
            let del: Vec<OsString> = ["update-ref", "-d", refname]
                .iter()
                .map(OsString::from)
                .collect();
            let _ = self
                .git
                .run(&del, Some(&req.worktree), false, STD_TIMEOUT_LOCAL, None);
        }
        Ok(())
    }

    /// Stopping → Cleaning（清快照）→ Closed。用于失败路径；结果锚点绝不删除。
    fn stop_and_cleanup(
        &self,
        tx_id: &str,
        snap_prefix: &str,
        worktree: &Path,
        engine: &crate::tx::TxEngine<'_>,
        reason: &str,
    ) -> Result<()> {
        self.append_log(0, &format!("[stop] {reason}\n"))?;
        // 从当前阶段进入 Stopping/Cleaning：阶段由 DB 内当前值决定，逐边尝试。
        self.force_stop_to_cleaning(tx_id, engine)?;
        // Stopping → Cleaning（已在 Cleaning 时该边非法，忽略即可）。
        let _ = engine.advance(tx_id, TxPhase::Cleaning, "merge", None);
        let probe = MergeRequest {
            project_id: 0,
            project_name: String::new(),
            repo_key: String::new(),
            worktree: worktree.to_path_buf(),
            source: String::new(),
            target: String::new(),
            baseline: Baseline::Remote,
            remote_name: String::new(),
            use_local_source: false,
            boot_id: String::new(),
            batch_id: None,
            stop_at_effect_ready: false,
        };
        let _ = self.delete_snapshot_refs(snap_prefix, &probe);
        engine.cleanup(tx_id, crate::model::CleanupState::Clean)?;
        engine.advance(tx_id, TxPhase::Closed, "merge", None)?;
        Ok(())
    }

    fn stop_and_cleanup_conflict(
        &self,
        tx_id: &str,
        snap_prefix: &str,
        worktree: &Path,
        engine: &crate::tx::TxEngine<'_>,
        op_id: i64,
        conflicts: &[String],
    ) -> Result<()> {
        self.db.write(|c| {
            c.execute(
                "UPDATE transactions SET detail_json=?2, updated_at=?3 WHERE id=?1",
                rusqlite::params![
                    tx_id,
                    serde_json::json!({"conflicts": conflicts}).to_string(),
                    now_secs()
                ],
            )?;
            Ok(())
        })?;
        self.append_log(op_id, &format!("[conflict] {}\n", conflicts.join(", ")))?;
        self.stop_and_cleanup(tx_id, snap_prefix, worktree, engine, "E_MERGE_CONFLICT")
    }

    /// 任意非终态阶段 → Stopping → Cleaning。逐边回退，不猜测当前阶段。
    fn force_stop_to_cleaning(&self, tx_id: &str, engine: &crate::tx::TxEngine<'_>) -> Result<()> {
        for _from in [
            TxPhase::Computing,
            TxPhase::Fetching,
            TxPhase::Checking,
            TxPhase::ResultReady,
            TxPhase::EffectReady,
        ] {
            if engine
                .advance(tx_id, TxPhase::Stopping, "merge", None)
                .is_ok()
            {
                return Ok(());
            }
        }
        // 已在 Stopping/Cleaning 也视为成功。
        Ok(())
    }
}

/// ls-remote 只读复核（§7.2）：返回端点上完整 ref 的 OID。
pub fn ls_remote_review(
    git: &GitRunner,
    endpoint: &str,
    full_ref: &str,
    cwd: Option<&Path>,
) -> Result<Option<String>> {
    let args: Vec<OsString> = [
        "ls-remote",
        "--exit-code",
        "--refs",
        "--",
        endpoint,
        full_ref,
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let out = git.run(&args, cwd, true, STD_TIMEOUT_LSREMOTE, None)?;
    if out.code == Some(2) {
        return Ok(None);
    }
    if out.code != Some(0) || out.truncated {
        return Err(GfmError::GitCmd {
            cmd: format!("ls-remote {full_ref}"),
            kind: GitCmdError::Exited(out.code.unwrap_or(-1)),
        });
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
// 模式，只准备与结算本地待应用结果；单项目流程负责实际应用和推送。
// 任何成员失败 → 停止后续成员。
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
        MergeEngine {
            db: self.db,
            git: self.git,
            logs_dir: self.logs_dir.clone(),
        }
    }

    /// 阶段一：创建批次并逐成员串行准备（RepoKey 互斥由调用方调度器保证）。
    /// 返回 batch_id。全部成员 Prepared 才能冻结；任何失败即停止后续成员。
    pub fn prepare(
        &self,
        members: &[BatchCandidate],
        spec: &BatchSpec,
        cancel: &AtomicBool,
    ) -> Result<String> {
        if members.is_empty() {
            return Err(GfmError::Config("批次没有成员".into()));
        }
        let unique_repos: std::collections::HashSet<_> = members
            .iter()
            .map(|member| member.repo_key.as_str())
            .collect();
        if unique_repos.len() != members.len() {
            return Err(GfmError::Config("批次成员包含重复的物理仓库身份".into()));
        }
        let batch_id = format!(
            "batch-{}-{}-{}",
            now_secs(),
            std::process::id() % 100000,
            BATCH_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let engine = self.inner();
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
                self.mark_member(&batch_id, idx as i64 + 1, m, spec, "Cancelled")?;
                continue;
            }
            let req = MergeRequest {
                project_id: m.project_id,
                project_name: m.project_name.clone(),
                repo_key: m.repo_key.clone(),
                worktree: m.worktree.clone(),
                source: spec.source.clone(),
                target: spec.target.clone(),
                baseline: spec.baseline,
                remote_name: spec.remote_name.clone(),
                use_local_source: spec.use_local_source,
                boot_id: spec.boot_id.clone(),
                batch_id: Some(batch_id.clone()),
                stop_at_effect_ready: true,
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
                    self.fail_member(&batch_id, idx as i64 + 1, m, spec, "conflict")?;
                }
                Err(e) => {
                    stopped_reason = Some(format!("成员 {} 失败: {e}", m.project_name));
                    self.fail_member(&batch_id, idx as i64 + 1, m, spec, "prepare_failed")?;
                }
            }
        }
        // Persist the completed count while the batch is still Preparing; after a
        // failed batch enters Stopping its plan is immutable.
        self.db.write(|c| {
            c.execute(
                "UPDATE batches SET members_ready=?2,updated_at=?3 WHERE id=?1",
                rusqlite::params![batch_id, members_ready, now_secs()],
            )?;
            Ok(())
        })?;
        // 全员 Prepared → 可冻结；否则 Preparing→Stopping→NeedsReview（合法边）。
        if stopped_reason.is_some() {
            self.db.write(|c| {
                c.execute(
                    "UPDATE batches SET state='Stopping',updated_at=?2 WHERE id=?1",
                    rusqlite::params![batch_id, now_secs()],
                )?;
                Ok(())
            })?;
            self.db.write(|c| {
                c.execute("UPDATE batches SET state='NeedsReview',updated_at=?2,detail_json=?3 WHERE id=?1",
                    rusqlite::params![batch_id, now_secs(),
                        serde_json::json!({"reason": stopped_reason}).to_string()])?;
                Ok(())
            })?;
        }
        Ok(batch_id)
    }

    /// 成员失败落位：先插 NotStarted（批次 Preparing），再结算 Failed。
    fn batch_member_tx(
        &self,
        batch_id: &str,
        m: &BatchCandidate,
        spec: &BatchSpec,
    ) -> Result<String> {
        let existing: Option<String> = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT id FROM transactions WHERE batch_id=?1 AND project_id=?2 AND repo_key=?3 ORDER BY created_at DESC LIMIT 1",
                rusqlite::params![batch_id, m.project_id, m.repo_key], |r| r.get(0),
            ).optional()?)
        })?;
        if let Some(tx_id) = existing {
            return Ok(tx_id);
        }

        // A member can fail validation before prepare_merge creates its normal
        // transaction. Persist a terminal, no-effect member transaction so the
        // batch remains complete and never borrows a transaction from an older run.
        let generation: i64 = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT identity_generation FROM projects WHERE id=?1",
                [m.project_id],
                |r| r.get(0),
            )?)
        })?;
        let seq = TX_SEQ.fetch_add(1, Ordering::Relaxed);
        let tx_id = format!("tx-{}-{}-{seq}", now_secs(), std::process::id() % 100000);
        let full_source = format!("refs/heads/{}", spec.source);
        let full_target = format!("refs/heads/{}", spec.target);
        let engine = crate::tx::TxEngine {
            db: self.db,
            git: self.git,
        };
        engine.create_tx(
            &tx_id,
            m.project_id,
            &m.project_name,
            &m.repo_key,
            generation,
            "merge",
            &full_source,
            &full_target,
            Some(batch_id),
            spec.baseline.as_str(),
        )?;
        engine.advance(&tx_id, TxPhase::Stopping, "merge", Some(batch_id))?;
        engine.advance(&tx_id, TxPhase::Cleaning, "merge", Some(batch_id))?;
        engine.cleanup(&tx_id, CleanupState::Clean)?;
        engine.advance(&tx_id, TxPhase::Closed, "merge", Some(batch_id))?;
        Ok(tx_id)
    }

    fn fail_member(
        &self,
        batch_id: &str,
        seq: i64,
        m: &BatchCandidate,
        spec: &BatchSpec,
        reason: &str,
    ) -> Result<()> {
        let tx_id = self.batch_member_tx(batch_id, m, spec)?;
        let now = now_secs();
        self.db.write(|c| {
            c.execute(
                "INSERT INTO batch_members(batch_id,seq,tx_id,project_id,project_name,repo_key,
                   member_state,prepared_at,detail_json)
                 VALUES (?1,?2,?3,?4,?5,?6,'NotStarted',?7,'{}')",
                rusqlite::params![
                    batch_id,
                    seq,
                    tx_id,
                    m.project_id,
                    m.project_name,
                    m.repo_key,
                    now
                ],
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

    fn mark_member(
        &self,
        batch_id: &str,
        seq: i64,
        m: &BatchCandidate,
        spec: &BatchSpec,
        state: &str,
    ) -> Result<()> {
        let tx_id = self.batch_member_tx(batch_id, m, spec)?;
        let now = now_secs();
        self.db.write(|c| {
            c.execute(
                "INSERT INTO batch_members(batch_id,seq,tx_id,project_id,project_name,repo_key,
                   member_state,prepared_at,detail_json)
                 VALUES (?1,?2,?3,?4,?5,?6,'NotStarted',?7,'{}')",
                rusqlite::params![
                    batch_id,
                    seq,
                    tx_id,
                    m.project_id,
                    m.project_name,
                    m.repo_key,
                    now
                ],
            )?;
            c.execute(
                "UPDATE batch_members SET member_state=?4,settled_at=?5,continue_allowed=0
                 WHERE batch_id=?1 AND seq=?2 AND tx_id=?3 AND member_state='NotStarted'",
                rusqlite::params![batch_id, seq, tx_id, state, now],
            )?;
            Ok(())
        })
    }

    /// 阶段二：冻结（Preparing → ReadyToCommit）。要求全员 Prepared 且事务 EffectReady。
    pub fn freeze(&self, batch_id: &str) -> Result<()> {
        let (total, ready, state): (i64, i64, String) = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT members_total,members_ready,state FROM batches WHERE id=?1",
                rusqlite::params![batch_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })?;
        if state != "Preparing" {
            return Err(GfmError::Invariant("batch not in Preparing"));
        }
        if ready != total {
            return Err(GfmError::GateBlocked(format!(
                "只有 {ready}/{total} 名成员完成准备；批次无法冻结（原批次不重跑，请新建）"
            )));
        }
        let barrier: Option<String> = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT tx_id FROM batch_members WHERE batch_id=?1 AND seq=1",
                rusqlite::params![batch_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(GfmError::Storage)?)
        })?;
        let Some(barrier_tx) = barrier else {
            return Err(GfmError::Invariant("no barrier member"));
        };
        let boot: String = self.db.write(|c| {
            Ok(
                c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| {
                    r.get(0)
                })?,
            )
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
            Ok(
                c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| {
                    r.get(0)
                })?,
            )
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
        let members: Vec<(i64, String, String, String, String, Option<String>)> =
            self.db.write(|c| {
                let mut stmt = c.prepare(
                "SELECT seq,tx_id,project_name,repo_key,member_state,result_oid FROM batch_members
                 WHERE batch_id=?1 ORDER BY seq")?;
                let rows = stmt.query_map(rusqlite::params![batch_id], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(Into::into)
            })?;
        for (seq, tx_id, _name, _rk, state, _res) in &members {
            if failed || *state != "Prepared" {
                continue;
            }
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
            return Err(GfmError::GateBlocked(
                "批次提交中途失败；后续成员已停止，批次已关闭".into(),
            ));
        }
        self.db.write(|c| {
            c.execute("UPDATE batches SET state='Closed',closed_at=?2,updated_at=?2 WHERE id=?1 AND state='Committing'",
                rusqlite::params![batch_id, now_secs()])?;
            Ok(())
        })?;
        Ok(format!(
            "批次 {batch_id} 完成：{settled} 名成员已准备就绪（本地待应用）"
        ))
    }

    /// LocalPending 结算：tx → Cleaning（Retained）→ Closed；成员带 no-write 证据。
    /// 证据必须满足 trg_batch_members_settlement 第二分支 + v_batch_next_effect。
    fn settle_member_local_pending(&self, batch_id: &str, seq: i64, tx_id: &str) -> Result<()> {
        let engine = crate::tx::TxEngine {
            db: self.db,
            git: self.git,
        };
        let (phase, target_ref): (String, String) = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT phase,target_ref FROM transactions WHERE id=?1",
                rusqlite::params![tx_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })?;
        if phase != TxPhase::EffectReady.as_str() {
            return Err(GfmError::Invariant("member tx not at EffectReady"));
        }
        engine.advance(tx_id, TxPhase::Cleaning, "merge", Some(batch_id))?;
        engine.cleanup(tx_id, crate::model::CleanupState::Retained)?;
        engine.advance(tx_id, TxPhase::Closed, "merge", Some(batch_id))?;
        let boot: String = self.db.write(|c| {
            Ok(
                c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| {
                    r.get(0)
                })?,
            )
        })?;
        let evidence = serde_json::json!({
            "boot_id": boot,
            "ref_name": target_ref,
            "qualified": 1,
            "reason": "no_exclusivity",
        })
        .to_string();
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
        let engine = crate::tx::TxEngine {
            db: self.db,
            git: self.git,
        };
        let (phase,): (String,) = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT phase FROM transactions WHERE id=?1",
                rusqlite::params![tx_id],
                |r| Ok((r.get(0)?,)),
            )?)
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

    #[test]
    fn scp_endpoint_resolvers_preserve_real_git_config_values_without_network() {
        struct TempConfigRepo(PathBuf);
        impl Drop for TempConfigRepo {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = TempConfigRepo(std::env::temp_dir().join(format!(
            "gfm-scp-config-{}-{nonce}", std::process::id()
        )));
        std::fs::create_dir_all(&root.0).unwrap();
        let exe = crate::git::locate_git("").unwrap();
        let run = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let env = Vec::new();
            let out = crate::process::run_managed(&RunSpec {
                exe: &exe, args: &args, cwd: Some(&root.0), extra_env: &env,
                read_only: false, timeout: STD_TIMEOUT_LOCAL, cancel: None,
                output_limit: 64 * 1024,
            }).unwrap();
            assert_eq!(out.code, Some(0), "{}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "--initial-branch=main"]);
        let db = Db::open(&root.0.join("data.db"), true).unwrap();
        let git = GitRunner::detect(exe.clone()).unwrap();
        let engine = MergeEngine { db: &db, git: &git, logs_dir: root.0.join("logs") };
        let req = MergeRequest {
            project_id: 0, project_name: "fixture".into(), repo_key: String::new(),
            worktree: root.0.clone(), source: "develop".into(), target: "main".into(),
            baseline: Baseline::Remote, remote_name: "Origin".into(), use_local_source: false,
            boot_id: String::new(), batch_id: None, stop_at_effect_ready: false,
        };
        // The differently cased remote must not accidentally route either resolver.
        run(&["config", "--local", "remote.origin.url", "wrong:repository"]);
        for endpoint in [
            "HOST:Org/Repo.git",
            "git@HOST:Org/Repo[1].git",
            "git@[2001:db8::1]:Org/Repo.git",
            "[2001:db8::1]:Org/Repo.git",
        ] {
            run(&["config", "--local", "remote.Origin.url", endpoint]);
            run(&["config", "--local", "remote.Origin.pushurl", endpoint]);
            assert_eq!(engine.resolve_fetch_endpoint(&req).unwrap(), endpoint);
            assert_eq!(engine.resolve_push_endpoint(&root.0, "Origin").unwrap(), endpoint);
        }
        run(&["config", "--local", "url.git@HOST:Org/.insteadOf", "read:"]);
        run(&["config", "--local", "remote.Origin.url", "read:Repo.git"]);
        run(&["config", "--local", "url.git@[2001:db8::1]:Write/.insteadOf", "write:"]);
        run(&["config", "--local", "remote.Origin.pushurl", "write:Repo.git"]);
        assert_eq!(engine.resolve_fetch_endpoint(&req).unwrap(), "git@HOST:Org/Repo.git");
        assert_eq!(engine.resolve_push_endpoint(&root.0, "Origin").unwrap(), "git@[2001:db8::1]:Write/Repo.git");
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a
            .to_string_lossy()
            .replace('/', "\\")
            .eq_ignore_ascii_case(&b.to_string_lossy().replace('/', "\\")),
    }
}

fn sanitize_url_creds(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("://") {
        out.push_str(&rest[..pos + 3]);
        let after = &rest[pos + 3..];
        let end = after
            .find(|c: char| c.is_whitespace() || c == '/' || c == '"' || c == '\'')
            .unwrap_or(after.len());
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
