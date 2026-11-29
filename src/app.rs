//! 应用装配：数据目录 → SQLite → 新 boot_id → Slint 事件循环。
//! 所有 UI 回调只入队（调度器 Job），绝不同步等待 Git；结果经 Dispatcher 回流。
//! 任务闭包可捕获 ui weak 直接更新界面；DB 快照读取在 UI 线程内完成。

use crate::db::{now_secs, Db};
use crate::error::{GfmError, Result};
use crate::git::{self, GitRunner};
use crate::merge::{Baseline, BatchCandidate, BatchEngine, BatchSpec, MergeEngine, MergeRequest};
use crate::merge_selection::{self, ProjectChoice, Selection};
use crate::native_window::{self, FolderPurpose};
use crate::sched::{Job, JobId, JobOutcome, RepoKey, Scheduler};
use crate::service;
use slint::{ComponentHandle, Model, SharedString, VecModel};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

slint::include_modules!();

pub struct AppState {
    pub db: Arc<Db>,
    pub git: Arc<Mutex<Option<GitRunner>>>,
    pub scheduler: Mutex<Scheduler>,
    pub boot_id: String,
    pub logs_dir: PathBuf,
    pub inflight: AtomicUsize,
    pub batch: Mutex<Option<String>>,
    pub batch_selected: Mutex<HashSet<i64>>,
    pub branches_cache: Mutex<Vec<crate::model::BranchRow>>,
    merge_selection: Mutex<Selection>,
    branch_load_generation: AtomicUsize,
}

/// 数据目录：默认 %LOCALAPPDATA%\GitFlowManager；仅本地卷，UNC/网络盘拒绝。
pub fn resolve_data_dir(explicit: Option<&str>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.trim().is_empty() { return validate_local_dir(PathBuf::from(p)); }
    }
    let base = std::env::var_os("LOCALAPPDATA").ok_or_else(|| GfmError::Config("LOCALAPPDATA 缺失".into()))?;
    validate_local_dir(PathBuf::from(base).join("GitFlowManager"))
}

fn validate_local_dir(path: PathBuf) -> Result<PathBuf> {
    let display = path.to_string_lossy();
    if display.starts_with("\\\\") || display.to_ascii_lowercase().starts_with("//") {
        return Err(GfmError::Config("数据目录不支持 UNC/网络盘".into()));
    }
    std::fs::create_dir_all(&path)?;
    Ok(path)
}

/// 全新 boot_id：时间戳 + 进程标识（仅作本次启动身份；不复用旧值）。
pub fn new_boot_id() -> String {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos()).unwrap_or(0);
    format!("boot-{nanos}-{}", std::process::id())
}

/// 跨会话数据目录互斥：CreateFileW 独占打开 instance.lock（dwShareMode=0）。
/// 第二个实例打开失败 → 拒绝启动。句柄保持到进程退出，由 OS 回收并释放锁。
pub fn acquire_instance_lock(data_dir: &std::path::Path) -> Result<()> {
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_ALWAYS};
    let path = data_dir.join("instance.lock");
    let wide: Vec<u16> = path.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let handle: HANDLE = CreateFileW(
            wide.as_ptr(), GENERIC_WRITE, 0,          // 不共享 → 第二实例被拒
            std::ptr::null_mut(), OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut(),
        );
        if handle == INVALID_HANDLE_VALUE {
            return Err(GfmError::Config(
                "数据目录已被另一个 GitFlow Manager 实例占用（instance.lock 独占）。".into()));
        }
        // HANDLE 为裸指针别名且无 Drop；句柄保活至进程结束（设计要求跨会话互斥）。
        std::mem::forget(handle);
    }
    Ok(())
}

/// 把 MiSans（OFL 之外的小米自有许可，允许嵌入应用）以内存字体注册进 Slint 的共享
/// fontdb。`include_bytes!` 使字体随 EXE 分发，不依赖用户系统安装；必须在 UI 线程、
/// 窗口创建前调用。注册后显式核验家族名，宁可启动失败也不静默退回系统字体。
fn register_misans_font() -> Result<()> {
    static REGULAR: &[u8] = include_bytes!("../assets/fonts/MiSans-Regular.ttf");
    static SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/MiSans-Semibold.ttf");
    i_slint_common::sharedfontdb::register_font_from_memory(REGULAR)
        .map_err(|e| GfmError::Config(format!("MiSans Regular 注册失败: {e}")))?;
    i_slint_common::sharedfontdb::register_font_from_memory(SEMIBOLD)
        .map_err(|e| GfmError::Config(format!("MiSans Semibold 注册失败: {e}")))?;
    let found = i_slint_common::sharedfontdb::FONT_DB.with_borrow(|db| {
        db.faces().any(|f| f.families.iter().any(|(name, _)| name == "MiSans"))
    });
    if !found {
        return Err(GfmError::Config("MiSans 字体注册后未能解析出 MiSans 家族".into()));
    }
    Ok(())
}

fn status_text(status: &crate::model::ProjectStatus) -> &'static str {
    match status {
        crate::model::ProjectStatus::Valid => "Valid",
        crate::model::ProjectStatus::PathInvalid => "PathInvalid",
        crate::model::ProjectStatus::IdentityChanged => "IdentityChanged",
        crate::model::ProjectStatus::Archived => "Archived",
        crate::model::ProjectStatus::Unknown => "Unknown",
    }
}

fn status_label_zh(status: &crate::model::ProjectStatus) -> &'static str {
    match status {
        crate::model::ProjectStatus::Valid => "有效",
        crate::model::ProjectStatus::PathInvalid => "路径不可用",
        crate::model::ProjectStatus::IdentityChanged => "身份变更",
        crate::model::ProjectStatus::Archived => "已归档",
        crate::model::ProjectStatus::Unknown => "待核验",
    }
}

fn short_oid(oid: &str) -> String {
    oid.chars().take(7).collect()
}

fn to_project_item(v: &crate::db::ProjectView, selected: &HashSet<i64>) -> ProjectItem {
    let p = &v.row;
    ProjectItem {
        id: p.id as i32,
        name: SharedString::from(p.name.clone()),
        path: SharedString::from(p.path_display.clone()),
        status: SharedString::from(status_text(&p.status)),
        status_label: SharedString::from(status_label_zh(&p.status)),
        favorite: p.favorite,
        branch: SharedString::from(v.last_branch.clone()),
        remote: SharedString::from(v.last_remote.clone()),
        local_count: SharedString::from(v.local_count.map(|n| n.to_string()).unwrap_or_else(|| "-".into())),
        remote_count: SharedString::from(v.remote_count.map(|n| n.to_string()).unwrap_or_else(|| "-".into())),
        dirty: SharedString::from(v.dirty_files.map(|n| n.to_string()).unwrap_or_else(|| "-".into())),
        head_oid: SharedString::from(short_oid(&v.head_oid)),
        last_commit: SharedString::from(v.last_commit_msg.clone()),
        batch_selected: selected.contains(&p.id),
    }
}

