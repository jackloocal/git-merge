# GitFlow Manager — 08 Windows 兼容与发布设计（规范版）
> 历史设计稿：本文早于当前实现编写。产品实际行为以根目录 [README.md](../README.md)、[IMPLEMENTATION.md](../IMPLEMENTATION.md)、`src/` 与 `tests/` 为准；冲突时按当前代码处理。


> **本文是 Windows 平台行为、进程纳管、长路径、MSVC/PE 发布门禁与 Git 版本兼容策略的规范。** Git 命令与写入门禁以 [03-Git操作引擎与安全事务设计.md](03-Git操作引擎与安全事务设计.md) 为准；数据目录与代次恢复以 [04-持久化与数据设计.md](04-持久化与数据设计.md) 为准；线程与进程预算以 [05-并发与任务调度设计.md](05-并发与任务调度设计.md) 为准。
>
> 平台承诺：Windows 10 22H2 x64 与 **指定构建号的 Windows 11 x64** 是同一发布物的双平台验收目标。所有兼容性结论必须针对**同一个发布 SHA-256** 的 EXE，且必须在开发完成后真机/干净环境执行；本设计阶段不宣称已通过。

---

## 1. Windows API 使用面（不得使用 Win11 专属能力）

| 能力 | 实现 | 基线 |
|---|---|---|
| 窗口/输入/事件循环 | winit，PerMonitorV2 DPI | Win10 1703+；22H2 基线 |
| 渲染 | Slint femtovg（OpenGL ES3）→ 软件渲染回退 | 见 §2.2 |
| 进程创建与纳管 | `CreateProcessW` + `STARTUPINFOEXW` + Job Object | 见 §2.1 |
| 文件身份 | `GetFileInformationByHandleEx(FileIdInfo)`（卷序列号 + 128-bit File ID） | 用于 `RepoKey`/`WorktreeKey` |
| 长路径 | 应用清单 `longPathAware` + Win32 文件 API 使用 `\\?\`/`\\?\UNC\` | 见 §2.3 |
| 数据目录独占 | `CreateFileW` 排他锁文件句柄（`dwShareMode=0`） | 同物理数据目录、跨 Windows 会话；见 §2.5 |
| 主题探测 | `HKCU\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize\AppsUseLightTheme` | Win10 1809+；更早默认深色 |
| 开机自启（可选，默认关） | `HKCU\...\Run` | 仅用户显式开启 |
| 打开目录/URL | `ShellExecuteW` | 通用 |
| 高 DPI 清单 | 嵌入 `PerMonitorV2` + `longPathAware` + `asInvoker` | 见 §4.3 |

**禁用清单**：Mica/亚克力系统背板、Win11 上下文菜单 API、DWM system backdrop、任何只在 Win11 可用的 API 或清单字段。窗口材质为自绘纯色/渐变，两代系统观感一致。

---

## 2. Windows 平台行为

### 2.1 子进程创建与 Job Object（硬规则）

Git 子进程必须按以下顺序创建，**不允许「先运行再尝试纳管」**：

```text
① 建立 stdin/stdout/stderr 管道（无输入时 stdin 接 NUL）；仅子端可继承
   STARTUPINFOEXW：STARTF_USESTDHANDLES、PROC_THREAD_ATTRIBUTE_HANDLE_LIST
   白名单只含三个标准流所用句柄，不含父端、Job、数据库或数据目录锁
② CreateProcessW(
     EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
     bInheritHandles = TRUE（仅按句柄白名单继承）,
     lpApplicationName = 已核验的 git.exe 绝对路径,
     lpCommandLine = 参数数组按 Windows 规则引用并序列化为可写 UTF-16 缓冲区)
   属性、管道或创建失败 → SpawnFailed；不降级到无白名单启动
