//! 应用装配：数据目录 → SQLite → 新 boot_id → Slint 事件循环。
//! 所有 UI 回调只入队（调度器 Job），绝不同步等待 Git；结果经 Dispatcher 回流。
//! 任务闭包可捕获 ui weak 直接更新界面；DB 快照读取在 UI 线程内完成。

use crate::db::{now_secs, Db};
use crate::diag;
use crate::error::{GfmError, Result, redact};
use crate::git::{self, GitRunner};
use crate::merge::{Baseline, BatchCandidate, BatchEngine, BatchSpec, ExecuteMergeResult, LocalApplyMode, MergeEngine, MergeProgress, MergeRequest, PushRequest, PushStatus, ZERO_OID};
use crate::merge_selection::{self, BatchSelection, ProjectChoice, RefKind, Selection};
use crate::native_window::{self, FolderPurpose, RendererPreference, SelectedRenderer};
use crate::sched::{Job, JobId, JobOutcome, RepoKey, Scheduler};
use crate::service;
use slint::{ComponentHandle, Model, SharedString, VecModel};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use windows::Win32::Graphics::DirectWrite::{DWRITE_FACTORY_TYPE_SHARED, DWriteCreateFactory, IDWriteFactory};
use windows::core::{BOOL, PCWSTR};

slint::include_modules!();

#[path = "delete_ui.rs"]
mod delete_ui;

#[derive(Clone)]
struct LastMergeContext {
    tx_id: String,
    project_id: i64,
    project_name: String,
    repo_key: String,
    worktree: PathBuf,
    target: String,
    remote_name: String,
    result_oid: String,
    result_ref: String,
    expected_old: String,
    result_generation: u64,
    pushed: bool,
}

pub struct AppState {
    pub db: Arc<Db>,
    pub git: Arc<Mutex<Option<GitRunner>>>,
    pub scheduler: Mutex<Scheduler>,
    pub boot_id: String,
    pub logs_dir: PathBuf,
    pub inflight: AtomicUsize,
    pub batch: Mutex<Option<String>>,
    pub batch_selected: Mutex<HashSet<i64>>,
    batch_selection: Mutex<BatchSelection>,
    pub branches_cache: Mutex<Vec<crate::model::BranchRow>>,
    merge_selection: Mutex<Selection>,
    last_merge: Mutex<Option<LastMergeContext>>,
    merge_log_lines: Mutex<Vec<String>>,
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
/// 第二个实例打开失败 → 拒绝启动。RAII 守卫在优雅退出或回退重启时关闭句柄释放锁；
/// 异常崩溃时由 OS 回收。
pub struct InstanceLock(isize);

impl Drop for InstanceLock {
    fn drop(&mut self) {
        if self.0 != 0 && self.0 != -1 {
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0 as _);
            }
        }
    }
}

pub fn acquire_instance_lock_guard(data_dir: &std::path::Path) -> Result<InstanceLock> {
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
            let os_err = std::io::Error::last_os_error();
            return match os_err.raw_os_error() {
                Some(32) => Err(GfmError::Config(
                    "数据目录已被另一个 GitFlow Manager 实例占用（instance.lock 独占）。".into(),
                )),
                Some(code) => Err(GfmError::Config(format!(
                    "无法打开实例锁文件 {}（Win32 错误 {code}: {os_err}）。",
                    path.display()
                ))),
                None => Err(GfmError::Config(format!(
                    "无法打开实例锁文件 {}（{os_err}）。",
                    path.display()
                ))),
            };
        }
        Ok(InstanceLock(handle as isize))
    }
}

pub fn acquire_instance_lock(data_dir: &std::path::Path) -> Result<()> {
    let guard = acquire_instance_lock_guard(data_dir)?;
    std::mem::forget(guard);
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

/// 已安装字体族检测：查询 DirectWrite 系统字体集合（Slint 1.19 的字体族匹配同样基于它）。
fn installed_font_family(candidates: &[&'static str]) -> Option<&'static str> {
    // SAFETY: 只调用系统字体集合的只读 COM 方法，不传出任何指针。
    let collection = unsafe {
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let mut collection = None;
        factory.GetSystemFontCollection(&mut collection, false).ok()?;
        collection?
    };
    candidates.iter().copied().find(|candidate| {
        let wide: Vec<u16> = candidate.encode_utf16().chain(std::iter::once(0)).collect();
        let mut index = 0u32;
        let mut exists = BOOL(0);
        matches!(
            unsafe { collection.FindFamilyName(PCWSTR(wide.as_ptr()), &mut index, &mut exists) },
            Ok(()) if exists.as_bool()
        )
    })
}

fn system_ui_font_family() -> Option<&'static str> {
    // DirectWrite 把 Win11 可变字体登记为 Text/Display/Small 三种光学尺寸；正文用 Text。
    installed_font_family(&["Segoe UI Variable Text", "Segoe UI Variable", "Segoe UI"])
}

fn system_cjk_font_family() -> Option<&'static str> {
    const CANDIDATES: [&str; 7] = [
        "Microsoft YaHei UI",
        "Microsoft YaHei",
        "Noto Sans SC",
        "Noto Sans CJK SC",
        "DengXian",
        "SimHei",
        "SimSun",
    ];
    installed_font_family(&CANDIDATES)
}

/// 等宽字体链：Consolas -> Cascadia Mono -> Courier New；仅使用系统已安装字体。
fn system_mono_font_family() -> Option<&'static str> {
    installed_font_family(&["Consolas", "Cascadia Mono", "Courier New"])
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
        g.clone()
    };
    let valid_cnt = valid_ids.len() as i32;
    let invalid_cnt = (views.len() as i32) - valid_cnt;
    let items: Vec<ProjectItem> = views.iter().map(|v| to_project_item(v, &selected)).collect();
    ui.set_projects(slint::ModelRc::new(VecModel::from(items)));
    publish_batch_projects(ui, st);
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
    submit_batch_options(st, ui, false);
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

    // 总览页独立搜索（不继承项目管理页的「全部/有效/异常」筛选）
    let oq = ui.get_overview_search().to_string().to_ascii_lowercase();
    let overview: Vec<ProjectItem> = views.iter().filter(|v| {
        let q = oq.trim();
        q.is_empty()
            || v.row.name.to_ascii_lowercase().contains(q)
            || v.row.path_display.to_ascii_lowercase().contains(q)
    }).map(|v| to_project_item(v, selected)).collect();
    ui.set_overview_projects(slint::ModelRc::new(VecModel::from(overview)));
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
    let (source, target, source_index, target_index) = {
        let mut s = st.merge_selection.lock().unwrap();
        s.filter_branches(ui.get_merge_local_source(), ui.get_merge_remote_baseline(),
            ui.get_merge_source_query().as_str(), ui.get_merge_target_query().as_str());
        let view = |matches: &[merge_selection::Candidate], selected| {
            let index = matches.iter().position(|r| Some(r) == selected).map_or(-1, |i| i as i32);
            let labels = matches.iter().map(|r| SharedString::from(r.label())).collect::<Vec<_>>();
            (labels, index)
        };
        let (source, source_index) = view(&s.source_matches, s.source.as_ref());
        let (target, target_index) = view(&s.target_matches, s.target.as_ref());
        (source, target, source_index, target_index)
    };
    ui.set_merge_single_source_index(source_index);
    ui.set_merge_single_target_index(target_index);
    ui.set_merge_single_source_options(slint::ModelRc::new(VecModel::from(source)));
    ui.set_merge_single_target_options(slint::ModelRc::new(VecModel::from(target)));
    ui.set_result_visible(false);
    ui.set_can_push_result(false);
    if let Ok(mut lm) = st.last_merge.lock() { *lm = None; }
    clear_merge_log(ui, st);
    sync_quick_preset_props(ui, st);
}

