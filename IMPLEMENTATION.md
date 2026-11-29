# GitFlow Manager — 实施记录（阶段二：功能完整版）

本文件记录按 `docs/00`–`docs/14` 设计包落地的**可运行产品**。所有实现期门禁仍按《13 开发里程碑》执行；本文件只陈述已验证事实与诚实边界。

## 已实现（可编译、可测试、可运行、可日常使用）

| 模块 | 文件 | 落地内容 |
|---|---|---|
| 权威 DDL | `src/schema.sql` | 从《04》§3 原样抽取：30 表、7 视图、50+ 触发器；`include_str!` 编译进二进制 |
| 数据层 | `src/db.rs` | WAL + synchronous=FULL + foreign_keys + trusted_schema=OFF；单写连接；幂等 `request_log`；boot_id 轮换；批次重启置 Stopping；项目/事务/操作/缓存查询 |
| 错误模型 | `src/error.rs` | `GfmError` 全类 + 单遍 `redact`（URL userinfo / token 凭据） |
| 状态模型 | `src/model.rs` | 12 阶段 / 31 条合法边（与 DDL 触发器一致，测试断言边数）；四维结果分离 |
| Git 运行器 | `src/git.rs` | git.exe 探测；**应用内临时夹具能力探测**（porcelain v2 / worktree -z / merge-tree -z / commit-tree 真实执行后才启用能力位）；子命令白名单；`--no-optional-locks` 与配置收敛；**探测证据缓存**（settings.probe_cache：路径+二进制 size/mtime+版本三项复核一致即复用夹具证据，任一变化全量重探；能力位启用语义不变） |
| 受管进程 | `src/process.rs` | CreateProcessW(CREATE_SUSPENDED, STARTUPINFOEXW, 3 句柄白名单) → Job(KILL_ON_JOB_CLOSE) → ResumeThread；任一步失败进程绝不运行；超时/取消 TerminateJobObject 整树；argv 直传无 shell |
| porcelain 解析 | `src/porcelain.rs` | 只认同次完整未截断的服务端接受记录；`=`/`*`/`+` 不是 ACK；区分服务端拒绝/hook 拒绝/传输失败；端点脱敏哈希（读/写分离） |
| 写入门禁 | `src/gate.rs` | 有效配置读取与唯一端点冻结（`config --list --null --show-origin` 按 NUL 段解析）；禁 `ext::`/file://；pre-push 严格单记录；绑定 ref/旧值/新值/attempt/端点 |
| 事务层 | `src/tx.rs` | Created 事务；合法边双重复核；先持久化不可变意图后派发；launch 准入（当前 boot + 无终局 + 5 项预检）；四维结算；push/delete argv 无 force/mirror |
| 身份核验 | `src/identity.rs` | Win32 FileIdInfo 强身份；`--git-common-dir` 相对路径回退；拒绝继承父库；严格干净判定；Worktree 占用盘点 |
| 调度器 | `src/sched.rs` | 有界队列 64；Git 预算 2..=4；RepoKey 互斥域（测试验证严格串行）；任务闭包；终态事件不丢弃 |
| **合并引擎** | `src/merge.rs` | **完整 docs/03 §4–§6 落地**：冻结读端点（含 insteadOf 最长前缀重写，歧义阻断）→ 受限 Fetch（`--no-tags --no-recurse-submodules --no-write-fetch-head --refmap= --atomic --no-auto-maintenance --no-prune --no-prune-tags --show-forced-updates`，只写 `refs/gfm/snap/<tx>/remote/*`）→ 快照解析 → §5 基线/源合法性（E_REMOTE_TARGET_MISSING / E_TARGET_AHEAD / E_TARGET_MISSING / E_SOURCE_AHEAD / E_SAME_BRANCH）→ 形态判定（SourceContained/FastForward/TrueMerge）→ 快速档 `merge-tree --write-tree -z --no-messages`（冲突条目 `<mode> <oid> <stage>\t<path>` 严格解析）→ `commit-tree`（应用身份 env，两父）→ 零值 CAS 锚定 `refs/gfm/result/<tx>` + show-ref 核验 → ResultReady→EffectReady→Cleaning→Closed；快照引用删除、结果锚点 Retained；失败路径 Stopping→Cleaning→Closed + 冲突/失败操作记录；**预合并身份复核**（当前 boot 的 identity_checks + repo_reconciliation，write_eligible 必要条件）|
| **批次引擎** | `src/merge.rs` | Preparing 逐成员串行准备（成员事务停 EffectReady，冻结门槛要求）→ 全员 Prepared 才可冻结（barrier + gate_boot_id，`trg_batches_gate_plan` 全项校验）→ 用户显式确认 → Committing 同 boot → 严格串行逐成员 LocalPending 结算（no-write 证据 `{boot_id, ref_name, qualified:1, reason:'no_exclusivity'}`，满足 `trg_batch_members_settlement` 第二分支 + `v_batch_next_effect`）→ 首个失败即 Stopping（Committing 内成员不能直接结算为 Failed）→ 剩余 Cancelled → Closed；重启后原批次不续发 |
| 服务层 | `src/service.rs` | 添加项目（强身份 + 幂等登记）；有界根扫描（深度 1–16 默认 4、200k 条目上限、跳过符号链接/大目录、候选=含 .git 目录、裸库不登记、**已归档项目不静默恢复**）；只读刷新（路径有效性→身份→worktree→分支缓存）；分支列表（含 checked-out/gone）；归档不删除；显式重绑（identity_rebinds 原子应用）|
| UI | `ui/app.slint` | **对齐 `design/ui/` 与《06》设计规范**：原生 Slint 深色主题（`Palette.color-scheme = ColorScheme.dark` 强制 Fluent 深色控件）+ 自绘矢量 SVG `Path` 图标 + 1px 描边卡片/分隔线 + 语义彩色胶囊徽标（`Badge`）+ 筛选圆角胶囊（`Chip`）+ 自绘 `GCheckBox`/`Callout`/`QuickActionCard`；12 页（首次引导/总览双栏+空态 STEP/项目管理+根目录+筛选/项目详情 KV/分支管理/单项目合并流向节点图/快捷合并/批量合并/批量删除/操作历史与事务四维卡/设置/重启恢复）全部接真实回调；**所有 Git 操作经调度器后台执行，UI 线程零阻塞** |
| 字体 | `assets/fonts/` + `src/app.rs` | **全界面 MiSans**（Regular 400 + Semibold 600，`include_bytes!` 编入 EXE，经 `i_slint_common::sharedfontdb` 在 UI 线程、窗口创建前注册）；启动时核验 fontdb 能解析出 `MiSans` 家族，否则启动失败而非静默回退。所有 `default-font-family`/`font-family`（含结果 OID、锚点、冲突、手动命令、事务 ID）均为 `MiSans`；设置页含许可署名，`assets/fonts/LICENSE-MiSans.pdf` 为官方许可全文 |
| 装配 | `src/app.rs` | `%LOCALAPPDATA%\GitFlowManager`；**CreateFileW 独占 instance.lock（dwShareMode=0），第二实例拒绝启动**；boot 轮换 + 旧批次停止；设置持久化；Dispatcher 轮询回 UI；操作日志落 `logs/op-*.log`；**Git 探测移出启动关键路径**（先建窗显示「正在检测 Git…」，后台线程复核缓存/全量探测后经事件循环回 UI 更新能力位与 settings 缓存） |