③ 关闭父进程持有的子端副本，释放属性列表；启动有界流式读/写
④ CreateJobObjectW → SetInformationJobObject(JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE)
   → AssignProcessToJobObject(job, process)
   任一步失败 → TerminateProcess（仍挂起）→ 等待回收 → JobAssignFailed
⑤ ResumeThread(primaryThread)；失败 → TerminateJobObject → 回收 → SpawnFailed
⑥ 关闭主线程句柄；保留 Job/进程与必要父端管道句柄
⑦ 超时/取消/退出 → 终止 Job 整树 → 有界等待并确认整树回收 → 关闭句柄
```

- 未确认整树回收不得当作正常结束或释放该进程预算；按《05》/《09》保守处置。可用 Job 的活动进程计数核验；仅等待根进程退出不能证明所有 helper 退出。所有失败路径由各句柄的所有者负责回收资源；不绕过进程纳管。

- **禁止** `CREATE_BREAKAWAY_FROM_JOB`；应用自身若处于外部 Job 中，依赖 Windows 8+ 的嵌套 Job 支持；分配失败一律不运行。
- **禁止** `cmd.exe /c`、PowerShell 包装或任何 shell 展开；调用方传参数数组；Win32 网关负责把它序列化为 UTF-16 命令行，不经 shell。
- 环境：继承用户凭据相关配置（GCM、SSH-Agent、系统代理），注入 `GIT_TERMINAL_PROMPT=0`；清除会重定向仓库/索引/对象库的 `GIT_DIR`、`GIT_WORK_TREE`、`GIT_INDEX_FILE`、`GIT_OBJECT_DIRECTORY`、`GIT_ALTERNATE_OBJECT_DIRECTORIES`、`GIT_COMMON_DIR`、`GIT_NAMESPACE`、`GIT_CONFIG*`、`GIT_TRACE*`、`GIT_EXTERNAL_DIFF`；需要时由引擎显式设置已核验的 `GIT_DIR`。
- 退出码与 stderr 必须读取并归档（脱敏后按字节截断）；不得仅凭「进程结束」推断成功。

### 2.2 渲染栈与回退

```text
femtovg（OpenGL ES3/WGL）初始化失败（RDP 基本显示适配器、驱动禁用 GL）
  → Slint software renderer（CPU 光栅化，功能完整、帧率较低）
  → 仍失败 → 明确错误页（更新驱动/联系支持），不静默黑屏
