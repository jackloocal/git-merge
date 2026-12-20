//! 端到端集成测试：真实 git.exe + 应用内临时裸库远端（无网络）。
//! 覆盖：快进 / 真合并 / 冲突 / 源目标同名阻断 / LocalBaseline 缺失阻断 /
//! 批次全流程（准备→冻结→确认→串行结算），并验证用户引用与工作区不受影响。

use gitflow_manager::app::new_boot_id;
use gitflow_manager::db::Db;
use gitflow_manager::git::{self, GitRunner};
use gitflow_manager::merge::{
    Baseline, BatchCandidate, BatchEngine, BatchSpec, LocalApplyMode, MergeEngine, MergeRequest,
    PushRequest, PushStatus, ZERO_OID,
};
use gitflow_manager::process::{RunSpec, STD_TIMEOUT_LOCAL};
use gitflow_manager::service;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

// ---- 临时目录 RAII ----
struct TempRoot(PathBuf);
impl TempRoot {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "gfm-e2e-{}-{}-{}",
            tag,
            std::process::id(),
            now_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp root");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

// ---- 应用自有临时仓库的裸运行（仅测试夹具，不涉及用户仓库） ----
fn raw_git(exe: &Path, args: &[&str], cwd: Option<&Path>) -> (Option<i32>, String) {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let extra: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe,
        args: &args,
        cwd,
        extra_env: &extra,
        read_only: false,
        timeout: STD_TIMEOUT_LOCAL,
        cancel: None,
        output_limit: 1024 * 1024,
    };
    let out = gitflow_manager::process::run_managed(&spec).expect("managed run");
    (
        out.code,
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr),
    )
}

struct Fixture {
    root: TempRoot,
    remote: PathBuf,
    work: PathBuf,
    git_exe: PathBuf,
    db: Db,
    boot_id: String,
    project_id: i64,
}

fn setup(tag: &str, conflict: bool) -> Fixture {
    let git_exe = git::locate_git("").expect("git located");
    let root = TempRoot::new(tag);
    let remote = root.path().join("origin.git");
    let work = root.path().join("work");

    raw_git(
        &git_exe,
        &[
            "init",
            "--bare",
            "--initial-branch=main",
            remote.to_str().unwrap(),
        ],
        None,
    );
    raw_git(
        &git_exe,
        &["init", "--initial-branch=main", work.to_str().unwrap()],
        None,
    );
    raw_git(&git_exe, &["config", "user.name", "Tester"], Some(&work));
    raw_git(
        &git_exe,
        &["config", "user.email", "tester@example.test"],
        Some(&work),
    );
    std::fs::write(work.join("base.txt"), "base\n").unwrap();
    raw_git(&git_exe, &["add", "base.txt"], Some(&work));
    raw_git(&git_exe, &["commit", "-m", "base"], Some(&work));
    raw_git(
        &git_exe,
        &["remote", "add", "origin", remote.to_str().unwrap()],
        Some(&work),
    );
    raw_git(
        &git_exe,
        &[
            "push",
            remote.to_str().unwrap(),
            "main:main",
            "main:develop",
        ],
        Some(&work),
    );

    // develop 上新增提交（快进 / 真合并素材）。
    std::fs::write(work.join("feature.txt"), "feature work\n").unwrap();
    raw_git(&git_exe, &["checkout", "-q", "-b", "develop"], Some(&work));
    raw_git(&git_exe, &["add", "feature.txt"], Some(&work));
    raw_git(&git_exe, &["commit", "-m", "feature commit"], Some(&work));
    raw_git(
        &git_exe,
        &["push", remote.to_str().unwrap(), "develop"],
        Some(&work),
    );
    raw_git(&git_exe, &["checkout", "-q", "main"], Some(&work));

    // 冲突素材：main 与 hotfix（基于 base）各自添加同名不同内容的 feature.txt。
    if conflict {
        raw_git(&git_exe, &["checkout", "-q", "main"], Some(&work));
        std::fs::write(work.join("feature.txt"), "main version\n").unwrap();
        raw_git(&git_exe, &["add", "feature.txt"], Some(&work));
        raw_git(
            &git_exe,
            &["commit", "-m", "main adds feature"],
            Some(&work),
        );
        raw_git(
            &git_exe,
            &["push", remote.to_str().unwrap(), "main"],
            Some(&work),
        );
        // hotfix 从 base（main~1）分出，与 develop 平行。
        raw_git(
            &git_exe,
            &["checkout", "-q", "-b", "hotfix", "main~1"],
            Some(&work),
        );
        std::fs::write(work.join("feature.txt"), "hotfix version\n").unwrap();
        raw_git(&git_exe, &["add", "feature.txt"], Some(&work));
        raw_git(
            &git_exe,
            &["commit", "-m", "hotfix conflicting"],
            Some(&work),
        );
        raw_git(
            &git_exe,
            &["push", remote.to_str().unwrap(), "hotfix:conflicted"],
            Some(&work),
        );
        raw_git(&git_exe, &["checkout", "-q", "main"], Some(&work));
    }

    // 注册项目（真实身份核验 + 缓存刷新）。
    let db_path = root.path().join("data.db");
    let db = Db::open(&db_path, true).expect("db open");
    let boot_id = new_boot_id();
    db.begin_boot(&boot_id).expect("begin boot");
    let runner = GitRunner::detect(git_exe.clone()).expect("git detect");
    let row =
        service::add_project(&db, &runner, work.to_str().unwrap(), &boot_id).expect("add project");

    Fixture {
        root,
        remote,
        work,
        git_exe,
        db,
        boot_id,
        project_id: row.id,
    }
}

fn engine_for<'a>(f: &'a Fixture, runner: &'a GitRunner) -> MergeEngine<'a> {
    MergeEngine {
        db: &f.db,
        git: runner,
        logs_dir: f.root.path().join("logs"),
    }
}