## 实测结果（本机 Windows 10.0.26100 x64 / Rust 1.98 msvc / Git 2.53）

```text
cargo test
  单元 36 通过（含真实受管进程测试：git.exe 挂起创建→句柄白名单→Job→恢复→回收）
  端到端 9 通过（tests/merge_e2e.rs，真实 git.exe，仅使用本地临时仓库）：
    1. 快进合并：私有锚点=源 OID；用户 refs/远端 refs/工作区文件逐字节不变；
       事务 Closed+Retained+NotDispatched+NotRequested；快照引用全部清理
    2. 真合并：merge commit 两父（B 与 S）；用户引用不变；手动应用命令含锚点
    3. 冲突：识别 add/add 冲突文件；不锚定结果；事务 Closed+Clean；操作记录 conflict
    4. 同分支 / 本地目标缺失 / 远端目标缺失 → E_SAME_BRANCH / E_TARGET_MISSING /
       E_REMOTE_TARGET_MISSING 精确拒绝
    5. 批次全流程：2 成员准备→冻结(ReadyToCommit)→确认(Committing)→串行结算
       →批次 Closed；成员 LocalPending；成员事务 local_outcome=Pending（经 DDL 触发器）
    6. 身份伪造 → E_IDENTITY_CHANGED，事务行不创建、无任何锚点
    7. LocalBaseline：以本地 ref 为基线的快进准备成功，local_target_old 记录在案
    8. 本地目标领先远端 → E_TARGET_AHEAD 拒绝，无锚点、无远端写入
    9. 扫描含中文和空格的本地根目录，首次发现并登记仓库；重扫推进代次，不重复登记

cargo build --offline --locked --release → target/release/gitflow-manager.exe
  Windows x64 GUI 子系统，24,379,392 字节；内嵌 MiSans Regular/Semibold
  SHA-256 fe42ff41feb66fd643a624dfe0e44828477998945703f4074e299489de33e60b
本轮实机（启动性能，Win 10.0.26100 x64，debug 构建打点 eprintln）：
          首次启动（无缓存，夹具全量探测 12 进程）：窗口创建累计 ~124ms，后台探测完成累计 ~3.0s；
          二次启动（probe_cache 命中，仅 1 次 git --version 复核）：窗口创建累计 ~169ms，探测完成累计 ~367ms。
          改动前探测同步阻塞在窗口创建之前（实测全量探测 ~3s 挡住首窗）；现首窗不再等待 Git 探测。
          cargo test 全量通过（单元 + 20 端到端，含 GitRunner::detect 全量探测路径与缓存路径共存）。
本轮实机（项目组合选择，release 构建实机目验）：单项目合并/快捷合并页项目选择为单框组合
          （搜索+下拉合一，回显仅项目名不展示路径）；下拉开合、实时过滤、连续输入、行选中均验证通过。
          注意：PopupWindow 方案因独立弹层抢键盘焦点（连续输入丢字符）被否决，改为页内覆盖层。
本轮实机（分支组合选择，debug 构建实机目验）：单项目合并页源/目标分支同样合并为单框组合
          （搜索+下拉合一），下拉在卡内展开（不遮盖页面）；候选不带占位项、索引 0 基
          （-1 = 未选，selected() 拒绝负索引维持门禁）；选中回显带类型标注（如 main  (本地)），
          选中后清空过滤词；切换源/目标类型或项目时清空回显与已选；项目下拉面板加宽至 380px。
          全部 cargo test 通过（单元 + 20 端到端）。
既往实机：隔离数据目录验证原生文件夹选择器，取消不新增记录，确认可添加含中文与空格的本地仓库；
          已保存的根目录可重扫并登记子仓库；观察到普通及错误通知自动消失。
          浅色 Windows 主题下主窗标题栏为深色，测试窗口可最大化、还原；最终 Release 正常启动并加载隔离数据。
既往冒烟：启动生成 instance.lock；第二实例使用同一数据目录时被拒绝启动。
字体：MiSans Regular 9c120f0a…f5feea6 / Semibold 77c23f31…0a4ce6（来自官方 MiSans.zip）
      启动时注册后核验 fontdb 家族名 = "MiSans"；缺失则启动失败（不静默回退）
设计校验：node docs/tools/validate-design.mjs → must-fix=0 notes=4
```

