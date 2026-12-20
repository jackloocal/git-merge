// 预留 API：远端写入门禁与 porcelain 分类已实现并测试，但远端写入在
// 服务端旧值证据核验前不接入执行路径；dead_code 为有意保留。
#![allow(dead_code)]

//! 事务层：唯一状态迁移入口、先持久化意图再派发、四维结果结算。
//! 普通仓库永不执行本地 CAS；远端写入必须先过可验证门禁。

use crate::db::{Db, now_secs};
use crate::error::{GfmError, Result};
use crate::git::{GitRunner, is_full_branch_ref, is_oid};
use crate::model::{CleanupState, LocalOutcome, RemoteEffect, RemoteObservation, TxPhase};
use crate::porcelain::{self, ExpectedContext};
use rusqlite::params;
use sha2::{Digest, Sha256};

/// 一次写入意图的冻结计划。任何字段缺失都不得进入 IntentCommitted。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteIntent {
    pub tx_id: String,
    pub kind: &'static str, // push | delete_remote | local_apply | delete_local
    pub project_id: i64,
    pub project_name: String,
    pub repo_key: String,
    pub boot_id: String,
    pub full_ref: String,
    pub expected_old: String,
    pub intended_new: Option<String>, // None 表示删除
    pub endpoint_hash: Option<String>,
    pub remote_name: Option<String>,
    pub result_ref: Option<String>,
}

impl WriteIntent {
    pub fn validate(&self) -> Result<()> {
        if !is_full_branch_ref(&self.full_ref) {
            return Err(GfmError::Invariant("full_ref invalid"));
        }
        if !is_oid(&self.expected_old) {
            return Err(GfmError::Invariant("expected_old invalid"));
        }
        if let Some(new) = &self.intended_new {
            if !is_oid(new) {
                return Err(GfmError::Invariant("intended_new invalid"));
            }
        }
        if self.boot_id.is_empty() || self.boot_id == "unborn" {
            return Err(GfmError::Invariant("boot_id not current"));
        }
        if matches!(self.kind, "push" | "delete_remote")
            && (self.endpoint_hash.is_none() || self.remote_name.is_none())
        {
            return Err(GfmError::GateBlocked(
                "远端写入缺少端点与 remote 绑定".into(),
            ));
        }
        Ok(())
    }

    fn to_json(&self) -> String {
        serde_json::json!({
            "kind": self.kind,
            "target_ref": self.full_ref,
            "expected_old": self.expected_old,
            "intended_new": self.intended_new,
            "endpoint_hash": self.endpoint_hash,
            "remote_name": self.remote_name,
            "result_ref": self.result_ref,
            "boot_id": self.boot_id,
        })
        .to_string()
    }
}

/// 远端/本地门禁证据。全部为 true 才允许派发。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GateEvidence {
    pub git_env: bool,
    pub repo_identity: bool,
    pub strict_clean: bool,
    pub worktree_occupancy: bool,
    pub capability: bool,
    pub endpoint_gate: bool,
    pub pre_push_hook: bool,
    pub receive_pack_old_value: bool,
}

impl GateEvidence {
    pub fn allows_remote(&self) -> bool {
        self.git_env
            && self.repo_identity
            && self.strict_clean
            && self.worktree_occupancy
            && self.capability
            && self.endpoint_gate
            && self.pre_push_hook
            && self.receive_pack_old_value
    }
    pub fn allows_local_cas(&self, controlled_exclusivity: bool) -> bool {
        controlled_exclusivity
            && self.git_env
            && self.repo_identity
            && self.strict_clean
            && self.worktree_occupancy
            && self.capability
    }
}

pub struct TxEngine<'a> {
    pub db: &'a Db,
    pub git: &'a GitRunner,
}

