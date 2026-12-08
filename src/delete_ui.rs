//! Independent controller for batch deletion. All Git work runs on the scheduler.
use super::{AppState, AppWindow, DeleteProjectItem, DeleteRowItem};
use crate::delete::{DeleteEngine, DeleteProject, DeleteScope, DeleteTarget};
use crate::delete_selection::DeleteSelection;
use crate::error::{redact, GfmError, Result};
use crate::model::ProjectStatus;
use slint::{ComponentHandle, SharedString, VecModel};
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct State {
    selected: HashSet<i64>,
    scope_remote: bool,
    remotes: Vec<String>,
    remote: String,
    selection: DeleteSelection,
    targets: Vec<DeleteTarget>,
    cancel: Arc<AtomicBool>,
    running: bool,
    loading: bool,
    project_snapshot: Vec<(i64, String, String, bool, bool, String)>,
}
type SharedState = Arc<Mutex<State>>;

pub(super) struct Controller {
    state: SharedState,
    _timer: slint::Timer,
}
impl Controller {
    pub(super) fn cancel(&self) {
        self.state
            .lock()
            .unwrap()
            .cancel
            .store(true, Ordering::SeqCst);
    }
}

fn invalidate(ui: &AppWindow, d: &mut State) {
    d.targets.clear();
    d.selection.reviewed = None;
    ui.set_delete_rows(slint::ModelRc::new(VecModel::from(
        Vec::<DeleteRowItem>::new(),
    )));
    ui.set_delete_ready_count(0);
    ui.set_delete_can_review(false);
    ui.set_delete_can_execute(false);
    ui.set_delete_confirm_open(false);
    ui.set_delete_confirm_text(SharedString::default());
}

fn publish_projects(ui: &AppWindow, st: &AppState, state: &SharedState) {
    let rows = st.db.list_projects_with_cache(false).unwrap_or_default();
    let mut d = state.lock().unwrap();
    let valid: HashSet<i64> = rows
        .iter()
        .filter(|(p, ..)| p.status == ProjectStatus::Valid)
        .map(|(p, ..)| p.id)
        .collect();
    let previous_count = d.selected.len();
    d.selected.retain(|id| valid.contains(id));
    if d.selected.len() != previous_count {
        d.selection.begin_load();
        invalidate(ui, &mut d);
        ui.set_delete_selected_branch(SharedString::default());
        ui.set_delete_branch_text(SharedString::default());
        publish_branches(ui, &d);
        ui.set_delete_status("项目状态已变化，请重新加载分支并预检。".into());
    }
    let snapshot = rows
        .iter()
        .map(|(p, ..)| {
            (
                p.id,
                p.name.clone(),
                p.path_display.clone(),
                d.selected.contains(&p.id),
                valid.contains(&p.id),
                super::status_label_zh(&p.status).to_string(),
            )
        })
        .collect::<Vec<_>>();
    if snapshot == d.project_snapshot {
        return;
    }
    d.project_snapshot = snapshot;
    let items = rows
        .iter()
        .map(|(p, ..)| DeleteProjectItem {
            id: p.id as i32,
            name: p.name.clone().into(),
            path: p.path_display.clone().into(),
            selected: d.selected.contains(&p.id),
            enabled: valid.contains(&p.id),
            status: super::status_label_zh(&p.status).into(),
        })
        .collect::<Vec<_>>();
    ui.set_delete_projects(slint::ModelRc::new(VecModel::from(items)));
    ui.set_delete_project_count(d.selected.len() as i32);
}

fn projects(st: &AppState, d: &State) -> Result<Vec<DeleteProject>> {
    let rows = st.db.list_projects_with_cache(false)?;
    let mut result = Vec::new();
    for (p, ..) in rows {
        if !d.selected.contains(&p.id) {
            continue;
        }
        if p.status != ProjectStatus::Valid {
            return Err(GfmError::Config(format!(
                "{} 状态已变化，请重新选择",
                p.name
            )));
        }
        let repo_key = st.db.write(|c| {
            Ok(
                c.query_row("SELECT repo_key FROM projects WHERE id=?1", [p.id], |r| {
                    r.get::<_, String>(0)
                })?,
            )
        })?;
        result.push(DeleteProject {
            id: p.id,
            name: p.name,
            path: PathBuf::from(p.path_display),
            repo_key,
        });
    }
    if result.len() != d.selected.len() {
        return Err(GfmError::Config("项目记录已变化，请重新选择".into()));
    }
    Ok(result)
}