fn reload_projects(ui: &AppWindow, st: &Arc<AppState>) {
    let views = st.db.list_project_views(false).unwrap_or_default();
    let valid_ids: HashSet<i64> = views.iter().filter(|v| v.row.status == crate::model::ProjectStatus::Valid).map(|v| v.row.id).collect();
    let selected = {
        let mut g = st.batch_selected.lock().unwrap();
        g.retain(|id| valid_ids.contains(id));
        ui.set_batch_project_count(g.len() as i32);
        g.clone()
    };
    let valid_cnt = valid_ids.len() as i32;
    let invalid_cnt = (views.len() as i32) - valid_cnt;
    let items: Vec<ProjectItem> = views.iter().map(|v| to_project_item(v, &selected)).collect();
    ui.set_projects(slint::ModelRc::new(VecModel::from(items)));
    ui.set_valid_project_count(valid_cnt);
    ui.set_invalid_project_count(invalid_cnt);

    // 同步当前选中详情（若有）；已归档/移除则清空详情与分支缓存
    let sel_id = ui.get_selected_project();
    if let Some(v) = views.iter().find(|v| v.row.id as i32 == sel_id) {
        sync_selected_project_props(ui, v);
    } else if sel_id >= 0 {
        ui.set_selected_project(-1);
        ui.set_selected_project_name(SharedString::from("未选择项目"));
        ui.set_selected_project_path(SharedString::default());
        ui.set_selected_project_status(SharedString::default());
        ui.set_selected_project_branch(SharedString::default());
        ui.set_selected_project_local_cnt(SharedString::from("-"));
        ui.set_selected_project_remote_cnt(SharedString::from("-"));
        ui.set_selected_project_dirty(SharedString::from("-"));
        ui.set_selected_project_oid(SharedString::default());
        ui.set_selected_project_commit(SharedString::default());
        if let Ok(mut cache) = st.branches_cache.lock() { cache.clear(); }
        ui.set_branches(slint::ModelRc::new(VecModel::from(Vec::<BranchItem>::new())));
        apply_branch_filter(ui, st);
    }

    // 合并页项目下拉（与总览/项目页一致按 favorite DESC, sort_order, id 排序）。
    let names: Vec<SharedString> = views.iter().map(|v| SharedString::from(v.row.name.clone())).collect();
    ui.set_project_options(slint::ModelRc::new(VecModel::from(names)));
    if refresh_merge_project_matches(ui, st, &views) {
        submit_merge_options(st, ui);
    }

    // 扫描根目录摘要
    let roots: Vec<RootItem> = st.db.list_roots().unwrap_or_default().into_iter().map(|r| RootItem {
        id: r.id as i32,
        path: SharedString::from(r.path_display),
        depth: SharedString::from(r.scan_depth.to_string()),
        project_count: SharedString::from(r.project_count.to_string()),
    }).collect();
    ui.set_roots(slint::ModelRc::new(VecModel::from(roots)));

    let txs = st.db.list_transactions(300).unwrap_or_default();
    ui.set_tx_count(txs.iter().filter(|t| t.2 != "Closed" || t.6 != "Clean").count() as i32);
    ui.set_op_count(txs.len() as i32);
    apply_project_filter(ui, &views, &selected);
}

fn sync_selected_project_props(ui: &AppWindow, v: &crate::db::ProjectView) {
    ui.set_selected_project_name(SharedString::from(v.row.name.clone()));
    ui.set_selected_project_path(SharedString::from(v.row.path_display.clone()));
    ui.set_selected_project_status(SharedString::from(status_text(&v.row.status)));
    ui.set_selected_project_branch(SharedString::from(v.last_branch.clone()));
    ui.set_selected_project_remote(SharedString::from(v.last_remote.clone()));
    ui.set_selected_project_local_cnt(SharedString::from(v.local_count.map(|n| n.to_string()).unwrap_or_else(|| "-".into())));
    ui.set_selected_project_remote_cnt(SharedString::from(v.remote_count.map(|n| n.to_string()).unwrap_or_else(|| "-".into())));
    ui.set_selected_project_dirty(SharedString::from(v.dirty_files.map(|n| n.to_string()).unwrap_or_else(|| "-".into())));
    ui.set_selected_project_oid(SharedString::from(short_oid(&v.head_oid)));
    ui.set_selected_project_commit(SharedString::from(v.last_commit_msg.clone()));
}

fn apply_project_filter(ui: &AppWindow, views: &[crate::db::ProjectView], selected: &HashSet<i64>) {
    let q = ui.get_project_search().to_string().to_ascii_lowercase();
    let mode = ui.get_project_filter();
    let filtered: Vec<ProjectItem> = views.iter().filter(|v| {
        let status_ok = match mode {
            1 => v.row.status == crate::model::ProjectStatus::Valid,
            2 => v.row.status != crate::model::ProjectStatus::Valid,
            _ => true,
        };
        if !status_ok { return false; }
        if q.trim().is_empty() { return true; }
        v.row.name.to_ascii_lowercase().contains(q.trim())
            || v.row.path_display.to_ascii_lowercase().contains(q.trim())
    }).map(|v| to_project_item(v, selected)).collect();
    ui.set_filtered_projects(slint::ModelRc::new(VecModel::from(filtered)));
}

fn apply_branch_filter(ui: &AppWindow, st: &AppState) {
    let q = ui.get_branch_search().to_string().to_ascii_lowercase();
    let mode = ui.get_branch_filter();
    let branches = st.branches_cache.lock().map(|g| g.clone()).unwrap_or_default();
    let items: Vec<BranchItem> = branches.iter().filter(|b| {
        let kind_ok = match mode {
            1 => !b.is_remote,
            2 => b.is_remote,
            _ => true,
        };
        if !kind_ok { return false; }
        if q.trim().is_empty() { return true; }
        b.name.to_ascii_lowercase().contains(q.trim())
    }).map(|b| BranchItem {
        name: SharedString::from(b.name.clone()),
        oid: SharedString::from(short_oid(&b.oid)),
        kind: SharedString::from(if b.is_remote { "remote" } else { "local" }),
        checked: b.checked_out,
        gone: b.gone,
    }).collect();
    ui.set_filtered_branches(slint::ModelRc::new(VecModel::from(items)));
}

fn apply_history_filter(ui: &AppWindow, st: &AppState) {
    let q = ui.get_history_search().to_string().to_ascii_lowercase();
    let mode = ui.get_history_filter();
    let ops = st.db.list_operations(200).unwrap_or_default();
    let items: Vec<OpItem> = ops.iter().filter(|(_, proj, kind, status, code, msg)| {
        let status_ok = match mode {
            1 => status == "success",
            2 => status != "success",
            _ => true,
        };
        if !status_ok { return false; }
        if q.trim().is_empty() { return true; }
        let qt = q.trim();
        proj.to_ascii_lowercase().contains(qt)
            || kind.to_ascii_lowercase().contains(qt)
            || code.to_ascii_lowercase().contains(qt)
            || msg.to_ascii_lowercase().contains(qt)
    }).map(|(id, proj, kind, status, code, msg)| {
        let detail = if msg.is_empty() { code.clone() } else { format!("{code} {msg}") };
        OpItem {
            id: SharedString::from(id.to_string()),
            project: SharedString::from(proj.clone()),
            op_type: SharedString::from(kind.clone()),
            status: SharedString::from(status.clone()),
            detail: SharedString::from(detail),
        }
    }).collect();
    ui.set_filtered_ops(slint::ModelRc::new(VecModel::from(items)));
}

fn reload_transactions(ui: &AppWindow, st: &AppState) {
    let txs = st.db.list_transactions(300).unwrap_or_default();
    let items: Vec<TxItem> = txs.iter().map(|(id, proj, phase, effect, obs, local, cleanup, target, rref)| TxItem {
        id: SharedString::from(id.clone()),
        project: SharedString::from(proj.clone().unwrap_or_default()),
        phase: SharedString::from(phase.clone()),
        effect: SharedString::from(effect.clone()),
        observation: SharedString::from(obs.clone()),
        local: SharedString::from(local.clone()),
        cleanup: SharedString::from(cleanup.clone()),
        target: SharedString::from(target.clone()),
        result_ref: SharedString::from(rref.clone().unwrap_or_default()),
    }).collect();
    ui.set_transactions(slint::ModelRc::new(VecModel::from(items)));
}