```

- 支持 `--renderer=femtovg|software` 与设置页强制选项；回退路径不得改变业务语义。
- RDP/无 GPU 下的回退**未在开发前验证**；不得在发布说明中宣称已通过，须由 `TC-W-06` 在真实环境记录。

### 2.3 路径、编码与长路径

| 用途 | 形式 | 规则 |
|---|---|---|
| 展示/持久化 | `path_display` | 原始 Win32 路径，保留中文、空格、大小写 |
| 比较/去重 | `path_key` | 绝对路径 → 去尾分隔符 → `\` 分隔 → 小写折叠；由应用计算，不依赖 SQLite `NOCASE` |
| Win32 文件 API | `NativeIoPath` | `\\?\C:\...` 或 `\\?\UNC\server\share\...`；仅用于句柄/属性/File ID 查询 |
| Git 参数 | 普通绝对路径 | 不加 `\\?\`；由 `-c core.longpaths=true` 处理 |

- 应用清单必须声明 `longPathAware`；系统 `LongPathsEnabled` 关闭时 `\\?\` 仍可用，文档不得声称依赖该策略开启。
- Win32 长路径上限 32,767 字符；单个路径组件仍受文件系统限制（NTFS 约 255）。超过上限 → 明确拒绝并提示，不截断、不拼接。
- 不使用 `\??\`（NT 对象管理器前缀）直接调用 Win32 API；不把 `\\?\` 传给 Git 参数。
- `.git` 为文件（链接 Worktree）时，必须经 Git 解析 `gitdir`/`common-dir` 并计算 `RepoKey`；不得按文本解析 `.git` 文件内容作为身份来源。
- 中文与空格：`CreateProcessW` 接收正确引用的 UTF-16 命令行；Slint 显示层统一 UTF-8 转换；日志与归档保留原文（脱敏后）。
- 数据目录限定本地卷；项目路径可为 UNC，但扫描身份、文件锁与性能需在 UI 明示限制，且不得作为 v1 的数据目录。

### 2.4 凭据、网络与代理

- 完全复用用户环境：GCM 弹窗、SSH-Agent 服务、`GIT_SSH` 配置；`GIT_TERMINAL_PROMPT=0` 禁止终端型提示导致挂起。
- 代理：尊重系统/环境变量代理，不注入、不覆盖；禁止把凭据、userinfo、`Authorization`、`Proxy-Authorization`、`GIT_TRACE*` 写入日志（统一 sink 在落盘/展示前脱敏）。
- 远程写入必须先通过《03》§7.3 的端点信任与同次请求旧值门禁；门禁不可用 → 禁用该端点写入，不做「普通非 force」降级。

### 2.5 崩溃、单实例与关机

- `panic = "abort"`：panic hook 在 abort 前写入 `logs\crash-<ts>.log`（panic 摘要 + 最近事件时间线），随后进程终止；**不使用 `catch_unwind` 续跑**，下次启动按《03》§10 对账。
- 可选 `SetUnhandledExceptionFilter` 仅记录异常码后交还默认处理，不做自救或静默重启。
- **跨会话数据目录独占**：解析并核验本地数据目录的物理身份，在目录内固定锁文件上以 `CreateFileW(OPEN_ALWAYS, dwShareMode=0)` 取得不可继承的独占句柄；任何日志/SQLite 打开、迁移或恢复之前取得，DB/后台任务完全关闭后才释放。路径别名必须落到同一物理锁文件，不得在运行中删除或替换；目录切换先取得目标锁，再切换，关闭旧 DB 后才释放旧锁。锁文件残留不代表持有，崩溃由 OS 关闭句柄。共享冲突或无法验证独占时禁止打开该目录（包括另一个 Windows 会话）；聚焦已有窗只是同会话便利功能，命名 Mutex 不作正确性门禁。
- `WM_ENDSESSION`：停止新任务，尽力同步保存 `app_state`；保留既有 ACK；仅无可信结论且可能已发出的远端写入留待下次按 `Unknown` 处理，不续跑原批次；Job Object 随进程关闭终止子进程树。
- 崩溃日志不得包含凭据或完整命令行中的敏感值。

---

## 3. 兼容性验收矩阵

> **门禁**：全部行必须针对**同一个发布 SHA-256** 的最终 EXE；结论必须留存截图、日志与系统构建号。CI 编译通过不算兼容性通过。

| 环境 | 验证内容 |
|---|---|
| **Windows 10 22H2 x64（真机，非 VM）** | 全功能冒烟：安装/解压 → 引导 → 扫描 → 合并 → 冲突 → 批量 → 删除 → 设置 → 升级 → 卸载；记录 `winver`/build |
| **Windows 11 x64（Windows 11 24H2，build 26100）** | 同一 SHA 的**干净安装**（无历史数据）全功能冒烟；RC 时记录实际最新累积更新的完整构建号（`UBR`）并写入发布清单 |
| 两系统 × 100%/125%/150% DPI | 布局、文本清晰度、表格行对齐、弹窗居中、最小窗口尺寸 |
| 深浅主题切换（两系统） | 运行时跟随；重启后保持 |
| RDP 到 Win10 / 禁用显卡 | 软件渲染回退可用；功能不缺失 |
| 无 Git / <2.25 / Git 2.25 / 2.30 / 2.31 / 2.37 / 2.38 / 当前稳定版 | 探测与能力门禁；不可用能力必须禁用，禁止静默降级（见 §6） |
| 中文路径 + 空格 + >260 字符 + UNC 项目路径 | 扫描、详情、合并全链路；明确不支持项 |
| 系统长路径策略开/关 | `\\?\` 路径仍可用 |
| 数据目录：本地 NTFS / 只读 / 磁盘满 | 引导切换、错误码、无半可用状态 |
| 跨会话同一数据目录、路径别名 | 第二实例在日志/DB 打开前被拒；持有者退出后可打开，残留锁文件非占用证据 |
| 系统关机/注销/崩溃 | 恢复中心列出真实待裁决项；不自动推送/应用 |

**Windows 10 支持边界（必须写入发布说明）**：Windows 10 22H2 常规支持已于 2025-10-14 结束；本项目把它列为兼容性验证基线，不等于承诺微软持续安全更新。Windows 11 不得笼统写「Win11 x64」，必须写明验收构建号。

**发布时序**：先满足 Win10 22H2 真机门禁；Win11 干净环境的**同一 SHA** 门禁可以稍后执行，但在两项均通过前不得公开发布，也不得用重新编译的「近似版本」替代。

---

## 4. MSVC 构建、PE 门禁与 RC 工具链固定

### 4.1 构建

```text
目标：x86_64-pc-windows-msvc（MSVC，不用 GNU 工具链）
命令：cargo build --locked --release --target x86_64-pc-windows-msvc
配置：[profile.release] opt-level=3, lto="fat", codegen-units=1,
      panic="abort", strip="symbols"