## 诚实边界（不得声称已通过）

- **远端写入（推送 / 远端分支删除）被完全禁用**：服务端 receive-pack 旧值语义未经隔离夹具核验，信任端点集初始为空（`remote_gate=false`）。推送按钮点击给出明确阻断说明；合并结果照常锚定，可手动本地应用。这是设计要求的 fail-closed，不是缺失功能——待 receive-pack 夹具通过后按《13》门禁开放。
- **本地分支删除 / 本地 CAS 应用被禁用**：普通仓库无受控排他证明（OID CAS 不是占用证据）。UI 明示禁用原因。
- **经典 Worktree 合并引擎未实现**：仅快速档（merge-tree，Git ≥2.38 且夹具通过）。2.31–2.37 环境显示"合并引擎不可用"。
- **Win10 22H2 / 指定 Win11 同签名 EXE、DPI/RDP、硬断电、性能数据**：按《14》保持未验证。
- 备份/恢复代次切换、扫描根的自动增量刷新、批量删除的完整流程：DDL 与规则就绪，UI/流程未实现（不影响核心合并使用）。
- `panic = "abort"` 生效；无 Tokio、无 WebView、无 shell 调用、无网络硬编码端点。

## 运行

```bash
cargo build --release
./target/release/gitflow-manager.exe
```