fn sync_quick_preset_props(ui: &AppWindow, st: &AppState) {
    let quick = st.merge_selection.lock().unwrap().quick_pair();
    match quick {
        Some((_proj, src, tgt, use_local, _remote_base)) => {
            ui.set_quick_preset_ready(true);
            ui.set_quick_source_label(SharedString::from(src.short.clone()));
            ui.set_quick_target_label(SharedString::from(tgt.short.clone()));
            let hint = if use_local {
                format!("本地源 · {} → 本地 {}（先 Fetch 再合并落地）", src.short, tgt.short)
            } else {
                format!("远端源 · origin/{} → origin/{}（以本次 Fetch 快照为准）", src.short, tgt.short)
            };
            ui.set_quick_mode_hint(SharedString::from(hint));
        }
        None => {
            ui.set_quick_preset_ready(false);
            ui.set_quick_source_label(SharedString::from("develop"));
            ui.set_quick_target_label(SharedString::from("master"));
            ui.set_quick_mode_hint(SharedString::from("尚未匹配 develop → master/main 预设"));
        }
    }
}

fn publish_batch_projects(ui: &AppWindow, st: &AppState) {
    let selected = st.batch_selected.lock().unwrap().clone();
    let only_selected = ui.get_batch_only_selected();
    // 「仅看已选」用于核对完整成员列表，忽略之前的搜索词。
    let query = ui.get_batch_project_search().trim().to_lowercase();
    let items: Vec<_> = ui.get_projects().iter().filter_map(|mut p| {
        p.batch_selected = selected.contains(&i64::from(p.id));
        let visible = if only_selected { p.batch_selected } else {
            p.name.to_lowercase().contains(&query) || p.path.to_lowercase().contains(&query)
                || p.branch.to_lowercase().contains(&query)
        };
        visible.then_some(p)
    }).collect();
    ui.set_batch_project_count(selected.len() as i32);
    ui.set_batch_projects(slint::ModelRc::new(VecModel::from(items)));
}

fn batch_ref_kinds(ui: &AppWindow) -> (RefKind, RefKind) {
    (if ui.get_batch_local_source() { RefKind::Local } else { RefKind::Origin },
     if ui.get_batch_remote_baseline() { RefKind::Origin } else { RefKind::Local })
}

fn publish_batch_candidates(ui: &AppWindow, st: &AppState) {
    let (source_kind, target_kind) = batch_ref_kinds(ui);
    let batch = st.batch_selection.lock().unwrap();
    let labels = |kind, query: &str| {
        batch.matches(kind, query).iter().map(|r| SharedString::from(r.label())).collect::<Vec<_>>()
    };
    let source = labels(source_kind, ui.get_batch_source_query().as_str());
    let target = labels(target_kind, ui.get_batch_target_query().as_str());
    let same_branch = batch.source.as_ref().zip(batch.target.as_ref())
        .is_some_and(|(source, target)| source.short == target.short);
    ui.set_batch_source_options(slint::ModelRc::new(VecModel::from(source)));
    ui.set_batch_target_options(slint::ModelRc::new(VecModel::from(target)));
    ui.set_batch_same_branch(same_branch);
    ui.set_batch_has_pair(batch.selected(source_kind, target_kind).is_some());
}

fn reset_batch_fields(ui: &AppWindow) {
    ui.set_batch_source_query(SharedString::default());
    ui.set_batch_target_query(SharedString::default());
    ui.set_batch_source_text(SharedString::default());
    ui.set_batch_target_text(SharedString::default());
    ui.set_batch_source_open(false);
    ui.set_batch_target_open(false);
}

fn edit_batch_branch(ui: &AppWindow, st: &AppState, source: bool, query: SharedString) {
    if source {
        st.batch_selection.lock().unwrap().source = None;
        ui.set_batch_source_query(query);
    } else {
        st.batch_selection.lock().unwrap().target = None;
        ui.set_batch_target_query(query);
    }
    publish_batch_candidates(ui, st);
}

fn choose_batch_branch(ui: &AppWindow, st: &AppState, source: bool, index: i32) {
    let Ok(index) = usize::try_from(index) else { return };
    let (source_kind, target_kind) = batch_ref_kinds(ui);
    let mut batch = st.batch_selection.lock().unwrap();
    if source {
        batch.source = batch.matches(source_kind, ui.get_batch_source_query().as_str()).into_iter().nth(index);
        ui.set_batch_source_text(batch.source.as_ref().map(|r| r.label().into()).unwrap_or_default());
        ui.set_batch_source_query(SharedString::default());
    } else {
        batch.target = batch.matches(target_kind, ui.get_batch_target_query().as_str()).into_iter().nth(index);
        ui.set_batch_target_text(batch.target.as_ref().map(|r| r.label().into()).unwrap_or_default());
        ui.set_batch_target_query(SharedString::default());
    }
    drop(batch);
    publish_batch_candidates(ui, st);
}

fn submit_batch_options(st: &Arc<AppState>, ui: &AppWindow, force: bool) {
    let selected = st.batch_selected.lock().unwrap().clone();
    let members: Vec<_> = ui.get_projects().iter().filter(|p| selected.contains(&i64::from(p.id)))
        .map(|p| ProjectChoice { id: i64::from(p.id), name: p.name.to_string(), path: p.path.to_string() })
        .collect();
    let generation = {
        let mut batch = st.batch_selection.lock().unwrap();
        if !force && batch.members == members { return; }
        batch.begin_load(members.clone())
    };
    reset_batch_fields(ui);
    publish_batch_candidates(ui, st);
    ui.set_batch_options_loading(!members.is_empty());
    if members.is_empty() {
        ui.set_batch_options_status("勾选项目后加载共同分支。".into());
        return;
    }

    ui.set_batch_options_status("正在读取已选项目的分支…".into());
    let st_job = st.clone();
    let weak = ui.as_weak();
    let queued = submit(st.clone(), ui, "batch-options", None, move |cancel| {
        let result = (|| {
            let g = st_job.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
            let git = g.as_ref().ok_or_else(|| GfmError::GitEnv("Git 未检测".into()))?;
            let mut lists = Vec::with_capacity(members.len());
            for member in members {
                if cancel.load(Ordering::Relaxed) { return Err(GfmError::Cancelled); }
                lists.push(merge_selection::read_candidates(git, std::path::Path::new(&member.path))
                    .map_err(|e| GfmError::Config(format!("{}：{e}", member.label())))?);
            }
            Ok(merge_selection::common_refs(lists))
        })();
        slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else { return };
            let (refs, status) = match result {
                Ok(refs) => (refs, "候选分支须同时存在于所有已选项目。远端选项读取 origin 跟踪分支。".into()),
                Err(e) => (Vec::new(), format!("加载共同分支失败：{e}")),
            };
            if !st_job.batch_selection.lock().unwrap().complete(generation, refs) { return; }
            ui.set_batch_options_loading(false);
            ui.set_batch_options_status(status.into());
            publish_batch_candidates(&ui, &st_job);
        }).ok();
        Ok(String::new())
    });
    if !queued {
        ui.set_batch_options_loading(false);
        ui.set_batch_options_status("分支加载未入队，请刷新分支。".into());
    }
}