CRT：-C target-feature=+crt-static（静态 CRT，单 EXE 无 VC Redist 依赖）
清单：PerMonitorV2 + longPathAware + requestedExecutionLevel=asInvoker
资源：版本资源、图标、产品名；`#![windows_subsystem = "windows"]`
```

### 4.2 RC 精确工具链固定

**Release Candidate 构建必须固定并记录精确工具链，禁止 `latest`、浮动 channel、范围版本或构建机默认值。** 至少锁定：

- `rustc`/`cargo` 精确版本（`rust-toolchain.toml` 写死 channel 与组件）；
- MSVC 工具集版本与 Visual Studio Build Tools 版本；
- Windows SDK 版本；
- 资源编译器 `rc.exe` 的精确路径与版本（以及 `mt.exe`、`link.exe`）；
- `rusqlite` bundled 的 SQLite 版本与 `windows`/`slint`/`winit` crate 精确版本（`Cargo.lock` 提交）；
- 用于验收的 Git for Windows 精确版本清单；
- 安装包工具（如 Inno Setup）与签名工具（如 `signtool`）版本。

RC 清单（`release/rc-toolchain.json`）由构建脚本校验：实际工具链与清单不一致 → 构建失败，不得「先出包再补记录」。验收与发布说明引用该清单，保证同一 SHA 可追溯到同一工具链。

### 4.3 PE 门禁（发布前必须自动检查）

先完成全部改变 EXE 字节的步骤（包括可选 Authenticode 签名和时间戳）；若签名，先验证签名。随后冻结并计算最终 EXE SHA-256。以下 PE 检查与双平台验收均使用**这份最终字节**，任一失败即阻断发布；再改任何字节须重新走门禁。

1. **架构/子系统**：`dumpbin /headers` 或等价工具确认 `machine = x64`、`subsystem = Windows GUI`；无控制台窗口。
2. **静态 CRT**：`dumpbin /dependents` 不得出现 `VCRUNTIME140*.dll`、`MSVCP140*.dll`、`ucrtbase.dll`、`api-ms-win-crt-*.dll`；导入表只允许系统 DLL 白名单（kernel32、user32、gdi32、advapi32、ole32、oleaut32、shell32、comctl32、dwmapi、opengl32、ws2_32、bcrypt 等），新增 DLL 必须评审并记录。
3. **清单**：`mt.exe -inputresource:<exe>;#1 -out:<manifest>` 后确认包含 `PerMonitorV2`、`longPathAware`、`requestedExecutionLevel level="asInvoker"`；无 `requireAdministrator`。
4. **版本资源/图标**：FileVersion/ProductVersion 与 RC 版本一致；图标可读。
5. **调试信息**：发布 PE 不包含指向构建机绝对路径的调试目录/PDB 引用（`strip` 后复核）。
6. **哈希与签名**：公布最终 SHA-256；记录签名校验结果或明确未签名。便携版与安装包携带的 EXE 必须与验收哈希一致。
7. **可执行性冒烟**：无 Git 环境可启动并浏览列表；有 Git 环境可完成一次只读探测；单实例互斥生效。

