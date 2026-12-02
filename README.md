# GitFlow Manager

基于 **Rust + Slint + SQLite** 的 Windows 原生 Git 分支管理工具，用于集中管理本地仓库、查看分支状态，以及执行单项目合并、快捷合并和批量合并准备。

合并时先 Fetch 远端快照，在私有引用中计算并保留结果，再按所选操作更新本地目标分支或推送远端。应用提供实时进度、操作历史和诊断日志，方便追踪每一步的结果。

> 当前版本为 `0.1.0`，处于开发阶段。单项目合并已支持本地更新与非强制推送；批量合并目前只完成结果准备与待应用结算。部分设计文档和实施记录描述的是规划或较早版本，功能范围以当前源码及下文说明为准。

## 功能概览

| 功能 | 当前支持情况 |
| --- | --- |
| 项目管理 | 添加仓库工作目录、扫描父目录发现仓库、重新扫描、搜索筛选、收藏和归档 |
| 项目与分支状态 | 查看仓库身份、工作区状态、本地与远端跟踪分支、Worktree 占用情况 |
| 单项目合并 | 选择本地或远端源分支，使用本地或远端目标基线，识别已包含、快进、真合并和冲突 |
| 本地应用 | 未检出的目标分支通过旧 OID 校验更新引用；当前工作区检出的目标通过 `merge --ff-only` 更新 |
| 远端推送 | 合并并推送，或在本地合并后单独推送结果；使用非强制推送 |
| 快捷合并 | 自动匹配 `develop → master/main`，支持仅本地合并或合并并推送 |
| 批量合并 | 全员准备、冻结批次、确认提交、串行结算；结果保留为本地待应用 |
| 历史与诊断 | 查看操作和事务结果、实时合并日志、应用日志与启动失败日志 |
| 原生界面 | Slint 深色界面、Windows 文件夹选择器、内嵌 MiSans 字体、硬件与软件渲染 |

## 环境要求

运行环境：

- **Windows x64**。设计兼容目标为 Windows 10 22H2 与 Windows 11；具体兼容性验收要求见 [Windows 兼容与发布设计](docs/08-Windows兼容与发布设计.md)。
- **Git for Windows**。建议使用 Git **2.38 或更新版本**；快速合并引擎还需要通过应用内的实际能力探测。Git 2.25 是只读能力基线。
- 可写的本地应用数据目录。

从源码构建还需要：

- **Rust 1.85+**，使用 MSVC 工具链（`x86_64-pc-windows-msvc`）。
- **Visual Studio Build Tools** 的“使用 C++ 的桌面开发”组件及 Windows SDK。

SQLite 使用 `rusqlite` 的 bundled 构建，字体也编入可执行文件，无需单独安装 SQLite 或 MiSans。首次构建需要下载 Cargo 依赖。

## 快速开始

在项目根目录执行以下 PowerShell 命令：

```powershell
# 检查工具链
rustc --version
cargo --version
git --version

# 构建发布版本
cargo build --locked --release

# 启动应用
.\target\release\gitflow-manager.exe
```

开发时可以直接运行：

```powershell
cargo run --locked
```

Release 版本使用 Windows GUI 子系统，启动时不显示控制台；Debug 版本保留控制台诊断输出。项目的 [Cargo 配置](.cargo/config.toml) 为 Windows x64 MSVC 目标启用了静态 CRT。

### 首次使用

1. 打开“设置”，等待 Git 检测完成；如果未找到 Git，指定 `git.exe` 路径并重新检测。
2. 在“项目管理”中点击“添加项目”，选择仓库的**工作目录**；也可以选择“扫描根目录”来发现其下的多个仓库。
3. 打开项目详情或分支管理，确认源分支、目标分支和工作区状态。
4. 在“单项目合并”选择项目、源与目标后，执行“执行合并”或“合并并推送”。
5. 在结果区域及“操作历史”查看本地应用、远端推送和清理状态。

添加项目时选择工作目录，例如 `D:\code\my-project`，不要选择其中的 `.git` 目录。扫描默认深度为 4，单次遍历最多 200,000 个条目，并跳过符号链接及部分常见大目录；取消文件夹选择不会新增记录。

## 合并行为

### 单项目合并

每次合并都会先从配置的远端 Fetch 到私有快照：

```text
refs/gfm/snap/<事务 ID>/remote/*
```

Fetch 失败时停止处理，不使用已有缓存代替当次快照。源分支已被目标包含时，也会先执行 Fetch。

两种目标基线的区别：

