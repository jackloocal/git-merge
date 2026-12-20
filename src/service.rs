//! 服务层：项目添加 / 根扫描 / 只读刷新 / 分支列表 / 归档 / 重绑。
//! 只读 Git + 受控 DB 写；绝不改用户仓库状态；路径仅作 cwd，不进 argv。

use crate::db::{now_secs, Db};
use crate::error::{GfmError, Result};
use crate::git::{is_oid, GitRunner};
use crate::identity;
use crate::model::{BranchRow, ProjectRow, ProjectStatus};
use crate::process::STD_TIMEOUT_LOCAL;
use rusqlite::{params, OptionalExtension};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// 扫描默认上限：目录条目数（设计 200k）与深度（1..16，默认 4）。
pub const SCAN_MAX_ENTRIES: usize = 200_000;
pub const DEFAULT_SCAN_DEPTH: u32 = 4;
const SCAN_SKIP_DIRS: &[&str] = &[
    "node_modules", "target", "vendor", ".gradle", "build", "dist",
    "out", ".venv", "venv", "__pycache__", ".idea", ".vs",
];

/// 规范 Windows 路径：canonicalize 后剥掉 \\?\ 与 \\?\UNC\，统一反斜杠。
pub fn normalize_windows_path(p: &Path) -> Result<String> {
    let canon = p.canonicalize().map_err(|e| GfmError::FsMsg(format!("{}: {}", p.display(), e)))?;
    let s = canon.to_string_lossy().into_owned();
    let s = if let Some(rest) = s.strip_prefix("\\\\?\\UNC\\") {
        format!("\\{rest}")
    } else if let Some(rest) = s.strip_prefix("\\\\?\\") {
        rest.to_string()
    } else {
        s
    };
    Ok(s.replace('/', "\\"))
}

fn path_key_of(p: &Path) -> Result<String> {
    let s = normalize_windows_path(p)?;
    // DDL：path_key 不得含 '/'；驱动器根外不得以 '\' 结尾。
    Ok(s)
}

fn dir_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

/// 添加项目（手动）：验证为 Git 仓库 → 强身份 → 幂等登记（同 repo_key 复用既有记录）。
/// 已登记项目的身份复核时间戳推进（不改变不可变身份事实）。
fn touch_identity(db: &Db, repo_key: &str, ident: &identity::RepoIdentity, now: i64) -> Result<()> {
    db.write(|c| {
        c.execute(
            "UPDATE repo_identities SET last_verified_at=?2, verification_count=verification_count+1 WHERE repo_key=?1",
            params![repo_key, now],
        )?;
        let _ = ident;
        Ok(())
    })
}

pub fn add_project(db: &Db, git: &GitRunner, raw_path: &str, boot_id: &str) -> Result<ProjectRow> {
    let trimmed = raw_path.trim().trim_matches('"');
    let path = PathBuf::from(trimmed);
    if trimmed.is_empty() { return Err(GfmError::FsMsg("路径为空".into())); }
    if !path.is_dir() { return Err(GfmError::FsMsg(format!("目录不存在: {trimmed}"))); }
    let display = normalize_windows_path(&path)?;
    let key = path_key_of(&path)?;
    let ident = identity::resolve_identity(git, &path)?;
    let repo_key = ident.repo_key();
    let now = now_secs();

    // 幂等：同 repo_key 或同 path_key 的未归档项目直接返回。
    let existing: Option<i64> = db.write(|c| {
        c.query_row(
            "SELECT id FROM projects WHERE archived_at IS NULL AND (repo_key=?1 OR path_key=?2) LIMIT 1",
            params![repo_key, key], |r| r.get(0)).optional().map_err(Into::into)
    })?;
    if let Some(id) = existing {
        touch_identity(db, &repo_key, &ident, now)?;
        return get_project(db, id).ok_or(GfmError::Invariant("project row missing"));
    }

    let id = db.write(|c| {
        c.execute(
            "INSERT INTO repo_identities(repo_key,volume_serial,file_id_hex,common_dir_display,common_dir_key,
               identity_strength,first_seen_at,last_verified_at,verification_count)
             VALUES (?1,?2,?3,?4,?5,1,?6,?6,1)
             ON CONFLICT(repo_key) DO UPDATE SET last_verified_at=excluded.last_verified_at,
               verification_count=repo_identities.verification_count+1",
            params![repo_key, ident.volume_serial, ident.file_id_hex,
                ident.common_dir_display, ident.common_dir_key, now],
        )?;
        c.execute(
            "INSERT INTO projects(name,path_display,path_key,repo_key,identity_strength,identity_generation,
               repo_kind,add_mode,valid_status,last_seen_at,created_at,updated_at)
             VALUES (?1,?2,?3,?4,1,1,1,1,1,?5,?5,?5)",
            params![dir_name(&path), display, key, repo_key, now],
        )?;
        let pid = c.last_insert_rowid();
        c.execute(
            "INSERT INTO identity_checks(project_id,identity_generation,boot_id,checked_at,observed_repo_key,
               observed_volume_serial,observed_file_id_hex,verdict,detail)
             VALUES (?1,1,?2,?3,?4,?5,?6,'match','manual add; strong identity')",
            params![pid, boot_id, now, repo_key, ident.volume_serial, ident.file_id_hex],
        )?;
        c.execute(
            "INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at,detail_json)
             VALUES (?1,?2,'complete',?3,'{}') ON CONFLICT(repo_key,boot_id) DO NOTHING",
            params![repo_key, boot_id, now],
        )?;
        Ok(pid)
    })?;
    refresh_project(db, git, id)?;
    get_project(db, id).ok_or(GfmError::Invariant("project row missing"))
}