/// Selection and publication are keyed by project ID and a monotonically changing generation.
fn submit_merge_options(st: &Arc<AppState>, ui: &AppWindow) {
    let (project, generation) = {
        let mut s = st.merge_selection.lock().unwrap();
        let project = s.project.clone();
        let generation = s.begin_load();
        (project, generation)
    };
    ui.set_merge_source_query(SharedString::default());
    ui.set_merge_target_query(SharedString::default());
    ui.set_merge_single_source_combo_text(SharedString::default());
    ui.set_merge_single_target_combo_text(SharedString::default());
    ui.set_merge_single_source_open(false);
    ui.set_merge_single_target_open(false);
    publish_merge_candidates(ui, st);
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
                        } else if let Some((_p, src, tgt, use_local, _rb)) = s.quick_pair() {
                            let prefix = if use_local { "" } else { "origin/" };
                            format!("已加载 本地 {local_cnt} / origin {origin_cnt} 个分支（{prefix}{} → {prefix}{} 快捷预设就绪）。", src.short, tgt.short)
                        } else {
                            format!("已加载 本地 {local_cnt} / origin {origin_cnt} 个分支；请选择源和目标分支。")
                        }
                    };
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
    ui.set_toast_kind(SharedString::from(if is_error { "err" } else { "ok" }));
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

const MAX_MERGE_LOG_LINES: usize = 200;

fn clear_merge_log(ui: &AppWindow, st: &AppState) {
    if ui.get_merge_running() {
        return;
    }
    if let Ok(mut lines) = st.merge_log_lines.lock() {
        lines.clear();
    }
    ui.set_merge_progress_step(0);
    ui.set_merge_progress_total(0);
    ui.set_merge_progress_stage(SharedString::default());
    ui.set_merge_exec_log(SharedString::default());
}

fn append_merge_log_line(ui: &AppWindow, st: &AppState, raw_line: &str) {
    let entry = format!("[{}] {}", diag::local_time_hms(), redact(raw_line));
    diag::info("merge", raw_line);
    let joined = {
        let mut guard = st.merge_log_lines.lock().unwrap();
        guard.push(entry);
        if guard.len() > MAX_MERGE_LOG_LINES {
            let overflow = guard.len() - MAX_MERGE_LOG_LINES;
            guard.drain(..overflow);
        }
        guard.join("\n")
    };
    ui.set_merge_exec_log(SharedString::from(joined));
}

fn post_merge_progress(
    st: &Arc<AppState>,
    ui_weak: &slint::Weak<AppWindow>,
    result_generation: u64,
    progress: MergeProgress,
) {
    let st_ui = st.clone();
    let weak = ui_weak.clone();
    slint::invoke_from_event_loop(move || {
        let Some(ui) = weak.upgrade() else { return };
        let current = st_ui.merge_selection.lock().unwrap().result_generation == result_generation;
        if !current {
            return;
        }
        ui.set_merge_progress_step(progress.step as i32);
        ui.set_merge_progress_total(progress.total as i32);
        ui.set_merge_progress_stage(SharedString::from(progress.stage));
        if !progress.log_line.is_empty() {
            append_merge_log_line(&ui, &st_ui, &progress.log_line);
        }
    })
    .ok();
}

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

#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    pub explicit_data_dir: Option<String>,
    pub git_path: String,
    pub renderer: Option<RendererPreference>,
    pub no_renderer_fallback: bool,
    pub mirror_stderr: bool,
    pub pass_console: bool,
}

/// 启动阶段打点：统一写入诊断日志（debug 或 `--console` 时同步输出 stderr）。
fn boot_trace(label: &str, t0: std::time::Instant) {
    diag::info("boot", &format!("{label} 完成（累计 {:.1?}）", t0.elapsed()));
}

pub fn run(explicit_data_dir: Option<&str>, git_path: &str) -> Result<()> {
    run_with_options(RunOptions {
        explicit_data_dir: explicit_data_dir.map(|s| s.to_string()),
        git_path: git_path.to_string(),
        mirror_stderr: cfg!(debug_assertions),
        ..Default::default()
    })
}