### 4.4 产物与安装

- **便携版（主推）**：单个自包含 EXE（静态 CRT + 静态 SQLite + 资源内嵌），解压即用。
- **安装包（可选）**：Inno Setup，安装到 `%LOCALAPPDATA%\Programs\GitFlowManager`，免管理员；卸载仅移除安装清单显式列出的安装器所拥有文件及条目（如快捷方式）；不得递归删除程序目录，只可移除已空的安装器自建目录。保留未列出文件、数据目录、日志/备份及 Git 项目。
- 运行依赖零（不需要 VC Redist/.NET/WebView/Rust）；Git 操作依赖系统已装 Git for Windows，缺失时软件内引导。
- 未签名 EXE 会触发 SmartScreen；发布说明提供 SHA-256 与「更多信息 → 仍要运行」指引。v1 不做内置自动更新。

---

## 5. 发布检查单（发布前逐项签署）

- [ ] 同一 SHA-256 的 EXE 在 **Win10 22H2 真机**全功能冒烟通过（截图 + build 号）
- [ ] 同一 SHA-256 的 EXE 在**指定 Win11 干净环境**全功能冒烟通过（截图 + build 号）；未通过则不得发布
- [ ] 100%/125%/150% DPI 截图审查通过（两系统）
- [ ] RDP / 禁用显卡的软件渲染回退通过（开发后）
- [ ] 无 Git、<2.25、Git 2.25、2.30、2.31、2.37、2.38、当前稳定版：能力门禁正确，不可用能力被禁用
- [ ] 中文、空格、>260 字符、UNC 项目路径全链路通过；超上限路径明确拒绝
- [ ] 系统长路径策略开/关均可用
- [ ] `cargo clippy -D warnings`、`cargo deny`（许可证/漏洞）通过
- [ ] `cargo build --locked` 重建；RC 工具链清单与实际一致
- [ ] 最终 EXE（可选签名之后）PE 门禁（§4.3）全部通过：x64 GUI、静态 CRT、导入白名单、清单、版本资源、无调试路径
- [ ] 跨会话数据目录独占、句柄继承白名单、Job Object 纳管与绑定失败不运行（TC-W-01/02/03 加专项验证）
- [ ] 升级/卸载/重装不触碰用户数据与项目记录；卸载只按安装清单移除，未列出文件保留（TC-W-10 加专项验证）
- [ ] SHA-256、版本号、RC 工具链清单、验收记录一致归档

---

## 6. Git for Windows 版本与能力门禁

### 6.1 支持档位

| 档位 | 条件 | 允许能力 |
|---|---|---|
| **不支持：< 2.25** | 低于只读基线 | 仅浏览已存记录，引导升级 |
| **只读：2.25–2.30** | 对应读取命令可用 | 只读探测、扫描、项目管理；不启用经典/快速合并、Fetch 写私有快照或远端写入 |
| **经典：2.31–2.37** | 经典模式所需命令与安全行为在真实版本夹具验证通过 | 只读及显式经典 Worktree 合并；远端写入另须独立验证门禁 |
| **快速：≥ 2.38** | 快速模式所需命令与安全行为在真实版本夹具验证通过 | 只读及快速合并；显式经典模式和远端写入分别要求其能力验证通过 |