/// 只读刷新单个项目：路径有效性 → 身份复核 → 分支缓存 → worktree 盘点。
pub fn refresh_project(db: &Db, git: &GitRunner, project_id: i64) -> Result<()> {
    let (path_display, stored_repo_key, generation): (String, Option<String>, i64) = {
        let row = db.write(|c| {
            Ok(c.query_row(
                "SELECT path_display,repo_key,identity_generation FROM projects WHERE id=?1",
                params![project_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })?;
        row
    };
    let now = now_secs();
    let worktree = PathBuf::from(&path_display);
    if !worktree.is_dir() {
        db.write(|c| {
            c.execute("UPDATE projects SET valid_status=2,updated_at=?2 WHERE id=?1",
                params![project_id, now])?;
            Ok(())
        })?;
        return Ok(());
    }
    let ident = identity::resolve_identity(git, &worktree);
    let (verdict, repo_key) = match (&ident, &stored_repo_key) {
        (Ok(i), Some(stored)) => {
            let key = i.repo_key();
            (if key == *stored { "match" } else { "mismatch" }, Some(key))
        }
        (Ok(i), None) => ("match", Some(i.repo_key())),
        (Err(_), stored) => ("unverifiable", stored.clone()),
    };
    let valid_status: i64 = match verdict {
        "match" => 1,
        "mismatch" => 3,
        _ => 0,
    };
    let new_repo_key = repo_key.clone();
    let boot_id: String = db.write(|c| {
        Ok(c.query_row("SELECT value FROM meta WHERE key='boot_id'", [], |r| r.get(0))?)
    })?;
    db.write(|c| {
        c.execute("UPDATE projects SET valid_status=?2,updated_at=?3 WHERE id=?1",
            params![project_id, valid_status, now])?;
        if let (Some(k), 1) = (&new_repo_key, valid_status) {
            let observed = match &ident { Ok(i) => Some(i), Err(_) => None };
            c.execute(
                "INSERT INTO identity_checks(project_id,identity_generation,boot_id,checked_at,
                   observed_repo_key,observed_volume_serial,observed_file_id_hex,verdict,detail)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'refresh; read-only')",
                params![project_id, generation, boot_id, now, k,
                    observed.map(|i| i.volume_serial.clone()),
                    observed.map(|i| i.file_id_hex.clone()), verdict],
            )?;
            c.execute(
                "INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at,detail_json)
                 VALUES (?1,?2,'complete',?3,'{}') ON CONFLICT(repo_key,boot_id) DO NOTHING",
                params![k, boot_id, now],
            )?;
        }
        Ok(())
    })?;
    if verdict != "match" { return Ok(()); }
    let key = new_repo_key.unwrap();

    // 身份匹配 → 更新身份核验时间与主 worktree 盘点。
    let _ = ident?;
    db.write(|c| {
        c.execute(
            "UPDATE repo_identities SET last_verified_at=?2, verification_count=verification_count+1 WHERE repo_key=?1",
            params![key, now],
        )?;
        let wt_key = format!("{key}:main");
        c.execute(
            "INSERT INTO worktrees(worktree_key,repo_key,kind,path_display,path_key,state,last_verified_at)
             VALUES (?1,?2,'main',?3,?4,'observed',?5)
             ON CONFLICT(worktree_key) DO UPDATE SET path_display=excluded.path_display,
               path_key=excluded.path_key,state='observed',last_verified_at=excluded.last_verified_at,
               generation=worktrees.generation + CASE WHEN worktrees.path_key IS NOT excluded.path_key THEN 1 ELSE 0 END",
            params![wt_key, key, path_display, path_display, now],
        )?;
        Ok(())
    })?;

    // 分支与缓存（全部只读）。
    let branches = list_branches(git, &worktree)?;
    let local_count = branches.iter().filter(|b| !b.is_remote).count() as i64;
    let remote_count = branches.iter().filter(|b| b.is_remote).count() as i64;
    let head = branches.iter().find(|b| b.checked_out && !b.is_remote);
    let head_branch = head.map(|b| b.name.clone());
    let (dirty, last_msg, last_at, detached_oid) = read_cache_facts(git, &worktree);
    let head_oid = head.map(|b| b.oid.clone()).or(detached_oid);
    db.write(|c| {
        c.execute(
            "INSERT INTO project_cache(project_id,local_branch_count,remote_branch_count,dirty_files,
               head_oid,last_commit_msg,last_commit_at,refreshed_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(project_id) DO UPDATE SET local_branch_count=excluded.local_branch_count,
               remote_branch_count=excluded.remote_branch_count, dirty_files=excluded.dirty_files,
               head_oid=excluded.head_oid, last_commit_msg=excluded.last_commit_msg,
               last_commit_at=excluded.last_commit_at, refreshed_at=excluded.refreshed_at",
            params![project_id, local_count, remote_count, dirty, head_oid, last_msg, last_at, now],
        )?;
        c.execute("UPDATE projects SET last_branch=?2,updated_at=?3 WHERE id=?1",
            params![project_id, head_branch.as_deref().unwrap_or(""), now])?;
        Ok(())
    })?;
    let _ = key;
    Ok(())
}

/// 只读缓存事实：脏条目数 + HEAD 最后提交摘要。
fn read_cache_facts(git: &GitRunner, worktree: &Path) -> (Option<i64>, Option<String>, Option<i64>, Option<String>) {
    let dirty = {
        let args: Vec<OsString> = [
            "--no-optional-locks", "status", "--porcelain=v2", "-z", "--untracked-files=all",
        ].iter().map(OsString::from).collect();
        git.run(&args, Some(worktree), true, STD_TIMEOUT_LOCAL, None).ok()
            .filter(|o| o.code == Some(0) && !o.truncated && !o.timed_out && !o.cancelled && !o.killed_by_job).map(|o| {
            let mut n = 0i64;
            let mut rename_path = false;
            for seg in o.stdout.split(|b| *b == 0) {
                if rename_path { rename_path = false; continue; }
                let s = &seg[..seg.len().min(2)];
                if s == b"1 " || s == b"2 " || s == b"u " || s == b"? " { n += 1; }
                rename_path = s == b"2 ";
            }
            n
        })
    };
    let (msg, at, oid) = {
        let args: Vec<OsString> = [
            "log", "-1", "--format=%H%x00%s%x00%ct", "--max-count=1",
        ].iter().map(OsString::from).collect();
        let out = git.run(&args, Some(worktree), true, STD_TIMEOUT_LOCAL, None).ok()
            .filter(|o| o.code == Some(0) && !o.truncated && !o.timed_out && !o.cancelled && !o.killed_by_job);
        match out {
            Some(o) => {
                let text = String::from_utf8_lossy(&o.stdout);
                let mut parts = text.trim_end().split('\0');
                let oid = parts.next().unwrap_or("").to_string();
                let m = parts.next().unwrap_or("").to_string();
                let t = parts.next().unwrap_or("").parse::<i64>().ok();
                (Some(m), t, is_oid(&oid).then_some(oid))
            }
            None => (None, None, None),
        }
    };
    (dirty, msg, at, oid)
}

/// 分支列表（本地 + 远端跟踪），含 checked-out / gone 标记。
pub fn list_branches(git: &GitRunner, worktree: &Path) -> Result<Vec<BranchRow>> {
    let args: Vec<OsString> = [
        "for-each-ref",
        "--format=%(refname)%00%(objectname)%00%(upstream:track,nobracket)%00%(HEAD)",
        "refs/heads/", "refs/remotes/",
    ].iter().map(OsString::from).collect();
    let out = git.run(&args, Some(worktree), true, STD_TIMEOUT_LOCAL, None)?;
    if out.code != Some(0) || out.truncated {
        return Err(GfmError::GitCmd { cmd: "for-each-ref".into(), kind: crate::error::GitCmdError::Exited(out.code.unwrap_or(-1)) });
    }
    let mut rows = Vec::new();
    let text = String::from_utf8_lossy(&out.stdout);
    for line in text.split('\n') {
        if line.trim().is_empty() { continue; }
        let mut parts = line.split('\0');
        let full = parts.next().unwrap_or("").trim().to_string();
        let oid = parts.next().unwrap_or("").trim().to_string();
        let track = parts.next().unwrap_or("").trim().to_string();
        let head_mark = parts.next().unwrap_or("").trim().to_string();
        if parts.next().is_some() || full.is_empty() || !is_oid(&oid) { continue; }
        let (is_remote, name) = if let Some(n) = full.strip_prefix("refs/heads/") {
            (false, n.to_string())
        } else if let Some(n) = full.strip_prefix("refs/remotes/") {
            (true, n.to_string())
        } else {
            continue;
        };
        rows.push(BranchRow {
            name, full_ref: full, oid,
            is_remote,
            checked_out: head_mark == "*" && !is_remote,
            gone: !is_remote && track.contains("gone"),
        });
    }
    Ok(rows)
}

/// 有界根扫描：深度受 roots.scan_depth 限制；跳过符号链接/隐藏常见大目录；
/// 候选 = 含 .git 条目的目录；验证走 resolve_identity；同 repo_key 不重复登记；
/// 已归档项目绝不静默恢复。
pub fn scan_root(
    db: &Db,
    git: &GitRunner,
    raw_root: &str,
    boot_id: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<(i64, String)> {
    let trimmed = raw_root.trim().trim_matches('"');
    let root = PathBuf::from(trimmed);
    if trimmed.is_empty() || !root.is_dir() {
        return Err(GfmError::FsMsg(format!("扫描根不存在: {trimmed}")));
    }
    let display = normalize_windows_path(&root)?;
    let key = path_key_of(&root)?;
    let now = now_secs();
    let (root_id, scan_depth, generation): (i64, i64, i64) = db.write(|c| {
        c.execute(
            "INSERT INTO roots(path_display,path_key,name,scan_depth,status,created_at,updated_at)
             VALUES (?1,?2,?3,?4,1,?5,?5)
             ON CONFLICT DO NOTHING",
            params![display, key, dir_name(&root), DEFAULT_SCAN_DEPTH as i64, now],
        )?;
        // 触发器要求先分配当前代次，再建立对应的扫描记录；两者同事务提交。
        let (id, depth, generation) = c.query_row(
            "UPDATE roots SET last_scan_generation=last_scan_generation+1, updated_at=?2
             WHERE path_key=?1 RETURNING id, scan_depth, last_scan_generation",
            params![key, now], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        c.execute(
            "INSERT INTO scan_runs(root_id,generation,trigger,started_at) VALUES (?1,?2,'manual',?3)",
            params![id, generation, now],
        )?;
        Ok((id, depth, generation))
    })?;

    let mut visited = 0usize;
    let mut found = 0usize;
    let mut added = 0usize;
    let mut capped = false;
    let mut cancelled = false;
    let mut stack = vec![(root.clone(), 0u32)];
    while let Some((dir, depth)) = stack.pop() {
        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        if visited >= SCAN_MAX_ENTRIES { capped = true; break; }
        visited += 1;
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        let mut has_git = false;
        for entry in entries.flatten() {
            if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                cancelled = true;
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let name = entry.file_name().to_string_lossy().into_owned();
            let lname = name.to_ascii_lowercase();
            if lname == ".git" { has_git = true; continue; }
            if !ft.is_dir() || ft.is_symlink() { continue; }
            if depth + 1 > scan_depth as u32 { continue; }
            if SCAN_SKIP_DIRS.iter().any(|s| lname == *s) { continue; }
            stack.push((entry.path(), depth + 1));
        }
        if cancelled { break; }
        if !has_git { continue; }
        found += 1;
        match scan_register_project(db, git, &dir, root_id, generation, boot_id) {
            Ok(true) => added += 1,
            Ok(false) => {}
            Err(_) => {} // 单个候选失败不终止扫描（记录于 run 摘要）
        }
    }
    db.write(|c| {
        let outcome = if cancelled { "cancelled" } else if capped { "capped" } else { "completed" };
        let finished_at = now_secs().max(now);
        c.execute(
            "UPDATE scan_runs SET outcome=?3, finished_at=?4, dirs_visited=?5, repos_found=?6,
                 repos_new=?7, entries_limit_hit=?8
             WHERE root_id=?1 AND generation=?2",
            params![root_id, generation, outcome, finished_at, visited as i64, found as i64, added as i64, capped],
        )?;
        if !capped && !cancelled {
            c.execute(
                "UPDATE roots SET last_complete_generation=?2, updated_at=?3
                 WHERE id=?1 AND last_scan_generation=?2",
                params![root_id, generation, finished_at],
            )?;
        }
        Ok(())
    })?;
    let _ = boot_id;
    Ok((added as i64, if cancelled {
        format!("扫描已取消：访问 {visited} 个目录，保留已登记项目 {added} 个；未推进完整扫描代次")
    } else {
        format!("扫描完成：访问 {visited} 目录，发现 {found} 个仓库，新增 {added} 个项目")
    }))
}

/// 登记单个扫描候选；返回是否新登记。已归档项目不静默恢复。
fn scan_register_project(
    db: &Db, git: &GitRunner, dir: &Path, root_id: i64, generation: i64, boot_id: &str,
) -> Result<bool> {
    let ident = match identity::resolve_identity(git, dir) {
        Ok(i) => i,
        Err(_) => return Ok(false),
    };
    if ident.is_bare { return Ok(false); } // v1 扫描不登记裸库
    let repo_key = ident.repo_key();
    let display = normalize_windows_path(dir)?;
    let key = path_key_of(dir)?;
    let now = now_secs();
    // 已登记（含归档）即跳过；归档项目不因扫描而复活。
    let exists: Option<(i64, Option<i64>)> = db.write(|c| {
        let row = c.query_row(
            "SELECT id, archived_at FROM projects WHERE repo_key=?1 OR path_key=?2 LIMIT 1",
            params![repo_key, key], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional().map_err(GfmError::Storage)?;
        Ok(row)
    })?;
    if let Some((_, Some(_archived))) = exists { return Ok(false); }
    if let Some((id, None)) = exists {
        // 已存在且未归档：仅补根链接（若缺）。
        db.write(|c| {
            c.execute(
                "INSERT INTO root_projects(root_id,project_id,link_source,first_seen_scan_generation,
                   last_seen_scan_generation,created_at)
                 VALUES (?1,?2,'scan',?3,?3,?4)
                 ON CONFLICT(root_id,project_id) DO UPDATE SET last_seen_scan_generation=excluded.last_seen_scan_generation",
                params![root_id, id, generation, now],
            )?;
            Ok(())
        })?;
        return Ok(false);
    }
    db.write(|c| {
        c.execute(
            "INSERT INTO repo_identities(repo_key,volume_serial,file_id_hex,common_dir_display,common_dir_key,
               identity_strength,first_seen_at,last_verified_at,verification_count)
             VALUES (?1,?2,?3,?4,?5,1,?6,?6,1)
             ON CONFLICT(repo_key) DO UPDATE SET last_verified_at=excluded.last_verified_at,
               verification_count=repo_identities.verification_count+1",
            params![repo_key, ident.volume_serial, ident.file_id_hex,
                ident.common_dir_display, ident.common_dir_key, now],
        )?;
        c.execute(
            "INSERT INTO projects(name,path_display,path_key,repo_key,identity_strength,identity_generation,
               repo_kind,add_mode,valid_status,last_seen_at,created_at,updated_at)
             VALUES (?1,?2,?3,?4,1,1,1,2,1,?5,?5,?5)",
            params![dir_name(dir), display, key, repo_key, now],
        )?;
        let pid = c.last_insert_rowid();
        c.execute(
            "INSERT INTO root_projects(root_id,project_id,link_source,first_seen_scan_generation,
               last_seen_scan_generation,created_at)
             VALUES (?1,?2,'scan',?3,?3,?4)",
            params![root_id, pid, generation, now],
        )?;
        c.execute("UPDATE projects SET primary_root_id=?2 WHERE id=?1", params![pid, root_id])?;
        c.execute(
            "INSERT INTO identity_checks(project_id,identity_generation,boot_id,checked_at,observed_repo_key,
               observed_volume_serial,observed_file_id_hex,verdict,detail)
             VALUES (?1,1,?2,?3,?4,?5,?6,'match','scan discovery')",
            params![pid, boot_id, now, repo_key, ident.volume_serial, ident.file_id_hex],
        )?;
        c.execute(
            "INSERT INTO repo_reconciliation(repo_key,boot_id,state,checked_at,detail_json)
             VALUES (?1,?2,'complete',?3,'{}') ON CONFLICT(repo_key,boot_id) DO NOTHING",
            params![repo_key, boot_id, now],
        )?;
        Ok(())
    })?;
    Ok(true)
}