pub fn run_with_options(opts: RunOptions) -> Result<()> {
    let boot_t0 = std::time::Instant::now();
    diag::init_early(opts.mirror_stderr);
    diag::info(
        "boot",
        &format!("启动开始 version={} pid={}", env!("CARGO_PKG_VERSION"), std::process::id()),
    );

    let env_info = diag::collect_env_info();
    diag::info(
        "env",
        &format!(
            "os={} arch={} rdp={} gpus={:?} exe={} cwd={} localappdata={}",
            env_info.os_version,
            env_info.arch,
            env_info.is_rdp,
            env_info.gpu_adapters,
            env_info.exe_path,
            env_info.cwd,
            env_info.local_app_data
        ),
    );

    let data_dir = resolve_data_dir(opts.explicit_data_dir.as_deref())?;
    diag::info("boot", &format!("数据目录已解析: {}", data_dir.display()));
    let instance_lock = acquire_instance_lock_guard(&data_dir)?;
    diag::info("boot", "instance.lock 独占锁已取得");

    let boot_id = new_boot_id();
    let logs_dir = data_dir.join("logs");
    match diag::attach_session_log(&logs_dir, &boot_id) {
        Ok(p) => diag::info("boot", &format!("会话日志文件已打开: {}", p.display())),
        Err(e) => diag::warn("boot", &format!("无法打开会话日志文件 {}: {e}", logs_dir.display())),
    }

    let db_path = data_dir.join("data.db");
    let db = Db::open(&db_path, true)?;
    db.begin_boot(&boot_id)?;
    let stopped = db.stop_batches_on_boot()?;
    diag::info(
        "db",
        &format!(
            "SQLite 打开完成 path={} boot_id={} stopped_batches={stopped}",
            db_path.display(),
            boot_id
        ),
    );
    boot_trace("数据库与 boot", boot_t0);

    // 读取持久化设置（git 路径与渲染模式）。
    let settings = db.settings().unwrap_or_default();
    let saved_git_path = settings
        .get("git_path")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .unwrap_or_default();
    let effective_git_path = if opts.git_path.is_empty() {
        saved_git_path.clone()
    } else {
        opts.git_path.clone()
    };
    let db_renderer_pref = settings
        .get("renderer")
        .and_then(|v| v.as_str())
        .and_then(RendererPreference::parse);
    let env_renderer_pref = std::env::var("GFM_RENDERER")
        .ok()
        .as_deref()
        .and_then(RendererPreference::parse);
    let slint_backend_env = std::env::var("SLINT_BACKEND").ok();
    let ui_pending_path = logs_dir.join("ui-init.pending");
    let has_pending_ui_init = ui_pending_path.exists();

    let (effective_pref, selected_renderer, renderer_reason) = native_window::resolve_renderer(
        opts.renderer.or(env_renderer_pref),
        slint_backend_env.as_deref(),
        db_renderer_pref,
        env_info.is_rdp,
        &env_info.gpu_adapters,
        has_pending_ui_init,
    );
    diag::info(
        "ui",
        &format!(
            "渲染器决策: pref={} selected={} reason={}",
            effective_pref.as_str(),
            selected_renderer.as_slint_name(),
            renderer_reason
        ),
    );
    diag::set_active_renderer(selected_renderer.as_slint_name());

    if selected_renderer == SelectedRenderer::FemtoVG {
        let _ = std::fs::create_dir_all(&logs_dir);
        let _ = std::fs::write(&ui_pending_path, format!("boot_id={boot_id}\n"));
        diag::set_ui_init_pending(Some(ui_pending_path.clone()));
    } else {
        diag::set_ui_init_pending(None);
    }

    let scheduler = Scheduler::with_budget(3)?;

    native_window::select_backend(selected_renderer)
        .map_err(|e| GfmError::Config(format!("UI 后端初始化失败 ({}): {e}", selected_renderer.as_slint_name())))?;
    let ui = AppWindow::new().map_err(|e| GfmError::Config(format!("UI 初始化失败: {e}")))?;
    // Slint uses its shared font database and script-aware fallback for text.
    // FemtoVG prefers the Windows UI family; software prefers an installed CJK
    // face because its fallback path resolves one family for each text run.
    let latin_family = system_ui_font_family().unwrap_or("Segoe UI");
    let cjk_family = system_cjk_font_family();
    let ui_font_family = match selected_renderer {
        SelectedRenderer::FemtoVG => Some(latin_family),
        SelectedRenderer::Software => cjk_family,
    };
    let saved_theme_dark = settings
        .get("theme")
        .and_then(|v| v.as_str())
        .map(|v| v.eq_ignore_ascii_case("dark"))
        .unwrap_or(false);
    let mono_family = system_mono_font_family().unwrap_or("Consolas");
    let theme = ui.global::<Theme>();
    theme.set_latin_family(latin_family.into());
    if let Some(family) = cjk_family {
        theme.set_cjk_family(family.into());
    }
    theme.set_mono_family(mono_family.into());
    theme.set_dark(saved_theme_dark);
    theme.on_is_latin(|text| text.is_ascii());
    ui.set_input_theme_mode(if saved_theme_dark { 1 } else { 0 });
    ui.set_dark_theme(saved_theme_dark);
    if let Some(family) = ui_font_family {
        ui.set_ui_font_family(family.into());
        diag::info("ui", &format!(
            "界面字体族: {family}，西文与数字: {latin_family}，中文: {}，等宽: {mono_family}，主题: {}",
            cjk_family.unwrap_or("系统回退"),
            if saved_theme_dark { "dark" } else { "light" }
        ));
    } else {
        diag::warn("ui", "未找到已安装的 Windows 中文界面字体，软件渲染将使用 Slint 默认字体");
        diag::info("ui", &format!("等宽字体: {mono_family}，主题: {}", if saved_theme_dark { "dark" } else { "light" }));
    }
    boot_trace("UI 后端与窗口创建", boot_t0);

    let window_ready = Arc::new(AtomicBool::new(false));
    let caption_window = ui.as_weak();
    let ready_flag = window_ready.clone();
    let pending_marker = ui_pending_path.clone();
    let renderer_name_log = selected_renderer.as_slint_name();
    slint::spawn_local(async move {
        if let Some(ui) = caption_window.upgrade() {
            let theme = ui.global::<Theme>();
            if native_window::configure_window(ui.window(), theme.get_bg_layer(), theme.get_t1()).await {
                ready_flag.store(true, Ordering::SeqCst);
                let _ = std::fs::remove_file(&pending_marker);
                diag::set_ui_init_pending(None);
                diag::info(
                    "ui",
                    &format!(
                        "主窗口创建并就绪 (renderer={renderer_name_log}, 累计 {:.1?})",
                        boot_t0.elapsed()
                    ),
                );
            } else {
                diag::warn("ui", "未能获取 winit 窗口句柄，主窗口就绪标记未置位");
            }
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
        batch_selection: Mutex::new(BatchSelection::default()),
        branches_cache: Mutex::new(Vec::new()),
        merge_selection: Mutex::new(Selection::default()),
        last_merge: Mutex::new(None),
        merge_log_lines: Mutex::new(Vec::new()),
        branch_load_generation: AtomicUsize::new(0),
    });

    ui.set_input_git_path(SharedString::from(saved_git_path));
    ui.set_app_version(env!("CARGO_PKG_VERSION").into());
    ui.set_app_data_dir(SharedString::from(data_dir.to_string_lossy().into_owned()));
    ui.set_app_logs_dir(SharedString::from(logs_dir.to_string_lossy().into_owned()));
    ui.set_app_renderer_active(SharedString::from(format!(
        "{} — {}",
        selected_renderer.display_label(),
        renderer_reason
    )));
    ui.set_app_renderer_name(SharedString::from(selected_renderer.as_slint_name()));
    ui.set_input_renderer_mode(
        db_renderer_pref.unwrap_or(RendererPreference::Auto).to_ui_index(),
    );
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
                diag::info("git", &format!("定位 git.exe: {}", exe.display()));
                let cache = st.db.settings().ok()
                    .and_then(|s| s.get("probe_cache").cloned())
                    .and_then(|v| serde_json::from_value::<git::ProbeCache>(v).ok());
                GitRunner::detect_with_cache(&exe, cache.as_ref()).map(|(r, fresh)| {
                    let _ = st.db.set_setting("probe_cache",
                        serde_json::to_value(&fresh).unwrap_or(serde_json::Value::Null));
                    r
                })
            });
            match &outcome {
                Ok(r) => {
                    let c = r.capabilities;
                    diag::info(
                        "git",
                        &format!(
                            "Git 探测完成 version={}.{}.{} fast={} classic={} read_baseline={} exe={}",
                            c.major, c.minor, c.patch, c.fast, c.classic, c.read_baseline, r.exe.display()
                        ),
                    );
                }
                Err(e) => diag::warn("git", &format!("Git 探测失败（只读模式继续）: {e}")),
            }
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
                        if ui.get_batch_project_count() > 0 {
                            submit_batch_options(&st, &ui, true);
                        }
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
            let project = usize::try_from(index).ok()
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
            if let Some(ui) = weak.upgrade() {
                st.merge_selection.lock().unwrap().source = None;
                ui.set_merge_source_query(query);
                publish_merge_candidates(&ui, &st);
            }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_target_query_changed(move |query| {
            if let Some(ui) = weak.upgrade() {
                st.merge_selection.lock().unwrap().target = None;
                ui.set_merge_target_query(query);
                publish_merge_candidates(&ui, &st);
            }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_mode_changed(move || {
            if let Some(ui) = weak.upgrade() {
                // 源/目标类型翻转后旧回显失效：清空回显，由重发布的候选列表重新选择。
                ui.set_merge_single_source_combo_text(SharedString::default());
                ui.set_merge_single_target_combo_text(SharedString::default());
                ui.set_merge_source_query(SharedString::default());
                ui.set_merge_target_query(SharedString::default());
                {
                    let mut selection = st.merge_selection.lock().unwrap();
                    selection.source = None;
                    selection.target = None;
                }
                publish_merge_candidates(&ui, &st);
            }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_source_chosen(move |index| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = st.merge_selection.lock().unwrap();
                    s.source = usize::try_from(index).ok().and_then(|i| s.source_matches.get(i).cloned());
                }
                // 回显标签；清空过滤词并按「全部同类型分支」重建候选，已选索引保持有效。
                ui.set_merge_single_source_combo_text(SharedString::from(
                    st.merge_selection.lock().unwrap().source.as_ref().map(|r| r.label()).unwrap_or_default()));
                ui.set_merge_source_query(SharedString::default());
                publish_merge_candidates(&ui, &st);
            }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_merge_target_chosen(move |index| {
            if let Some(ui) = weak.upgrade() {
                {
                    let mut s = st.merge_selection.lock().unwrap();
                    s.target = usize::try_from(index).ok().and_then(|i| s.target_matches.get(i).cloned());
                }
                ui.set_merge_single_target_combo_text(SharedString::from(
                    st.merge_selection.lock().unwrap().target.as_ref().map(|r| r.label()).unwrap_or_default()));
                ui.set_merge_target_query(SharedString::default());
                publish_merge_candidates(&ui, &st);
            }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_batch_source_chosen(move |index| {
            if let Some(ui) = weak.upgrade() { choose_batch_branch(&ui, &st, true, index); }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_batch_target_chosen(move |index| {
            if let Some(ui) = weak.upgrade() { choose_batch_branch(&ui, &st, false, index); }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_batch_source_edited(move |query| {
            if let Some(ui) = weak.upgrade() { edit_batch_branch(&ui, &st, true, query); }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_batch_target_edited(move |query| {
            if let Some(ui) = weak.upgrade() { edit_batch_branch(&ui, &st, false, query); }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_batch_mode_changed(move || {
            let Some(ui) = weak.upgrade() else { return };
            {
                let mut batch = st.batch_selection.lock().unwrap();
                batch.source = None;
                batch.target = None;
            }
            reset_batch_fields(&ui);
            publish_batch_candidates(&ui, &st);
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_batch_refresh_options(move || {
            if let Some(ui) = weak.upgrade() { submit_batch_options(&st, &ui, true); }
        });
    }
    {
        let st = state.clone(); let weak = ui.as_weak();
        ui.on_batch_filter_changed(move || {
            if let Some(ui) = weak.upgrade() { publish_batch_projects(&ui, &st); }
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
                    Err(e) => {
                        diag::warn("git", &format!("手动检测 Git 失败: {e}"));
                        (format!("检测失败: {e}"), false)
                    },
                };
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_git_ok(fast_ok);
                        ui.set_git_version(SharedString::from(text));
                        if fast_ok && ui.get_batch_project_count() > 0 {
                            submit_batch_options(&st, &ui, true);
                        }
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
            match service::archive_project(&st.db, id as i64) {
                Ok(()) => {
                    reload_projects(&ui, &st);
                    toast(&ui, "项目已归档（记录保留，不删除磁盘文件）。");
                }
                Err(error) => error_toast(&ui, &error.to_string()),
            }
        });
    }

    {
        let st = state.clone();
        let weak = ui.as_weak();
        ui.on_toggle_favorite(move |id| {
            let Some(ui) = weak.upgrade() else { return; };
            match st.db.write(|c| {
                c.execute("UPDATE projects SET favorite=1-favorite,updated_at=?2 WHERE id=?1 AND archived_at IS NULL", rusqlite::params![id as i64, now_secs()])?;
                Ok(())
            }) {
                Ok(()) => reload_projects(&ui, &st),
                Err(error) => error_toast(&ui, &error.to_string()),
            }
        });
    }

    // 回调：单项目实际合并（Fetch → 计算 + 私有锚点 → 安全落地本地分支）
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
                if remote { Baseline::Remote } else { Baseline::Local }, local, false);
        });
    }

    // 回调：单项目合并并推送
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_merge_and_push(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let local = ui.get_merge_local_source();
            let remote = ui.get_merge_remote_baseline();
            let chosen = st.merge_selection.lock().unwrap().selected(
                ui.get_merge_single_source_index(),
                ui.get_merge_single_target_index(), local, remote);
            let Some((project, source, target)) = chosen else { error_toast(&ui, "请选择当前项目的源与目标分支。"); return; };
            trigger_single_merge(st.clone(), &ui, ui_weak.clone(), project, source.short, target.short,
                if remote { Baseline::Remote } else { Baseline::Local }, local, true);
        });
    }

    // 回调：快捷合并（仅本地落地）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_quick_merge(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let choice = st.merge_selection.lock().unwrap().quick_pair();
            let Some((project, source, target, use_local, remote_base)) = choice else {
                error_toast(&ui, "未检测到 develop → master/main 分支预设，请使用「自选分支合并」。"); return;
            };
            trigger_single_merge(st.clone(), &ui, ui_weak.clone(), project,
                source.short, target.short,
                if remote_base { Baseline::Remote } else { Baseline::Local }, use_local, false);
        });
    }

    // 回调：快捷合并并一键推送
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_quick_merge_and_push(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let choice = st.merge_selection.lock().unwrap().quick_pair();
            let Some((project, source, target, use_local, remote_base)) = choice else {
                error_toast(&ui, "未检测到 develop → master/main 分支预设，请使用「自选分支合并」。"); return;
            };
            trigger_single_merge(st.clone(), &ui, ui_weak.clone(), project,
                source.short, target.short,
                if remote_base { Baseline::Remote } else { Baseline::Local }, use_local, true);
        });
    }

    // 回调：推送最近一次已合并的结果到远端
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_push_result(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let ctx = st.last_merge.lock().unwrap().clone();
            let Some(ctx) = ctx else {
                error_toast(&ui, "请先执行一次合并。");
                return;
            };
            if ctx.pushed {
                toast(&ui, "本次合并结果已推送到远端。");
                return;
            }
            ui.set_can_push_result(false);
            ui.set_merge_running(true);
            ui.set_merge_progress_step(0);
            ui.set_merge_progress_total(2);
            ui.set_merge_progress_stage(SharedString::from("正在排队等待推送…"));
            append_merge_log_line(
                &ui,
                &st,
                &format!("--- 开始推送远端：{} ({} → {}/{}) ---", ctx.project_name, ctx.target, ctx.remote_name, ctx.target),
            );

            let st_job = st.clone();
            let ui_weak = ui_weak.clone();
            let repo_key = ctx.repo_key.clone();
            let pid = ctx.project_id;
            let res_gen = ctx.result_generation;
            let queued = submit(st.clone(), &ui, "push", Some(repo_key.clone()), move |cancel| {
                let push_res = (|| -> Result<crate::merge::PushResult> {
                    let g = st_job.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
                    let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
                    let engine = MergeEngine { db: &st_job.db, git: g, logs_dir: st_job.logs_dir.clone() };
                    let push_req = PushRequest {
                        tx_id: ctx.tx_id.clone(),
                        project_id: ctx.project_id,
                        project_name: ctx.project_name.clone(),
                        repo_key: ctx.repo_key.clone(),
                        worktree: ctx.worktree.clone(),
                        target: ctx.target.clone(),
                        remote_name: ctx.remote_name.clone(),
                        result_oid: ctx.result_oid.clone(),
                        result_ref: ctx.result_ref.clone(),
                        expected_old: ctx.expected_old.clone(),
                        boot_id: st_job.boot_id.clone(),
                    };
                    let res = engine.push_prepared_with_progress(&push_req, cancel, &|p| {
                        post_merge_progress(&st_job, &ui_weak, res_gen, p);
                    });
                    let _ = service::refresh_project(&st_job.db, g, pid);
                    res
                })();
                let st_ui = st_job.clone();
                let ui_w = ui_weak.clone();
                match push_res {
                    Ok(pr) => {
                        let summary = pr.summary.clone();
                        let remote_ref = pr.remote_ref.clone();
                        slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                reload_projects(&ui, &st_ui);
                                reload_transactions(&ui, &st_ui);
                                reload_ops(&ui, &st_ui);
                                let current = st_ui.merge_selection.lock().unwrap().result_generation == res_gen;
                                if current {
                                    ui.set_merge_running(false);
                                    ui.set_merge_progress_step(2);
                                    ui.set_merge_progress_total(2);
                                    ui.set_merge_progress_stage(SharedString::from("推送完成"));
                                    append_merge_log_line(&ui, &st_ui, &format!("[成功] {summary}"));
                                    if let Ok(mut lm) = st_ui.last_merge.lock() {
                                        if let Some(m) = lm.as_mut() { m.pushed = true; }
                                    }
                                    ui.set_can_push_result(false);
                                    ui.set_result_ok(true);
                                    ui.set_result_title(SharedString::from(format!("已合并并推送到 {remote_ref}")));
                                    ui.set_result_hint(SharedString::from(summary.clone()));
                                }
                            }
                        }).ok();
                        Ok(pr.summary)
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        let unknown = matches!(e, GfmError::EffectUnknown)
                            || st_job.db.write(|c| Ok(c.query_row(
                                "SELECT EXISTS(SELECT 1 FROM transactions t WHERE t.kind='merge' AND json_extract(t.detail_json,'$.kind')='push' AND json_extract(t.detail_json,'$.source_tx')=?1 AND (t.remote_effect='Unknown' OR EXISTS(SELECT 1 FROM attempts a WHERE a.tx_id=t.id AND a.launch_state='launched' AND NOT EXISTS(SELECT 1 FROM attempt_outcomes o WHERE o.attempt_id=a.id AND o.is_final=1))))",
                                [&ctx.tx_id], |r| r.get::<_, bool>(0),
                            )?)).unwrap_or(true);
                        let cancelled = matches!(e, GfmError::Cancelled)
                            || matches!(e, GfmError::GitCmd { kind: crate::error::GitCmdError::Cancelled, .. });
                        slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_w.upgrade() {
                                reload_projects(&ui, &st_ui);
                                reload_transactions(&ui, &st_ui);
                                reload_ops(&ui, &st_ui);
                                let current = st_ui.merge_selection.lock().unwrap().result_generation == res_gen;
                                if current {
                                    ui.set_merge_running(false);
                                    ui.set_merge_progress_stage(SharedString::from(if unknown { "推送结果未知，等待核验" } else if cancelled { "推送已取消" } else { "推送失败" }));
                                    append_merge_log_line(&ui, &st_ui, &format!("[失败] {msg}"));
                                    ui.set_can_push_result(!unknown);
                                    ui.set_result_ok(!unknown);
                                    ui.set_result_title(SharedString::from(if unknown {
                                        "本地已合并，远端结果未知"
                                    } else if cancelled {
                                        "本地已合并，推送已取消"
                                    } else {
                                        "本地已合并，推送远端失败"
                                    }));
                                    ui.set_result_hint(SharedString::from(if unknown {
                                        format!("远端可能已经接收本次请求，已禁用重复推送。请在「操作历史」核对记录，并通过 Git 只读检查远端引用；本地合并与结果锚点保留。\n{msg}")
                                    } else {
                                        format!("本地合并结果保留。本次推送未完成：{msg}\n检查网络、权限和远端状态后可重新推送；目标已变化时须重新合并。")
                                    }));
                                }
                            }
                        }).ok();
                        Err(e)
                    }
                }
            });
            if !queued {
                ui.set_merge_running(false);
                ui.set_can_push_result(true);
                ui.set_merge_progress_stage(SharedString::from("推送未入队"));
                append_merge_log_line(&ui, &st, "[失败] 推送任务未入队（后台队列已满或正在关闭）");
            }
        });
    }

    // 回调：批次勾选
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_toggle_batch(move |id| {
            let Some(ui) = ui_weak.upgrade() else { return };
            if !ui.get_projects().iter().any(|p| p.id == id && p.status == "Valid") { return; }
            let id = i64::from(id);
            {
                let mut set = st.batch_selected.lock().unwrap();
                if !set.remove(&id) { set.insert(id); }
            }
            publish_batch_projects(&ui, &st);
            submit_batch_options(&st, &ui, false);
        });
    }

    // 回调：批次准备（Preparing 阶段逐成员串行）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_start_batch_prepare(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            if ui.get_busy() || ui.get_batch_options_loading() { return; }
            let (selected, source, target) = {
                let batch = st.batch_selection.lock().unwrap();
                let (source_kind, target_kind) = batch_ref_kinds(&ui);
                let Some((source, target)) = batch.selected(source_kind, target_kind) else {
                    error_toast(&ui, "请从当前共同分支列表选择不同的源与目标。");
                    return;
                };
                (batch.members.clone(), source.to_owned(), target.to_owned())
            };
            let rows = st.db.list_projects_with_cache(false).unwrap_or_default();
            let mut members = Vec::new();
            for member in &selected {
                let Some((p, ..)) = rows.iter().find(|(p, ..)| {
                    p.id == member.id && p.status == crate::model::ProjectStatus::Valid
                        && p.path_display == member.path
                }) else {
                    error_toast(&ui, &format!("{} 的项目状态已变更，请重新勾选。", member.name));
                    return;
                };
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
            let remote_name = members.first().map(|m| guess_remote(&st, m.project_id)).unwrap_or_default();
            let spec = BatchSpec {
                source, target,
                baseline: if ui.get_batch_remote_baseline() { Baseline::Remote } else { Baseline::Local },
                remote_name, use_local_source: ui.get_batch_local_source(),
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

    // 回调：主题切换（即时生效、持久化并联动 Windows 标题栏 DWM 颜色）
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_theme_changed(move |mode| {
            let Some(ui) = ui_weak.upgrade() else { return };
            let dark = mode == 1;
            ui.set_input_theme_mode(if dark { 1 } else { 0 });
            ui.set_dark_theme(dark);
            ui.global::<Theme>().set_dark(dark);
            if let Err(error) = st.db.set_setting("theme", serde_json::json!(if dark { "dark" } else { "light" })) {
                diag::warn("settings", &format!("主题设置写入失败: {error}"));
            }
            let weak = ui.as_weak();
            slint::spawn_local(async move {
                if let Some(ui) = weak.upgrade() {
                    let theme = ui.global::<Theme>();
                    let _ = native_window::refresh_caption_colors(
                        ui.window(),
                        theme.get_bg_layer(),
                        theme.get_t1(),
                    ).await;
                }
            }).ok();
        });
    }

    // 回调：设置保存
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_save_settings(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            let path_in = ui.get_input_git_path().to_string();
            let renderer_pref = RendererPreference::from_ui_index(ui.get_input_renderer_mode());
            let theme_name = if ui.get_input_theme_mode() == 1 { "dark" } else { "light" };
            let prev_renderer = st.db.settings().ok()
                .and_then(|s| s.get("renderer").and_then(|v| v.as_str().map(|x| x.to_string())));
            if let Err(error) = st.db.set_setting("git_path", serde_json::json!(path_in))
                .and_then(|_| st.db.set_setting("renderer", serde_json::json!(renderer_pref.as_str())))
                .and_then(|_| st.db.set_setting("theme", serde_json::json!(theme_name))) {
                error_toast(&ui, &format!("设置未能保存：{error}"));
                return;
            }
            diag::info(
                "settings",
                &format!("保存设置 git_path={path_in} renderer={}", renderer_pref.as_str()),
            );
            let changed_renderer = prev_renderer.as_deref() != Some(renderer_pref.as_str())
                && !(prev_renderer.is_none() && renderer_pref == RendererPreference::Auto);
            if changed_renderer {
                toast(&ui, "设置已保存；渲染模式将在下次启动时生效。");
            } else {
                toast(&ui, "设置已保存（settings 表持久化）。");
            }
        });
    }

    // 回调：打开诊断日志目录
    {
        let st = state.clone();
        let ui_weak = ui.as_weak();
        ui.on_open_logs_dir(move || {
            let Some(ui) = ui_weak.upgrade() else { return };
            diag::info("ui", &format!("请求打开日志目录: {}", st.logs_dir.display()));
            if let Err(e) = diag::open_directory_in_explorer(&st.logs_dir) {
                diag::error("ui", &format!("打开日志目录失败: {e}"));
                error_toast(&ui, &e.to_string());
            }
        });
    }

    // 回调：取消（共享取消组；不撤回已派发操作）
    {
        let st = state.clone();
        ui.on_cancel_op(move || {
            if let Ok(s) = st.scheduler.lock() { s.cancel("default"); }
        });
    }

    let delete_controller = delete_ui::install(&ui, state.clone());

    // Dispatcher：轮询调度事件；更新 toast / busy。
    let ui_weak = ui.as_weak();
    let poll_state = state.clone();
    let dispatcher_stop = Arc::new(AtomicBool::new(false));
    let poll_stop = dispatcher_stop.clone();
    let poll = std::thread::spawn(move || {
        while !poll_stop.load(Ordering::SeqCst) {
            let event = poll_state.scheduler.lock().ok().and_then(|s| s.poll_outcome());
            match event {
                Some(outcome) => {
                    poll_state.inflight.fetch_sub(1, Ordering::SeqCst);
                    let (detail, is_err) = match &outcome {
                        JobOutcome::Completed { id, detail } => {
                            diag::info("job", &format!("任务完成 id={} detail={detail}", id.0));
                            (detail.clone(), false)
                        }
                        JobOutcome::Failed { id, error } => {
                            diag::error("job", &format!("任务失败 id={} error={error}", id.0));
                            (error.clone(), true)
                        }
                        JobOutcome::Cancelled { id } => {
                            diag::warn("job", &format!("任务已取消 id={}", id.0));
                            ("已取消".into(), false)
                        }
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

    let run_res = ui.run();
    delete_controller.cancel();
    dispatcher_stop.store(true, Ordering::SeqCst);
    let _ = poll.join();
    if let Ok(mut s) = state.scheduler.lock() { s.shutdown(Duration::from_secs(2)); }

    match run_res {
        Ok(()) => {
            diag::info("boot", "主事件循环正常退出");
            drop(ui);
            drop(state);
            drop(instance_lock);
            Ok(())
        }
        Err(e) => {
            let err_text = format!("UI 运行失败: {e}");
            diag::error("ui", &err_text);
            let can_fallback = !window_ready.load(Ordering::SeqCst)
                && effective_pref == RendererPreference::Auto
                && selected_renderer == SelectedRenderer::FemtoVG
                && !opts.no_renderer_fallback;
            if can_fallback {
                diag::warn("ui", "femtovg 首窗未就绪且运行失败，尝试以 --renderer=software 自动回退重启");
                drop(ui);
                drop(state);
                drop(instance_lock);
                if let Err(spawn_err) = relaunch_with_software_renderer(&opts) {
                    diag::error("ui", &format!("自动回退启动 software 渲染失败: {spawn_err}"));
                    return Err(GfmError::Config(format!(
                        "{err_text}（自动切换软件渲染重启亦失败: {spawn_err}）"
                    )));
                }
                return Ok(());
            }
            drop(ui);
            drop(state);
            drop(instance_lock);
            Err(GfmError::Config(err_text))
        }
    }
}

fn relaunch_with_software_renderer(opts: &RunOptions) -> std::io::Result<()> {
    let exe = std::env::current_exe()?;
    let mut cmd = std::process::Command::new(exe);
    if let Some(dir) = &opts.explicit_data_dir {
        cmd.arg("--data-dir").arg(dir);
    }
    if !opts.git_path.is_empty() {
        cmd.arg("--git-path").arg(&opts.git_path);
    }
    if opts.pass_console {
        cmd.arg("--console");
    }
    cmd.arg("--renderer=software").arg("--no-renderer-fallback");
    cmd.spawn()?;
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
            Err(e) => {
                diag::error("ui", &format!("文件夹选择器失败: {e}"));
                error_toast(&ui, &e.to_string());
            }
        }
    }) {
        ui.set_folder_picker_open(false);
        diag::error("ui", &format!("无法调度文件夹选择器回调: {e}"));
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
    submit(st.clone(), ui, "scan", None, move |cancel| {
        let g = st.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
        let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
        let (_added, msg) = service::scan_root(&st.db, g, &path_in, &st.boot_id, cancel)?;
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

#[allow(clippy::too_many_arguments)]
fn trigger_single_merge(
    st: Arc<AppState>,
    ui: &AppWindow,
    ui_weak: slint::Weak<AppWindow>,
    project: ProjectChoice,
    source: String,
    target: String,
    baseline: Baseline,
    use_local_source: bool,
    also_push: bool,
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
    ui.set_can_push_result(false);
    if let Ok(mut lm) = st.last_merge.lock() { *lm = None; }

    let repo_key: String = st.db.write(|c| {
        Ok(c.query_row(
            "SELECT repo_key FROM projects WHERE id=?1", rusqlite::params![pid], |r| r.get(0))?)
    }).unwrap_or_default();
    if repo_key.is_empty() { error_toast(ui, "项目缺少仓库身份；请先刷新。"); return; }
    let remote_name = guess_remote(&st, pid);
    let total_steps: i32 = if also_push { 6 } else { 5 };
    let source_kind = if use_local_source { "本地源" } else { "远端源" };
    let base_kind = match baseline { Baseline::Remote => "远端基线", Baseline::Local => "本地基线" };
    let attribution = format!("{} — {} · {} ({}) → {} ({})", pname, path, source, source_kind, target, base_kind);

    if let Ok(mut lines) = st.merge_log_lines.lock() {
        lines.clear();
    }
    ui.set_merge_running(true);
    ui.set_merge_progress_step(0);
    ui.set_merge_progress_total(total_steps);
    ui.set_merge_progress_stage(SharedString::from("正在排队等待执行…"));
    ui.set_merge_exec_log(SharedString::default());
    append_merge_log_line(
        &ui,
        &st,
        &format!(
            "开始{}：{attribution}",
            if also_push { "合并并推送" } else { "本地合并" }
        ),
    );

    let op_label = if also_push { "merge-push" } else { "merge" };
    let st_job = st.clone();
    let ui_w = ui_weak.clone();
    let queued = submit(st.clone(), ui, op_label, Some(repo_key.clone()), move |cancel| {
        let exec_res = (|| -> Result<ExecuteMergeResult> {
            let g = st_job.git.lock().map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
            let Some(g) = g.as_ref() else { return Err(GfmError::GitEnv("Git 未检测".into())) };
            let engine = MergeEngine { db: &st_job.db, git: g, logs_dir: st_job.logs_dir.clone() };
            let worktree_path = PathBuf::from(&path);
            let req = MergeRequest {
                project_id: pid, project_name: pname.clone(), repo_key: repo_key.clone(),
                worktree: worktree_path.clone(), source: source.clone(), target: target.clone(),
                baseline, remote_name: remote_name.clone(), use_local_source,
                boot_id: st_job.boot_id.clone(), batch_id: None, stop_at_effect_ready: false,
            };
            let res = if also_push {
                engine.execute_merge_and_push_with_progress(&req, cancel, &|p| {
                    post_merge_progress(&st_job, &ui_w, result_generation, p);
                })
            } else {
                engine.execute_merge_with_progress(&req, cancel, &|p| {
                    post_merge_progress(&st_job, &ui_w, result_generation, p);
                })
            };
            let _ = service::refresh_project(&st_job.db, g, pid);
            res
        })();

        let ui_weak = ui_w.clone();
        let st_ui = st_job.clone();
        match exec_res {
            Ok(res) => {
                let r = res.prepared.clone();
                let local_mode = res.local_mode;
                let pushed_res = res.pushed.clone();
                let push_err = res.push_error.clone();
                let push_unknown = res.push_unknown;
                let summary = res.summary.clone();
                let attribution_ok = attribution.clone();
                let target_clone = target.clone();
                let remote_clone = remote_name.clone();
                let pname_clone = pname.clone();
                let repo_key_clone = repo_key.clone();
                let worktree_clone = PathBuf::from(&path);

                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        reload_projects(&ui, &st_ui);
                        reload_transactions(&ui, &st_ui);
                        reload_ops(&ui, &st_ui);
                        let current = st_ui.merge_selection.lock().unwrap().result_generation == result_generation;
                        if !current { return; }
                        ui.set_merge_running(false);
                        ui.set_merge_progress_step(total_steps);
                        ui.set_merge_progress_total(total_steps);
                        let conflicts = r.conflicts.join("\n");
                        if !conflicts.is_empty() {
                            ui.set_merge_progress_stage(SharedString::from("合并存在冲突"));
                            append_merge_log_line(&ui, &st_ui, "[冲突] 合并存在冲突，未修改本地分支");
                            ui.set_result_ok(false);
                            ui.set_result_title(SharedString::from("合并存在冲突；未修改本地分支"));
                            ui.set_result_conflicts(SharedString::from(conflicts));
                            ui.set_result_hint(SharedString::from("请解决冲突后重新发起合并。"));
                            ui.set_can_push_result(false);
                        } else {
                            let pushed_ok = pushed_res.is_some();
                            let can_push = local_mode.is_some() && !pushed_ok && !push_unknown;
                            let title = if let Some(pr) = &pushed_res {
                                match pr.status {
                                    PushStatus::Pushed => format!("合并并推送完成 · {}", r.form.as_str()),
                                    PushStatus::UpToDate => format!("合并完成（远端已是最新） · {}", r.form.as_str()),
                                }
                            } else if push_unknown {
                                format!("本地已合并，远端结果未知 · {}", r.form.as_str())
                            } else if push_err.is_some() {
                                format!("本地已合并，推送远端失败 · {}", r.form.as_str())
                            } else {
                                match local_mode {
                                    Some(LocalApplyMode::AlreadyUpToDate) => format!("本地已是最新 · {}", r.form.as_str()),
                                    Some(LocalApplyMode::UpdateRef) | Some(LocalApplyMode::MergeFfOnly) => {
                                        format!("本地合并完成 · {}", r.form.as_str())
                                    }
                                    None => format!("准备完成 · {}", r.form.as_str()),
                                }
                            };
                            let hint = if push_unknown {
                                format!("本地分支 {target_clone} 已更新，远端请求结果未知。已禁用重复推送，请先在「操作历史」核对事务和远端引用；结果锚点保留。")
                            } else if let Some(err_msg) = &push_err {
                                format!("本地分支 {target_clone} 已更新到 {}，但推送远端失败：{err_msg}\n可排查后点击「推送远端」重试。", r.result_oid)
                            } else if pushed_ok {
                                summary.clone()
                            } else {
                                format!("{summary}\n如需同步到远端仓库，可直接点击「推送远端」。")
                            };
                            ui.set_merge_progress_stage(SharedString::from(title.clone()));
                            append_merge_log_line(&ui, &st_ui, &format!("[完成] {title} · {summary}"));
                            ui.set_result_ok(!push_unknown);
                            ui.set_result_title(SharedString::from(title));
                            ui.set_result_conflicts(SharedString::from(""));
                            ui.set_result_hint(SharedString::from(hint));
                            ui.set_can_push_result(can_push);
                            if local_mode.is_some() {
                                if let Ok(mut lm) = st_ui.last_merge.lock() {
                                    *lm = Some(LastMergeContext {
                                        tx_id: r.tx_id.clone(),
                                        project_id: pid,
                                        project_name: pname_clone,
                                        repo_key: repo_key_clone,
                                        worktree: worktree_clone,
                                        target: target_clone,
                                        remote_name: remote_clone,
                                        result_oid: r.result_oid.clone(),
                                        result_ref: r.result_ref.clone(),
                                        expected_old: r.remote_expected_old.clone().unwrap_or_else(|| ZERO_OID.to_string()),
                                        result_generation,
                                        pushed: pushed_ok,
                                    });
                                }
                            }
                        }
                        ui.set_result_attribution(SharedString::from(attribution_ok));
                        ui.set_result_form(SharedString::from(r.form.as_str()));
                        ui.set_result_oid(SharedString::from(r.result_oid.clone()));
                        ui.set_result_ref(SharedString::from(r.result_ref.clone()));
                        ui.set_result_visible(true);
                    }
                }).ok();

                if !res.prepared.conflicts.is_empty() {
                    Err(GfmError::RepoState { code: "E_MERGE_CONFLICT", detail: "存在冲突文件".into() })
                } else if let Some(err_msg) = res.push_error {
                    Err(GfmError::GitEnv(err_msg))
                } else {
                    Ok(res.summary)
                }
            }
            Err(e) => {
                let err_msg = e.to_string();
                let cancelled = matches!(e, GfmError::Cancelled)
                    || matches!(e, GfmError::GitCmd { kind: crate::error::GitCmdError::Cancelled, .. });
                let attribution_err = attribution.clone();
                slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        reload_projects(&ui, &st_ui);
                        reload_transactions(&ui, &st_ui);
                        reload_ops(&ui, &st_ui);
                        let current = st_ui.merge_selection.lock().unwrap().result_generation == result_generation;
                        if !current { return; }
                        ui.set_merge_running(false);
                        ui.set_merge_progress_stage(SharedString::from(if cancelled { "任务已取消" } else { "合并执行失败" }));
                        append_merge_log_line(&ui, &st_ui, &format!("[失败] {err_msg}"));
                        ui.set_result_ok(false);
                        ui.set_result_title(SharedString::from(if cancelled {
                            "合并任务已取消"
                        } else {
                            "合并执行失败"
                        }));
                        ui.set_result_attribution(SharedString::from(attribution_err));
                        ui.set_result_form(SharedString::default());
                        ui.set_result_oid(SharedString::default());
                        ui.set_result_ref(SharedString::default());
                        ui.set_result_conflicts(SharedString::default());
                        ui.set_result_hint(SharedString::from(err_msg));
                        ui.set_can_push_result(false);
                        ui.set_result_visible(true);
                    }
                }).ok();
                Err(e)
            }
        }
    });
    if !queued {
        ui.set_merge_running(false);
        ui.set_merge_progress_stage(SharedString::from("任务未入队"));
        append_merge_log_line(ui, &st, "[失败] 合并任务未入队（后台队列已满或正在关闭）");
    }
}