fn scope(d: &State) -> DeleteScope {
    if d.scope_remote {
        DeleteScope::Remote
    } else {
        DeleteScope::Local
    }
}

fn publish_branches(ui: &AppWindow, d: &State) {
    let options = d
        .selection
        .matches
        .iter()
        .map(|(name, count)| {
            SharedString::from(format!("{name}  ({count}/{} 个项目)", d.selected.len()))
        })
        .collect::<Vec<_>>();
    ui.set_delete_branch_options(slint::ModelRc::new(VecModel::from(options)));
}

fn target_row(t: &DeleteTarget) -> DeleteRowItem {
    DeleteRowItem {
        project: format!("{} · {}", t.project.name, t.project.path.display()).into(),
        ref_name: format!("refs/heads/{}", t.branch).into(),
        old_oid: t.expected_old.clone().into(),
        endpoint: redact(
            &t.endpoint
                .clone()
                .unwrap_or_else(|| t.project.path.display().to_string()),
        )
        .into(),
        status: if t.eligible { "可删除" } else { "已跳过" }.into(),
        detail: redact(&t.reason).into(),
        tone: if t.eligible { "ok" } else { "warn" }.into(),
    }
}

fn load(ui: &AppWindow, st: Arc<AppState>, state: SharedState) {
    publish_projects(ui, &st, &state);
    let (generation, projects, scope, wanted_remote, token) = {
        let mut d = state.lock().unwrap();
        if d.running {
            return;
        }
        invalidate(ui, &mut d);
        let generation = d.selection.begin_load();
        ui.set_delete_selected_branch(SharedString::default());
        ui.set_delete_branch_text(SharedString::default());
        ui.set_delete_branch_open(false);
        publish_branches(ui, &d);
        let projects = match projects(&st, &d) {
            Ok(p) => p,
            Err(e) => {
                ui.set_delete_status(redact(&e.to_string()).into());
                return;
            }
        };
        if projects.is_empty() {
            d.loading = false;
            ui.set_delete_loading(false);
            ui.set_delete_status("请先勾选项目，再选择实际分支。".into());
            return;
        }
        d.loading = true;
        d.cancel = Arc::new(AtomicBool::new(false));
        (
            generation,
            projects,
            scope(&d),
            d.remote.clone(),
            d.cancel.clone(),
        )
    };
    ui.set_delete_loading(true);
    ui.set_delete_status("正在读取项目的分支列表…".into());
    let weak = ui.as_weak();
    let state_task = state.clone();
    let st_task = st.clone();
    let queued = super::submit(st, ui, "delete-branches", None, move |_| {
        let result = (|| {
            let g = st_task
                .git
                .lock()
                .map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
            let git = g
                .as_ref()
                .ok_or_else(|| GfmError::GitEnv("Git 未检测".into()))?;
            let engine = DeleteEngine {
                db: &st_task.db,
                git,
                boot_id: &st_task.boot_id,
                logs_dir: st_task.logs_dir.clone(),
            };
            let mut remotes = BTreeSet::new();
            if scope == DeleteScope::Remote {
                for p in &projects {
                    if token.load(Ordering::SeqCst) {
                        return Err(GfmError::Cancelled);
                    }
                    remotes.extend(engine.remotes(p)?);
                }
            }
            let remotes = remotes.into_iter().collect::<Vec<_>>();
            let remote = if remotes.contains(&wanted_remote) {
                wanted_remote
            } else if remotes.iter().any(|r| r == "origin") {
                "origin".into()
            } else {
                remotes.first().cloned().unwrap_or_default()
            };
            if scope == DeleteScope::Remote && remote.is_empty() {
                return Err(GfmError::Config("所选项目没有配置远端".into()));
            }
            let candidates = engine.candidates(&projects, scope, &remote, &token)?;
            Ok((
                remotes,
                remote,
                candidates
                    .into_iter()
                    .map(|b| (b.name, b.project_count))
                    .collect::<Vec<_>>(),
            ))
        })();
        slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut d = state_task.lock().unwrap();
            if d.selection.generation != generation {
                return;
            }
            d.loading = false;
            ui.set_delete_loading(false);
            match result {
                Ok((remotes, remote, candidates)) => {
                    d.remotes = remotes;
                    d.remote = remote;
                    ui.set_delete_remote_options(slint::ModelRc::new(VecModel::from(
                        d.remotes
                            .iter()
                            .cloned()
                            .map(SharedString::from)
                            .collect::<Vec<_>>(),
                    )));
                    ui.set_delete_remote_index(
                        d.remotes
                            .iter()
                            .position(|r| *r == d.remote)
                            .map_or(-1, |i| i as i32),
                    );
                    let count = candidates.len();
                    d.selection.complete(generation, candidates);
                    publish_branches(&ui, &d);
                    ui.set_delete_status(
                        format!(
                            "已读取 {} 个项目，共 {count} 个分支；请选择分支后预检。",
                            d.selected.len()
                        )
                        .into(),
                    );
                }
                Err(e) => {
                    ui.set_delete_status(redact(&e.to_string()).into());
                }
            }
        })
        .ok();
        Ok(String::new())
    });
    if !queued {
        state.lock().unwrap().loading = false;
        ui.set_delete_loading(false);
        ui.set_delete_status("分支加载未入队，请重试。".into());
    }
}

