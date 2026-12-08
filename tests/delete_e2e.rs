//! Isolated real-Git branch deletion regression tests. Never uses user repositories.
use gitflow_manager::app::new_boot_id;
use gitflow_manager::db::Db;
use gitflow_manager::delete::{DeleteEngine, DeleteProject, DeleteScope};
use gitflow_manager::git::{self, GitRunner};
use gitflow_manager::process::{run_managed, RunSpec, STD_TIMEOUT_LOCAL};
use gitflow_manager::service;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

struct CleanupGuard(PathBuf);
impl Drop for CleanupGuard {
    fn drop(&mut self) {
        // Last fixture field: SQLite and all processes have closed before cleanup.
        let temp = std::env::temp_dir();
        if self.0.parent() == Some(temp.as_path())
            && self
                .0
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .starts_with("gfm-delete-test-")
        {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}
struct Fixture {
    root: PathBuf,
    work: PathBuf,
    remote: PathBuf,
    git: GitRunner,
    db: Db,
    boot: String,
    project: DeleteProject,
    _cleanup: CleanupGuard,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "gfm-delete-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let work = root.join("work");
        let remote = root.join("remote.git");
        let exe = git::locate_git("").unwrap();
        run(&exe, &root, &["init", "-b", "main", work.to_str().unwrap()]);
        run(
            &exe,
            &root,
            &[
                "init",
                "--bare",
                "--initial-branch=main",
                remote.to_str().unwrap(),
            ],
        );
        run(&exe, &work, &["config", "user.name", "Tester"]);
        run(&exe, &work, &["config", "user.email", "test@example.test"]);
        std::fs::write(work.join("base.txt"), "base\n").unwrap();
        run(&exe, &work, &["add", "base.txt"]);
        run(&exe, &work, &["commit", "-m", "base"]);
        run(&exe, &work, &["branch", "feature/old"]);
        run(&exe, &work, &["branch", "untouched"]);
        run(
            &exe,
            &work,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run(
            &exe,
            &work,
            &["push", "origin", "main", "feature/old", "untouched"],
        );
        let git = GitRunner::detect(exe).unwrap();
        let db = Db::open(&root.join("data.db"), true).unwrap();
        let boot = new_boot_id();
        db.begin_boot(&boot).unwrap();
        let row = service::add_project(&db, &git, work.to_str().unwrap(), &boot).unwrap();
        let repo_key = db
            .write(|c| {
                Ok(
                    c.query_row("SELECT repo_key FROM projects WHERE id=?1", [row.id], |r| {
                        r.get(0)
                    })?,
                )
            })
            .unwrap();
        let project = DeleteProject {
            id: row.id,
            name: row.name,
            path: work.clone(),
            repo_key,
        };
        let cleanup = CleanupGuard(root.clone());
        Self {
            root,
            work,
            remote,
            git,
            db,
            boot,
            project,
            _cleanup: cleanup,
        }
    }
    fn engine(&self) -> DeleteEngine<'_> {
        DeleteEngine {
            db: &self.db,
            git: &self.git,
            boot_id: &self.boot,
            logs_dir: self.root.join("logs"),
        }
    }
    fn target(&self, scope: DeleteScope, branch: &str) -> gitflow_manager::delete::DeleteTarget {
        self.engine()
            .preflight(
                &[self.project.clone()],
                scope,
                "origin",
                branch,
                &AtomicBool::new(false),
            )
            .unwrap()
            .remove(0)
    }
    fn oid(&self, dir: &Path, branch: &str) -> String {
        run(
            &self.git.exe,
            dir,
            &["rev-parse", &format!("refs/heads/{branch}")],
        )
        .trim()
        .to_string()
    }
    fn exists(&self, dir: &Path, branch: &str) -> bool {
        let args: Vec<OsString> = ["show-ref", "--verify", &format!("refs/heads/{branch}")]
            .iter()
            .map(OsString::from)
            .collect();
        self.git
            .run(&args, Some(dir), true, STD_TIMEOUT_LOCAL, None)
            .unwrap()
            .code
            == Some(0)
    }
}
fn run(exe: &Path, dir: &Path, args: &[&str]) -> String {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let out = run_managed(&RunSpec {
        exe,
        args: &args,
        cwd: Some(dir),
        extra_env: &[],
        read_only: false,
        timeout: STD_TIMEOUT_LOCAL,
        cancel: None,
        output_limit: 1024 * 1024,
    })
    .unwrap();
    assert_eq!(
        out.code,
        Some(0),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn local_candidates_and_delete_leave_unrelated_refs_and_files_untouched() {
    let f = Fixture::new();
    let engine = f.engine();
    let candidates = engine
        .candidates(
            &[f.project.clone()],
            DeleteScope::Local,
            "origin",
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(candidates
        .iter()
        .any(|c| c.name == "feature/old" && c.project_count == 1));
    let untouched = f.oid(&f.work, "untouched");
    let head = f.oid(&f.work, "main");
    let target = f.target(DeleteScope::Local, "feature/old");
    assert!(target.eligible, "{}", target.reason);
    let result = engine.execute(&target, &AtomicBool::new(false)).unwrap();
    assert_eq!(result.status, "success", "{}", result.detail);
    assert!(!f.exists(&f.work, "feature/old"));
    assert_eq!(f.oid(&f.work, "untouched"), untouched);
    assert_eq!(f.oid(&f.work, "main"), head);
    assert_eq!(
        std::fs::read_to_string(f.work.join("base.txt")).unwrap(),
        "base\n"
    );
    let (kind,phase,outcome):(String,String,String) = f.db.write(|c| Ok(c.query_row("SELECT kind,phase,local_outcome FROM transactions ORDER BY created_at DESC LIMIT 1", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?)).unwrap();
    assert_eq!(
        (kind.as_str(), phase.as_str(), outcome.as_str()),
        ("delete_local", "Closed", "Applied")
    );
}
#[test]
fn local_protected_checked_out_unmerged_and_missing_branches_are_blocked() {
    let f = Fixture::new();
    assert!(!f.target(DeleteScope::Local, "main").eligible);
    assert!(!f.target(DeleteScope::Local, "missing").eligible);
    run(&f.git.exe, &f.work, &["checkout", "feature/old"]);
    assert!(!f.target(DeleteScope::Local, "feature/old").eligible);
    std::fs::write(f.work.join("new.txt"), "new").unwrap();
    run(&f.git.exe, &f.work, &["add", "new.txt"]);
    run(&f.git.exe, &f.work, &["commit", "-m", "new"]);
    run(&f.git.exe, &f.work, &["checkout", "main"]);
    let t = f.target(DeleteScope::Local, "feature/old");
    assert!(!t.eligible, "unmerged branch was eligible");
}
#[test]
fn local_old_value_change_and_other_worktree_prevent_deletion() {
    let f = Fixture::new();
    let target = f.target(DeleteScope::Local, "feature/old");
    std::fs::write(f.work.join("base.txt"), "next\n").unwrap();
    run(&f.git.exe, &f.work, &["commit", "-am", "next"]);
    run(
        &f.git.exe,
        &f.work,
        &["branch", "-f", "feature/old", "main"],
    );
    assert_eq!(
        f.engine()
            .execute(&target, &AtomicBool::new(false))
            .unwrap()
            .status,
        "failed"
    );
    assert!(f.exists(&f.work, "feature/old"));
    let wt = f.root.join("linked");
    run(
        &f.git.exe,
        &f.work,
        &["worktree", "add", wt.to_str().unwrap(), "feature/old"],
    );
    assert!(!f.target(DeleteScope::Local, "feature/old").eligible);
}
#[test]
fn remote_uses_actual_refs_and_deletes_only_confirmed_ref_with_audit() {
    let f = Fixture::new();
    let original = f.oid(&f.remote, "untouched");
    run(&f.git.exe, &f.work, &["branch", "local-only"]);
    let candidates = f
        .engine()
        .candidates(
            &[f.project.clone()],
            DeleteScope::Remote,
            "origin",
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(!candidates.iter().any(|c| c.name == "local-only"));
    let t = f.target(DeleteScope::Remote, "feature/old");
    assert!(t.eligible, "{}", t.reason);
    let res = f.engine().execute(&t, &AtomicBool::new(false)).unwrap();
    assert_eq!(res.status, "success", "{}", res.detail);
    assert!(!f.exists(&f.remote, "feature/old"));
    assert!(f.exists(&f.work, "feature/old"));
    assert_eq!(f.oid(&f.remote, "untouched"), original);
    let effect: String =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT remote_effect FROM transactions WHERE kind='delete_remote'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(effect, "AckAccepted");
}
#[test]
fn remote_stale_plan_and_missing_or_protected_branch_never_delete() {
    let f = Fixture::new();
    assert!(!f.target(DeleteScope::Remote, "main").eligible);
    assert!(!f.target(DeleteScope::Remote, "missing").eligible);
    let target = f.target(DeleteScope::Remote, "feature/old");
    std::fs::write(f.work.join("base.txt"), "next").unwrap();
    run(&f.git.exe, &f.work, &["commit", "-am", "next"]);
    run(&f.git.exe, &f.work, &["push", "origin", "main:feature/old"]);
    let result = f
        .engine()
        .execute(&target, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(result.status, "failed");
    assert!(f.exists(&f.remote, "feature/old"));
}
#[test]
fn server_rejection_is_failed_and_preserves_remote_ref() {
    let f = Fixture::new();
    let target = f.target(DeleteScope::Remote, "feature/old");
    run(
        &f.git.exe,
        &f.remote,
        &["config", "receive.denyDeletes", "true"],
    );
    let res = f
        .engine()
        .execute(&target, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(res.status, "failed", "{}", res.detail);
    assert!(f.exists(&f.remote, "feature/old"));
}
#[test]
fn cancelled_or_changed_identity_does_not_write_refs() {
    let f = Fixture::new();
    let target = f.target(DeleteScope::Local, "feature/old");
    assert_eq!(
        f.engine()
            .execute(&target, &AtomicBool::new(true))
            .unwrap()
            .status,
        "cancelled"
    );
    let mut forged = target.clone();
    forged.project.repo_key = "wrong".into();
    assert_eq!(
        f.engine()
            .execute(&forged, &AtomicBool::new(false))
            .unwrap()
            .status,
        "failed"
    );
    assert!(f.exists(&f.work, "feature/old"));
}
#[test]
fn candidates_skip_projects_without_selected_remote_and_preflight_explains_them() {
    let f = Fixture::new();
    let second = f.root.join("second");
    run(
        &f.git.exe,
        &f.root,
        &[
            "clone",
            f.remote.to_str().unwrap(),
            second.to_str().unwrap(),
        ],
    );
    run(
        &f.git.exe,
        &second,
        &["remote", "rename", "origin", "upstream"],
    );
    let row = service::add_project(&f.db, &f.git, second.to_str().unwrap(), &f.boot).unwrap();
    let repo_key =
        f.db.write(|c| {
            Ok(
                c.query_row("SELECT repo_key FROM projects WHERE id=?1", [row.id], |r| {
                    r.get(0)
                })?,
            )
        })
        .unwrap();
    let p = DeleteProject {
        id: row.id,
        name: row.name,
        path: second,
        repo_key,
    };
    let projects = vec![f.project.clone(), p];
    let choices = f
        .engine()
        .candidates(
            &projects,
            DeleteScope::Remote,
            "origin",
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(choices
        .iter()
        .any(|c| c.name == "feature/old" && c.project_count == 1));
    let targets = f
        .engine()
        .preflight(
            &projects,
            DeleteScope::Remote,
            "origin",
            "feature/old",
            &AtomicBool::new(false),
        )
        .unwrap();
    assert_eq!(targets.len(), 2);
    assert!(targets[0].eligible);
    assert!(!targets[1].eligible);
}
#[test]
fn remote_delete_does_not_follow_tags_or_touch_other_remote_refs() {
    let f = Fixture::new();
    run(&f.git.exe, &f.work, &["config", "push.followTags", "true"]);
    run(
        &f.git.exe,
        &f.work,
        &["tag", "-a", "unpublished", "-m", "must stay local"],
    );
    let t = f.target(DeleteScope::Remote, "feature/old");
    assert!(t.eligible, "{}", t.reason);
    assert_eq!(
        f.engine()
            .execute(&t, &AtomicBool::new(false))
            .unwrap()
            .status,
        "success"
    );
    let tags = run(&f.git.exe, &f.remote, &["tag", "--list"]);
    assert!(tags.trim().is_empty(), "unrelated tags pushed: {tags}");
}
#[test]
fn log_write_failure_does_not_change_confirmed_delete_success() {
    let f = Fixture::new();
    let t = f.target(DeleteScope::Local, "feature/old");
    let logs = f.root.join("not-a-directory");
    std::fs::write(&logs, "occupied").unwrap();
    let engine = DeleteEngine {
        db: &f.db,
        git: &f.git,
        boot_id: &f.boot,
        logs_dir: logs,
    };
    let res = engine.execute(&t, &AtomicBool::new(false)).unwrap();
    assert_eq!(res.status, "success", "{}", res.detail);
    assert!(!f.exists(&f.work, "feature/old"));
}
#[test]
fn outcome_storage_failure_after_dispatch_is_unknown_not_failed() {
    let f = Fixture::new();
    let t = f.target(DeleteScope::Local, "feature/old");
    f.db.write(|c|{c.execute_batch("CREATE TRIGGER test_reject_outcome BEFORE INSERT ON attempt_outcomes BEGIN SELECT RAISE(ABORT,'injected disk failure'); END;")?;Ok(())}).unwrap();
    let res = f.engine().execute(&t, &AtomicBool::new(false)).unwrap();
    assert_eq!(res.status, "unknown", "{}", res.detail);
    assert!(!f.exists(&f.work, "feature/old"));
    let phase: String =
        f.db.write(|c| {
            Ok(c.query_row(
                "SELECT phase FROM transactions WHERE kind='delete_local'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(phase, "NeedsReview");
}
#[test]
fn remote_alias_cannot_redirect_deletion_to_another_push_endpoint() {
    let f = Fixture::new();
    let other = f.root.join("other.git");
    run(
        &f.git.exe,
        &f.root,
        &[
            "clone",
            "--bare",
            f.remote.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    run(
        &f.git.exe,
        &f.work,
        &["remote", "add", "backup", f.remote.to_str().unwrap()],
    );
    run(
        &f.git.exe,
        &f.work,
        &["config", "remote.backup.pushurl", other.to_str().unwrap()],
    );
    run(
        &f.git.exe,
        &f.work,
        &["config", "remote.origin.pushurl", "backup"],
    );
    let target = f.target(DeleteScope::Remote, "feature/old");
    assert!(
        !target.eligible,
        "alias must never be accepted as literal endpoint"
    );
    assert!(f.exists(&f.remote, "feature/old"));
    assert!(f.exists(&other, "feature/old"));
}
#[test]
fn repeated_url_rewrite_is_blocked_before_delete() {
    let f = Fixture::new();
    let other = f.root.join("other.git");
    run(
        &f.git.exe,
        &f.root,
        &[
            "clone",
            "--bare",
            f.remote.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    let key = format!("url.{}.pushInsteadOf", other.to_str().unwrap());
    run(
        &f.git.exe,
        &f.work,
        &["config", &key, f.remote.to_str().unwrap()],
    );
    // A second rule matching the already-expanded push URL would run again during push.
    let key2 = format!("url.{}.pushInsteadOf", f.remote.to_str().unwrap());
    run(
        &f.git.exe,
        &f.work,
        &["config", &key2, other.to_str().unwrap()],
    );
    let t = f.target(DeleteScope::Remote, "feature/old");
    assert!(!t.eligible, "recursive effective rewrite must be blocked");
    assert!(f.exists(&f.remote, "feature/old"));
    assert!(f.exists(&other, "feature/old"));
}
#[test]
fn windows_case_alias_cannot_bypass_protection_or_current_branch_guard() {
    let f = Fixture::new();
    run(
        &f.git.exe,
        &f.work,
        &["branch", "-m", "main", "temporary-main"],
    );
    run(
        &f.git.exe,
        &f.work,
        &["branch", "-m", "temporary-main", "Main"],
    );
    run(&f.git.exe, &f.work, &["checkout", "feature/old"]);
    assert!(
        !f.target(DeleteScope::Local, "Main").eligible,
        "case alias bypassed protected main"
    );
    assert!(
        !f.target(DeleteScope::Local, "FEATURE/OLD").eligible,
        "case alias bypassed current HEAD guard"
    );
}
#[test]
fn archive_during_intent_persistence_stops_before_git_launch() {
    let f = Fixture::new();
    let t = f.target(DeleteScope::Local, "feature/old");
    f.db.write(|c|{c.execute_batch("CREATE TRIGGER test_archive_before_launch AFTER INSERT ON preflight_results WHEN NEW.check_code='capability' BEGIN UPDATE projects SET archived_at=unixepoch(),valid_status=0 WHERE id=(SELECT project_id FROM attempts WHERE id=NEW.attempt_id); END;")?;Ok(())}).unwrap();
    let res = f.engine().execute(&t, &AtomicBool::new(false)).unwrap();
    assert_eq!(res.status, "failed");
    assert!(f.exists(&f.work, "feature/old"));
    let (phase,launch):(String,String)=f.db.write(|c|Ok(c.query_row("SELECT t.phase,a.launch_state FROM transactions t JOIN attempts a ON a.tx_id=t.id WHERE t.kind='delete_local'",[],|r|Ok((r.get(0)?,r.get(1)?)))?)).unwrap();
    assert_eq!(
        (phase.as_str(), launch.as_str()),
        ("Closed", "not_launched")
    );
}