fn reload_ops(ui: &AppWindow, st: &AppState) {
    let ops = st.db.list_operations(200).unwrap_or_default();
    let items: Vec<OpItem> = ops.iter().map(|(id, proj, kind, status, code, msg)| {
        let detail = if msg.is_empty() { code.clone() } else { format!("{code} {msg}") };
        OpItem {
            id: SharedString::from(id.to_string()),
            project: SharedString::from(proj.clone()),
            op_type: SharedString::from(kind.clone()),
            status: SharedString::from(status.clone()),
            detail: SharedString::from(detail),
        }
    }).collect();
    ui.set_history_ops(slint::ModelRc::new(VecModel::from(items)));
    apply_history_filter(ui, st);
}

/// Returns true if a previously committed merge project was invalidated and branch options should reset.
fn refresh_merge_project_matches(ui: &AppWindow, st: &AppState, views: &[crate::db::ProjectView]) -> bool {
    let projects: Vec<ProjectChoice> = views.iter().map(|v| ProjectChoice {
        id: v.row.id,
        name: v.row.name.clone(),
        path: v.row.path_display.clone(),
    }).collect();
    let (labels, selected_index, invalidated, selected_label, combo_text) = {
        let mut selection = st.merge_selection.lock().unwrap();
        let invalidated = if let Some(cur) = &selection.project {
            if !projects.iter().any(|p| p == cur) {
                selection.project = None;
                true
            } else { false }
        } else { false };
        selection.filter_projects(projects, ui.get_merge_project_query().as_str());
        // 下拉列表与回显都只放项目名（不含路径、无占位项，0 基索引）；
        // 完整 label 仍用于「已选项目/参考项目」上下文行。
        let labels: Vec<SharedString> = selection.project_matches.iter()
            .map(|p| SharedString::from(p.name.clone())).collect();
        let selected_index = selection.project.as_ref()
            .and_then(|cur| selection.project_matches.iter().position(|p| p == cur))
            .map(|i| i as i32)
            .unwrap_or(0);
        let selected_label = selection.project.as_ref().map(|p| p.label()).unwrap_or_default();
        let combo_text = selection.project.as_ref().map(|p| p.name.clone()).unwrap_or_default();
        (labels, selected_index, invalidated, selected_label, combo_text)
    };
    ui.set_merge_project_options(slint::ModelRc::new(VecModel::from(labels)));
    ui.set_merge_project_index(selected_index);
    if invalidated {
        ui.set_merge_project_selected_label(SharedString::default());
        // 项目被移除/归档导致选择失效：清空组合框回显（该路径不发生在打字过程中，安全）。
        ui.set_merge_project_combo_text(SharedString::default());
    } else if !selected_label.is_empty() {
        ui.set_merge_project_selected_label(SharedString::from(selected_label));
        ui.set_merge_project_combo_text(SharedString::from(combo_text));
    }
    invalidated
}

fn publish_merge_candidates(ui: &AppWindow, st: &AppState) {
    let mut s = st.merge_selection.lock().unwrap();
    s.filter_branches(ui.get_merge_local_source(), ui.get_merge_remote_baseline(),
        ui.get_merge_source_query().as_str(), ui.get_merge_target_query().as_str());
    // 候选列表不带占位项；filter_branches 已清空已选，索引回到未选哨兵 -1。
    let source: Vec<SharedString> = s.source_matches.iter().map(|r| SharedString::from(r.label())).collect();
    let target: Vec<SharedString> = s.target_matches.iter().map(|r| SharedString::from(r.label())).collect();
    ui.set_merge_single_source_index(-1);
    ui.set_merge_single_target_index(-1);
    ui.set_merge_single_source_options(slint::ModelRc::new(VecModel::from(source)));
    ui.set_merge_single_target_options(slint::ModelRc::new(VecModel::from(target)));
    ui.set_result_visible(false);
}

/// 重建单模式分支组合框：候选按当前源/目标类型全量给出（不带占位项），
/// 已选项保留并回填 0 基索引。不触碰 merge-source-query / merge-target-query。
fn publish_branch_combo_state(ui: &AppWindow, st: &AppState) {
    let (source, target, src_idx, tgt_idx) = st.merge_selection.lock().unwrap()
        .combo_view(ui.get_merge_local_source(), ui.get_merge_remote_baseline());
    ui.set_merge_single_source_options(slint::ModelRc::new(VecModel::from(
        source.into_iter().map(SharedString::from).collect::<Vec<_>>())));
    ui.set_merge_single_target_options(slint::ModelRc::new(VecModel::from(
        target.into_iter().map(SharedString::from).collect::<Vec<_>>())));
    ui.set_merge_single_source_index(src_idx);
    ui.set_merge_single_target_index(tgt_idx);
}

fn publish_batch_candidates(ui: &AppWindow, st: &AppState) {
    let mut s = st.merge_selection.lock().unwrap();
    let source_kind = if ui.get_merge_local_source() { merge_selection::RefKind::Local } else { merge_selection::RefKind::Origin };
    let target_kind = if ui.get_merge_remote_baseline() { merge_selection::RefKind::Origin } else { merge_selection::RefKind::Local };
    s.batch_source_matches = s.refs.iter().filter(|r| r.kind == source_kind).cloned().collect();
    s.batch_target_matches = s.refs.iter().filter(|r| r.kind == target_kind).cloned().collect();
    s.batch_source = None; s.batch_target = None;
    let mut source = vec![SharedString::from("请选择源分支…")];
    let mut target = vec![SharedString::from("请选择目标分支…")];
    source.extend(s.batch_source_matches.iter().map(|r| SharedString::from(r.label())));
    target.extend(s.batch_target_matches.iter().map(|r| SharedString::from(r.label())));
    ui.set_merge_source_index(0); ui.set_merge_target_index(0);
    ui.set_source_options(slint::ModelRc::new(VecModel::from(source)));
    ui.set_target_options(slint::ModelRc::new(VecModel::from(target)));
}

/// Selection and publication are keyed by project ID and a monotonically changing generation.
fn submit_merge_options(st: &Arc<AppState>, ui: &AppWindow) {
    let (project, generation) = {
        let mut s = st.merge_selection.lock().unwrap();
        let project = s.project.clone();
        let generation = s.begin_load();
        (project, generation)
    };
    publish_merge_candidates(ui, st);
    publish_batch_candidates(ui, st);
    let Some(project) = project else {
        st.merge_selection.lock().unwrap().loading = false;
        ui.set_merge_options_loading(false);
        ui.set_merge_options_status(SharedString::from("请选择项目。"));
        return;
    };
    ui.set_merge_options_loading(true);
    ui.set_merge_options_status(SharedString::from("正在加载分支…"));
    let repo_key: Option<String> = st.db.write(|c| {
        Ok(c.query_row("SELECT COALESCE(repo_key,'') FROM projects WHERE id=?1",
            rusqlite::params![project.id], |r| r.get(0))?)
    }).ok().filter(|s: &String| !s.is_empty());
    let st_job = st.clone();
    let ui_weak = ui.as_weak();
    let pid = project.id;
    let queued = submit(st.clone(), ui, "merge-options", repo_key, move |_| {
        let result = (|| {
            let g = st_job.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
            let g = g.as_ref().ok_or_else(|| GfmError::GitEnv("Git 未检测".into()))?;
            let path = PathBuf::from(&project.path);
            merge_selection::read_candidates(g, &path)
        })();
        slint::invoke_from_event_loop(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            match result {
                Ok(refs) => {
                    let local_cnt = refs.iter().filter(|r| r.kind == merge_selection::RefKind::Local).count();
                    let origin_cnt = refs.iter().filter(|r| r.kind == merge_selection::RefKind::Origin).count();
                    let status_msg = {
                        let mut s = st_job.merge_selection.lock().unwrap();
                        if !s.complete(generation, pid, refs) { return; }
                        if local_cnt == 0 && origin_cnt == 0 {
                            "该项目暂无本地或 origin 远端分支。".to_string()
                        } else if s.quick().is_some() {
                            format!("已加载 本地 {local_cnt} / origin {origin_cnt} 个分支（origin/develop → origin/master 快捷预设就绪）。")
                        } else {
                            format!("已加载 本地 {local_cnt} / origin {origin_cnt} 个分支；请选择源和目标分支。")
                        }
                    };
                    publish_batch_candidates(&ui, &st_job);
                    publish_merge_candidates(&ui, &st_job);
                    ui.set_merge_options_loading(false);
                    ui.set_merge_options_status(SharedString::from(status_msg));
                }
                Err(e) => {
                    if !st_job.merge_selection.lock().unwrap().fail(generation, pid) { return; }
                    ui.set_merge_options_loading(false);
                    ui.set_merge_options_status(SharedString::from(format!("分支加载失败：{e}")));
                }
            }
        }).ok();
        Ok(String::new())
    });
    if !queued && st.merge_selection.lock().unwrap().fail(generation, pid) {
        ui.set_merge_options_loading(false);
        ui.set_merge_options_status(SharedString::from("分支加载未入队，请重试。"));
    }
}