pub(super) fn install(ui: &AppWindow, st: Arc<AppState>) -> Controller {
    let state = Arc::new(Mutex::new(State::default()));
    publish_projects(ui, &st, &state);
    {
        let st = st.clone();
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_toggle_project(move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_busy() {
                return;
            }
            {
                let mut s = d.lock().unwrap();
                if s.running || s.loading {
                    return;
                }
                if !s.selected.remove(&(id as i64)) {
                    s.selected.insert(id as i64);
                }
            }
            load(&ui, st.clone(), d.clone());
        });
    }
    {
        let st = st.clone();
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_select_all(move |all| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_busy() {
                return;
            }
            let ids = st
                .db
                .list_projects_with_cache(false)
                .unwrap_or_default()
                .into_iter()
                .filter(|(p, ..)| p.status == ProjectStatus::Valid)
                .map(|(p, ..)| p.id)
                .collect();
            {
                let mut s = d.lock().unwrap();
                if s.running || s.loading {
                    return;
                }
                s.selected = if all { ids } else { HashSet::new() };
            }
            load(&ui, st.clone(), d.clone());
        });
    }
    {
        let st = st.clone();
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_scope_changed(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_busy() {
                return;
            }
            {
                let mut s = d.lock().unwrap();
                if s.running || s.loading {
                    return;
                }
                s.scope_remote = index == 1;
            }
            ui.set_delete_scope_index(if index == 1 { 1 } else { 0 });
            load(&ui, st.clone(), d.clone());
        });
    }
    {
        let st = st.clone();
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_remote_chosen(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_busy() {
                return;
            }
            {
                let mut s = d.lock().unwrap();
                if s.running || s.loading {
                    return;
                }
                let Some(remote) = usize::try_from(index)
                    .ok()
                    .and_then(|i| s.remotes.get(i))
                    .cloned()
                else {
                    return;
                };
                s.remote = remote;
            }
            ui.set_delete_remote_index(index);
            load(&ui, st.clone(), d.clone());
        });
    }
    {
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_query_changed(move |query| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut s = d.lock().unwrap();
            if s.running || s.loading {
                return;
            }
            invalidate(&ui, &mut s);
            s.selection.query(query.as_str());
            ui.set_delete_selected_branch(SharedString::default());
            publish_branches(&ui, &s);
        });
    }
    {
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_branch_chosen(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut s = d.lock().unwrap();
            if s.running || s.loading {
                return;
            }
            invalidate(&ui, &mut s);
            if s.selection.choose(index) {
                let branch = s.selection.branch.clone().unwrap();
                ui.set_delete_selected_branch(branch.clone().into());
                ui.set_delete_branch_text(branch.into());
            }
        });
    }
    {
        let st = st.clone();
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_refresh(move || {
            if let Some(ui) = weak.upgrade() {
                if !ui.get_busy() {
                    load(&ui, st.clone(), d.clone());
                }
            }
        });
    }
    {
        let st = st.clone();
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_preflight(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_busy() {
                return;
            }
            let (members, scope, remote, branch, revision, token) = {
                let mut s = d.lock().unwrap();
                if s.running || s.loading {
                    return;
                }
                let Some(branch) = s.selection.branch.clone() else {
                    return;
                };
                let members = match projects(&st, &s) {
                    Ok(p) => p,
                    Err(e) => {
                        super::error_toast(&ui, &e.to_string());
                        return;
                    }
                };
                if members.is_empty() {
                    return;
                }
                invalidate(&ui, &mut s);
                s.loading = true;
                s.cancel = Arc::new(AtomicBool::new(false));
                (
                    members,
                    scope(&s),
                    s.remote.clone(),
                    branch,
                    s.selection.revision,
                    s.cancel.clone(),
                )
            };
            ui.set_delete_loading(true);
            ui.set_delete_status("正在逐项目预检…".into());
            let weak = weak.clone();
            let d_task = d.clone();
            let st_task = st.clone();
            let queued = super::submit(st.clone(), &ui, "delete-preflight", None, move |_| {
                let result = (|| {
                    let g = st_task
                        .git
                        .lock()
                        .map_err(|_| GfmError::Invariant("git mutex poisoned"))?;
                    let git = g
                        .as_ref()
                        .ok_or_else(|| GfmError::GitEnv("Git 未检测".into()))?;
                    DeleteEngine {
                        db: &st_task.db,
                        git,
                        boot_id: &st_task.boot_id,
                        logs_dir: st_task.logs_dir.clone(),
                    }
                    .preflight(&members, scope, &remote, &branch, &token)
                })();
                slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else {
                        return;
                    };
                    let mut s = d_task.lock().unwrap();
                    if s.selection.revision != revision {
                        return;
                    }
                    s.loading = false;
                    ui.set_delete_loading(false);
                    match result {
                        Ok(targets) if s.selection.review(revision) => {
                            let ready = targets.iter().filter(|t| t.eligible).count();
                            ui.set_delete_rows(slint::ModelRc::new(VecModel::from(
                                targets.iter().map(target_row).collect::<Vec<_>>(),
                            )));
                            ui.set_delete_ready_count(ready as i32);
                            ui.set_delete_can_review(ready > 0);
                            ui.set_delete_can_execute(ready > 0);
                            ui.set_delete_status(
                                format!(
                                    "预检完成：{ready} 项可删除，{} 项跳过。请核对下方目标。",
                                    targets.len() - ready
                                )
                                .into(),
                            );
                            s.targets = targets;
                        }
                        Ok(_) => {}
                        Err(e) => {
                            ui.set_delete_status(redact(&e.to_string()).into());
                        }
                    }
                })
                .ok();
                Ok(String::new())
            });
            if !queued {
                d.lock().unwrap().loading = false;
                ui.set_delete_loading(false);
            }
        });
    }
    {
        let st = st.clone();
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_execute(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if ui.get_busy() {
                return;
            }
            let (targets, token) = {
                let mut s = d.lock().unwrap();
                if s.running
                    || s.loading
                    || !s.selection.can_execute()
                    || !ui.get_delete_confirm_open()
                    || s.selection.branch.as_deref() != Some(ui.get_delete_confirm_text().as_str())
                {
                    return;
                }
                let targets = s.targets.clone();
                if !targets.iter().any(|t| t.eligible) {
                    return;
                }
                s.running = true;
                s.selection.reviewed = None;
                s.cancel = Arc::new(AtomicBool::new(false));
                (targets, s.cancel.clone())
            };
            ui.set_delete_running(true);
            ui.set_delete_can_execute(false);
            ui.set_delete_can_review(false);
            ui.set_delete_confirm_open(false);
            ui.set_delete_status("正在串行执行删除…".into());
            let weak_task = weak.clone();
            let st_task = st.clone();
            let d_task = d.clone();
            let queued = super::submit(st.clone(), &ui, "delete-execute", None, move |_| {
                let mut rows = targets.iter().map(target_row).collect::<Vec<_>>();
                let mut stopped = false;
                let mut success = 0;
                for (index, target) in targets.iter().enumerate() {
                    if !target.eligible {
                        continue;
                    }
                    let result = if stopped || token.load(Ordering::SeqCst) {
                        None
                    } else {
                        Some(match st_task.git.lock() {
                            Ok(g) => match g.as_ref() {
                                Some(git) => DeleteEngine {
                                    db: &st_task.db,
                                    git,
                                    boot_id: &st_task.boot_id,
                                    logs_dir: st_task.logs_dir.clone(),
                                }
                                .execute(target, &token),
                                None => Err(GfmError::GitEnv("Git 未检测".into())),
                            },
                            Err(_) => Err(GfmError::Invariant("git mutex poisoned")),
                        })
                    };
                    let (status, detail, tone) = match result {
                        Some(Ok(r)) => {
                            if r.status == "success" {
                                success += 1;
                                ("已删除", r.detail, "ok")
                            } else {
                                stopped = true;
                                (
                                    if r.status == "unknown" {
                                        "结果未知"
                                    } else if r.status == "cancelled" {
                                        "已取消"
                                    } else {
                                        "失败"
                                    },
                                    r.detail,
                                    "err",
                                )
                            }
                        }
                        Some(Err(e)) => {
                            stopped = true;
                            ("失败", e.to_string(), "err")
                        }
                        None => ("未执行", "批次已停止或取消，未派发该项删除。".into(), "mut"),
                    };
                    rows[index].status = status.into();
                    rows[index].detail = redact(&detail).into();
                    rows[index].tone = tone.into();
                    let weak = weak_task.clone();
                    let update = rows.clone();
                    slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak.upgrade() {
                            ui.set_delete_rows(slint::ModelRc::new(VecModel::from(update)));
                        }
                    })
                    .ok();
                }
                let summary = format!(
                    "批次结束：成功删除 {success} 项；其余结果请查看明细。{}",
                    if stopped {
                        "发生失败或未知，已停止后续删除。"
                    } else {
                        ""
                    }
                );
                slint::invoke_from_event_loop(move || {
                    d_task.lock().unwrap().running = false;
                    if let Some(ui) = weak_task.upgrade() {
                        ui.set_delete_running(false);
                        ui.set_delete_ready_count(0);
                        ui.set_delete_status(summary.into());
                        super::reload_projects(&ui, &st_task);
                        super::reload_transactions(&ui, &st_task);
                        super::reload_ops(&ui, &st_task);
                    }
                })
                .ok();
                Ok(String::new())
            });
            if !queued {
                let mut s = d.lock().unwrap();
                s.running = false;
                ui.set_delete_running(false);
                ui.set_delete_status("删除任务未入队，请重新预检。".into());
            }
        });
    }
    {
        let d = state.clone();
        let weak = ui.as_weak();
        ui.on_delete_cancel(move || {
            d.lock().unwrap().cancel.store(true, Ordering::SeqCst);
            if let Some(ui) = weak.upgrade() {
                ui.set_delete_status("正在停止，请等待当前任务结果…".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_delete_close_confirm(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_delete_confirm_open(false);
                ui.set_delete_confirm_text(SharedString::default());
            }
        });
    }
    // The project model is refreshed by existing project mutations. Observe it without
    // changing that shared model or any merge selections.
    let weak = ui.as_weak();
    let watch_st = st;
    let watch_d = state.clone();
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(500),
        move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_active_page() == super::Page::BatchDelete
                    && !ui.get_busy()
                    && !watch_d.lock().unwrap().running
                {
                    publish_projects(&ui, &watch_st, &watch_d);
                }
            }
        },
    );
    Controller {
        state,
        _timer: timer,
    }
}