`release` 构建为 **GUI 子系统**（PE subsystem=2）：启动无控制台黑窗口；启动期致命错误
（如第二个实例占用数据目录）用系统消息框提示。debug 构建保留控制台便于看诊断输出。

1. 「设置」检测 Git（临时夹具探测，只读）。
2. 在「项目管理」点「添加项目」选择仓库工作目录（不是 `.git`），或点「扫描根目录」选择父目录。确认后才会开始添加或扫描；取消不会新增记录。已保存的根目录可直接点「重新扫描」。
   右上角普通通知会在 4 秒后关闭，错误通知为 8 秒；新通知从显示时重新计时，不影响操作历史或恢复横幅。
3. 「单项目合并」选源/目标与基线 →「准备合并」。结果只锚定到 `refs/gfm/result/<事务>`，
   页面给出手动应用命令（普通仓库的本地分支由用户亲自更新）。
4. 「批量合并」勾选成员 → ① 准备全员 → ② 冻结 → ③ 确认提交（严格串行，任何失败即停）。
5. 「操作历史」查看操作与事务四维结果；数据与日志在 `%LOCALAPPDATA%\GitFlowManager`。

## 字体与许可（MiSans）

- 全界面字体为 **MiSans**（小米科技有限责任公司，官方下载 <https://hyperos.mi.com/font/zh/download/>）。
  构建输入：`assets/fonts/MiSans-Regular.ttf`（400）与 `MiSans-Semibold.ttf`（600），
  启动时用 `i_slint_common::sharedfontdb::register_font_from_memory` 注册进 Slint fontdb，
  由 Slint 在 UI 线程实际取用；不依赖用户系统安装。
- 许可要求（《MiSans 字体知识产权许可协议》）：在软件中特别注明使用了 MiSans 字体；
  不得改编/二次开发字体；不得单独再分发字体软件。本应用已在「设置」页注明字体来源，
  字体仅以嵌入 EXE 的方式随应用分发，未修改字体文件；发布时随包附
  `assets/fonts/LICENSE-MiSans.pdf`（官方许可全文，4 页）。仓库中的 TTF 仅为构建输入，
  请勿单独分发。
- 代价：EXE 由 6.5 MB 增至 22.7 MB（两个完整中文字库，属预期）。
- 性能决策记录：曾评估「字体子集化以缩减 EXE、加快注册」，经核对许可条款 2-2
  「不得对 MiSans 字体或其任何单独组件进行改编或二次开发」，子集化属改编且随 EXE
  再分发，判定不可行；字体保持官方原样。EXE 体积带来的冷启动杀毒扫描成本以代码
  签名（或终端防护排除项）解决，与字体无关。启动期实测见「实测结果」打点记录。