fn project_by_id(st: &AppState, id: i64) -> Option<(i64, String, String)> {
    let rows = st.db.list_projects_with_cache(false).ok()?;
    rows.iter().find(|(p, _, _, _, _)| p.id == id)
        .map(|(p, _, _, _, _)| (p.id, p.path_display.clone(), p.name.clone()))
}

thread_local! {
    static TOAST_TIMER: slint::Timer = slint::Timer::default();
}

fn show_toast(ui: &AppWindow, msg: &str, is_error: bool) {
    ui.set_toast(SharedString::from(msg));
    let weak = ui.as_weak();
    // A new message restarts the deadline, even if the text is identical.
    TOAST_TIMER.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, Duration::from_secs(if is_error { 8 } else { 4 }), move || {
            if let Some(ui) = weak.upgrade() { ui.set_toast(SharedString::default()); }
        });
    });
}

fn toast(ui: &AppWindow, msg: &str) { show_toast(ui, msg, false); }
fn error_toast(ui: &AppWindow, msg: &str) { show_toast(ui, msg, true); }

/// 入队一个调度任务：占用 in-flight 计数与可选 RepoKey 互斥域。
fn submit<F>(st: Arc<AppState>, ui: &AppWindow, label: &str, repo_key: Option<String>, task: F) -> bool
where F: FnOnce(&AtomicBool) -> Result<String> + Send + 'static {
    st.inflight.fetch_add(1, Ordering::SeqCst);
    ui.set_busy(true);
    let id = format!("job-{}-{}", now_secs(), label);
    let result = match st.scheduler.lock() {
        Ok(s) => s.submit(Job { id: JobId(id), repo_key: repo_key.map(RepoKey), task: Box::new(task) }),
        Err(_) => Err(GfmError::Invariant("scheduler mutex poisoned")),
    };
    if let Err(e) = result {
        if st.inflight.fetch_sub(1, Ordering::SeqCst) == 1 { ui.set_busy(false); }
        error_toast(ui, &format!("任务未入队：{e}"));
        false
    } else { true }
}

/// 启动阶段打点：debug 构建输出累计耗时，release 为空操作（GUI 子系统无控制台）。
#[cfg(debug_assertions)]
fn boot_trace(label: &str, t0: std::time::Instant) {
    eprintln!("[启动] {label} 累计 {:.1?}", t0.elapsed());
}
#[cfg(not(debug_assertions))]
fn boot_trace(_label: &str, _t0: std::time::Instant) {}