| 基线 | 使用的目标提交 | 主要约束 |
| --- | --- | --- |
| 远端基线 | 当次 Fetch 得到的远端目标分支 | 远端目标必须存在；本地目标含远端没有的提交时拒绝处理 |
| 本地基线 | 本地 `refs/heads/<目标>` | 本地目标必须存在 |

使用本地源分支时，如果它配置了 upstream，应用会按完整配置核对所选远端及当次快照；本地源领先 upstream、配置不完整或无法唯一核验时会阻断操作。

计算结果分为三种：源已包含、快进、真合并。真合并通过 `git merge-tree` 计算树，再使用 `git commit-tree` 创建合并提交；存在冲突时列出冲突文件，不更新目标分支。成功结果会保留在：

```text
refs/gfm/result/<事务 ID>
```

本地落地按目标分支状态处理：

- **目标未在任何 Worktree 检出**：校验历史关系，使用带旧 OID 的引用更新。
- **目标在当前工作区检出**：要求工作区严格干净，再执行 `git merge --ff-only`，同步更新文件。
- **目标在其他 Worktree 检出**：拒绝直接更新，保留结果锚点。
- **目标已等于结果**：记录为已是最新。

“合并并推送”先完成本地应用，再执行远端非强制推送。如果推送失败，本地合并结果会保留，页面会单独显示推送错误；不会自动回滚已完成的本地更新。

### 批量合并

批量流程为：**选择项目 → 准备全员 → 冻结批次 → 确认提交 → 串行结算**。

当前批量引擎会为各成员准备并锚定合并结果，确认后结算为 `LocalPending`（本地待应用），**不会自动更新成员的本地分支或批量推送远端**。成员失败时停止后续处理；应用重启后不会续发原批次。

### 当前限制

- 本地分支删除、远端分支删除和完整批量删除流程尚未开放。
- 经典 Worktree 合并引擎尚未实现；真合并依赖通过能力探测的快速引擎。
- 自动增量扫描、完整备份恢复及数据代次切换流程尚未完成。
- 合并准备需要访问远端，当前没有离线合并模式。
- HTML 原型包含示例数据及规划中的交互，不代表桌面应用已经实现全部能力。

## 命令行选项

```text
gitflow-manager.exe [选项]
```

| 选项 | 说明 |
| --- | --- |
| `--data-dir <PATH>` | 指定数据目录，默认 `%LOCALAPPDATA%\GitFlowManager` |
| `--git-path <PATH>` | 指定 `git.exe` 路径 |
| `--renderer <MODE>` | 选择 `auto`、`femtovg` 或 `software` |
| `--no-renderer-fallback` | 禁用自动软件渲染回退 |
| `--console` | 附加或开启控制台，输出实时诊断日志 |
| `-V, --version` | 显示版本 |
| `-h, --help` | 显示帮助 |

路径和渲染器选项同时支持 `--选项=值` 的写法。例如：

```powershell
# 指定 Git 安装位置
.\target\release\gitflow-manager.exe --git-path "C:\Program Files\Git\cmd\git.exe"

# 使用独立的本地数据目录
.\target\release\gitflow-manager.exe --data-dir "D:\GitFlowManagerData"

# 使用软件渲染并打开诊断控制台
.\target\release\gitflow-manager.exe --renderer=software --console
```

## 数据与日志

默认数据目录：

```text
%LOCALAPPDATA%\GitFlowManager\
├── data.db                # SQLite 数据库：项目、设置、缓存、事务与操作历史
├── data.db-wal            # SQLite WAL 文件，运行时可能存在
├── data.db-shm            # SQLite 共享内存文件，运行时可能存在
├── instance.lock          # 数据目录独占锁
└── logs\
    ├── app-YYYYMMDD.log    # 应用会话日志，可按大小分卷
    ├── op-<操作 ID>.log    # Git 操作日志
    ├── startup-error-*.log # 启动失败诊断，发生失败时生成
    └── crash-*.log         # 崩溃诊断，发生崩溃时生成
```

同一数据目录只允许一个实例使用。请使用本地目录，应用会拒绝 UNC 路径；不同数据目录可通过 `--data-dir` 隔离。数据库以 WAL 模式运行，启用外键及 `synchronous=FULL`。

若在取得数据目录锁之前启动失败，诊断日志会写入：

```text
%TEMP%\GitFlowManager-logs\startup-error-*.log
```

## 常见问题

**找不到 Git，或显示“合并引擎不可用”**

确认已安装 Git for Windows，并在“设置”中指定实际 `git.exe`。快速引擎除了要求 Git 2.38+，还要通过临时仓库中的 `porcelain v2`、`worktree -z`、`merge-tree` 和 `commit-tree` 能力探测。