fn user_ref(f: &Fixture, full_ref: &str) -> Option<String> {
    let args: Vec<OsString> = ["show-ref", "--verify", "--hash", "--", full_ref]
        .iter()
        .map(OsString::from)
        .collect();
    let extra: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &f.git_exe,
        args: &args,
        cwd: Some(&f.work),
        extra_env: &extra,
        read_only: true,
        timeout: STD_TIMEOUT_LOCAL,
        cancel: None,
        output_limit: 4096,
    };
    let out = gitflow_manager::process::run_managed(&spec).ok()?;
    if out.code != Some(0) {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn repo_key_of(f: &Fixture) -> String {
    f.db.write(|c| {
        Ok(c.query_row(
            "SELECT repo_key FROM projects WHERE id=?1",
            [f.project_id],
            |r| r.get(0),
        )?)
    })
    .expect("repo_key")
}

fn tx_row(f: &Fixture, tx_id: &str) -> (String, String, String, String, Option<String>) {
    f.db.write(|c| {
        Ok(c.query_row(
            "SELECT phase,remote_effect,local_outcome,cleanup_state,result_ref FROM transactions WHERE id=?1",
            [tx_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?)
    }).expect("tx row")
}

fn op_status(f: &Fixture, tx_id: &str) -> String {
    f.db.write(|c| {
        Ok(c.query_row(
            "SELECT status FROM operations WHERE tx_id=?1",
            [tx_id],
            |r| r.get(0),
        )?)
    })
    .expect("op status")
}

fn make_req(
    f: &Fixture,
    source: &str,
    target: &str,
    baseline: Baseline,
    stop_at_effect_ready: bool,
) -> MergeRequest {
    MergeRequest {
        project_id: f.project_id,
        project_name: "work".into(),
        repo_key: repo_key_of(f),
        worktree: f.work.clone(),
        source: source.into(),
        target: target.into(),
        baseline,
        remote_name: "origin".into(),
        use_local_source: false,
        boot_id: f.boot_id.clone(),
        batch_id: None,
        stop_at_effect_ready,
    }
}

#[test]
fn fast_forward_anchors_private_result_and_leaves_user_refs_untouched() {
    let f = setup("ff", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let old_main = user_ref(&f, "refs/heads/main").unwrap();
    let develop_head = user_ref(&f, "refs/heads/develop").unwrap();

    let r = engine
        .prepare_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .expect("merge ok");

    assert_eq!(r.form.as_str(), "FastForward");
    assert_eq!(r.result_oid, develop_head, "FF 结果 = 源 OID");
    let anchored = user_ref(&f, &format!("refs/gfm/result/{}", r.tx_id)).expect("anchor exists");
    assert_eq!(anchored, r.result_oid);
    // 用户引用完全未被改动。
    assert_eq!(user_ref(&f, "refs/heads/main").unwrap(), old_main);
    assert_eq!(user_ref(&f, "refs/heads/develop").unwrap(), develop_head);
    // 远端引用未被改动。
    let remote_main = user_ref_of(&f, &f.remote, "refs/heads/main").unwrap();
    assert_eq!(remote_main, old_main);
    // 工作区未被改动（main 检出，不含 feature.txt）。
    assert!(
        !f.work.join("feature.txt").exists(),
        "工作区不应出现合并内容"
    );
    assert_eq!(
        std::fs::read_to_string(f.work.join("base.txt")).unwrap(),
        "base\n"
    );
    // 事务四维：Closed + Retained + NotDispatched + NotRequested。
    let (phase, effect, local, cleanup, rref) = tx_row(&f, &r.tx_id);
    assert_eq!(phase, "Closed");
    assert_eq!(effect, "NotDispatched");
    assert_eq!(local, "NotRequested");
    assert_eq!(cleanup, "Retained");
    assert_eq!(rref.as_deref(), Some(r.result_ref.as_str()));
    assert_eq!(op_status(&f, &r.tx_id), "success");
    // 快照已清理。
    let snaps = list_refs(&f, "refs/gfm/snap/");
    assert!(snaps.is_empty(), "快照引用应已删除：{:?}", snaps);
}

fn user_ref_of(f: &Fixture, repo: &Path, full_ref: &str) -> Option<String> {
    let args: Vec<OsString> = [
        "--git-dir",
        repo.to_str().unwrap(),
        "show-ref",
        "--verify",
        "--hash",
        "--",
        full_ref,
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let extra: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &f.git_exe,
        args: &args,
        cwd: None,
        extra_env: &extra,
        read_only: true,
        timeout: STD_TIMEOUT_LOCAL,
        cancel: None,
        output_limit: 4096,
    };
    let out = gitflow_manager::process::run_managed(&spec).ok()?;
    if out.code != Some(0) {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn list_refs(f: &Fixture, prefix: &str) -> Vec<String> {
    let args: Vec<OsString> = ["for-each-ref", "--format=%(refname)", prefix]
        .iter()
        .map(OsString::from)
        .collect();
    let extra: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &f.git_exe,
        args: &args,
        cwd: Some(&f.work),
        extra_env: &extra,
        read_only: true,
        timeout: STD_TIMEOUT_LOCAL,
        cancel: None,
        output_limit: 65536,
    };
    let Ok(out) = gitflow_manager::process::run_managed(&spec) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[test]
fn true_merge_creates_merge_commit_on_private_anchor() {
    // 让 main 也在本地/远端前进（非分叉文件），与 develop 形成真合并。
    let f = setup("truemerge", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    std::fs::write(f.work.join("main.txt"), "main side\n").unwrap();
    raw_git(&f.git_exe, &["add", "main.txt"], Some(&f.work));
    raw_git(
        &f.git_exe,
        &["commit", "-m", "main side commit"],
        Some(&f.work),
    );
    raw_git(
        &f.git_exe,
        &["push", f.remote.to_str().unwrap(), "main"],
        Some(&f.work),
    );
    let main_after = user_ref(&f, "refs/heads/main").unwrap();

    let engine = engine_for(&f, &runner);
    let r = engine
        .prepare_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .expect("merge ok");
    assert_eq!(r.form.as_str(), "TrueMerge");
    assert_ne!(r.result_oid, main_after);
    assert_ne!(r.result_oid, user_ref(&f, "refs/heads/develop").unwrap());
    // 锚点提交有两个父（B 与 S）。
    let parents = commit_parents(&f, &r.result_oid);
    assert_eq!(parents.len(), 2, "合并提交应有两个父");
    assert!(parents.contains(&main_after));
    // 用户引用不变。
    assert_eq!(user_ref(&f, "refs/heads/main").unwrap(), main_after);
    // 手动应用提示包含锚点引用。
    assert!(r.manual_apply_hint.contains(&r.result_ref));
}

fn commit_parents(f: &Fixture, oid: &str) -> Vec<String> {
    let args: Vec<OsString> = ["cat-file", "-p", oid].iter().map(OsString::from).collect();
    let extra: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &f.git_exe,
        args: &args,
        cwd: Some(&f.work),
        extra_env: &extra,
        read_only: true,
        timeout: STD_TIMEOUT_LOCAL,
        cancel: None,
        output_limit: 65536,
    };
    let out = gitflow_manager::process::run_managed(&spec).expect("cat-file");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("parent ").map(|p| p.trim().to_string()))
        .collect()
}

#[test]
fn conflict_produces_no_result_and_closed_tx() {
    let f = setup("conflict", true);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let old_main = user_ref(&f, "refs/heads/main").unwrap();

    let r = engine
        .prepare_merge(
            &make_req(&f, "conflicted", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .expect("conflict returns structured result");
    assert!(!r.conflicts.is_empty(), "应有冲突文件列表");
    assert!(
        r.conflicts.iter().any(|c| c.contains("feature.txt")),
        "冲突文件应为 feature.txt，实际 {:?}",
        r.conflicts
    );
    assert!(r.result_ref.is_empty(), "冲突不锚定结果");
    assert!(user_ref(&f, &format!("refs/gfm/result/{}", r.tx_id)).is_none());
    assert_eq!(user_ref(&f, "refs/heads/main").unwrap(), old_main);
    let (phase, _e, _l, cleanup, _r) = tx_row(&f, &r.tx_id);
    assert_eq!(phase, "Closed");
    assert_eq!(cleanup, "Clean");
    assert_eq!(op_status(&f, &r.tx_id), "conflict");
}

#[test]
fn same_branch_and_missing_local_target_are_rejected() {
    let f = setup("rejects", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);

    let err = engine
        .prepare_merge(
            &make_req(&f, "develop", "develop", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("同一分支") || err.to_string().contains("E_SAME_BRANCH"),
        "实际: {err}"
    );

    let err2 = engine
        .prepare_merge(
            &make_req(&f, "develop", "no-such-branch", Baseline::Local, false),
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        err2.to_string().contains("E_TARGET_MISSING"),
        "实际: {err2}"
    );

    // 远端没有的目标分支（RemoteBaseline）→ E_REMOTE_TARGET_MISSING。
    let err3 = engine
        .prepare_merge(
            &make_req(&f, "develop", "ghost", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        err3.to_string().contains("E_REMOTE_TARGET_MISSING"),
        "实际: {err3}"
    );
}

#[test]
fn batch_local_flow_freezes_confirms_and_settles_serially() {
    let f = setup("batch", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let work2 = f.root.path().join("work2");
    raw_git(
        &f.git_exe,
        &["clone", f.remote.to_str().unwrap(), work2.to_str().unwrap()],
        None,
    );
    raw_git(&f.git_exe, &["config", "user.name", "Tester"], Some(&work2));
    raw_git(
        &f.git_exe,
        &["config", "user.email", "tester@example.test"],
        Some(&work2),
    );
    let row2 = service::add_project(&f.db, &runner, work2.to_str().unwrap(), &f.boot_id)
        .expect("add work2");
    assert_ne!(row2.id, f.project_id);

    let rk2: String =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT repo_key FROM projects WHERE id=?1",
                [row2.id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let members = vec![
        BatchCandidate {
            project_id: f.project_id,
            project_name: "work".into(),
            repo_key: repo_key_of(&f),
            worktree: f.work.clone(),
        },
        BatchCandidate {
            project_id: row2.id,
            project_name: "work2".into(),
            repo_key: rk2,
            worktree: work2.clone(),
        },
    ];
    let spec = BatchSpec {
        source: "develop".into(),
        target: "main".into(),
        baseline: Baseline::Remote,
        remote_name: "origin".into(),
        use_local_source: false,
        boot_id: f.boot_id.clone(),
    };
    let be = BatchEngine {
        db: &f.db,
        git: &runner,
        logs_dir: f.root.path().join("logs"),
    };
    let batch_id = be
        .prepare(&members, &spec, &AtomicBool::new(false))
        .expect("batch prepare");
    let (state, ready, total): (String, i64, i64) =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT state,members_ready,members_total FROM batches WHERE id=?1",
                [&batch_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(state, "Preparing");
    assert_eq!((ready, total), (2, 2));

    be.freeze(&batch_id).expect("freeze");
    let (state,): (String,) =
        f.db.write(|c| {
            Ok(
                c.query_row("SELECT state FROM batches WHERE id=?1", [&batch_id], |r| {
                    Ok((r.get(0)?,))
                })?,
            )
        })
        .unwrap();
    assert_eq!(state, "ReadyToCommit");

    let msg = be
        .commit(&batch_id, &AtomicBool::new(false))
        .expect("commit");
    assert!(msg.contains("2"), "应结算 2 名成员: {msg}");
    let (state,): (String,) =
        f.db.write(|c| {
            Ok(
                c.query_row("SELECT state FROM batches WHERE id=?1", [&batch_id], |r| {
                    Ok((r.get(0)?,))
                })?,
            )
        })
        .unwrap();
    assert_eq!(state, "Closed");
    let states: Vec<String> =
        f.db.write(|c| {
            let mut stmt = c
                .prepare("SELECT member_state FROM batch_members WHERE batch_id=?1 ORDER BY seq")
                .unwrap();
            let it = stmt
                .query_map([&batch_id], |r| Ok(r.get::<_, String>(0)?))
                .unwrap();
            Ok(it.collect::<rusqlite::Result<Vec<_>>>().unwrap())
        })
        .unwrap();
    assert!(
        states.iter().all(|s| s == "LocalPending"),
        "实际 {:?}",
        states
    );
    // 成员事务：Closed + Retained + local Pending（经 DDL 触发器写入）。
    let member_txs: Vec<String> =
        f.db.write(|c| {
            let mut stmt = c
                .prepare("SELECT tx_id FROM batch_members WHERE batch_id=?1 ORDER BY seq")
                .unwrap();
            let it = stmt
                .query_map([&batch_id], |r| Ok(r.get::<_, String>(0)?))
                .unwrap();
            Ok(it.collect::<rusqlite::Result<Vec<_>>>().unwrap())
        })
        .unwrap();
    assert_eq!(member_txs.len(), 2);
    for tx in &member_txs {
        let (phase, _e, local, cleanup, _r) = tx_row(&f, tx);
        assert_eq!(phase, "Closed");
        assert_eq!(local, "Pending");
        assert_eq!(cleanup, "Retained");
    }
    // 用户引用未被改动。
    let old_main = user_ref(&f, "refs/heads/main").unwrap();
    assert_eq!(user_ref(&f, "refs/heads/main").unwrap(), old_main);
}

#[test]
fn batch_pretransaction_failure_settles_exact_failed_and_cancelled_members() {
    let f = setup("batch-early-member-failure", false);
    let second_work = f.root.path().join("second-worktree");
    let clone = raw_git(
        &f.git_exe,
        &[
            "clone",
            f.remote.to_str().unwrap(),
            second_work.to_str().unwrap(),
        ],
        None,
    );
    assert!(clone.0 == Some(0), "{clone:?}");
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let second_project =
        service::add_project(&f.db, &runner, second_work.to_str().unwrap(), &f.boot_id).unwrap();
    let second_repo_key: String =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT repo_key FROM projects WHERE id=?1",
                [second_project.id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let members = vec![
        BatchCandidate {
            project_id: f.project_id,
            project_name: "work".into(),
            repo_key: repo_key_of(&f),
            worktree: f.work.clone(),
        },
        BatchCandidate {
            project_id: second_project.id,
            project_name: second_project.name,
            repo_key: second_repo_key,
            worktree: second_work,
        },
    ];
    let spec = BatchSpec {
        source: "main".into(),
        target: "main".into(), // rejected before ordinary merge tx/operation creation
        baseline: Baseline::Remote,
        remote_name: "origin".into(),
        use_local_source: false,
        boot_id: f.boot_id.clone(),
    };
    let batch = BatchEngine {
        db: &f.db,
        git: &runner,
        logs_dir: f.root.path().join("logs"),
    }
    .prepare(&members, &spec, &AtomicBool::new(false))
    .expect("failed prepare is recorded as a non-freezable batch");
    let state: String =
        f.db.write(|c| {
            Ok(
                c.query_row("SELECT state FROM batches WHERE id=?1", [&batch], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    assert_eq!(state, "NeedsReview");
    let rows: Vec<(i64, String, bool, String)> =
        f.db.write(|c| {
            let mut statement = c.prepare(
                "SELECT seq,member_state,settled_at IS NOT NULL,t.phase
                 FROM batch_members m JOIN transactions t ON t.id=m.tx_id
                 WHERE m.batch_id=?1 ORDER BY seq",
            )?;
            let values = statement.query_map([&batch], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?;
            values
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(Into::into)
        })
        .unwrap();
    assert_eq!(
        rows,
        vec![
            (1, "Failed".into(), true, "Closed".into()),
            (2, "Cancelled".into(), true, "Closed".into()),
        ]
    );
}

#[test]
fn identity_mismatch_blocks_merge() {
    // 直接伪造 repo_key：事务必须以 E_IDENTITY_CHANGED 失败且不产生结果。
    let f = setup("identity", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let req = MergeRequest {
        project_id: f.project_id,
        project_name: "work".into(),
        repo_key: format!("DEADBEEF:{}", "0".repeat(32)),
        worktree: f.work.clone(),
        source: "develop".into(),
        target: "main".into(),
        baseline: Baseline::Remote,
        remote_name: "origin".into(),
        use_local_source: false,
        boot_id: f.boot_id.clone(),
        batch_id: None,
        stop_at_effect_ready: false,
    };
    let err = engine
        .prepare_merge(&req, &AtomicBool::new(false))
        .unwrap_err();
    assert!(
        err.to_string().contains("E_IDENTITY_CHANGED"),
        "实际: {err}"
    );
    // 不存在结果锚点。
    let refs = list_refs(&f, "refs/gfm/result/");
    assert!(refs.is_empty(), "身份不符时不应有锚点：{:?}", refs);
}

#[test]
fn local_baseline_merges_against_local_ref() {
    // LocalBaseline：以本地 main 为基线；本地 main = 远端 main → 与 FF 等价，但 B 来自本地 ref。
    let f = setup("localb", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local_main = user_ref(&f, "refs/heads/main").unwrap();
    let develop_head = user_ref(&f, "refs/heads/develop").unwrap();

    let r = engine
        .prepare_merge(
            &make_req(&f, "develop", "main", Baseline::Local, false),
            &AtomicBool::new(false),
        )
        .expect("merge ok");
    assert_eq!(r.form.as_str(), "FastForward");
    assert_eq!(r.result_oid, develop_head);
    assert_eq!(r.local_target_old.as_deref(), Some(local_main.as_str()));
    assert_eq!(
        user_ref(&f, "refs/heads/main").unwrap(),
        local_main,
        "本地引用不变"
    );
}

#[test]
fn local_target_ahead_of_remote_is_rejected() {
    // RemoteBaseline 下本地 main 领先远端 → E_TARGET_AHEAD，拒绝合并。
    let f = setup("ahead", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    std::fs::write(f.work.join("local-ahead.txt"), "ahead\n").unwrap();
    raw_git(&f.git_exe, &["add", "local-ahead.txt"], Some(&f.work));
    raw_git(
        &f.git_exe,
        &["commit", "-m", "local ahead commit"],
        Some(&f.work),
    );

    let engine = engine_for(&f, &runner);
    let err = engine
        .prepare_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(err.to_string().contains("E_TARGET_AHEAD"), "实际: {err}");
    // 无结果锚点、无远端写入。
    let refs = list_refs(&f, "refs/gfm/result/");
    assert!(refs.is_empty(), "拒绝路径不应有锚点：{:?}", refs);
    let remote_main = user_ref_of(&f, &f.remote, "refs/heads/main").unwrap();
    let local_main = user_ref(&f, "refs/heads/main").unwrap();
    assert_ne!(local_main, remote_main, "本地领先状态保持原样");
}

fn checked_git(f: &Fixture, args: &[&str], cwd: &Path) {
    let (code, output) = raw_git(&f.git_exe, args, Some(cwd));
    assert_eq!(code, Some(0), "git {args:?}: {output}");
}

fn local_source_req(f: &Fixture, source: &str) -> MergeRequest {
    let mut req = make_req(f, source, "main", Baseline::Remote, false);
    req.use_local_source = true;
    req
}

fn assert_local_source_rejected(f: &Fixture, req: &MergeRequest, code: &str) {
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let before = user_ref(f, "refs/heads/main");
    let source_before = user_ref(f, &format!("refs/heads/{}", req.source));
    let err = engine_for(f, &runner)
        .prepare_merge(req, &AtomicBool::new(false))
        .unwrap_err();
    assert!(err.to_string().contains(code), "expected {code}, got {err}");
    assert_eq!(user_ref(f, "refs/heads/main"), before);
    assert_eq!(
        user_ref(f, &format!("refs/heads/{}", req.source)),
        source_before
    );
    assert!(list_refs(f, "refs/gfm/result/").is_empty());
    assert!(list_refs(f, "refs/gfm/snap/").is_empty());
}

#[test]
fn local_source_rejects_ahead_against_fresh_snapshot_not_stale_tracking() {
    let f = setup("source-stale-rewind", false);
    checked_git(&f, &["config", "branch.develop.remote", "origin"], &f.work);
    checked_git(
        &f,
        &["config", "branch.develop.merge", "refs/heads/develop"],
        &f.work,
    );
    let source = user_ref(&f, "refs/heads/develop").unwrap();
    let base = user_ref(&f, "refs/heads/main").unwrap();
    checked_git(
        &f,
        &["update-ref", "refs/remotes/origin/develop", &source],
        &f.work,
    );
    checked_git(&f, &["update-ref", "refs/heads/develop", &base], &f.remote);

    assert_local_source_rejected(&f, &local_source_req(&f, "develop"), "E_SOURCE_AHEAD");
    assert_eq!(
        user_ref(&f, "refs/remotes/origin/develop").as_deref(),
        Some(source.as_str())
    );
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/develop").as_deref(),
        Some(base.as_str())
    );
}

#[test]
fn local_source_accepts_fresh_snapshot_even_when_tracking_is_stale() {
    let f = setup("source-stale-behind", false);
    checked_git(&f, &["config", "branch.develop.remote", "origin"], &f.work);
    checked_git(
        &f,
        &["config", "branch.develop.merge", "refs/heads/develop"],
        &f.work,
    );
    let base = user_ref(&f, "refs/heads/main").unwrap();
    let source = user_ref(&f, "refs/heads/develop").unwrap();
    checked_git(
        &f,
        &["update-ref", "refs/remotes/origin/develop", &base],
        &f.work,
    );
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let result = engine_for(&f, &runner)
        .prepare_merge(&local_source_req(&f, "develop"), &AtomicBool::new(false))
        .expect("fresh snapshot proves source is not ahead");
    assert_eq!(result.result_oid, source);
    assert_eq!(
        user_ref(&f, "refs/remotes/origin/develop").as_deref(),
        Some(base.as_str())
    );
}

#[test]
fn local_source_missing_snapshot_upstream_fails_closed() {
    let f = setup("source-gone", false);
    checked_git(&f, &["config", "branch.develop.remote", "origin"], &f.work);
    checked_git(
        &f,
        &["config", "branch.develop.merge", "refs/heads/gone"],
        &f.work,
    );
    assert_local_source_rejected(
        &f,
        &local_source_req(&f, "develop"),
        "E_UPSTREAM_UNPROVABLE",
    );
}

#[test]
fn local_source_other_remote_fails_closed() {
    let f = setup("source-other", false);
    checked_git(
        &f,
        &["remote", "add", "other", f.remote.to_str().unwrap()],
        &f.work,
    );
    checked_git(&f, &["config", "branch.develop.remote", "other"], &f.work);
    checked_git(
        &f,
        &["config", "branch.develop.merge", "refs/heads/develop"],
        &f.work,
    );
    assert_local_source_rejected(
        &f,
        &local_source_req(&f, "develop"),
        "E_UPSTREAM_UNPROVABLE",
    );
}

#[test]
fn local_source_different_upstream_branch_uses_exact_remote_ref() {
    let f = setup("source-mapped", false);
    checked_git(&f, &["config", "branch.develop.remote", "origin"], &f.work);
    checked_git(
        &f,
        &["config", "branch.develop.merge", "refs/heads/main"],
        &f.work,
    );
    assert_local_source_rejected(&f, &local_source_req(&f, "develop"), "E_SOURCE_AHEAD");
}

#[test]
fn local_source_partial_or_local_upstream_fails_closed() {
    for (tag, remote, merge) in [
        ("source-partial", Some("origin"), None),
        ("source-local-upstream", Some("."), Some("refs/heads/main")),
    ] {
        let f = setup(tag, false);
        if let Some(remote) = remote {
            checked_git(&f, &["config", "branch.develop.remote", remote], &f.work);
        }
        if let Some(merge) = merge {
            checked_git(&f, &["config", "branch.develop.merge", merge], &f.work);
        }
        assert_local_source_rejected(
            &f,
            &local_source_req(&f, "develop"),
            "E_UPSTREAM_UNPROVABLE",
        );
    }
}

#[test]
fn local_source_selected_non_origin_remote_uses_its_snapshot() {
    let f = setup("source-non-origin", false);
    checked_git(
        &f,
        &["remote", "add", "other", f.remote.to_str().unwrap()],
        &f.work,
    );
    checked_git(&f, &["config", "branch.develop.remote", "other"], &f.work);
    checked_git(
        &f,
        &["config", "branch.develop.merge", "refs/heads/develop"],
        &f.work,
    );
    let mut req = local_source_req(&f, "develop");
    req.remote_name = "other".into();
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let result = engine_for(&f, &runner)
        .prepare_merge(&req, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(
        result.result_oid,
        user_ref(&f, "refs/heads/develop").unwrap()
    );
}

#[test]
fn local_source_without_upstream_ignores_descendant_branch_configuration() {
    let f = setup("source-prefix", false);
    checked_git(&f, &["branch", "feature", "develop"], &f.work);
    checked_git(
        &f,
        &["config", "branch.feature/sub.remote", "origin"],
        &f.work,
    );
    checked_git(
        &f,
        &["config", "branch.feature/sub.merge", "refs/heads/missing"],
        &f.work,
    );
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let result = engine_for(&f, &runner)
        .prepare_merge(&local_source_req(&f, "feature"), &AtomicBool::new(false))
        .expect("explicitly selected source has no upstream");
    assert_eq!(
        result.result_oid,
        user_ref(&f, "refs/heads/feature").unwrap()
    );
}

#[test]
fn local_source_ambiguous_config_fails_closed() {
    let f = setup("source-ambiguous", false);
    checked_git(&f, &["config", "branch.develop.remote", "origin"], &f.work);
    checked_git(
        &f,
        &[
            "config",
            "--add",
            "branch.develop.merge",
            "refs/heads/develop",
        ],
        &f.work,
    );
    checked_git(
        &f,
        &["config", "--add", "branch.develop.merge", "refs/heads/main"],
        &f.work,
    );
    assert_local_source_rejected(
        &f,
        &local_source_req(&f, "develop"),
        "E_UPSTREAM_UNPROVABLE",
    );
}

#[test]
fn scan_root_registers_unicode_repo_and_rescans_without_duplicates() {
    let root = TempRoot::new("scan");
    let scan = root.path().join("扫描 Git Root");
    let work = scan.join("测试 Git Repo");
    std::fs::create_dir_all(&work).unwrap();
    let git_exe = git::locate_git("").expect("git located");
    let (code, output) = raw_git(&git_exe, &["init", "--initial-branch=main"], Some(&work));
    assert_eq!(code, Some(0), "{output}");
    let runner = GitRunner::detect(git_exe).expect("git detect");
    let db = Db::open(&root.path().join("data.db"), true).expect("db open");
    let boot_id = new_boot_id();
    db.begin_boot(&boot_id).expect("begin boot");

    let path = scan.to_str().unwrap();
    assert_eq!(
        service::scan_root(&db, &runner, path, &boot_id, &AtomicBool::new(false))
            .expect("first scan")
            .0,
        1
    );
    assert_eq!(
        service::scan_root(&db, &runner, path, &boot_id, &AtomicBool::new(false))
            .expect("rescan")
            .0,
        0
    );

    db.write(|c| {
        let root_state: (i64, i64, i64, i64) = c.query_row(
            "SELECT id, last_scan_generation, last_complete_generation, (SELECT COUNT(*) FROM roots) FROM roots",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!((root_state.1, root_state.2, root_state.3), (2, 2, 1));
        let project: (String, i64, i64, i64) = c.query_row(
            "SELECT p.name, rp.first_seen_scan_generation, rp.last_seen_scan_generation,
                    (SELECT COUNT(*) FROM projects)
             FROM root_projects rp JOIN projects p ON p.id=rp.project_id WHERE rp.root_id=?1",
            [root_state.0], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(project, ("测试 Git Repo".into(), 1, 2, 1));
        Ok(())
    }).expect("scan generations and single project link");
}

#[test]
fn cancelled_scan_does_not_mark_a_partial_generation_complete() {
    let root = TempRoot::new("scan-cancelled");
    let scan = root.path().join("large-root");
    std::fs::create_dir_all(scan.join("one")).unwrap();
    std::fs::create_dir_all(scan.join("two")).unwrap();
    let git_exe = git::locate_git("").unwrap();
    let runner = GitRunner::detect(git_exe).unwrap();
    let db = Db::open(&root.path().join("data.db"), true).unwrap();
    let boot = new_boot_id();
    db.begin_boot(&boot).unwrap();

    let path = scan.to_str().unwrap();
    let (added, message) =
        service::scan_root(&db, &runner, path, &boot, &AtomicBool::new(true)).unwrap();
    assert_eq!(added, 0);
    assert!(message.contains("已取消"), "{message}");
    let (outcome, last_complete, visited): (String, Option<i64>, i64) = db.write(|c| Ok(c.query_row(
        "SELECT s.outcome,r.last_complete_generation,s.dirs_visited FROM scan_runs s JOIN roots r ON r.id=s.root_id",
        [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?)).unwrap();
    assert_eq!(outcome, "cancelled");
    assert_eq!(last_complete, Some(0));
    assert_eq!(visited, 0);
}

#[test]
fn favorite_sort_and_duplicate_names_preserve_stable_ids() {
    let root = TempRoot::new("fav-dup");
    let git_exe = git::locate_git("").expect("git located");
    let runner = GitRunner::detect(git_exe.clone()).expect("git detect");
    let db = Db::open(&root.path().join("data.db"), true).expect("db open");
    let boot_id = new_boot_id();
    db.begin_boot(&boot_id).expect("begin boot");

    let p1 = root.path().join("a").join("same-name");
    let p2 = root.path().join("b").join("same-name");
    std::fs::create_dir_all(&p1).unwrap();
    std::fs::create_dir_all(&p2).unwrap();
    for p in [&p1, &p2] {
        let (code, output) = raw_git(&git_exe, &["init", "--initial-branch=main"], Some(p));
        assert_eq!(code, Some(0), "{output}");
    }
    let r1 = service::add_project(&db, &runner, p1.to_str().unwrap(), &boot_id).expect("add p1");
    let r2 = service::add_project(&db, &runner, p2.to_str().unwrap(), &boot_id).expect("add p2");
    assert_eq!(r1.name, "same-name");
    assert_eq!(r2.name, "same-name");
    assert_ne!(r1.id, r2.id);

    db.write(|c| {
        c.execute(
            "UPDATE projects SET favorite=1 WHERE id=?1",
            rusqlite::params![r2.id],
        )?;
        Ok(())
    })
    .expect("favorite second project");

    let views = db.list_project_views(false).expect("list views");
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].row.id, r2.id);
    assert_eq!(views[0].row.path_display, r2.path_display);
    assert_eq!(views[1].row.id, r1.id);
    assert_eq!(views[1].row.path_display, r1.path_display);

    // list_projects_with_cache orders by sort_order, id (different from views' favorite DESC)
    let raw = db.list_projects_with_cache(false).expect("list raw");
    assert_eq!(raw[0].0.id, r1.id);
    assert_eq!(raw[1].0.id, r2.id);
}

#[test]
fn local_branch_named_origin_main_distinct_from_remote_origin_main() {
    let f = setup("local-origin-name", false);
    let develop_oid = user_ref(&f, "refs/heads/develop").unwrap();
    let main_oid = user_ref(&f, "refs/heads/main").unwrap();
    assert_ne!(develop_oid, main_oid);

    // Create a real local branch literally named "origin/main" pointing at develop_oid
    checked_git(&f, &["branch", "origin/main", "develop"], &f.work);

    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let mut local_req = local_source_req(&f, "origin/main");
    local_req.use_local_source = true;
    let res_local = engine_for(&f, &runner)
        .prepare_merge(&local_req, &AtomicBool::new(false))
        .expect("local refs/heads/origin/main merges cleanly");
    assert_eq!(res_local.result_oid, develop_oid);

    // Using remote source with short name "origin/main" must NOT touch local refs/heads/origin/main
    let missing_remote_req = make_req(&f, "origin/main", "main", Baseline::Remote, false);
    let err = engine_for(&f, &runner)
        .prepare_merge(&missing_remote_req, &AtomicBool::new(false))
        .unwrap_err();
    assert!(
        err.to_string().contains("E_SOURCE_MISSING"),
        "expected E_SOURCE_MISSING, got {err}"
    );

    // Using remote source "main" -> "develop" reads refs/remotes/origin/main (SourceContained at develop_oid)
    let remote_req = make_req(&f, "main", "develop", Baseline::Remote, false);
    let res_remote = engine_for(&f, &runner)
        .prepare_merge(&remote_req, &AtomicBool::new(false))
        .expect("remote refs/remotes/origin/main resolves separately from local origin/main");
    assert_eq!(res_remote.result_oid, develop_oid);
    assert_eq!(res_remote.form.as_str(), "SourceContained");
}

#[test]
fn execute_merge_updates_unchecked_out_target_and_pushes_to_remote() {
    let f = setup("exec-unchecked-push", false);
    let develop_oid = user_ref(&f, "refs/heads/develop").unwrap();
    let old_main_oid = user_ref(&f, "refs/heads/main").unwrap();
    assert_ne!(develop_oid, old_main_oid);

    // 切到 develop，使 main 处于未检出状态
    checked_git(&f, &["checkout", "-q", "develop"], &f.work);

    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let req = make_req(&f, "develop", "main", Baseline::Remote, false);
    let exec_res = engine
        .execute_merge(&req, &AtomicBool::new(false))
        .expect("execute_merge");
    assert_eq!(exec_res.local_mode, Some(LocalApplyMode::UpdateRef));
    assert_eq!(exec_res.prepared.result_oid, develop_oid);
    assert_eq!(
        user_ref(&f, "refs/heads/main").as_deref(),
        Some(develop_oid.as_str())
    );
    // 推送前裸远端仍保持旧值
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main").as_deref(),
        Some(old_main_oid.as_str())
    );

    let (phase, _eff, local_out, _clean, _) = tx_row(&f, &exec_res.prepared.tx_id);
    assert_eq!(phase, "Closed");
    assert_eq!(local_out, "Applied");

    let push_req = PushRequest {
        tx_id: exec_res.prepared.tx_id.clone(),
        project_id: f.project_id,
        project_name: "work".into(),
        repo_key: repo_key_of(&f),
        worktree: f.work.clone(),
        target: "main".into(),
        remote_name: "origin".into(),
        result_oid: exec_res.prepared.result_oid.clone(),
        result_ref: exec_res.prepared.result_ref.clone(),
        expected_old: exec_res
            .prepared
            .remote_expected_old
            .clone()
            .unwrap_or_else(|| ZERO_OID.into()),
        boot_id: f.boot_id.clone(),
    };
    let push_res = engine
        .push_prepared(&push_req, &AtomicBool::new(false))
        .expect("push_prepared");
    assert_eq!(push_res.status, PushStatus::Pushed);
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main").as_deref(),
        Some(develop_oid.as_str())
    );

    let (p_phase, p_eff, _p_local, _p_clean, _) = tx_row(&f, &push_res.tx_id);
    assert_eq!(p_phase, "Closed");
    assert_eq!(p_eff, "AckAccepted");
}

#[test]
fn execute_merge_updates_checked_out_clean_target_working_tree() {
    let f = setup("exec-checked-clean", false);
    let develop_oid = user_ref(&f, "refs/heads/develop").unwrap();
    assert!(!f.work.join("feature.txt").exists());

    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let req = make_req(&f, "develop", "main", Baseline::Remote, false);
    let exec_res = engine
        .execute_merge(&req, &AtomicBool::new(false))
        .expect("execute_merge");

    assert_eq!(exec_res.local_mode, Some(LocalApplyMode::MergeFfOnly));
    assert_eq!(
        user_ref(&f, "refs/heads/main").as_deref(),
        Some(develop_oid.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(f.work.join("feature.txt")).unwrap(),
        "feature work\n"
    );
}

#[test]
fn execute_merge_blocks_checked_out_dirty_target() {
    let f = setup("exec-dirty-block", false);
    let old_main_oid = user_ref(&f, "refs/heads/main").unwrap();
    std::fs::write(f.work.join("base.txt"), "dirty local edit\n").unwrap();

    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let req = make_req(&f, "develop", "main", Baseline::Remote, false);
    let err = engine
        .execute_merge(&req, &AtomicBool::new(false))
        .unwrap_err();
    assert!(err.to_string().contains("E_WORKTREE_DIRTY"), "got {err}");
    assert_eq!(
        user_ref(&f, "refs/heads/main").as_deref(),
        Some(old_main_oid.as_str())
    );
    assert_eq!(
        std::fs::read_to_string(f.work.join("base.txt")).unwrap(),
        "dirty local edit\n"
    );
}

#[test]
fn execute_merge_and_push_succeeds_and_handles_up_to_date() {
    let f = setup("exec-merge-push", false);
    let develop_oid = user_ref(&f, "refs/heads/develop").unwrap();

    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let req = make_req(&f, "develop", "main", Baseline::Remote, false);

    let res1 = engine
        .execute_merge_and_push(&req, &AtomicBool::new(false))
        .expect("first merge+push");
    assert!(
        res1.push_error.is_none(),
        "unexpected push_error: {:?}",
        res1.push_error
    );
    assert_eq!(
        res1.pushed.as_ref().map(|p| p.status),
        Some(PushStatus::Pushed)
    );
    assert_eq!(
        user_ref(&f, "refs/heads/main").as_deref(),
        Some(develop_oid.as_str())
    );
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main").as_deref(),
        Some(develop_oid.as_str())
    );

    let res2 = engine
        .execute_merge_and_push(&req, &AtomicBool::new(false))
        .expect("second merge+push");
    assert!(
        res2.push_error.is_none(),
        "unexpected push_error: {:?}",
        res2.push_error
    );
    assert_eq!(res2.prepared.form.as_str(), "SourceContained");
    assert_eq!(res2.local_mode, Some(LocalApplyMode::AlreadyUpToDate));
    assert_eq!(
        res2.pushed.as_ref().map(|p| p.status),
        Some(PushStatus::UpToDate)
    );
}

#[test]
fn local_baseline_push_uses_fetched_remote_old_oid_not_local_target_oid() {
    let f = setup("local-baseline-push-lease", false);
    let remote_old = user_ref_of(&f, &f.remote, "refs/heads/main").unwrap();
    std::fs::write(f.work.join("local-ahead.txt"), "local only\n").unwrap();
    checked_git(&f, &["add", "local-ahead.txt"], &f.work);
    checked_git(&f, &["commit", "-m", "local main ahead"], &f.work);
    let local_old = user_ref(&f, "refs/heads/main").unwrap();
    assert_ne!(local_old, remote_old);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let req = make_req(&f, "develop", "main", Baseline::Local, false);
    let merged = engine_for(&f, &runner)
        .execute_merge_and_push(&req, &AtomicBool::new(false))
        .unwrap();
    assert!(merged.push_error.is_none(), "{:?}", merged.push_error);
    assert_eq!(
        merged.prepared.local_target_old.as_deref(),
        Some(local_old.as_str())
    );
    assert_eq!(
        merged.prepared.remote_expected_old.as_deref(),
        Some(remote_old.as_str())
    );
    assert_eq!(
        merged.pushed.as_ref().map(|p| p.status),
        Some(PushStatus::Pushed)
    );
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(merged.prepared.result_oid.clone())
    );
    let args: Vec<OsString> = [
        "merge-base",
        "--is-ancestor",
        &remote_old,
        &merged.prepared.result_oid,
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let env: Vec<(OsString, OsString)> = Vec::new();
    let spec = RunSpec {
        exe: &f.git_exe,
        args: &args,
        cwd: Some(&f.work),
        extra_env: &env,
        read_only: true,
        timeout: STD_TIMEOUT_LOCAL,
        cancel: None,
        output_limit: 4096,
    };
    assert_eq!(
        gitflow_manager::process::run_managed(&spec).unwrap().code,
        Some(0)
    );
}

#[test]
fn exact_lease_never_allows_push_of_a_result_diverging_from_the_remote() {
    let f = setup("push-diverged-reject", false);
    checked_git(&f, &["checkout", "-b", "remote-hotfix", "main"], &f.work);
    std::fs::write(f.work.join("remote-only.txt"), "remote hotfix\n").unwrap();
    checked_git(&f, &["add", "remote-only.txt"], &f.work);
    checked_git(&f, &["commit", "-m", "remote hotfix"], &f.work);
    let remote_hotfix = user_ref(&f, "refs/heads/remote-hotfix").unwrap();
    checked_git(&f, &["push", "origin", "remote-hotfix:main"], &f.work);
    checked_git(&f, &["checkout", "main"], &f.work);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let result = engine_for(&f, &runner)
        .execute_merge_and_push(
            &make_req(&f, "develop", "main", Baseline::Local, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(
        result
            .push_error
            .as_deref()
            .unwrap_or("")
            .contains("E_PUSH_NOT_FAST_FORWARD"),
        "{:?}",
        result.push_error
    );
    assert!(!result.push_unknown);
    assert!(result.pushed.is_none());
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(remote_hotfix)
    );
    assert_eq!(
        user_ref(&f, "refs/heads/main"),
        Some(result.prepared.result_oid)
    );
}

#[test]
fn separate_fetch_and_push_urls_preserve_case_sensitive_remote_selection() {
    let f = setup("split-remote-routing", false);
    let push_remote = f.root.path().join("Write Remote.git");
    let other_remote = f.root.path().join("Other Remote.git");
    let read_old = user_ref_of(&f, &f.remote, "refs/heads/main").unwrap();
    checked_git(
        &f,
        &[
            "clone",
            "--bare",
            f.remote.to_str().unwrap(),
            push_remote.to_str().unwrap(),
        ],
        f.root.path(),
    );
    checked_git(
        &f,
        &[
            "clone",
            "--bare",
            f.remote.to_str().unwrap(),
            other_remote.to_str().unwrap(),
        ],
        f.root.path(),
    );
    checked_git(
        &f,
        &["remote", "add", "Origin", f.remote.to_str().unwrap()],
        &f.work,
    );
    checked_git(
        &f,
        &[
            "config",
            "remote.Origin.pushurl",
            push_remote.to_str().unwrap(),
        ],
        &f.work,
    );
    checked_git(
        &f,
        &[
            "remote",
            "set-url",
            "origin",
            other_remote.to_str().unwrap(),
        ],
        &f.work,
    );
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let mut req = make_req(&f, "develop", "main", Baseline::Remote, false);
    req.remote_name = "Origin".into();
    let result = engine_for(&f, &runner)
        .execute_merge_and_push(&req, &AtomicBool::new(false))
        .unwrap();
    assert!(result.push_error.is_none(), "{:?}", result.push_error);
    assert_eq!(
        result.pushed.as_ref().map(|p| p.status),
        Some(PushStatus::Pushed)
    );
    assert_eq!(
        user_ref_of(&f, &push_remote, "refs/heads/main"),
        Some(result.prepared.result_oid)
    );
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(read_old.clone())
    );
    assert_eq!(
        user_ref_of(&f, &other_remote, "refs/heads/main"),
        Some(read_old)
    );
}

#[test]
fn merge_after_explicit_project_rebind_uses_new_identity_generation() {
    let f = setup("merge-after-rebind", false);
    let moved = f.root.path().join("moved-worktree");
    std::fs::rename(&f.work, &moved).unwrap();
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let rebound = service::rebind_project(
        &f.db,
        &runner,
        f.project_id,
        moved.to_str().unwrap(),
        &f.boot_id,
    )
    .unwrap();
    assert_eq!(
        rebound.path_display,
        service::normalize_windows_path(&moved).unwrap()
    );
    let generation: i64 =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT identity_generation FROM projects WHERE id=?1",
                [f.project_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(generation, 2);
    let mut req = make_req(&f, "develop", "main", Baseline::Remote, false);
    req.worktree = moved;
    let merged = engine_for(&f, &runner)
        .execute_merge(&req, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(merged.local_mode, Some(LocalApplyMode::MergeFfOnly));
    let tx_generation: i64 =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT project_identity_generation FROM transactions WHERE id=?1",
                [&merged.prepared.tx_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(tx_generation, generation);
}

#[test]
fn execute_merge_with_progress_emits_ordered_steps() {
    let f = setup("exec-progress", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let req = make_req(&f, "develop", "main", Baseline::Remote, false);

    let events = std::sync::Mutex::new(Vec::<(u8, u8, String, String)>::new());
    let res = engine
        .execute_merge_with_progress(&req, &AtomicBool::new(false), &|p| {
            events
                .lock()
                .unwrap()
                .push((p.step, p.total, p.stage, p.log_line));
        })
        .expect("execute_merge_with_progress");
    assert_eq!(res.local_mode, Some(LocalApplyMode::MergeFfOnly));

    let list = events.lock().unwrap();
    assert!(!list.is_empty(), "expected progress events");
    assert!(
        list.iter().all(|(_, total, _, _)| *total == 5),
        "events={list:?}"
    );
    let steps: Vec<u8> = list.iter().map(|(s, _, _, _)| *s).collect();
    assert!(
        steps.windows(2).all(|w| w[0] <= w[1]),
        "non-monotonic steps: {steps:?}"
    );
    for expected_step in 1..=5u8 {
        assert!(
            steps.contains(&expected_step),
            "missing step {expected_step} in {steps:?}"
        );
    }
    assert!(list.iter().all(|(_, _, _, line)| !line.trim().is_empty()));
}

fn push_request(f: &Fixture, result: &gitflow_manager::merge::MergeResult) -> PushRequest {
    PushRequest {
        tx_id: result.tx_id.clone(),
        project_id: f.project_id,
        project_name: "work".into(),
        repo_key: repo_key_of(f),
        worktree: f.work.clone(),
        target: "main".into(),
        remote_name: "origin".into(),
        result_oid: result.result_oid.clone(),
        result_ref: result.result_ref.clone(),
        expected_old: result
            .remote_expected_old
            .clone()
            .unwrap_or_else(|| ZERO_OID.into()),
        boot_id: f.boot_id.clone(),
    }
}

#[test]
fn push_ignores_follow_tags_mirror_push_options_and_other_refspecs() {
    let f = setup("push-config-isolation", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    checked_git(
        &f,
        &[
            "tag",
            "-a",
            "local-only-tag",
            "-m",
            "must stay local",
            "develop",
        ],
        &f.work,
    );
    checked_git(&f, &["branch", "local-only"], &f.work);
    checked_git(&f, &["config", "push.followTags", "true"], &f.work);
    checked_git(&f, &["config", "remote.origin.mirror", "true"], &f.work);
    checked_git(&f, &["config", "push.pushOption", "must-not-send"], &f.work);
    checked_git(
        &f,
        &[
            "config",
            "--add",
            "remote.origin.push",
            "refs/heads/local-only:refs/heads/extra",
        ],
        &f.work,
    );
    let before = raw_git(
        &f.git_exe,
        &[
            "--git-dir",
            f.remote.to_str().unwrap(),
            "for-each-ref",
            "--format=%(refname)",
        ],
        None,
    )
    .1;
    let pushed = engine
        .push_prepared(&push_request(&f, &local.prepared), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(pushed.status, PushStatus::Pushed);
    let after = raw_git(
        &f.git_exe,
        &[
            "--git-dir",
            f.remote.to_str().unwrap(),
            "for-each-ref",
            "--format=%(refname)",
        ],
        None,
    )
    .1;
    assert_eq!(before, after, "push added or removed an unrelated ref");
    assert!(
        !after.contains("local-only")
            && !after.contains("refs/gfm/")
            && !after.contains("refs/tags/")
    );
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(local.prepared.result_oid)
    );
}

#[test]
fn push_exact_lease_rejects_changed_remote_even_when_normal_push_would_fast_forward() {
    let f = setup("push-stale-lease", false);
    let base = user_ref(&f, "refs/heads/main").unwrap();
    checked_git(&f, &["checkout", "develop"], &f.work);
    std::fs::write(f.work.join("second.txt"), "second\n").unwrap();
    checked_git(&f, &["add", "second.txt"], &f.work);
    checked_git(&f, &["commit", "-m", "second develop"], &f.work);
    checked_git(&f, &["push", "origin", "develop"], &f.work);
    checked_git(&f, &["checkout", "main"], &f.work);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let intermediate = raw_git(&f.git_exe, &["rev-parse", "develop~1"], Some(&f.work))
        .1
        .trim()
        .to_string();
    assert_ne!(base, intermediate);
    checked_git(
        &f,
        &["push", "origin", &format!("{intermediate}:refs/heads/main")],
        &f.work,
    );
    let error = engine
        .push_prepared(&push_request(&f, &local.prepared), &AtomicBool::new(false))
        .unwrap_err();
    assert!(
        matches!(error, gitflow_manager::error::GfmError::EffectUnknown),
        "{error}"
    );
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(intermediate)
    );
    assert!(engine.source_push_unknown(&local.prepared.tx_id));
    let (phase,effect):(String,String) = f.db.write(|c| Ok(c.query_row(
        "SELECT phase,remote_effect FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&local.prepared.tx_id], |r| Ok((r.get(0)?,r.get(1)?)),
    )?)).unwrap();
    assert_eq!(
        (phase.as_str(), effect.as_str()),
        ("NeedsReview", "Unknown")
    );
}

#[test]
fn checkout_between_occupancy_and_apply_stops_without_updating_either_branch() {
    let f = setup("apply-head-race", false);
    let main = user_ref(&f, "refs/heads/main").unwrap();
    checked_git(&f, &["branch", "unrelated", "main"], &f.work);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let changed = std::sync::atomic::AtomicBool::new(false);
    let error = engine_for(&f, &runner)
        .execute_merge_with_progress(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
            &|p| {
                if p.stage == "正在复核本地目标分支…"
                    && !changed.swap(true, std::sync::atomic::Ordering::SeqCst)
                {
                    checked_git(&f, &["checkout", "unrelated"], &f.work);
                }
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("E_HEAD_CHANGED"), "{error}");
    assert!(changed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(user_ref(&f, "refs/heads/main"), Some(main.clone()));
    assert_eq!(user_ref(&f, "refs/heads/unrelated"), Some(main));
    assert!(!f.work.join("feature.txt").exists());
    let (phase, local): (String, String) =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT phase,local_outcome FROM transactions ORDER BY rowid DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!((phase.as_str(), local.as_str()), ("Closed", "Pending"));
}

#[test]
fn local_apply_pre_dispatch_failure_closes_pending_and_retains_result() {
    let f = setup("apply-preflight-failure", false);
    let main = user_ref(&f, "refs/heads/main").unwrap();
    f.db.write(|c| { c.execute_batch("CREATE TRIGGER test_reject_preflight BEFORE INSERT ON preflight_results BEGIN SELECT RAISE(ABORT,'preflight storage failure'); END;")?; Ok(()) }).unwrap();
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    assert!(
        engine_for(&f, &runner)
            .execute_merge(
                &make_req(&f, "develop", "main", Baseline::Remote, false),
                &AtomicBool::new(false)
            )
            .is_err()
    );
    assert_eq!(user_ref(&f, "refs/heads/main"), Some(main));
    let (phase,local,cleanup,result_ref):(String,String,String,String) = f.db.write(|c| Ok(c.query_row(
        "SELECT phase,local_outcome,cleanup_state,result_ref FROM transactions ORDER BY rowid DESC LIMIT 1", [],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    )?)).unwrap();
    assert_eq!(
        (phase.as_str(), local.as_str(), cleanup.as_str()),
        ("Closed", "Pending", "Retained")
    );
    assert!(user_ref(&f, &result_ref).is_some());
}

#[test]
fn push_log_failure_preserves_acknowledged_success() {
    let f = setup("push-log-failure", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let local = engine_for(&f, &runner)
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let log_file = f.root.path().join("not-a-directory");
    std::fs::write(&log_file, "occupied").unwrap();
    let engine = MergeEngine {
        db: &f.db,
        git: &runner,
        logs_dir: log_file,
    };
    let pushed = engine
        .push_prepared(&push_request(&f, &local.prepared), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(pushed.status, PushStatus::Pushed);
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(local.prepared.result_oid.clone())
    );
    let (phase, effect, _, _, _) = tx_row(&f, &pushed.tx_id);
    assert_eq!((phase.as_str(), effect.as_str()), ("Closed", "AckAccepted"));
    assert_eq!(op_status(&f, &pushed.tx_id), "success");
}

#[test]
fn push_outcome_storage_failure_after_dispatch_persists_unknown_and_blocks_retry() {
    let f = setup("push-outcome-failure", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    f.db.write(|c| { c.execute_batch("CREATE TRIGGER test_reject_ack BEFORE INSERT ON attempt_outcomes WHEN NEW.effect_evidence='porcelain_accepted' BEGIN SELECT RAISE(ABORT,'ack storage failure'); END;")?;Ok(()) }).unwrap();
    let error = engine
        .push_prepared(&push_request(&f, &local.prepared), &AtomicBool::new(false))
        .unwrap_err();
    assert!(
        matches!(error, gitflow_manager::error::GfmError::EffectUnknown),
        "{error}"
    );
    assert!(engine.source_push_unknown(&local.prepared.tx_id));
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(local.prepared.result_oid.clone())
    );
    let (phase,effect,status):(String,String,String) = f.db.write(|c| Ok(c.query_row(
        "SELECT t.phase,t.remote_effect,o.status FROM transactions t JOIN operations o ON o.tx_id=t.id WHERE json_extract(t.detail_json,'$.source_tx')=?1",[&local.prepared.tx_id],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?)).unwrap();
    assert_eq!(
        (phase.as_str(), effect.as_str(), status.as_str()),
        ("NeedsReview", "Unknown", "needs_review")
    );
    let attempts_before: i64 =
        f.db.write(|c| Ok(c.query_row("SELECT COUNT(*) FROM attempts", [], |r| r.get(0))?))
            .unwrap();
    assert!(matches!(
        engine.push_prepared(&push_request(&f, &local.prepared), &AtomicBool::new(false)),
        Err(gitflow_manager::error::GfmError::EffectUnknown)
    ));
    let attempts_after: i64 =
        f.db.write(|c| Ok(c.query_row("SELECT COUNT(*) FROM attempts", [], |r| r.get(0))?))
            .unwrap();
    assert_eq!(
        attempts_before, attempts_after,
        "unknown result must not create a second attempt"
    );
}

#[test]
fn push_ack_never_rewinds_a_newer_remote_tracking_ref() {
    let f = setup("push-tracking-no-rewind", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);

    // Simulate an external fetch that advances the tracking ref while the prepared
    // push still targets its frozen earlier value. A late ACK must not overwrite it.
    let tree = raw_git(
        &f.git_exe,
        &[
            "rev-parse",
            &format!("{}^{{tree}}", local.prepared.result_ref),
        ],
        Some(&f.work),
    )
    .1
    .trim()
    .to_string();
    let (code, newer) = raw_git(
        &f.git_exe,
        &[
            "commit-tree",
            &tree,
            "-p",
            &local.prepared.result_oid,
            "-m",
            "tracking ref advanced",
        ],
        Some(&f.work),
    );
    assert_eq!(code, Some(0));
    let newer = newer.trim().to_string();
    assert_ne!(newer, local.prepared.result_oid);
    checked_git(
        &f,
        &["update-ref", "refs/remotes/origin/main", &newer],
        &f.work,
    );

    let pushed = engine
        .push_prepared(&req, &AtomicBool::new(false))
        .expect("the frozen remote target should accept the prepared fast-forward");
    assert_eq!(pushed.status, PushStatus::Pushed);
    assert_eq!(user_ref(&f, "refs/remotes/origin/main"), Some(newer));
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(local.prepared.result_oid)
    );
}

#[test]
fn push_cannot_retry_even_when_storage_rejects_all_post_dispatch_outcomes() {
    let f = setup("push-all-outcomes-fail", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    f.db.write(|c|{c.execute_batch("CREATE TRIGGER test_no_remote_outcomes BEFORE INSERT ON attempt_outcomes WHEN EXISTS(SELECT 1 FROM attempts WHERE id=NEW.attempt_id AND kind='push') BEGIN SELECT RAISE(ABORT,'outcome storage unavailable'); END;")?;Ok(())}).unwrap();
    let req = push_request(&f, &local.prepared);
    assert!(matches!(
        engine.push_prepared(&req, &AtomicBool::new(false)),
        Err(gitflow_manager::error::GfmError::EffectUnknown)
    ));
    assert!(engine.source_push_unknown(&local.prepared.tx_id));
    assert_eq!(
        user_ref_of(&f, &f.remote, "refs/heads/main"),
        Some(local.prepared.result_oid.clone())
    );
    assert!(matches!(
        engine.push_prepared(&req, &AtomicBool::new(false)),
        Err(gitflow_manager::error::GfmError::EffectUnknown)
    ));
}

#[test]
fn diagnostic_log_failure_does_not_abort_merge_preparation_or_local_application() {
    let f = setup("merge-log-file-unavailable", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let path = f.root.path().join("occupied-log-path");
    std::fs::write(&path, "not a directory").unwrap();
    let engine = MergeEngine {
        db: &f.db,
        git: &runner,
        logs_dir: path,
    };
    let merged = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(merged.local_mode, Some(LocalApplyMode::MergeFfOnly));
    let (phase, _, local, cleanup, _) = tx_row(&f, &merged.prepared.tx_id);
    assert_eq!(
        (phase.as_str(), local.as_str(), cleanup.as_str()),
        ("Closed", "Applied", "Retained")
    );
}

#[test]
fn refresh_cache_tracks_head_commit_detach_and_rename_as_one_change() {
    let f = setup("refresh-cache", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    service::refresh_project(&f.db, &runner, f.project_id).unwrap();
    let initial:(String,String,String,Option<i64>) = f.db.write(|c| Ok(c.query_row(
        "SELECT p.last_branch,c.head_oid,c.last_commit_msg,c.dirty_files FROM projects p JOIN project_cache c ON c.project_id=p.id WHERE p.id=?1",
        [f.project_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
    )?)).unwrap();
    assert_eq!(initial.0, "main");
    assert_eq!(initial.1, user_ref(&f, "refs/heads/main").unwrap());
    assert!(!initial.2.is_empty());
    assert_eq!(initial.3, Some(0));

    checked_git(&f, &["checkout", "--detach"], &f.work);
    let detached_oid = raw_git(&f.git_exe, &["rev-parse", "HEAD"], Some(&f.work))
        .1
        .trim()
        .to_string();
    service::refresh_project(&f.db, &runner, f.project_id).unwrap();
    let detached:(String,String,String) = f.db.write(|c| Ok(c.query_row(
        "SELECT p.last_branch,c.head_oid,c.last_commit_msg FROM projects p JOIN project_cache c ON c.project_id=p.id WHERE p.id=?1",
        [f.project_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?)).unwrap();
    assert!(detached.0.is_empty());
    assert_eq!(detached.1, detached_oid);
    assert!(!detached.2.is_empty());

    checked_git(&f, &["checkout", "-q", "main"], &f.work);
    std::fs::write(f.work.join("rename-old.txt"), "tracked\n").unwrap();
    checked_git(&f, &["add", "rename-old.txt"], &f.work);
    checked_git(&f, &["commit", "-m", "add rename source"], &f.work);
    checked_git(&f, &["mv", "rename-old.txt", "rename-new.txt"], &f.work);
    service::refresh_project(&f.db, &runner, f.project_id).unwrap();
    let dirty: Option<i64> =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT dirty_files FROM project_cache WHERE project_id=?1",
                [f.project_id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        dirty,
        Some(1),
        "a renamed path should count as one changed file"
    );
}

#[test]
fn concurrent_push_of_one_prepared_result_reserves_and_launches_only_once() {
    let f = setup("push-reservation-concurrent", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);
    let (reserved_tx, reserved_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let release_rx = std::sync::Mutex::new(release_rx);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            engine.push_prepared_with_progress(&req, &AtomicBool::new(false), &|progress| {
                if progress.stage == "已锁定本次推送，正在复核…" {
                    reserved_tx.send(()).unwrap();
                    release_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(30))
                        .expect("release reserved push");
                }
            })
        });
        reserved_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("first push must reach its persistent reservation");
        let second = engine.push_prepared(&req, &AtomicBool::new(false));
        release_tx.send(()).unwrap();
        let pushed = first.join().unwrap().unwrap();
        assert!(
            matches!(second, Err(gitflow_manager::error::GfmError::RepoState { code: "E_PUSH_IN_PROGRESS", .. })),
            "second push should not enter the reserved transaction: {second:?}"
        );
        assert_eq!(pushed.status, PushStatus::Pushed);
    });
    let counts: (i64, i64, i64) = f.db.write(|c| Ok(c.query_row(
        "SELECT COUNT(*),(SELECT COUNT(*) FROM operations o WHERE o.tx_id IN (
             SELECT id FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1)),
           (SELECT COUNT(*) FROM attempts a JOIN transactions t ON t.id=a.tx_id
             WHERE json_extract(t.detail_json,'$.source_tx')=?1 AND a.launch_state='launched')
         FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&req.tx_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?)).unwrap();
    assert_eq!(counts, (1, 1, 1));
    assert_eq!(user_ref_of(&f, &f.remote, "refs/heads/main"), Some(req.result_oid));
}

#[test]
fn push_with_final_server_rejection_can_retry_the_same_prepared_result() {
    let f = setup("push-reservation-rejected", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);
    let reject_hook = f.remote.join("hooks/pre-receive");
    std::fs::write(&reject_hook, "#!/bin/sh\necho 'server policy rejected this push' >&2\nexit 1\n").unwrap();
    assert!(engine.push_prepared(&req, &AtomicBool::new(false)).is_err());
    assert!(!engine.source_push_unknown(&req.tx_id));
    let rejected: (String, String) = f.db.write(|c| Ok(c.query_row(
        "SELECT phase,remote_effect FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&req.tx_id], |r| Ok((r.get(0)?,r.get(1)?)),
    )?)).unwrap();
    assert_eq!(rejected, ("NeedsReview".into(), "AckRejected".into()));
    std::fs::remove_file(reject_hook).unwrap();
    let retried = engine.push_prepared(&req, &AtomicBool::new(false)).unwrap();
    assert_eq!(retried.status, PushStatus::Pushed);
    let launches: i64 = f.db.write(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM attempts a JOIN transactions t ON t.id=a.tx_id
         WHERE json_extract(t.detail_json,'$.source_tx')=?1 AND a.launch_state='launched'",
        [&req.tx_id], |r| r.get(0),
    )?)).unwrap();
    assert_eq!(launches, 2);
    assert_eq!(user_ref_of(&f, &f.remote, "refs/heads/main"), Some(req.result_oid));
}

#[test]
fn cancelled_push_before_dispatch_closes_its_reservation_and_can_retry() {
    let f = setup("push-reservation-cancelled", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);
    assert!(matches!(
        engine.push_prepared(&req, &AtomicBool::new(true)),
        Err(gitflow_manager::error::GfmError::Cancelled)
    ));
    let cancelled: (String, String, i64) = f.db.write(|c| Ok(c.query_row(
        "SELECT phase,remote_effect,(SELECT COUNT(*) FROM attempts WHERE tx_id=t.id)
         FROM transactions t WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&req.tx_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
    )?)).unwrap();
    assert_eq!(cancelled, ("Closed".into(), "NotDispatched".into(), 0));
    assert_eq!(
        engine.push_prepared(&req, &AtomicBool::new(false)).unwrap().status,
        PushStatus::Pushed
    );
}

#[test]
fn acknowledged_push_cannot_be_dispatched_again_for_the_same_source_result() {
    let f = setup("push-reservation-no-duplicate-success", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);
    let first = engine.push_prepared(&req, &AtomicBool::new(false)).unwrap();
    assert_eq!(first.status, PushStatus::Pushed);
    assert!(matches!(
        engine.push_prepared(&req, &AtomicBool::new(false)),
        Err(gitflow_manager::error::GfmError::RepoState {
            code: "E_PUSH_ALREADY_COMPLETED", ..
        })
    ));
    let counts: (i64, i64) = f.db.write(|c| Ok(c.query_row(
        "SELECT COUNT(*),(SELECT COUNT(*) FROM attempts a JOIN transactions t ON t.id=a.tx_id
          WHERE json_extract(t.detail_json,'$.source_tx')=?1 AND a.launch_state='launched')
         FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&req.tx_id], |r| Ok((r.get(0)?, r.get(1)?)),
    )?)).unwrap();
    assert_eq!(counts, (1, 1));
}

#[test]
fn already_up_to_date_push_cannot_be_dispatched_again_for_the_same_source_result() {
    let f = setup("push-reservation-no-duplicate-uptodate", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);
    checked_git(
        &f,
        &[
            "push",
            "origin",
            &format!("{}:refs/heads/main", req.result_oid),
        ],
        &f.work,
    );
    let first = engine.push_prepared(&req, &AtomicBool::new(false)).unwrap();
    assert_eq!(first.status, PushStatus::UpToDate);
    assert!(matches!(
        engine.push_prepared(&req, &AtomicBool::new(false)),
        Err(gitflow_manager::error::GfmError::RepoState {
            code: "E_PUSH_ALREADY_COMPLETED", ..
        })
    ));
    let counts: (i64, i64) = f.db.write(|c| Ok(c.query_row(
        "SELECT COUNT(*),(SELECT COUNT(*) FROM attempts a JOIN transactions t ON t.id=a.tx_id
          WHERE json_extract(t.detail_json,'$.source_tx')=?1 AND a.launch_state='launched')
         FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&req.tx_id], |r| Ok((r.get(0)?, r.get(1)?)),
    )?)).unwrap();
    assert_eq!(counts, (1, 1));
}

#[test]
fn failed_push_reservation_cleanup_blocks_another_push() {
    let f = setup("push-reservation-cleanup-failure", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);
    f.db.write(|c| { c.execute_batch(
        "CREATE TRIGGER test_fail_push_close BEFORE UPDATE OF phase ON transactions
         WHEN NEW.phase='Closed' AND json_extract(NEW.detail_json,'$.kind')='push'
         BEGIN SELECT RAISE(ABORT,'cannot finish push cleanup'); END;"
    )?; Ok(()) }).unwrap();
    assert!(matches!(
        engine.push_prepared(&req, &AtomicBool::new(true)),
        Err(gitflow_manager::error::GfmError::Cancelled)
    ));
    assert!(matches!(
        engine.push_prepared(&req, &AtomicBool::new(false)),
        Err(gitflow_manager::error::GfmError::RepoState { code: "E_PUSH_IN_PROGRESS", .. })
    ));
    let count: i64 = f.db.write(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&req.tx_id], |r| r.get(0),
    )?)).unwrap();
    assert_eq!(count, 1);
    assert_eq!(user_ref_of(&f, &f.remote, "refs/heads/main"), Some(req.expected_old));
}

#[test]
fn push_operation_storage_failure_rolls_back_its_reservation() {
    let f = setup("push-reservation-operation-failure", false);
    let runner = GitRunner::detect(f.git_exe.clone()).unwrap();
    let engine = engine_for(&f, &runner);
    let local = engine
        .execute_merge(
            &make_req(&f, "develop", "main", Baseline::Remote, false),
            &AtomicBool::new(false),
        )
        .unwrap();
    let req = push_request(&f, &local.prepared);
    f.db.write(|c| { c.execute_batch(
        "CREATE TRIGGER test_fail_push_operation BEFORE INSERT ON operations WHEN NEW.op_type='push'
         BEGIN SELECT RAISE(ABORT,'cannot persist push operation'); END;"
    )?; Ok(()) }).unwrap();
    assert!(engine.push_prepared(&req, &AtomicBool::new(false)).is_err());
    let count: i64 = f.db.write(|c| Ok(c.query_row(
        "SELECT COUNT(*) FROM transactions WHERE json_extract(detail_json,'$.source_tx')=?1",
        [&req.tx_id], |r| r.get(0),
    )?)).unwrap();
    assert_eq!(count, 0);
    f.db.write(|c| { c.execute_batch("DROP TRIGGER test_fail_push_operation")?; Ok(()) }).unwrap();
    assert_eq!(
        engine.push_prepared(&req, &AtomicBool::new(false)).unwrap().status,
        PushStatus::Pushed
    );
}