pub fn run(explicit_data_dir: Option<&str>, git_path: &str) -> Result<()> {
    let boot_t0 = std::time::Instant::now();
    // 字体注册必须发生在 UI 线程、窗口创建/首帧渲染之前；
    // Slint 的 fontdb 是线程本地单例，注册后所有 Text 都可用 "MiSans" 家族名。
    register_misans_font()?;
    boot_trace("字体注册", boot_t0);
    let data_dir = resolve_data_dir(explicit_data_dir)?;
    acquire_instance_lock(&data_dir)?;
    let logs_dir = data_dir.join("logs");
    let db_path = data_dir.join("data.db");
    let db = Db::open(&db_path, true)?;
    let boot_id = new_boot_id();
    db.begin_boot(&boot_id)?;
    let stopped = db.stop_batches_on_boot()?;
    boot_trace("数据库与 boot", boot_t0);

    // 读取持久化设置（git 路径）。
    let saved_git_path = db.settings().ok()
        .and_then(|s| s.get("git_path").and_then(|v| v.as_str().map(|s| s.to_string())))
        .unwrap_or_default();
    let effective_git_path = if git_path.is_empty() { saved_git_path.clone() } else { git_path.to_string() };

    let scheduler = Scheduler::with_budget(3)?;

    native_window::select_backend().map_err(|e| GfmError::Config(format!("UI 后端初始化失败: {e}")))?;
    let ui = AppWindow::new().map_err(|e| GfmError::Config(format!("UI 初始化失败: {e}")))?;
    boot_trace("UI 后端与窗口创建", boot_t0);
    let caption_window = ui.as_weak();
    slint::spawn_local(async move {
        if let Some(ui) = caption_window.upgrade() {
            native_window::apply_caption_colors(ui.window()).await;
        }
    }).map_err(|e| GfmError::Config(format!("UI 初始化失败: {e}")))?;
    // Git 探测移出启动关键路径：先以未知能力位建窗，后台复核/探测完成后回 UI 更新；
    // 探测期间 Git 操作回调会得到「Git 未检测」，与探测失败时的行为一致。
    let state = Arc::new(AppState {
        db: Arc::new(db),
        git: Arc::new(Mutex::new(None)),
        scheduler: Mutex::new(scheduler),
        boot_id: boot_id.clone(),
        logs_dir: logs_dir.clone(),
        inflight: AtomicUsize::new(0),
        batch: Mutex::new(None),
        batch_selected: Mutex::new(HashSet::new()),
        branches_cache: Mutex::new(Vec::new()),
        merge_selection: Mutex::new(Selection::default()),
        branch_load_generation: AtomicUsize::new(0),
    });

    ui.set_input_git_path(SharedString::from(saved_git_path));
    ui.set_git_ok(false);
    ui.set_git_version(SharedString::from("正在检测 Git…"));
    if stopped > 0 {
        ui.set_banner(SharedString::from(format!(
            "本次启动已停止 {stopped} 个在途批次；原批次不会续发，请新建计划。")));
    }

    reload_projects(&ui, &state);
    reload_transactions(&ui, &state);
    reload_ops(&ui, &state);
    submit_merge_options(&state, &ui);
    boot_trace("首屏数据装载", boot_t0);

    // 后台 Git 探测：缓存命中（同路径/同二进制/同版本）只跑一次 --version 复核，
    // 否则全量夹具探测并写回 settings.probe_cache。失败不阻断应用。
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        std::thread::spawn(move || {
            let outcome = git::locate_git(&effective_git_path).and_then(|exe| {
                let cache = st.db.settings().ok()
                    .and_then(|s| s.get("probe_cache").cloned())
                    .and_then(|v| serde_json::from_value::<git::ProbeCache>(v).ok());
                GitRunner::detect_with_cache(&exe, cache.as_ref()).map(|(r, fresh)| {
                    let _ = st.db.set_setting("probe_cache",
                        serde_json::to_value(&fresh).unwrap_or(serde_json::Value::Null));
                    r
                })
            });
            if let Err(e) = &outcome { eprintln!("Git 探测失败（只读模式继续）: {e}"); }
            boot_trace("Git 探测", boot_t0);
            slint::invoke_from_event_loop(move || {
                let Some(ui) = ui_weak.upgrade() else { return };
                match outcome {
                    Ok(runner) => {
                        let caps = runner.capabilities;
                        if let Ok(mut g) = st.git.lock() { *g = Some(runner); }
                        let mut s = format!("Git {}.{}.{}", caps.major, caps.minor, caps.patch);
                        if caps.fast { s.push_str(" · 合并引擎可用"); } else { s.push_str(" · 合并引擎不可用"); }
                        ui.set_git_ok(caps.fast);
                        ui.set_git_version(SharedString::from(s));
                    }
                    Err(e) => {
                        ui.set_git_ok(false);
                        ui.set_git_version(SharedString::from(format!("Git 不可用：{e}")));
                    }
                }
            }).ok();
        });
    }

    // 回调：导航
    {
        let ui_weak = ui.as_weak();
        ui.on_navigate(move |page| {
            if let Some(ui) = ui_weak.upgrade() { ui.set_active_page(page); }
        });
    }

    // 回调：筛选 / 搜索变化
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_filter_changed(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let views = st.db.list_project_views(false).unwrap_or_default();
            let selected = st.batch_selected.lock().map(|g| g.clone()).unwrap_or_default();
            apply_project_filter(&ui, &views, &selected);
            apply_branch_filter(&ui, &st);
            apply_history_filter(&ui, &st);
        });
    }

    // Search is not selection: editing clears the committed identity and all old work.
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_project_query_changed(move |query| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_merge_project_query(query);
            st.merge_selection.lock().unwrap().project = None;
            ui.set_merge_project_selected_label(SharedString::default());
            ui.set_merge_project_index(0);
            let views = st.db.list_project_views(false).unwrap_or_default();
            refresh_merge_project_matches(&ui, &st, &views);
            submit_merge_options(&st, &ui);
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_project_chosen(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let clamped = index.max(0);
            let project = usize::try_from(clamped).ok()
                .and_then(|i| st.merge_selection.lock().unwrap().project_matches.get(i).cloned());
            st.merge_selection.lock().unwrap().project = project.clone();
            // 选中后框内回显项目名；清空过滤词，下拉下次展开列出全部项目。
            ui.set_merge_project_query(SharedString::default());
            // 项目切换后旧分支回显与已选失效：清空回显、收起分支下拉并重置分支候选。
            ui.set_merge_single_source_combo_text(SharedString::default());
            ui.set_merge_single_target_combo_text(SharedString::default());
            ui.set_merge_single_source_open(false);
            ui.set_merge_single_target_open(false);
            let views = st.db.list_project_views(false).unwrap_or_default();
            refresh_merge_project_matches(&ui, &st, &views);
            submit_merge_options(&st, &ui);
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_source_query_changed(move |query| {
            if let Some(ui) = weak.upgrade() { ui.set_merge_source_query(query); publish_merge_candidates(&ui, &st); }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_target_query_changed(move |query| {
            if let Some(ui) = weak.upgrade() { ui.set_merge_target_query(query); publish_merge_candidates(&ui, &st); }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_mode_changed(move || {
            if let Some(ui) = weak.upgrade() {
                // 源/目标类型翻转后旧回显失效：清空回显，由重发布的候选列表重新选择。
                ui.set_merge_single_source_combo_text(SharedString::default());
                ui.set_merge_single_target_combo_text(SharedString::default());
                publish_merge_candidates(&ui, &st);
                publish_batch_candidates(&ui, &st);
            }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_source_chosen(move |index| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = st.merge_selection.lock().unwrap();
                    s.source = usize::try_from(index.max(0)).ok().and_then(|i| s.source_matches.get(i).cloned());
                    s.invalidate_result();
                }
                ui.set_result_visible(false);
                // 回显标签；清空过滤词并按「全部同类型分支」重建候选，已选索引保持有效。
                ui.set_merge_single_source_combo_text(SharedString::from(
                    st.merge_selection.lock().unwrap().source.as_ref().map(|r| r.label()).unwrap_or_default()));
                ui.set_merge_source_query(SharedString::default());
                publish_branch_combo_state(&ui, &st);
            }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_target_chosen(move |index| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = st.merge_selection.lock().unwrap();
                    s.target = usize::try_from(index.max(0)).ok().and_then(|i| s.target_matches.get(i).cloned());
                    s.invalidate_result();
                }
                ui.set_result_visible(false);
                ui.set_merge_single_target_combo_text(SharedString::from(
                    st.merge_selection.lock().unwrap().target.as_ref().map(|r| r.label()).unwrap_or_default()));
                ui.set_merge_target_query(SharedString::default());
                publish_branch_combo_state(&ui, &st);
            }
        });
    }
    {
        let st = state.clone();
        ui.on_batch_source_chosen(move |index| {
            let mut s = st.merge_selection.lock().unwrap();
            s.batch_source = index.checked_sub(1).and_then(|i| usize::try_from(i).ok()).and_then(|i| s.batch_source_matches.get(i).cloned());
        });
    }
    {
        let st = state.clone();
        ui.on_batch_target_chosen(move |index| {
            let mut s = st.merge_selection.lock().unwrap();
            s.batch_target = index.checked_sub(1).and_then(|i| usize::try_from(i).ok()).and_then(|i| s.batch_target_matches.get(i).cloned());
        });
    }

    // 回调：页面刷新（数据 + 合并下拉）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_page_refresh(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            reload_projects(&ui, &st);
            reload_transactions(&ui, &st);
            reload_ops(&ui, &st);
            submit_merge_options(&st, &ui);
        });
    }

    // 回调：检测 Git（读设置输入并持久化）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_detect_git(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let path_in = ui.get_input_git_path().to_string();
            let st = st.clone();
            let ui_weak = ui_weak.clone();
            std::thread::spawn(move || {
                let result = git::locate_git(&path_in).and_then(|exe| {
                    let cache = st.db.settings().ok()
                        .and_then(|s| s.get("probe_cache").cloned())
                        .and_then(|v| serde_json::from_value::<git::ProbeCache>(v).ok());
                    GitRunner::detect_with_cache(&exe, cache.as_ref()).map(|(r, fresh)| {
                        let _ = st.db.set_setting("probe_cache",
                            serde_json::to_value(&fresh).unwrap_or(serde_json::Value::Null));
                        r
                    })
                });
                let (text, fast_ok) = match result {
                    Ok(r) => {
                        let ok = r.capabilities.fast;
                        let mut s = format!("Git {}.{}.{}", r.capabilities.major, r.capabilities.minor, r.capabilities.patch);
                        if ok { s.push_str(" · 合并引擎可用"); } else { s.push_str(" · 合并引擎不可用"); }
                        let _ = st.db.set_setting("git_path", serde_json::json!(path_in));
                        if let Ok(mut g) = st.git.lock() { *g = Some(r); }
                        (s, ok)
                    }
                    Err(e) => (format!("检测失败: {e}"), false),
                };
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_git_ok(fast_ok);
                        ui.set_git_version(SharedString::from(text));
                    }
                }).ok();
            });
        });
    }

    // 两个入口均由系统选择文件夹；确认后才提交后台任务。
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_add_project(move || {
            if let Some(ui) = ui_weak.upgrade() {
                choose_project_folder(st.clone(), &ui, FolderPurpose::Repository);
            }
        });
    }
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_scan_root(move || {
            if let Some(ui) = ui_weak.upgrade() {
                choose_project_folder(st.clone(), &ui, FolderPurpose::ScanRoot);
            }
        });
    }

    // 回调：重扫已有根目录
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_rescan_root(move |path| {
            let Some(ui) = ui_weak.upgrade() else { return };
            trigger_scan_root(st.clone(), &ui, ui_weak.clone(), path.to_string());
        });
    }

    // 回调：刷新单个项目
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_refresh_project(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some((pid, path, name)) = project_by_id(&st, id as i64) else { return };
            let st = st.clone();
            let ui_weak = ui_weak.clone();
            submit(st.clone(), &ui, "refresh", None, move |_| {
                let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
                let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
                let _ = &path;
                service::refresh_project(&st.db, g, pid)?;
                let ui_weak = ui_weak.clone();
                let st_ui = st.clone();
                let name_ui = name.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() { reload_projects(&ui, &st_ui); toast(&ui, &format!("已刷新 {name_ui}")); }
                }).ok();
                Ok(format!("已刷新 {name}"))
            });
        });
    }

    // 回调：刷新全部项目
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_refresh_all_projects(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = st.clone();
            let ui_weak = ui_weak.clone();
            submit(st.clone(), &ui, "refresh-all", None, move |cancel| {
                let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
                let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
                let list = st.db.list_projects(false)?;
                let mut ok_cnt = 0usize;
                for p in &list {
                    if cancel.load(Ordering::SeqCst) { break; }
                    if service::refresh_project(&st.db, g, p.id).is_ok() { ok_cnt += 1; }
                }
                let ui_weak = ui_weak.clone();
                let st_ui = st.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() { reload_projects(&ui, &st_ui); }
                }).ok();
                Ok(format!("已刷新 {ok_cnt}/{} 个项目", list.len()))
            });
        });
    }

    // 回调：打开项目（详情页 + 载入分支）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_open_project(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            open_project_and_load(st.clone(), &ui, ui_weak.clone(), id, Page::ProjectDetail);
        });
    }

    // 回调：打开项目分支页
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_open_project_branches(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            open_project_and_load(st.clone(), &ui, ui_weak.clone(), id, Page::Branches);
        });
    }

    // 回调：归档项目
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_archive_project(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let st = st.clone();
            if service::archive_project(&st.db, id as i64).is_ok() {
                reload_projects(&ui, &st);
                toast(&ui, "项目已归档（记录保留，不删除磁盘文件）。");
            }
        });
    }

    // 回调：单项目合并准备
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_merge(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let local = ui.get_merge_local_source();
            let remote = ui.get_merge_remote_baseline();
            let chosen = st.merge_selection.lock().unwrap().selected(
                ui.get_merge_single_source_index(),
                ui.get_merge_single_target_index(), local, remote);
            let Some((project, source, target)) = chosen else { error_toast(&ui, "请选择当前项目的源与目标分支。"); return; };
            trigger_single_merge(st.clone(), &ui, ui_weak.clone(), project, source.short, target.short,
                if remote { Baseline::Remote } else { Baseline::Local }, local);
        });
    }

    // 回调：快捷合并（develop -> master，远端基线）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_quick_merge(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let choice = st.merge_selection.lock().unwrap().quick();
            let Some((project, source, target)) = choice else {
                error_toast(&ui, "请先选择项目并加载 origin/develop 与 origin/master。"); return;
            };
            trigger_single_merge(st.clone(), &ui, ui_weak.clone(), project,
                source.short, target.short, Baseline::Remote, false);
        });
    }

    // 回调：推送（v1 一律阻断，诚实告知）
    {
        let ui_weak = ui.as_weak();
        ui.on_push_result(move || {
            if let Some(ui) = ui_weak.upgrade() {
                toast(&ui, "推送已阻断：服务端 receive-pack 旧值语义尚未经隔离夹具核验（信任端点集初始为空）。结果已锚定，可手动本地应用。");
            }
        });
    }

    // 回调：批次勾选
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_toggle_batch(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let id64 = id as i64;
            let added = {
                let mut set = st.batch_selected.lock().unwrap();
                let added = if set.contains(&id64) { set.remove(&id64); false } else { set.insert(id64); true };
                ui.set_batch_project_count(set.len() as i32);
                added
            };
            let auto_load = if added && st.merge_selection.lock().unwrap().project.is_none() {
                project_by_id(&st, id64).map(|(pid, path, name)| ProjectChoice { id: pid, name, path })
            } else { None };
            if let Some(proj) = auto_load {
                st.merge_selection.lock().unwrap().project = Some(proj.clone());
                ui.set_merge_project_query(SharedString::default());
                reload_projects(&ui, &st);
                submit_merge_options(&st, &ui);
            } else {
                reload_projects(&ui, &st);
            }
        });
    }

    // 回调：批次准备（Preparing 阶段逐成员串行）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_batch_prepare(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let selected: Vec<i64> = st.batch_selected.lock().unwrap().iter().copied().collect();
            if selected.is_empty() { error_toast(&ui, "请先勾选批次成员。"); return; }
            let rows = st.db.list_projects_with_cache(false).unwrap_or_default();
            let mut members = Vec::new();
            for id in &selected {
                if let Some((p, ..)) = rows.iter().find(|(pp, ..)| pp.id == *id) {
                    let repo_key: String = st.db.write(|c| {
                        Ok(c.query_row(
                            "SELECT COALESCE(repo_key,'') FROM projects WHERE id=?1",
                            rusqlite::params![p.id], |r| r.get(0))?)
                    }).unwrap_or_default();
                    if repo_key.is_empty() { error_toast(&ui, &format!("{} 缺少仓库身份", p.name)); return; }
                    members.push(BatchCandidate {
                        project_id: p.id, project_name: p.name.clone(),
                        repo_key, worktree: PathBuf::from(&p.path_display),
                    });
                }
            }
            let (source, target) = {
                let s = st.merge_selection.lock().unwrap();
                let source = ui.get_merge_source_index().checked_sub(1).and_then(|i| usize::try_from(i).ok()).and_then(|i| s.batch_source_matches.get(i));
                let target = ui.get_merge_target_index().checked_sub(1).and_then(|i| usize::try_from(i).ok()).and_then(|i| s.batch_target_matches.get(i));
                let kinds_ok = source.map(|r| r.kind) == Some(if ui.get_merge_local_source() { merge_selection::RefKind::Local } else { merge_selection::RefKind::Origin })
                    && target.map(|r| r.kind) == Some(if ui.get_merge_remote_baseline() { merge_selection::RefKind::Origin } else { merge_selection::RefKind::Local });
                if s.accepted_generation != Some(s.generation) || !kinds_ok || source != s.batch_source.as_ref() || target != s.batch_target.as_ref() {
                    error_toast(&ui, "请明确选择当前列表中的批次源与目标分支。"); return;
                }
                (source.unwrap().short.clone(), target.unwrap().short.clone())
            };
            let remote_name = members.first().map(|m| guess_remote(&st, m.project_id)).unwrap_or_default();
            let spec = BatchSpec {
                source, target,
                baseline: if ui.get_merge_remote_baseline() { Baseline::Remote } else { Baseline::Local },
                remote_name, use_local_source: ui.get_merge_local_source(),
                boot_id: st.boot_id.clone(),
            };
            ui.set_batch_state(SharedString::from("Preparing…"));
            let st = st.clone();
            let ui_weak = ui_weak.clone();
            submit(st.clone(), &ui, "batch-prepare", None, move |cancel| {
                let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
                let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
                let be = BatchEngine { db: &st.db, git: g, logs_dir: st.logs_dir.clone() };
                let batch_id = be.prepare(&members, &spec, cancel)?;
                *st.batch.lock().unwrap() = Some(batch_id.clone());
                let (state, ready, total): (String, i64, i64) = st.db.write(|c| {
                    Ok(c.query_row(
                        "SELECT state,members_ready,members_total FROM batches WHERE id=?1",
                        rusqlite::params![&batch_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
                })?;
                let can_freeze = state == "Preparing" && ready == total;
                let ui_weak = ui_weak.clone();
                let bid = batch_id.clone();
                let st_ui = st.clone();
                let rows_ui = batch_rows(&st_ui, &batch_id);
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_batch_id(SharedString::from(bid.clone()));
                        ui.set_batch_state(SharedString::from(state.clone()));
                        ui.set_batch_can_freeze(can_freeze);
                        ui.set_batch_rows(slint::ModelRc::new(VecModel::from(rows_ui)));
                        if !can_freeze {
                            ui.set_batch_summary(SharedString::from("存在失败成员；原批次不重跑，请新建。"));
                        }
                    }
                }).ok();
                Ok(format!("批次 {} 准备完成（{ready}/{total}）", batch_id))
            });
        });
    }

    // 回调：批次冻结
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_batch_freeze(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some(batch_id) = st.batch.lock().unwrap().clone() else { error_toast(&ui, "尚无批次。"); return };
            let st = st.clone();
            let ui_weak = ui_weak.clone();
            submit(st.clone(), &ui, "batch-freeze", None, move |_| {
                let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
                let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
                let be = BatchEngine { db: &st.db, git: g, logs_dir: st.logs_dir.clone() };
                be.freeze(&batch_id)?;
                let ui_weak = ui_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_batch_state(SharedString::from("ReadyToCommit（已冻结，等待显式确认）"));
                        ui.set_batch_can_freeze(false);
                        ui.set_batch_can_commit(true);
                    }
                }).ok();
                Ok("批次已冻结（ReadyToCommit）".into())
            });
        });
    }

    // 回调：批次确认提交（严格串行）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_batch_commit(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let Some(batch_id) = st.batch.lock().unwrap().clone() else { error_toast(&ui, "尚无批次。"); return };
            let st = st.clone();
            let ui_weak = ui_weak.clone();
            submit(st.clone(), &ui, "batch-commit", None, move |cancel| {
                let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
                let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
                let be = BatchEngine { db: &st.db, git: g, logs_dir: st.logs_dir.clone() };
                let msg = be.commit(&batch_id, cancel)?;
                let st_ui = st.clone();
                let rows_ui = batch_rows(&st_ui, &batch_id);
                let (state,): (String,) = st.db.write(|c| {
                    Ok(c.query_row(
                        "SELECT state FROM batches WHERE id=?1", rusqlite::params![&batch_id], |r| Ok((r.get(0)?,)))?)
                })?;
                let ui_weak = ui_weak.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_batch_state(SharedString::from(state));
                        ui.set_batch_can_commit(false);
                        ui.set_batch_rows(slint::ModelRc::new(VecModel::from(rows_ui)));
                        reload_transactions(&ui, &st_ui);
                        reload_ops(&ui, &st_ui);
                    }
                }).ok();
                Ok(msg)
            });
        });
    }

    // 回调：设置保存
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_save_settings(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let path_in = ui.get_input_git_path().to_string();
            let st = st.clone();
            let _ = st.db.set_setting("git_path", serde_json::json!(path_in));
            toast(&ui, "设置已保存（settings 表持久化）。");
        });
    }

    // 回调：取消（共享取消组；不撤回已派发操作）
    {
        let st = state.clone();
        ui.on_cancel_op(move || {
            if let Ok(s) = st.scheduler.lock() { s.cancel("default"); }
        });
    }

    // Dispatcher：轮询调度事件；更新 toast / busy。
    let ui_weak = ui.as_weak();
    let poll_state = state.clone();
    let poll = std::thread::spawn(move || {
        loop {
            let event = poll_state.scheduler.lock().ok().and_then(|s| s.poll_outcome());
            match event {
                Some(outcome) => {
                    poll_state.inflight.fetch_sub(1, Ordering::SeqCst);
                    let (detail, is_err) = match &outcome {
                        JobOutcome::Completed { detail, .. } => (detail.clone(), false),
                        JobOutcome::Failed { error, .. } => (error.clone(), true),
                        JobOutcome::Cancelled { .. } => ("已取消".into(), false),
                    };
                    let state_ui = poll_state.clone();
                    slint::invoke_from_event_loop({
                        let ui = ui_weak.clone();
                        move || {
                            if let Some(ui) = ui.upgrade() {
                                if !detail.is_empty() { show_toast(&ui, &detail, is_err); }
                                if state_ui.inflight.load(Ordering::SeqCst) == 0 { ui.set_busy(false); }
                            }
                        }
                    }).ok();
                }
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    });

    ui.run().map_err(|e| GfmError::Config(format!("UI 运行失败: {e}")))?;
    drop(poll);
    if let Ok(mut s) = state.scheduler.lock() { s.shutdown(Duration::from_secs(2)); }
    Ok(())
}

fn batch_rows(st: &AppState, batch_id: &str) -> Vec<BatchRowItem> {
    let rows: Vec<(i64, String, String, Option<String>)> = st.db.write(|c| {
        let mut stmt = c.prepare(
            "SELECT seq,project_name,member_state,COALESCE(no_write_evidence_json,'') FROM batch_members
             WHERE batch_id=?1 ORDER BY seq")?;
        let rows = stmt.query_map(rusqlite::params![batch_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
    }).unwrap_or_default();
    rows.into_iter().map(|(seq, name, state, evidence)| {
        let detail = evidence.unwrap_or_default();
        BatchRowItem {
            seq: SharedString::from(seq.to_string()),
            project: SharedString::from(name),
            state: SharedString::from(state),
            detail: SharedString::from(detail),
        }
    }).collect()
}

fn guess_remote(st: &AppState, _project_id: i64) -> String {
    // remote 名仅用于展示；执行一律走冻结端点解析。v1 约定 origin。
    let _ = st;
    "origin".into()
}

pub(crate) fn lookup_status(st: &AppState, pid: i64) -> Option<String> {
    st.db.list_projects_with_cache(false).ok()?
        .iter().find(|(p, ..)| p.id == pid)
        .map(|(p, ..)| status_text(&p.status).to_string())
}

fn choose_project_folder(st: Arc<AppState>, ui: &AppWindow, purpose: FolderPurpose) {
    if ui.get_folder_picker_open() || ui.get_busy() { return; }
    ui.set_folder_picker_open(true);
    let weak = ui.as_weak();
    // Leave the Slint input callback before entering the native modal message loop.
    if let Err(e) = slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let choice = native_window::choose_folder(ui.window(), purpose);
        ui.set_folder_picker_open(false);
        match choice {
            Ok(Some(path)) => match purpose {
                FolderPurpose::Repository => trigger_add_project(st, &ui, weak, path),
                FolderPurpose::ScanRoot => trigger_scan_root(st, &ui, weak, path),
            },
            Ok(None) => {},
            Err(e) => error_toast(&ui, &e.to_string()),
        }
    }) {
        ui.set_folder_picker_open(false);
        error_toast(ui, &format!("无法打开文件夹选择器：{e}"));
    }
}

fn trigger_add_project(st: Arc<AppState>, ui: &AppWindow, ui_weak: slint::Weak<AppWindow>, path_in: String) {
    submit(st.clone(), ui, "add", None, move |_| {
        let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
        let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测；请先在设置中检测 git.exe".into())) };
        let row = service::add_project(&st.db, g, &path_in, &st.boot_id)?;
        let msg = format!("已添加项目 {}（{}）", row.name, row.path_display);
        let st_ui = st.clone();
        slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() { reload_projects(&ui, &st_ui); submit_merge_options(&st_ui, &ui); }
        }).ok();
        Ok(msg)
    });
}