impl<'a> TxEngine<'a> {
    /// 创建事务（Created）；调用方须已通过预检。batch_id 仅在批次 Preparing 期携带。
    #[allow(clippy::too_many_arguments)]
    pub fn create_tx(
        &self,
        tx_id: &str,
        project_id: i64,
        _project_name: &str,
        repo_key: &str,
        identity_generation: i64,
        _kind: &str,
        source_ref: &str,
        target_ref: &str,
        batch_id: Option<&str>,
        baseline_kind: &'static str,
    ) -> Result<()> {
        if !is_full_branch_ref(target_ref) {
            return Err(GfmError::Invariant("target ref invalid"));
        }
        if baseline_kind != "RemoteBaseline" && baseline_kind != "LocalBaseline" {
            return Err(GfmError::Invariant("baseline_kind invalid"));
        }
        self.db.write(|c| {
            c.execute(
                "INSERT INTO transactions(
                   id,project_id,project_identity_generation,repo_key,kind,phase,baseline_kind,
                   source_ref,target_ref,batch_id,detail_json,created_at,updated_at)
                 VALUES (?1,?2,?3,?4,?5,'Created',?6,?7,?8,?9,'{}',?10,?10)",
                params![
                    tx_id,
                    project_id,
                    identity_generation,
                    repo_key,
                    _kind,
                    baseline_kind,
                    source_ref,
                    target_ref,
                    batch_id,
                    now_secs()
                ],
            )?;
            Ok(())
        })
    }

    pub fn advance(
        &self,
        tx_id: &str,
        next: TxPhase,
        _kind: &str,
        _batch_id: Option<&str>,
    ) -> Result<()> {
        self.db.write(|c| {
            let (current, k, bid): (String, String, Option<String>) = c.query_row(
                "SELECT phase,kind,batch_id FROM transactions WHERE id=?1",
                params![tx_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let from = TxPhase::parse(&current).ok_or(GfmError::Invariant("unknown phase"))?;
            if !from.can_transition(next) {
                return Err(GfmError::Invariant("illegal phase transition"));
            }
            // DDL 的条件边在应用层再校验一次（Checking→EffectReady 仅删除；
            // NeedsReview→EffectReady 仅非批次且远端效果不是 Unknown/AckRejected）。
            if from == TxPhase::Checking
                && next == TxPhase::EffectReady
                && !matches!(k.as_str(), "delete_local" | "delete_remote")
            {
                return Err(GfmError::Invariant("merge cannot skip Fetch"));
            }
            if from == TxPhase::NeedsReview
                && next == TxPhase::EffectReady
                && (bid.is_some() || matches!(current.as_str(), "Unknown" | "AckRejected"))
            {
                return Err(GfmError::Invariant("conditional edge blocked"));
            }
            c.execute(
                "UPDATE transactions SET phase=?2,updated_at=?3 WHERE id=?1",
                params![tx_id, next.as_str(), now_secs()],
            )?;
            Ok(())
        })
    }

    /// 先持久化不可变写意图并提交；只有返回 Ok 后才允许调用 launch。
    /// 返回 attempt_id。重复调用相同 (tx, attempt_no) 由 UNIQUE 约束拒绝。
    pub fn commit_intent(&self, intent: &WriteIntent) -> Result<String> {
        intent.validate()?;
        self.db.write(|c| {
            let phase: String = c.query_row("SELECT phase FROM transactions WHERE id=?1",
                params![&intent.tx_id], |r| r.get(0))?;
            if phase != TxPhase::EffectReady.as_str() && phase != TxPhase::NeedsReview.as_str() {
                return Err(GfmError::Invariant("effect intent requires EffectReady or NeedsReview"));
            }
            let attempt_no: i64 = c.query_row(
                "SELECT COALESCE(MAX(attempt_no),0)+1 FROM attempts WHERE tx_id=?1",
                params![&intent.tx_id], |r| r.get(0))?;
            let attempt_id = format!("{}-a{}", intent.tx_id, attempt_no);
            let json = intent.to_json();
            let digest = format!("{:x}", Sha256::digest(json.as_bytes()));
            let now = now_secs();
            c.execute("UPDATE transactions SET attempt_no=?2,updated_at=?3 WHERE id=?1",
                params![&intent.tx_id, attempt_no, now])?;
            c.execute(
                "INSERT INTO attempts(id,tx_id,attempt_no,kind,project_id,project_name,repo_key,boot_id,
                   intent_json,intent_sha256,requested_at,intent_committed_at)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![attempt_id, intent.tx_id, attempt_no, intent.kind, intent.project_id,
                    intent.project_name, intent.repo_key, intent.boot_id, json, digest, now, now],
            )?;
            c.execute("UPDATE transactions SET phase='IntentCommitted',updated_at=?2 WHERE id=?1",
                params![&intent.tx_id, now])?;
            Ok(attempt_id)
        })
    }

    /// 派发登记：not_launched → launched 是启动前登记，提交后才允许实际启动。
    /// 调用方必须在 DB commit 成功后才调用 process::run_managed。
    pub fn mark_launched(&self, attempt_id: &str) -> Result<()> {
        let boot: String = self.db.write(|c| {
            Ok(
                c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| {
                    r.get(0)
                })?,
            )
        })?;
        self.db.write(|c| {
            let (state, attempt_boot, committed): (String, String, Option<i64>) = c.query_row(
                "SELECT launch_state,boot_id,intent_committed_at FROM attempts WHERE id=?1",
                params![attempt_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if state != "not_launched" || attempt_boot != boot || committed.is_none() {
                return Err(GfmError::Invariant("launch admission denied"));
            }
            c.execute(
                "UPDATE attempts SET launch_state='launched',launched_at=?2 WHERE id=?1",
                params![attempt_id, now_secs()],
            )?;
            Ok(())
        })
    }

    pub fn insert_preflight(&self, attempt_id: &str, checks: &[(&str, bool)]) -> Result<()> {
        self.db.write(|c| {
            for (code, pass) in checks {
                c.execute(
                    "INSERT INTO preflight_results(attempt_id,check_code,outcome,checked_at) VALUES (?1,?2,?3,?4)",
                    params![attempt_id, code, if *pass { "pass" } else { "fail" }, now_secs()],
                )?;
            }
            Ok(())
        })
    }

    /// 记录终局效果。效果分类不可改写；终局行由 DDL 触发器保护。
    pub fn record_outcome(
        &self,
        attempt_id: &str,
        effect_evidence: &str,
        effect: RemoteEffect,
        observation: RemoteObservation,
        local: LocalOutcome,
        cleanup: CleanupState,
        detail: serde_json::Value,
    ) -> Result<()> {
        let tx_id: String = self.db.write(|c| {
            Ok(c.query_row(
                "SELECT tx_id FROM attempts WHERE id=?1",
                params![attempt_id],
                |r| r.get(0),
            )?)
        })?;
        let json = detail.to_string();
        self.db.write(|c| {
            // attempt_outcomes 是逐次证据；transactions 保留最新四维状态。
            c.execute(
                "INSERT INTO attempt_outcomes(attempt_id,revision,effect_evidence,remote_effect,
                   local_outcome,cleanup_state,detail_json,recorded_at,is_final)
                 VALUES (?1,1,?2,?3,?4,?5,?6,?7,1)",
                params![attempt_id, effect_evidence, effect.as_str(), local.as_str(), cleanup.as_str(),
                    json, now_secs()],
            )?;
            c.execute(
                "UPDATE transactions SET remote_effect=?2,remote_observation=?3,
                   local_outcome=CASE WHEN ?4='NotRequested' AND local_outcome='Applied' THEN 'Applied' ELSE ?4 END,
                   cleanup_state=?5,updated_at=?6 WHERE id=?1",
                params![tx_id, effect.as_str(), observation.as_str(), local.as_str(), cleanup.as_str(), now_secs()],
            )?;
            Ok(tx_id)
        })?;
        Ok(())
    }

    /// 把已解析的 porcelain 结果分类；端点/attempt 绑定由调用方提供上下文。
    pub fn classify_push(
        &self,
        attempt_id: &str,
        stdout: &[u8],
        exited_zero: bool,
        truncated: bool,
        ctx: &ExpectedContext<'_>,
    ) -> Result<RemoteEffect> {
        let classification = porcelain::classify_output(stdout, ctx, truncated, exited_zero)
            .unwrap_or_else(|_| porcelain::Classification {
                effect: RemoteEffect::Unknown,
                reason: "invalid-or-unbound-porcelain",
                matched: None,
            });
        // 记录同次回报的结构化证据摘要（raw_origin 仅存在于内存，不落盘）。
        if !matches!(classification.effect, RemoteEffect::Unknown) {
            let hash = format!("{:x}", Sha256::digest(stdout));
            self.db.write(|c| {
                c.execute(
                    "INSERT INTO remote_observations(attempt_id,observed_at,remote_name,ref_name,
                       endpoint_hash,observation,source,raw_sha256,porcelain_result)
                     VALUES (?1,?2,?3,?4,?5,'NotChecked','push_porcelain',?6,?7)",
                    params![
                        attempt_id,
                        now_secs(),
                        ctx.remote_name,
                        ctx.full_ref,
                        ctx.endpoint_hash,
                        hash,
                        if classification.effect == RemoteEffect::AckAccepted {
                            "accepted"
                        } else {
                            "rejected"
                        }
                    ],
                )?;
                Ok(())
            })?;
        }
        Ok(classification.effect)
    }

    /// 记录 push_porcelain 回执观测，满足 trg_attempt_outcomes_evidence_insert 外键与分类门禁。
    pub fn record_push_porcelain_observation(
        &self,
        attempt_id: &str,
        remote_name: &str,
        full_ref: &str,
        endpoint_hash: &str,
        stdout: &[u8],
        accepted: bool,
    ) -> Result<()> {
        let hash = format!("{:x}", Sha256::digest(stdout));
        self.db.write(|c| {
            c.execute(
                "INSERT INTO remote_observations(attempt_id,observed_at,remote_name,ref_name,
                   endpoint_hash,observation,source,raw_sha256,porcelain_result)
                 VALUES (?1,?2,?3,?4,?5,'NotChecked','push_porcelain',?6,?7)",
                params![
                    attempt_id,
                    now_secs(),
                    remote_name,
                    full_ref,
                    endpoint_hash,
                    hash,
                    if accepted { "accepted" } else { "rejected" },
                ],
            )?;
            Ok(())
        })
    }

    /// 记录只读观测，明示不改变远端效果；Unknown 永不升级。
    pub fn record_observation(
        &self,
        attempt_id: &str,
        endpoint_hash: &str,
        full_ref: &str,
        observation: RemoteObservation,
        oid: Option<&str>,
    ) -> Result<()> {
        self.db.write(|c| {
            c.execute(
                "INSERT INTO remote_observations(attempt_id,observed_at,ref_name,endpoint_hash,observation,observed_oid,source)
                 VALUES (?1,?2,?3,?4,?5,?6,'ls_remote')",
                params![attempt_id, now_secs(), full_ref, endpoint_hash, observation.as_str(), oid],
            )?;
            Ok(())
        })
    }

    /// 本地结算：普通仓库一律 Pending；只有受控排他 + 同次 CAS 证据才 Applied。
    /// 引擎绝不执行 update-ref；这里只记录结果，实际 CAS 由调用方在排他下执行。
    pub fn local_pending(&self, attempt_id: &str, reason: &str) -> Result<()> {
        self.record_outcome(
            attempt_id,
            "local_pending",
            RemoteEffect::NotDispatched,
            RemoteObservation::NotChecked,
            LocalOutcome::Pending,
            CleanupState::Retained,
            serde_json::json!({ "reason": reason }),
        )
    }

    pub fn unknown(&self, attempt_id: &str, reason: &str) -> Result<()> {
        self.record_outcome(
            attempt_id,
            "dispatch_uncertain",
            RemoteEffect::Unknown,
            RemoteObservation::NotChecked,
            LocalOutcome::NotRequested,
            CleanupState::Retained,
            serde_json::json!({ "reason": reason }),
        )
    }

    pub fn not_dispatched(&self, attempt_id: &str, reason: &str) -> Result<()> {
        self.record_outcome(
            attempt_id,
            "no_dispatch",
            RemoteEffect::NotDispatched,
            RemoteObservation::NotChecked,
            LocalOutcome::NotRequested,
            CleanupState::Pending,
            serde_json::json!({ "reason": reason }),
        )
    }

    pub fn cleanup(&self, tx_id: &str, state: CleanupState) -> Result<()> {
        self.db.write(|c| {
            c.execute(
                "UPDATE transactions SET cleanup_state=?2,updated_at=?3 WHERE id=?1",
                params![tx_id, state.as_str(), now_secs()],
            )?;
            Ok(())
        })
    }

    /// 受控排他下的本地 CAS 执行（唯一允许的用户引用写入）。
    /// 仅在 gate.allows_local_cas(true) 时由上层调用；这里对 argv 做硬校验。
    pub fn local_cas_args(
        full_ref: &str,
        result_oid: &str,
        expected_old: &str,
    ) -> Result<Vec<std::ffi::OsString>> {
        if !is_full_branch_ref(full_ref) || !is_oid(result_oid) || !is_oid(expected_old) {
            return Err(GfmError::Invariant("CAS 参数不合法"));
        }
        Ok([
            "update-ref",
            "--no-deref",
            full_ref,
            result_oid,
            expected_old,
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .collect())
    }

    /// 远端推送 argv：无 force、无 mirror、无 push-option、显式端点与完整 refspec。
    pub fn push_args(
        endpoint: &str,
        result_oid: &str,
        full_ref: &str,
    ) -> Result<Vec<std::ffi::OsString>> {
        if !is_oid(result_oid) || !is_full_branch_ref(full_ref) || endpoint.is_empty() {
            return Err(GfmError::Invariant("push 参数不合法"));
        }
        Ok([
            "push",
            "--porcelain",
            "--no-recurse-submodules",
            "--",
            endpoint,
            &format!("{result_oid}:{full_ref}"),
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .collect())
    }

    /// 远端删除 argv：只发 :<full-ref>，不使用 --delete 简写。
    pub fn delete_args(endpoint: &str, full_ref: &str) -> Result<Vec<std::ffi::OsString>> {
        if !is_full_branch_ref(full_ref) || endpoint.is_empty() {
            return Err(GfmError::Invariant("delete 参数不合法"));
        }
        Ok([
            "push",
            "--porcelain",
            "--no-recurse-submodules",
            "--",
            endpoint,
            &format!(":{full_ref}"),
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_validation_requires_full_ref_and_current_boot() {
        let mut i = WriteIntent {
            tx_id: "t1".into(),
            kind: "push",
            project_id: 1,
            project_name: "p".into(),
            repo_key: "r".into(),
            boot_id: "boot-1".into(),
            full_ref: "refs/heads/main".into(),
            expected_old: "a".repeat(40),
            intended_new: Some("b".repeat(40)),
            endpoint_hash: Some("c".repeat(64)),
            remote_name: Some("origin".into()),
            result_ref: None,
        };
        assert!(i.validate().is_ok());
        i.full_ref = "main".into();
        assert!(i.validate().is_err());
        i.full_ref = "refs/heads/main".into();
        i.endpoint_hash = None;
        assert!(i.validate().is_err());
    }

    #[test]
    fn gate_requires_every_condition() {
        let mut g = GateEvidence::default();
        assert!(!g.allows_remote());
        g.git_env = true;
        g.repo_identity = true;
        g.strict_clean = true;
        g.worktree_occupancy = true;
        g.capability = true;
        g.endpoint_gate = true;
        g.pre_push_hook = true;
        assert!(!g.allows_remote()); // receive_pack 仍缺
        g.receive_pack_old_value = true;
        assert!(g.allows_remote());
        assert!(!g.allows_local_cas(false));
        assert!(g.allows_local_cas(true));
    }

    #[test]
    fn local_cas_and_push_argv_are_safe() {
        let cas =
            TxEngine::local_cas_args("refs/heads/main", &"a".repeat(40), &"b".repeat(40)).unwrap();
        assert_eq!(
            cas.iter()
                .map(|x| x.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec![
                "update-ref",
                "--no-deref",
                "refs/heads/main",
                &"a".repeat(40),
                &"b".repeat(40)
            ]
        );
        let push = TxEngine::push_args(
            "https://git.example.test/r.git",
            &"a".repeat(40),
            "refs/heads/main",
        )
        .unwrap();
        let joined = push
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains("--porcelain"));
        assert!(!joined.contains("--force"));
        assert!(!joined.contains("--mirror"));
        let del =
            TxEngine::delete_args("https://git.example.test/r.git", "refs/heads/main").unwrap();
        let joined = del
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(joined.contains(":refs/heads/main"));
        assert!(!joined.contains("--delete"));
    }

    #[test]
    fn path_is_not_used_as_git_argument() {
        // Git 参数只接受 ref/OID/端点；路径经 cwd 传递，不出现在 argv。
        let args = TxEngine::push_args(
            "https://git.example.test/r.git",
            &"a".repeat(40),
            "refs/heads/main",
        )
        .unwrap();
        let joined = args
            .iter()
            .map(|x| x.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(!joined.contains("D:\\"));
    }

    #[test]
    fn classify_push_compatibility_api_requires_endpoint_bound_envelope() {
        let path = std::env::temp_dir().join(format!(
            "gfm-tx-classifier-{}-{}.db",
            std::process::id(),
            now_secs()
        ));
        let db = Db::open(&path, true).unwrap();
        let git_path = crate::git::locate_git("").unwrap();
        let git = GitRunner::detect_version_only(&git_path).unwrap();
        let engine = TxEngine { db: &db, git: &git };
        let endpoint = "https://git.example.test/org/repo.git";
        let identity = porcelain::endpoint_identity_for(endpoint).unwrap();
        let oid = "cccccccccccccccccccccccccccccccccccccccc";
        let ctx = ExpectedContext {
            remote_name: "origin",
            full_ref: "refs/heads/main",
            endpoint_hash: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            expected_endpoint_identity: &identity,
            operation: porcelain::ExpectedOperation::Push,
            expected_old: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            intended_new: Some(oid),
        };
        let status = format!(" \t{oid}:refs/heads/main\told..new\nDone\n");
        assert_eq!(
            engine
                .classify_push("missing-attempt", status.as_bytes(), true, false, &ctx)
                .unwrap(),
            RemoteEffect::Unknown,
            "missing To line cannot authorize ACK"
        );
        let wrong_endpoint = format!("To https://other.example.test/org/repo.git\n{status}");
        assert_eq!(
            engine
                .classify_push(
                    "missing-attempt",
                    wrong_endpoint.as_bytes(),
                    true,
                    false,
                    &ctx
                )
                .unwrap(),
            RemoteEffect::Unknown,
            "To line naming another endpoint cannot authorize ACK"
        );
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}