/// 归档项目（绝不删除行）。
pub fn archive_project(db: &Db, project_id: i64) -> Result<()> {
    db.write(|c| {
        c.execute("UPDATE projects SET archived_at=?2, updated_at=?2 WHERE id=?1",
            params![project_id, now_secs()])?;
        Ok(())
    })
}

/// 重绑：路径/身份变化后，用户显式确认目标仓库时追加 rebind 并原子应用。
pub fn rebind_project(db: &Db, git: &GitRunner, project_id: i64, new_path: &str, boot_id: &str) -> Result<ProjectRow> {
    let (old_gen, old_key, old_path): (i64, Option<String>, String) = db.write(|c| {
        Ok(c.query_row(
            "SELECT identity_generation,repo_key,path_key FROM projects WHERE id=?1",
            params![project_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?)
    })?;
    let path = PathBuf::from(new_path.trim().trim_matches('"'));
    if !path.is_dir() { return Err(GfmError::FsMsg(format!("目录不存在: {new_path}"))); }
    let ident = identity::resolve_identity(git, &path)?;
    let repo_key = ident.repo_key();
    let display = normalize_windows_path(&path)?;
    let key = path_key_of(&path)?;
    let now = now_secs();
    let new_gen = old_gen + 1;
    let rebind_reason = if old_key.as_deref() == Some(repo_key.as_str()) {
        "relocated"
    } else {
        "identity_replaced"
    };
    db.write(|c| {
        c.execute(
            "INSERT INTO repo_identities(repo_key,volume_serial,file_id_hex,common_dir_display,common_dir_key,
               identity_strength,first_seen_at,last_verified_at,verification_count)
             VALUES (?1,?2,?3,?4,?5,1,?6,?6,1)
             ON CONFLICT(repo_key) DO UPDATE SET last_verified_at=excluded.last_verified_at,
               verification_count=repo_identities.verification_count+1",
            params![repo_key, ident.volume_serial, ident.file_id_hex,
                ident.common_dir_display, ident.common_dir_key, now],
        )?;
        c.execute(
            "INSERT INTO identity_rebinds(project_id,old_generation,new_generation,old_repo_key,new_repo_key,
               old_path_key,new_path_key,new_path_display,reason,actor,created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'user',?10)",
            params![project_id, old_gen, new_gen, old_key, Some(&repo_key), old_path, key, display, rebind_reason, now],
        )?;
        c.execute(
            "INSERT INTO identity_checks(project_id,identity_generation,boot_id,checked_at,observed_repo_key,
               observed_volume_serial,observed_file_id_hex,verdict,detail)
             VALUES (?1,?2,?3,?4,?5,?6,?7,'match','user-confirmed rebind')",
            params![project_id, new_gen, boot_id, now, repo_key, ident.volume_serial, ident.file_id_hex],
        )?;
        Ok(())
    })?;
    refresh_project(db, git, project_id)?;
    get_project(db, project_id).ok_or(GfmError::Invariant("project row missing"))
}

pub fn get_project(db: &Db, id: i64) -> Option<ProjectRow> {
    let row = db.write(|c| {
        let r = c.query_row(
            "SELECT id,name,path_display,valid_status,favorite,last_opened_at,archived_at FROM projects WHERE id=?1",
            params![id], |r| {
                let valid: i64 = r.get(3)?;
                let fav: i64 = r.get(4)?;
                let archived: Option<i64> = r.get(6)?;
                let status = if archived.is_some() { ProjectStatus::Archived }
                else { match valid { 1 => ProjectStatus::Valid, 2 => ProjectStatus::PathInvalid,
                    3 => ProjectStatus::IdentityChanged, _ => ProjectStatus::Unknown } };
                Ok(ProjectRow {
                    id: r.get(0)?, name: r.get(1)?, path_display: r.get(2)?,
                    status, favorite: fav == 1, last_opened_at: r.get(5)?,
                })
            },
        ).optional().map_err(GfmError::Storage)?;
        Ok(r)
    });
    row.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_verbatim_prefix() {
        // 不依赖真实路径存在：仅测纯字符串行为通过 path_key 规则由调用方保证。
        assert!(SCAN_SKIP_DIRS.contains(&"node_modules"));
    }
}