fn trigger_scan_root(st: Arc<AppState>, ui: &AppWindow, ui_weak: slint::Weak<AppWindow>, path_in: String) {
    submit(st.clone(), ui, "scan", None, move |_| {
        let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
        let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
        let (_added, msg) = service::scan_root(&st.db, g, &path_in, &st.boot_id)?;
        let ui_weak = ui_weak.clone();
        let st_ui = st.clone();
        slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                reload_projects(&ui, &st_ui);
                submit_merge_options(&st_ui, &ui);
            }
        }).ok();
        Ok(msg)
    });
}

fn open_project_and_load(
    st: Arc<AppState>,
    ui: &AppWindow,
    ui_weak: slint::Weak<AppWindow>,
    id: i32,
    target_page: Page,
) {
    let Some((pid, path, name)) = project_by_id(&st, id as i64) else { return };
    ui.set_selected_project(id);
    if let Some(v) = st.db.list_project_views(false).unwrap_or_default().into_iter().find(|v| v.row.id == pid) {
        sync_selected_project_props(ui, &v);
    } else {
        ui.set_selected_project_name(SharedString::from(name.clone()));
        ui.set_selected_project_path(SharedString::from(path.clone()));
    }
    let project = ProjectChoice { id: pid, path: path.clone(), name: name.clone() };
    st.merge_selection.lock().unwrap().project = Some(project.clone());
    ui.set_merge_project_selected_label(SharedString::from(project.label()));
    ui.set_merge_project_query(SharedString::default());
    let views = st.db.list_project_views(false).unwrap_or_default();
    refresh_merge_project_matches(ui, &st, &views);
    submit_merge_options(&st, ui);
    ui.set_active_page(target_page);
    let generation = st.branch_load_generation.fetch_add(1, Ordering::SeqCst) + 1;
    if let Ok(mut cache) = st.branches_cache.lock() { cache.clear(); }
    apply_branch_filter(ui, &st);
    ui.set_branches(slint::ModelRc::new(VecModel::from(Vec::<BranchItem>::new())));
    let path_buf = PathBuf::from(path);
    submit(st.clone(), ui, "branches", None, move |_| {
        let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
        let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
        let branches = service::list_branches(g, &path_buf)?;
        let items: Vec<BranchItem> = branches.iter().map(|b| BranchItem {
            name: SharedString::from(b.name.clone()),
            oid: SharedString::from(short_oid(&b.oid)),
            kind: SharedString::from(if b.is_remote { "remote" } else { "local" }),
            checked: b.checked_out,
            gone: b.gone,
        }).collect();
        let ui_weak = ui_weak.clone();
        let st_ui = st.clone();
        slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                if st_ui.branch_load_generation.load(Ordering::SeqCst) != generation || ui.get_selected_project() as i64 != pid { return; }
                if let Ok(mut cache) = st_ui.branches_cache.lock() { *cache = branches; }
                ui.set_branches(slint::ModelRc::new(VecModel::from(items)));
                apply_branch_filter(&ui, &st_ui);
                if let Some(row) = lookup_status(&st_ui, pid) {
                    ui.set_selected_project_status(SharedString::from(row));
                }
            }
        }).ok();
        Ok(format!("已载入 {} 分支", name))
    });
}