### 6.2 逐命令能力探测（不靠版本号猜）

- 在**隔离的临时夹具仓库**中逐项验证实际行为：`status --porcelain=v2 -z`、`for-each-ref` 所需占位符、`rev-list --left-right --count`、`merge-base --is-ancestor`、`ls-remote --exit-code`、`fetch` 的 `--refmap/--atomic/--no-write-fetch-head` 支持、`push --porcelain` 语义、`update-ref` 旧值 CAS、`worktree list --porcelain [-z]`、`worktree add/remove`、`merge-tree --write-tree -z`。
- 探测仅在应用创建的隔离临时夹具执行。允许在该夹具内验证必要的 fetch/push/CAS/Worktree 写行为（含本地临时 bare 接收端与必失败钩子）；**禁止**对用户仓库或真实远端试探性写入。逐项测试 `push --porcelain` 的无更新状态，不能把 `=` 认作 ACK。
- 每次事务记录 `git_version + capability_snapshot`（`git_environments`），执行中版本/路径变化 → `NeedsReview`，不猜参数继续。
- **无安全自动回退**：快速模式解析失败/命令不支持时，不自动改用经典模式；由用户显式选择「用经典模式重新发起」（≥2.31 且对应能力已验证），新建事务并重新 Fetch；不得重放旧 attempt。
- **远端写入门禁缺失即禁用**：端点信任、同次请求旧值校验、标准 receive-pack 语义任一不能证明 → 该端点只准备结果、不推送；不得退化为普通非 force 推送。
- RC 验收必须记录实际测试过的 Git for Windows 精确版本（含 `windows.N` 后缀）与安装器 SHA-256；发布说明列出推荐版本与已知受限版本。

---

## 7. 测试映射（与《10-测试设计》一致）

- **TC-W-01**：挂起创建 → 绑定 Job → 恢复；取消时整棵进程树终止。
- **TC-W-02**：Job 绑定失败 → 进程立即终止，不运行未纳管进程。
- **TC-W-03**：取消时 Git 已派生 helper/子进程 → 随 Job 一并终止。
- **TC-W-04**：中文路径 + 空格全链路正常。
- **TC-W-05**：>260 字符路径扫描/详情/合并正常（`\\?\` + `core.longpaths`）。
- **TC-W-06**：RDP / 无 GPU 渲染回退可用（开发后验证）。
- **TC-W-07**：125% / 150% DPI 布局与文本（开发后验证）。
- **TC-W-08**：无 Git 环境阻断页正确，项目列表仍可浏览。
- **TC-W-09**：按 §3 版本矩阵验证逐命令能力，增加 2.30/2.31 分界用例；不支持能力被禁用。
- **TC-W-10**：安装/卸载/升级不触碰用户数据，升级后项目列表完整。

同一 SHA 的 Win10 真机与 Win11 干净环境验收属于发布门禁，必须由《10》/《14》记录为开发后验证；本设计阶段仅固定方法与判定标准。

---

## 8. 未验证项与限制

1. **Win10 22H2 真机与 Win11 干净环境**尚未执行；不得声称兼容性已通过。
2. **RDP/软件渲染回退**、真实 DPI 缩放、真实 `CreateProcessW` 挂起→Job 时序需在真实 Windows 上验证；当前为规范与检查表。
3. **PE 门禁**需在 RC 构建后执行；本文给出检查项与判定，不含构建产物结论。
4. 真实 NTFS/ReFS 上的 `FILE_ID`、长路径、UNC 项目路径、杀毒软件干预下的行为需实测；弱身份一律禁写。
5. Win11 固定构建号在 RC 冻结时写入发布清单；不得以「Win11 x64」笼统替代。
6. RC 工具链精确版本在 RC 冻结时写入 `release/rc-toolchain.json`；本文不预填未经核验的版本号。