**启动时黑屏、渲染初始化失败，或在远程桌面下无法显示**

使用 `--renderer=software --console` 启动，并查看应用日志；如果失败发生在数据目录初始化之前，查看上述临时日志目录。

**提示已有实例占用数据目录**

退出正在使用该目录的实例，或通过 `--data-dir` 指定另一目录。锁文件是否存在不代表仍被占用，独占状态由 Windows 文件句柄决定。

**本地合并被阻断**

查看目标分支是否在其他 Worktree 检出，或当前目标工作区是否有未提交、未跟踪内容。先提交或 stash 工作区内容，再重新执行；本地目标分叉、领先远端或历史关系无法核验，也会阻断相应操作。

**本地合并成功但推送失败**

查看结果中的推送错误和操作日志，确认远端权限、凭据、网络及分支保护规则。解决问题后可使用结果区域的“推送远端”；本地合并成功与远端推送成功分别记录。

## 开发与验证

```powershell
# 运行单元测试与端到端测试
cargo test --locked

# 仅运行真实 Git 仓库端到端测试
cargo test --locked --test merge_e2e

# 检查编译
cargo check --locked
```

端到端测试需要可用的 `git.exe`，会在临时目录创建本地工作仓库和裸仓库作为远端，覆盖快进、真合并、冲突、基线校验、upstream 核验、扫描、批次结算、本地应用与推送等场景。

依赖已缓存时，可以为 Cargo 命令添加 `--offline`。测试与编译通过不等于已完成 Windows 双平台、DPI、RDP 或异常断电验收，验收范围见 [测试设计](docs/10-测试设计.md) 和 [定稿验证记录](docs/14-定稿验证记录.md)。

## 项目结构

```text
.
├── src/
│   ├── main.rs            # 命令行参数与程序入口
│   ├── app.rs             # 应用装配、UI 回调与后台任务
│   ├── merge.rs           # 合并准备、本地应用、推送与批次引擎
│   ├── merge_selection.rs # 合并项目、分支选择及结果有效性
│   ├── git.rs             # Git 定位、版本和能力探测、命令构造
│   ├── process.rs         # Win32 子进程、Job Object、超时与取消
│   ├── identity.rs        # 仓库身份、工作区状态与 Worktree 占用
│   ├── tx.rs              # 持久事务、写入意图和结果记录
│   ├── gate.rs            # 端点配置与写入门禁规则
│   ├── sched.rs           # 有界任务队列、并发预算与仓库互斥
│   ├── service.rs         # 项目登记、扫描、刷新与分支查询
│   ├── db.rs / schema.sql # SQLite 访问与数据库结构
│   ├── diag.rs            # 应用日志、启动失败与崩溃诊断
│   ├── native_window.rs   # 原生窗口、文件夹选择器与渲染器选择
│   └── model.rs / error.rs# 状态模型与错误处理
├── ui/app.slint           # 原生桌面界面
├── assets/                # 图标、内嵌字体及字体许可
├── tests/merge_e2e.rs     # 真实 Git 仓库端到端测试
├── docs/                  # 需求、架构、数据、安全、测试和发布设计
├── design/ui/             # HTML 界面原型与导出图片
├── .cargo/config.toml     # Windows x64 MSVC 静态 CRT 配置
├── build.rs               # Slint UI 编译入口
└── IMPLEMENTATION.md       # 阶段性实施与验证记录
```

## 设计文档

- [交付总览](docs/00-交付总览.md)
- [总体架构与技术选型](docs/02-总体架构与技术选型.md)
- [Git 操作引擎与安全事务设计](docs/03-Git操作引擎与安全事务设计.md)
- [持久化与数据设计](docs/04-持久化与数据设计.md)
- [架构图与流程图](docs/11-架构图与流程图.md)
- [开发里程碑](docs/13-开发里程碑.md)
- [UI 原型说明](design/ui/README.md) · [原型画廊](design/ui/index.html)
- [实施记录](IMPLEMENTATION.md)

## 字体与许可

应用使用小米 **MiSans** Regular / Semibold 字体，并将字体嵌入可执行文件。字体来源为 [MiSans 官方下载](https://hyperos.mi.com/font/zh/download/)，许可全文见 [MiSans 字体知识产权许可协议](assets/fonts/LICENSE-MiSans.pdf)。分发应用时应随包附上该许可，不要单独分发或修改字体文件。

仓库目前尚未声明项目整体的开源许可证；MiSans 字体遵循其独立许可。