fn trigger_single_merge(
    st: Arc<AppState>,
    ui: &AppWindow,
    ui_weak: slint::Weak<AppWindow>,
    project: ProjectChoice,
    source: String,
    target: String,
    baseline: Baseline,
    use_local_source: bool,
) {
    let pid = project.id;
    let Some((_, path, pname)) = project_by_id(&st, pid) else { error_toast(ui, "所选项目已不存在，请重新选择。"); return };
    if path != project.path || pname != project.name {
        error_toast(ui, "所选项目已更改，请重新选择。"); return;
    }
    let result_generation = {
        let mut selection = st.merge_selection.lock().unwrap();
        if selection.project.as_ref() != Some(&project) { error_toast(ui, "所选项目已更改。"); return; }
        selection.invalidate_result();
        selection.result_generation
    };
    ui.set_result_visible(false);
    let repo_key: String = st.db.write(|c| {
        Ok(c.query_row(
            "SELECT repo_key FROM projects WHERE id=?1", rusqlite::params![pid], |r| r.get(0))?)
    }).unwrap_or_default();
    if repo_key.is_empty() { error_toast(ui, "项目缺少仓库身份；请先刷新。"); return; }
    let remote_name = guess_remote(&st, pid);
    submit(st.clone(), ui, "merge", Some(repo_key.clone()), move |cancel| {
        let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
        let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
        let engine = MergeEngine { db: &st.db, git: g, logs_dir: st.logs_dir.clone() };
        let req = MergeRequest {
            project_id: pid, project_name: pname.clone(), repo_key: repo_key.clone(),
            worktree: PathBuf::from(&path), source: source.clone(), target: target.clone(),
            baseline, remote_name: remote_name.clone(), use_local_source,
            boot_id: st.boot_id.clone(), batch_id: None, stop_at_effect_ready: false,
        };
        let result = engine.prepare_merge(&req, cancel)?;
        let ui_weak = ui_weak.clone();
        let st_ui = st.clone();
        let r = result.clone();
        let source_kind = if use_local_source { "本地源" } else { "远端源" };
        let base_kind = match baseline { Baseline::Remote => "远端基线", Baseline::Local => "本地基线" };
        let attribution = format!("{} — {} · {} ({}) → {} ({})", pname, path, source, source_kind, target, base_kind);
        let hint_with_check = if r.manual_apply_hint.is_empty() {
            String::new()
        } else {
            format!("{}\n提示：手动执行前请先核实目标仓库当前检出分支是否为 {}。", r.manual_apply_hint, target)
        };
        slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui_weak.upgrade() {
                let current = st_ui.merge_selection.lock().unwrap().result_generation == result_generation;
                reload_transactions(&ui, &st_ui);
                reload_ops(&ui, &st_ui);
                if !current { return; }
                let conflicts = r.conflicts.join("\n");
                if conflicts.is_empty() {
                    ui.set_result_ok(true);
                    ui.set_result_title(SharedString::from(format!("准备完成 · {}", r.form.as_str())));
                    ui.set_result_conflicts(SharedString::from(""));
                    ui.set_result_hint(SharedString::from(hint_with_check));
                } else {
                    ui.set_result_ok(false);
                    ui.set_result_title(SharedString::from("合并存在冲突；未产生结果，未锚定"));
                    ui.set_result_conflicts(SharedString::from(conflicts));
                    ui.set_result_hint(SharedString::from("请解决冲突后重新发起新事务。"));
                }
                ui.set_result_attribution(SharedString::from(attribution));
                ui.set_result_form(SharedString::from(r.form.as_str()));
                ui.set_result_oid(SharedString::from(r.result_oid.clone()));
                ui.set_result_ref(SharedString::from(r.result_ref.clone()));
                ui.set_result_visible(true);
            }
        }).ok();
        if result.conflicts.is_empty() {
            Ok(format!("合并准备完成：{}", result.result_ref))
        } else {
            Err(GfmError::RepoState { code: "E_MERGE_CONFLICT", detail: "存在冲突文件".into() })
        }
    });
}
