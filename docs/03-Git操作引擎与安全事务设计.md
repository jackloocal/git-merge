# GitFlow Manager — 03 Git 操作引擎与安全事务设计（规范版）
> 历史设计稿：本文早于当前实现编写。产品实际行为以根目录 [README.md](../README.md)、[IMPLEMENTATION.md](../IMPLEMENTATION.md)、`src/` 与 `tests/` 为准；冲突时按当前代码处理。


> **本文是 Git 写操作的唯一执行规范。** 合法阶段迁移与数据结构沿用《02》§4；阶段边的具体使用条件以本文为准。《10》的用例、《11》的流程图及 UI 文案均从本文派生。
>
> 红线（任何引擎执行路径均禁止）：`stash` / `reset --hard` / `clean` / `checkout -- .` / `restore` / `rebase` / 强推（包括 `+` push refspec、`--force*`、`--force-with-lease`）/ 自动解决冲突 / 强制移除 Worktree / 自动删除 Git 锁文件。

---

## 0. 设计立场：能证明才自动，不能证明就保留

| 情况 | 行为 |
|---|---|
| 本地用户引用有可验证的受控排他，且写入是单条原子 CAS | 仅在 §8 的门槛、确认和持久意图均满足时允许更新或删除；永不改用户工作区 |
| 普通仓库或不能证明受控排他 | **不通过引擎更新或删除本地用户引用，也不改 HEAD、索引或文件**。隔离合并仍可准备；需本地应用时锚定结果、标记 `Pending`，给出人工处理指引，不提供绕过门槛的执行按钮 |
| 远端写入无法建立同次请求旧 OID 门禁 | **禁用该远端写入**；只要独立的准备门槛满足，仍可留存并查看隔离结果 |
| 发送后无可归属于本次请求的确认，或无法证明未发送 | 保留 `Unknown` 及锚点，只做**只读观测**；不重发原 attempt、不应用、不回滚 |

这不是能力缺陷，而是诚实边界：Git 没有提供跨 ref/索引/工作区/外部进程的通用排他锁，客户端也无法强制任意服务器执行比较交换。设计选择是**缩小自动面，而不是扩大承诺**。

---

## 1. 能力探测与命令契约

### 1.1 Git 环境探测（启动一次，写入每个事务的能力快照）

探测顺序：用户指定路径 → `PATH` → 常见安装目录 → 卸载注册表项。解析 `git --version` 为 `(major, minor, patch)`，并记录 `git --exec-path`、`git version --build-options`（可得则记）。

**支持矩阵（硬门槛）**

| 能力 | 要求 | 不满足时 |
|---|---|---|
| 基线（读、扫描、持久化、项目管理） | Git ≥ 2.25 | 阻断 Git 功能页，项目恢复与列表仍可用 |
| 合并快速模式 | Git ≥ 2.38，且所用 Fetch、`merge-tree --write-tree -z --no-messages`、`commit-tree` 及结构化输出均经该版本夹具验证 | 该模式不可用；不自动切换引擎 |
| 合并经典模式（临时 Worktree） | Git ≥ 2.31，且所用 Fetch、`worktree add/list/remove`、`merge`/`merge --abort` 及结构化输出均经该版本夹具验证 | 该模式不可用 |
| 受门禁的远端写入（推送/删除） | §7.3 的**同次请求旧值门禁**与本次端点证据均通过 | **禁用**对应写操作并说明原因，不影响独立成立的隔离准备 |
| 结构化解析所需字段 | `status --porcelain=v2`、`for-each-ref` 所需占位符、`rev-list`、`merge-base --is-ancestor` | 相应功能禁用 |

- Git 2.25–2.30 仅支持 Git 只读能力；2.31–2.37 的合并只支持经过验证的经典模式；≥ 2.38 也必须按引擎分别验证，不按版本号推定能力。不支持 `worktree list --porcelain -z` 时，只允许使用已验证的非 `-z` 解析器，否则占用未知。
- 每次事务开始时记录 Git 可执行文件身份、版本、能力位、夹具验证档及探测时间；执行前发现环境变化 → `NeedsReview`。若已可能发送，另按 §7.5 结算效果，不做“猜参数继续”。
- 禁止在实际项目或目标端点以写操作试探兼容性；能力探测只使用只读命令与隔离夹具 (§7.3)。

### 1.2 统一命令构造

```text
git.exe
  [--no-optional-locks]                 // 仅只读命令
  -c core.quotepath=false
  -c i18n.logOutputEncoding=UTF-8
  -c core.longpaths=true
  <子命令及其参数数组>
```

- 参数一律数组直传 `CreateProcessW`，不经 shell；中文、空格、引号、`^&|` 无特殊含义。
- 进程以 **挂起状态** 创建 → 绑定 Job Object（`KILL_ON_JOB_CLOSE`）→ 恢复运行；绑定失败则终止进程并报错，**绝不运行未纳管进程**。
- 环境：继承用户凭据相关配置（GCM、SSH-Agent、代理），额外注入 `GIT_TERMINAL_PROMPT=0`。清除会重定向仓库/索引/对象库的继承变量（`GIT_DIR`、`GIT_WORK_TREE`、`GIT_INDEX_FILE`、`GIT_OBJECT_DIRECTORY`、`GIT_ALTERNATE_OBJECT_DIRECTORIES`、`GIT_COMMON_DIR`、`GIT_NAMESPACE`、`GIT_CONFIG*`、`GIT_TRACE*`、`GIT_EXTERNAL_DIFF`）；需要时由引擎显式设置 `GIT_DIR` 指向**已核验**的仓库。
- 超时：本地只读 15s，`merge-tree`/`commit-tree` 120s，`fetch`/`push`/`ls-remote` 300s/300s/60s，`worktree add` 300s。超时或取消 → `TerminateJobObject`（整树）→ `WaitForSingleObject` 回收 → 按 §9 处理**副作用**。
- 输出：stdout/stderr 以字节读取，进度回调先脱敏；**决策只解析结构化输出**（`-z` 优先）和受控门禁信号。解析层保留原始字节，UI 层转 UTF-8（lossy 仅用于展示）；含截断标记的输出不作为完整证据。
- 每条命令记录：`argv`（脱敏后）、exit code、耗时、是否超时/取消、关键结构化结果字段。原始未脱敏输出只存在于有界内存与同一次解析调用中。

### 1.3 子命令白名单（纵深防御，非唯一安全边界）

允许：`rev-parse`、`status`、`symbolic-ref`、`for-each-ref`、`show-ref`、`rev-list`、`merge-base`、`ls-remote`、`fetch`、`push`、`merge`（仅经典模式内）、`merge-tree`、`commit-tree`、`update-ref`、`worktree`（`add/list/remove`）、`branch`（只读查询）、`config --get/--list`（只读）。其余一律拒绝。

白名单只防误用，不防环境与配置层的影响——那由 §1.2 环境收敛、§2 配置检查与 §7.3 门禁负责。

### 1.4 仓库配置与扩展执行的门槛

在任何可能执行扩展的命令之前，读取含来源和 include 的有效配置（`config --list --show-origin`，使用经验证的结构化解析），按操作分类。核对 Git 全局、系统、仓库及 Worktree 配置、属性与环境；无法解析、证明覆盖生效或稳定绑定时，**阻断受影响路径**。冻结安全相关配置及批准范围，写意图提交前复核；执行者使用已验证的配置环境。仅比较两次配置快照不能防止随后重读时的变化；无法确保命令使用已核验配置则不发出该命令。

| 配置或扩展 | 处理 |
|---|---|
| hooks（含默认目录与 `core.hooksPath`）、`core.fsmonitor`、`filter.*`（含 LFS）、`merge.*.driver`、`diff.*.command`、属性与 `merge.renormalize` | 按实际命令的可达行为检查；尤其外部 merge driver **快速与经典都可能调用**，经典还可能调用检出过滤器与 hooks。默认禁用可验证为安全中和的扩展（如只读状态禁用 fsmonitor），或阻断受影响模式。经典显式信任只对核验过的具体扩展、路径、版本和行为有效；若仍可能改用户工作区、绕过门禁或执行禁止动作，则信任也不能放行。远端写入仅运行应用门禁 hook (§7.3) |
| `merge.autoStash`、`rerere.*`、签名相关配置 | 经典显式 `--no-autostash`，覆盖 `rerere.enabled=false`、`rerere.autoupdate=false`。默认不签名；仅启用经过验证并显式授权的签名器，失败即停止，不移除签名参数重试 |
| Fetch / push 扩展 | 禁标签、prune、子模块递归、自动维护及其它越界附带效果；使用显式 refspec。推送拒绝有效配置中的镜像、多 refspec、push options 或自定义 receive-pack 等不可接受的行为，不依赖默认配置或裸 remote 名 |
| URL 重写、传输 helper、`core.sshCommand`、SSH 路由、HTTP 重定向、代理及凭据程序 | 按 §7.1 核对最终端点及允许的传输/凭据链；拒绝未审计的程序、传输重定向和无法绑定目标的配置。不允许只因用户信任仓库就放行 |

`merge-tree` 不读写用户索引/工作区，临时 Worktree 管理自己的 HEAD/索引/文件；**两者都不是沙箱**。配置与扩展门槛不能被引擎选择、单次用户确认或批次批准绕过。

---

## 2. 预检（TxPhase = Checking）

按序执行，任一硬门槛失败即拒绝且不进入 Fetch/发送（需裁决时进 `NeedsReview`）：

1. 环境与能力快照可用；在后续命令可能加载扩展前先按 §1.4 验证配置隔离或覆盖，无法证明安全则停止。
2. 仓库身份核验（§3）：记录路径 `==` `rev-parse --show-toplevel`；计算并比对强 `RepoKey`（物理 common-dir 身份）。不一致 → 拒绝并要求重新定位。
3. 进行中操作：`MERGE_HEAD`、`rebase-merge/`、`rebase-apply/`、`CHERRY_PICK_HEAD`、`BISECT_LOG`、`REVERT_HEAD` 任一存在 → 拒绝。
4. 锁文件：`index.lock`、`shallow.lock`、`HEAD.lock` 等存在 → 拒绝（只提示，不代删）。
5. **严格干净**：对本次项目工作区及任何已知检出目标的关联 Worktree，按 §1.4 安全配置读取 `status --porcelain=v2 -z --untracked-files=all --ignore-submodules=none`，并检查相关进行中操作与锁。暂存、未暂存、未合并、未跟踪或子模块脏均拒绝；权限、锁、超时、格式错误等无法确认也拒绝。
6. Detached HEAD：隔离合并不依赖当前分支，允许并记录；同 OID 的 detached HEAD 不等于检出目标分支。
7. Worktree 盘点：使用已验证的 `worktree list --porcelain` 变体，核对 `WorktreeKey`、实际路径、HEAD 与 branch；解析失败、无法访问或无法判断目标占用 → **硬阻断**，不进入 Fetch/远端写入/本地写入。**目标已知在任一干净 Worktree 检出**，即使不是当前工作区，也不阻断隔离合并或经门禁的远端写入；只阻断本地目标引用更新及删除。
8. 浅克隆/部分克隆：记录并提示；仅在所需对象及祖先关系能完整证明且无未授权惰性 Fetch 时放行。祖先判断失败或不完备时不得当作 0 或非祖先。
9. 静态上必然失败的条件可前置拒绝；涉及远端分支存在性、本地领先等跨本地/远端的判定必须以本次 Fetch 为准 (§5)，不得用缓存拒绝或放行。

**预检通过 ≠ 写入授权**：所有合并（含已包含、快进、本地模式）成功准备均走 `Checking → Fetching → Computing → ResultReady`；结算从 `ResultReady → EffectReady` 开始。`Checking → EffectReady` 仅用于独立的本地/远端分支删除，在完整预检与删除确认通过后走该边。没有受控排他本身不阻断合并准备，但禁止本地删除 (§8)。

---

## 3. 仓库身份与互斥域

| 概念 | 定义 | 用途 |
|---|---|---|
| `DisplayPath` | 用户可读路径（保留原始大小写） | 展示、复制 |
| `NativeIoPath` | 加 `\\?\` / `\\?\UNC\` 前缀的 Win32 路径（仅文件 API 使用，不传给 git） | 文件操作 |
| `RepoKey` | `(volume serial, file id)`（经句柄取得）**且** `realpath(git-common-dir)` 的规范化值；两者都可用时取与验证；只能取得其一则记录为"弱身份" | 事务归属、互斥、恢复对账 |
| `WorktreeKey` | `(RepoKey, gitdir 的 file id, toplevel 的 file id)` | 区分主工作区/链接 Worktree |

- 弱身份仓库只允许只读浏览和不写 Git 的预览；Fetch、锚定结果、创建 Worktree、结算与清理均要求强身份。
- 关联 Worktree 与主仓库共享本规范涉及的分支和应用私有 refs：**互斥域按 `RepoKey`**，不按路径。任何按路径建立的锁都不足。
- SQLite 中的 `repo_key` 不是唯一身份来源；每次写前重新核验并比对，不符 → `NeedsReview`，禁止"接力"旧待办（防止原路径被另一个仓库占用后误接管）。
- 应用内互斥（`RepoSlots`）只保证本应用串行；**它不排除外部 Git 进程**，因此不能作为"写入安全"的证据。

---

## 4. Fetch（TxPhase = Fetching）

### 4.1 必须 Fetch

任何合并（无论是否推送、无论本地还是远端目标）都先 Fetch。**无可用 Remote 时明确阻断**：提示"该项目没有可用远端，无法完成合并前的同步校验"，不新增"免 Fetch 合并"的隐式例外。若后续产品确需离线合并，必须作为独立功能设计并重新评审，不得在本设计内静默放行。

### 4.2 受限 Fetch

```text
git -c ... fetch --no-tags --no-recurse-submodules --no-write-fetch-head \
    --refmap= --atomic --no-auto-maintenance --no-prune --no-prune-tags \
    --show-forced-updates -- <frozen-read-endpoint> \
    refs/heads/*:refs/gfm/snap/<tx-id>/remote/*
```

- 使用该版本预先验证的等价参数档；若不能保证只写本事务私有 refs、禁 prune/标签/子模块/自动维护且具备原子 ref 更新，则阻断。`--no-write-fetch-head` 必须生效，不以写 `FETCH_HEAD` 作兼容回退；Fetch 仍会写对象库，必要的仓库元数据副作用须有明确边界并记录，不能借此改用户 heads/tags/remotes。
- 每次准备使用全新命名空间；即便发生失败或取消也不在原命名空间重试。删除后的 UI 缓存只用只读观测刷新，不用 prune。
- 以 `for-each-ref refs/gfm/snap/<tx-id>/remote` 读取本次成功快照，得到 `RemoteHeads{name → OID}`。同一事务内解析所选基线及远端源；缺失按 §5 处理，缓存、`FETCH_HEAD` 和 `refs/remotes/*` 均非证据。推送要求基线所用远端快照与冻结写入端点同源 (§7.1)。
- Fetch 失败或取消后，不进入计算或发送；经 `Stopping` 等待命令回收，再按 §9 清理已核验快照，无法确认归属则 `NeedsReview` 并保留。

---

## 5. 合并计划（TxPhase = Computing）

### 5.1 基线选择（显式、不猜）

用户选择"目标"时同时确定**基线种类**（UI 必选其一，默认值见设置）：

- `RemoteBaseline`：以本次快照的 `<remote>/<target>` 为目标基线 `B`（用于"把 develop 合入远端 master 并推送"）。
- `LocalBaseline`：以本地 `refs/heads/<target>` 的当前 OID 为基线 `B`（用于"只更新本地分支"）。仍需 Fetch（§4.1），但 Fetch 只用于源分支新鲜度与冲突预判，不改变 `B`。

两者都要求目标在**对应基线源**中存在：`RemoteBaseline` 要求快照含该分支；`LocalBaseline` 要求本地有该分支（缺失 → 拒绝，不做"自动创建"）。

### 5.2 目标合法性

```text
Let L = local refs/heads/<target> (may be absent)
    R = snapshot <remote>/<target> (may be absent)

RemoteBaseline:
   R absent                      -> E_REMOTE_TARGET_MISSING（列出该 remote 相近分支）
   L present:
       ahead(L, R) > 0           -> E_TARGET_AHEAD（本地有未推送提交，拒绝）
       ahead == 0                -> B = R；记录 local_is_behind = (behind > 0)
   L absent                      -> B = R；记录 local_absent，本地应用默认跳过

LocalBaseline:
   L absent                      -> E_TARGET_MISSING
   B = L（不看 R）
```

**`SourceContained` 不等于所有目标都已同步**：不生成新提交，仍锚定 `result = B`。合并形态、远端效果、远端观测与本地状态分别结算。只有 §7.5 所述证据才可报 `RemoteNoOp`；本地可独立展示“本地已一致”或“本地待应用”，已有 OID 一致本身不是 `Applied` 证据。

### 5.3 源合法性

```text
S = 用户选择：
  远端跟踪（本次快照）             -> S_sha = snapshot OID（唯一权威）
  本地分支：
     upstream 存在且其远端在快照中   -> ahead(S, snapshot upstream) == 0 才允许；> 0 拒绝（E_SOURCE_AHEAD）
     upstream 不存在                 -> 默认拒绝（E_SOURCE_NO_UPSTREAM）；
                                        用户显式"使用本地分支作为源"确认后可用 S 的当前 OID（记录警示）
S == target 同名                    -> E_SAME_BRANCH
```

`ahead` 计算失败（浅历史、对象缺失、命令超时）→ 拒绝（无法证明），不得按 0 处理。

### 5.4 形态与结果

```text
base = merge-base(S_sha, B)     // 失败 -> 拒绝
base == S_sha  -> SourceContained      // result = B
base == B      -> FastForward          // result = S_sha
otherwise      -> TrueMerge
```

策略：`Auto`（允许快进，默认）/ `NoFf`（真合并与快进形态都生成合并提交，父1=B、父2=S_sha）。两种引擎、单项目/快捷/批量都必须遵循同一形态判定——批量不得硬编码某一引擎。

---

## 6. 双合并引擎（TxPhase = Computing）

### 6.1 快速模式（Git ≥ 2.38 且能力探测通过）

```text
① SourceContained → result = B；Auto + FastForward → result = S_sha
② TrueMerge 或 NoFf + FastForward：
     git merge-tree --write-tree -z --no-messages B S_sha
       exit 0 + 合法结构 → tree OID
       exit 1 + 合法冲突结构 → 冲突（条目仅用于展示）
       其它或输出不完备 → 引擎错误，不产生结果
     无冲突：git commit-tree <tree> -p B -p S_sha -m "<merge message>"
③ 用不存在旧值的 CAS 创建 refs/gfm/result/<tx-id>，核验指向 result
④ 结果锚点与冻结计划均已持久化后进入 ResultReady
```

- `--no-messages` 让判定只依赖退出码与结构化条目，**不解析人类可读冲突消息**（2.38 的消息格式与新版不同，且明确不稳定）。
- 冲突不是结果：对象可能已写入对象库，但不锚定冲突树为结果，也不进入 `ResultReady`。走 `Computing → Stopping → Cleaning`，无法安全清理则 `NeedsReview`。
- 快速模式不检出，不能假定不执行任何扩展；按 §1.4 验证可达行为。与经典模式的检出、过滤器与 hooks 差异必须在 UI 明示。

### 6.2 经典模式（Git ≥ 2.31 且能力探测通过）

```text
① 前置：§1.4 门槛通过；SourceContained → 直接锚定 B
② git worktree add --detach <common-dir>/gfm-wt/<tx-id> <B>
③ git -C <wt> merge --no-edit --no-autostash --no-overwrite-ignore [--ff-only | --no-ff] <S_sha>
   Auto + FastForward 用 --ff-only；TrueMerge 或 NoFf + FastForward 用 --no-ff
④ 冲突/中断/失败：不产出结果 → Stopping；按 §9 核验并清理
⑤ 成功：核验托管 HEAD、合并形态与父序后，按 §6.1 的 CAS 规则锚定结果
```

- Worktree 路径位于 common-dir 内的应用专属目录，扫描器跳过该目录。`--detach` 不占用分支名。
- `worktree remove` 仅针对本事务的托管路径。先核验物理身份、所属仓库与 gitdir 回链，并证明无锁、无进行中操作、无脏/未跟踪/ignored 内容、无子模块检出。任一不满足或无法证明 → `Retained` + `NeedsReview`，保留路径；不强制移除、不全库 `worktree prune`、不递归删除未知目录。

### 6.3 引擎选择

| 条件 | 模式 |
|---|---|
| Git 2.25–2.30 | 只读，不合并 |
| Git 2.31–2.37 | 仅经典模式可选，且必须通过验证与 §1.4 门槛 |
| Git ≥ 2.38 | 默认选经过验证的快速模式；经典需满足其独立门槛并显式选择 |
| 显式要求执行已审核的仓库 hooks | 仅经典可选，且须通过 §1.4 |
| 所选模式不受支持、探测失败或输出异常 | 阻断并报告；换引擎须用户重新发起新事务，重新预检及 Fetch，不重跑原 attempt |

---

## 7. 远端效果（推送与删除）

### 7.1 端点与引用冻结

- `remote name` 只用于展示与追溯。按有效配置解析 `pushurl`（存在时）或 `url`，落实 `insteadOf`/`pushInsteadOf` 的实际效果，确认最终为**唯一、可绑定的实际写入端点**。有效匹配有歧义、多 URL、读写路由不能证明一致、未知 helper、`ext::`、自定义 receive-pack 或不可钉住的重写、别名、跳转 → 不允许该写入，不任选一个 URL、不试推、不回退。
- 合并推送的 `expected_old` 只能来自本次成功 Fetch 且能绑定到同一实际仓库端点的目标快照。若 Fetch 读端点与写端点不能证明是同一仓库，不得用读取到的 OID 作为写入旧值；可独立准备，但推送请求硬失败。远端删除的旧值来自同一冻结端点上用于展示并获确认的完整 ref/OID。
- 冻结 `RepoKey`、remote 名、实际 endpoint、传输与安全配置身份、完整 `refs/heads/<target>`、非零 `expected_old`、`intended_new`（非零 result 或删除标记）以及能力/门禁证据。校验完整 ref、OID 格式和对象类型；不允许合并推送创建新分支。
- Fetch、复核、发送和恢复观测按各自已核验的直接端点运行，不以裸 remote 名为执行参数；确保传入直接端点后不再被重写或重定向。只持久化脱敏端点标识及核对证据，不落盘 userinfo、敏感 query 或凭据。观察时如不能无歧义重建原端点，只记 `Unreachable`，不观察替代端点。

### 7.2 写入前只读复核（用于早期停止，不代替门禁）

`ls-remote --exit-code --refs -- <frozen-write-endpoint> <full-ref>`：只接受恰好一条与冻结完整 ref 字节一致的记录和合法 OID。成功读取且 OID 等于 `expected_old` 才能进入后续判定；不符、缺失、不可达、重复、输出异常或配置/端点漂移均停止，不提交写意图。只有无匹配且命令完整、结果可归属该端点时才记 `Absent`。相等只证明观测时刻的值，不能替代 §7.3；已一致的快路径见 §7.5。

### 7.3 同次请求旧值门禁（远端写入的硬前提）

**两层门禁必须同时成立：**

1. **客户端（同一 push、同一次广告）**：使用身份与内容都已验证、用户仓库不能替换的应用自有 `core.hooksPath`。仅应用 `pre-push` 运行；UI 明示用户仓库的 push hooks 不运行。门禁核对本次 attempt、实际端点、操作类型；读取到 EOF，要求恰好一条合法记录。`remote-ref` 必须等于冻结完整 ref，广告 `remote-oid` 必须等于非零 `expected_old`。合并要求本地来源与冻结 refspec 一致、`local-oid == intended_new`；删除要求删除记录（`(delete)` 与匹配对象格式的零 `local-oid`）。空输入、任一不符、未知格式或验证器错误均拒绝发送；不以环境变量、stderr 文案或退出码单独证明门禁执行。
2. **服务端（同一次请求）**：需要可核验的端点证据，证明标准 `receive-pack` 将客户端发送的广告旧 OID 带入 ref 事务，在锁内比较后才更新/删除；禁止可绕过旧值校验的自定义实现、`proc-receive` 路由及不明的代理转发。只有用户信任或普通 `ls-remote` 不足以证明这一语义；仅允许经核验且显式启用的具体端点（初始为空），证据缺失、失效或执行环境漂移即禁用。门禁不检测 OID 的 ABA（推进后又回到旧 OID）。

**硬前提（任一失败均阻断，不降级）：**

- §7.1 的唯一端点、经过验证的 smart transport 和配置绑定成立；单完整 ref、非 force、非 mirror、无附带 refs/子模块/标签/推送选项，且不得使用 `--no-verify`。门禁失效不能改用普通 push。
- 当前 Git 与门禁程序组合通过隔离夹具（启动时核验，能力绑定于二进制和版本）：用真实发布路径验证 Windows hook 启动与拒绝证据、正确旧值写入、错误旧值拒绝、服务器锁内竞争拒绝、删除与无操作、`--porcelain` 结构和拒绝类别。夹具验证客户端组合与标准服务端行为，**不授权真实端点**。
- `expected_old` 必须是可验证的提交；删除不能在对象缺失或非提交时降级。验证失败保留已锚定结果，但推送/删除请求本身是阻断失败，而非无操作或成功。

### 7.4 推送 / 删除命令

```text
推送：
  git -c core.hooksPath=<app-hooks-dir> -c push.followTags=false \
      push --porcelain --no-recurse-submodules -- <frozen-write-endpoint> \
      <result>:refs/heads/<target>

删除：
  git -c core.hooksPath=<app-hooks-dir> -c push.followTags=false \
      push --porcelain --no-recurse-submodules -- <frozen-write-endpoint> \
      :refs/heads/<target>
```

- 发送前复核 §2 中与当次写入有关的仓库身份、占用、干净状态与配置；推送另校验 `merge-base --is-ancestor <expected_old> <result>`，且结果仍有同一事务的锚点。非 FF 或无法证明 → 拒绝，不能发给服务端试错。
- 删除仅在用户逐字确认分支名且核对 remote、实际端点、完整 ref 与旧 OID 后允许；只发送 `:<full-ref>`，不使用 `--delete` 简写或任何强制选项。
- §7.1–§7.3 全通过且不是 §7.5 的已一致操作时，才提交本次不可变写意图（含操作、端点、完整 ref、旧/新值及配置/门禁证据），从 `EffectReady → IntentCommitted`；提交成功后最多一次纳管启动，开始该效果尝试后进入 `Recording`，由证据判定是否实际发出更新。写意图提交或状态复核失败不得启动。不得用重发补救意图与启动之间的中断。

### 7.5 结果分类（四个独立维度，绝不合并成一个"成功/失败"）

| 维度 | 取值 | 含义 |
|---|---|---|
| 远端效果 | `NotDispatched` | 有证据表明未发更新：尚未启动、门禁在发送前拒绝，或下述已一致无操作；分别记录原因 |
| | `AckAccepted` | 同一受门禁 push 的可归属、完整服务端接受证据 |
| | `AckRejected` | 同一受门禁 push 的可归属、完整服务端明确拒绝证据 |
| | `Unknown` | 可能已发送，但没有可靠的本次请求确认，且无法证明未发送 |
| 当前远端观测 | `EqualDesired` / `EqualExpected` / `Other` / `Absent` / `Unreachable` / `NotChecked` | 独立的只读证据；非写入确认，不能证明或否定历史接受 |
| 本地应用 | `NotRequested` / `Applied` / `Pending` | 见 §8 |
| 清理 | `Pending` / `Clean` / `Retained` | 应用私有引用、快照、Worktree |

- **ACK 证据**：用已验证的解析器检查同一次、完整、未截断的 `push --porcelain` 输出。只允许一条匹配冻结源/目标的 ref 状态；必须与操作、经验证的门禁放行证据及进程结束状态一致。退出 0 且空格（现有分支快进）或 `-`（删除）并能归属于服务端接受，才记 `AckAccepted`。`*`（创建）、`+`（强制）不是允许的成功形态。`!` 必须能区分经验证的服务端明确拒绝（例如 `[remote rejected]`）与客户端 `[rejected]`、hook 拒绝、`[remote failure]` 或传输失败；后几种不记 `AckRejected`，有确定发送前证据才记 `NotDispatched`，否则记 `Unknown`。不得仅凭退出码、状态字符、stderr、后续观测或缺失 ACK 猜测结果；已可能发送且证据缺失、矛盾、截断、超时、被杀或中断 → `Unknown`。
- **无操作**：推送计划通过端点、能力与门禁资格复核，`expected_old == intended_new`，且 §7.2 在原端点实证该 ref 等于期望值，报告 `RemoteNoOp` = `NotDispatched`（原因“已一致”）+ `EqualDesired`；不提交写意图、不启动 push，因而无本次 hook/ACK。已启动时意外得到 `=` 不是 ACK；只有独立证据证明未发送更新，并有匹配的只读观测，才可按对应证据报告。旧值漂移（即使漂移到结果）、门禁失败、端点不可达或删除时 ref 缺失都不是经验证的无操作。
- **后续动作**：`Unknown` 不可被观测升级为 ACK，禁止再次发送、自动应用或清除锚点；`EqualDesired`/`Absent` 只陈述当前状态，可显式关单并保留证据。`AckRejected` 只有本轮重新观测为 `EqualExpected` 后才可由用户重新发起；其他明确未发送的阻断可在修复后重新准备。均为新事务、新 attempt，保留原记录，不重启原 attempt。

---

## 8. 本地结算（`LocalOutcome`）

**永不由引擎修改用户工作区。** `NotRequested` 表示未要求本地更新或经核实不需要更新（已有一致单独标注）；`Pending` 表示需应用但没有本次已应用证据；`Applied` 只由本次受控 CAS 成功证据产生，不由当前 OID 推定。`Unknown` 不得触发本地应用。

### 8.1 引用级结算（仅限受控排他）

以下条件缺一不可：

1. 强 `RepoKey`、正确物理身份、应用内写域、当次能力及安全配置通过；所有影响目标占用的 Worktree 已核验，**目标未被任何 Worktree 检出**。
2. 自最终占用与旧值检查前起，直至 CAS 完成及验证结束，存在可核验、持续生效的**受控排他**，排除所有可访问该仓库的外部引用写者、检出/切换分支和 Worktree 注册或变更者。例如经部署约束、且隔离机制可核验的专用仓库。普通用户仓库默认不能证明；`RepoSlots`、SQLite 租约、单次/多次 `worktree list`（即便 ≤2s）、Git ref 锁、目录命名、用户声明“没有其他工具在使用”都不构成此证明。
3. 结果来自已锚定计划；本地 ref 是期望的直接分支引用，当前非零旧 OID 仍等于冻结值，且能证明旧值是 `result` 的祖先。缺失分支不自动创建。不允许普通仓库因用户按钮或批次批准而绕过门槛。
4. 本地应用得到批准，并在 `EffectReady → IntentCommitted` 持久化一次 `local_apply` 写意图；保持排他，最多运行一次 `update-ref --no-deref refs/heads/<target> <result> <local_expected_old>`。成功且核验证据落库才记 `Applied`；失败停止，不重试原 attempt。

推送成员的远端效果不得兼作本地 CAS 授权。推送后如仍需本地同步，保留 `Pending`；若满足门槛，可由用户另行发起受控本地应用，或按 §8.2 手工处理。

### 8.2 工作区与普通仓库（仅人工指引）

目标已检出或无受控排他时，不执行 CAS、checkout 或 FF。保留结果锚点与 `Pending`。若已核验目标检出路径、分支名、提交及快进关系，可提供复制提示 `git -C <verified-worktree> merge --ff-only <result>`；提示用户先确认当前分支为目标、工作区干净且身份与旧 OID 仍一致。若目标未检出、目标已漂移或无法证明，展示目标完整 ref 与结果 OID、提示先人工检查；不生成指向其它工作区/当前分支的执行命令。UI 可打开目录或终端，但不代执行。

### 8.3 本地分支删除（单/批）

1. 冻结 `RepoKey`、完整 ref、非零旧 OID、合并判定基准 ref/OID；普通删除只有 `merge-base --is-ancestor <expected_old> <base>` 证明已合并才允许。确定未合并且启用高级选项时，另需逐字确认完整分支名；无法证明时拒绝，不当作“确定未合并”。
2. 普通删除也需显式确认。复核基准、目标引用与旧 OID，且 §8.1 第 1–2 条的占用及持续排他条件全部满足；目标检出、占用未知或无法证明受控排他 → **硬拒绝，普通仓库不由引擎删除**。批量批准不能替代逐项确认要求。
3. `Checking → EffectReady → IntentCommitted`：仅为经确认的删除提交一次 `delete_local` 意图，在持续排他下执行一次 `update-ref --no-deref -d refs/heads/<name> <expected_old>`；按本次 CAS 证据记录删除结果与原因，远端效果独立为 `NotDispatched`。

不使用 `branch -d/-D`，不改或删除 `branch.<name>` 配置；残留配置仅提示。远端删除遵循 §7。

---

## 9. 取消、中断与副作用

| 时刻 | 判定 | 处理 |
|---|---|---|
| `Checking` / `Fetching` / `Computing` | 未发送用户引用写入；可能已生成对象、私有快照或托管 Worktree | 停止新派发，回收进程树，经 `Stopping → Cleaning` 清理可证明归属的对象；无法核验则 `NeedsReview` |
| `ResultReady` / `EffectReady` | 尚无写意图、尚未发送 | 写明 `NotDispatched` 及取消/阻断原因；按合法边经 `Stopping` 清理或保留结果；`EffectReady` 在结算证据完备时可直接进 `Cleaning` |
| `IntentCommitted` / `Recording` | 意图已落盘；可能已发出 | 不重发；若同次可靠证据已取得，按证据记录；否则不能证明未发送即 `Unknown → NeedsReview`（本地写不确定单独记载），保留现场 |
| `Cleaning` | 只处理应用自有对象 | 清理完成 → `Closed`；失败或归属/进程状态不明 → `Retained` + `NeedsReview` |

- 经典计算中止后，先通过 `Stopping` 回收进程树。仅在核验托管 Worktree 物理归属、没有外部改动及安全配置仍成立，并确认该 `MERGE_HEAD` 来自本次合并时，才允许在该 Worktree 执行 `merge --abort`；验证无进行中操作且干净，再走 §6.2 清理。条件不明、abort 或校验失败 → `Retained` + `NeedsReview`；不升级为破坏性命令。
- 私有 ref 只按已知 OID 做 CAS 删除；不影响用户引用。`Pending`、`Unknown`、未裁决的已锚定计划或中断成员所需锚点不得当作垃圾清理。记录清理状态与保留原因，清理重试只针对已核验的应用私有对象并须显式触发，不是效果重试。
- 关机/崩溃后，`IntentCommitted` 或 `Recording` 如无已持久化的可定论证据，对远端效果保守记 `Unknown`；不尝试补发。不确定的本地 CAS/删除只读核对、保留现场，绝不补写。批次按 §11 停止，不继续原批次。

---

## 10. 崩溃恢复（启动对账）

启动时 `reconcile()` 收集三类来源的并集：
1. `transactions` 中非 `Closed` 的记录（含 `NeedsReview`，**不是终态**）；
2. `refs/gfm/result/*`、`refs/gfm/snap/*` 中存在的应用引用；
3. `worktree list` 中位于 `<common-dir>/gfm-wt/*` 的条目。

| 情况 | 动作 |
|---|---|
| 尚未提交写意图（`EffectReady` 或之前） | 不恢复原执行。记录未发送及中断原因；有锚点可供查看、人工裁决，或显式清理已核验的、不再需要的私有对象。允许的重新发起是完整的新事务 |
| 有写意图但没有已持久化的可定论证据（`IntentCommitted` / `Recording`） | 远端按 `Unknown`，本地不推断成功；`NeedsReview`，保存意图/结果/快照等锚点，只读观测原端点或本地 ref |
| 仅有结果引用，无记录 | 登记为孤儿（`NeedsReview`）；**不推断目标/远端/期望值**，只能显式认领或在核验归属及无保留义务后按 OID 清理 |
| 已有 `Applied` 或 ACK 本次证据 | 保留已记录效果；新读到的 OID 只作为当前观测，既不能补造也不能覆盖效果 |
| 快照 / 托管 Worktree 残留 | 保留仍需的锚点；其余经用户显式发起并通过 §6.2/§9 验证才清理，失败记 `Retained` + `NeedsReview` |
| 身份不一致（`RepoKey` / `WorktreeKey` 变化） | `NeedsReview`：禁止写入，禁止接管旧待办 |

启动对账只读，保存独立观测与恢复分类。任何后续私有对象清理须显式触发并可幂等核验；不自动推送、应用或删除用户引用。不转 `NeedsReview → EffectReady` 来重发旧意图；同一批次无论原阶段如何均不恢复派发 (§11)。

---

## 11. 批量合并（准备、批准、串行提交）

### 11.1 `Preparing → ReadyToCommit`：只冻结计划

- 准备可并行，但受全局 Git 进程预算与 `RepoKey` 写域约束。每个成员独立走 §2–§6：预检 → Fetch → 计算 → 私有结果锚定 → 记录成员计划。只允许准备副作用，不提交远端或本地效果写意图，不启动 push、本地 CAS 或删除。
- 全员准备成功且锚点可核验后，原子持久化 `ReadyToCommit`：冻结 `mode ∈ {Push, Local}`、完整成员集合与 `seq`、`members_ready`、`barrier_tx`、每成员 `RepoKey`、结果锚点/OID、预期值，以及按模式所需的端点、配置与能力证据。`barrier_tx` 属于当前成员集合；成员计划不可修改。**门禁行只证明全员就绪，不是批准，不是任何一个成员的写意图。** 变更成员、顺序、模式或计划必须新建批次。
- 任一成员准备失败、硬阻断或取消：停止准备派发，`Stopping` 等待在飞准备任务收束；不进入提交。保留仍需裁决的锚点，已明确可丢弃的私有对象按 §9 收尾；停止到 `Closed` 或 `NeedsReview`。

### 11.2 `ReadyToCommit → Committing`：显式批准后严格串行

- 用户审阅并显式批准本次冻结计划；批准绑定 `barrier_tx` 与该计划，仅当同一运行期门禁、成员、顺序、锚点与模式仍一致才转 `Committing`。批准失败、过期或不一致则停止，不改写原计划。
- 两种模式都按冻结 `seq` **严格串行，不可配置并发**。只复核当前成员，完成其结算并持久化证据（含清理状态）后才允许派发下一成员。真实写入至多一条，且必须先单独持久化该成员自己的不可变写意图（`push` 或 `local_apply`）；无操作、`Pending` 或发送前阻断不以虚假写意图补齐。批次批准不替代 §7/§8 的硬门槛。
  - **Push**：发送前复核 §7，真实发送时只发一次受门禁 push；记结果与观测。经验证的 `RemoteNoOp` 可继续；如需本地更新，只记 `Pending` 或“本地已一致”，不追加第二个写意图。
  - **Local**：不发送远端写入。已经一致不写；通常仓库缺乏受控排他或目标已知在干净工作区检出时，按正常 `Pending` 保留锚点，不执行 CAS；仅满足 §8 后可凭单条意图执行一次 CAS。
- 首个**阻断失败**停止全部后续成员，包括预检/门禁失败、旧值/配置/身份漂移、锚点缺失、意图持久化或证据落库失败、启动失败、`AckRejected`、`Unknown`、CAS 失败、清理失败或取消。不能把硬失败改标为无操作或正常 `Pending` 来继续；预期的非写入 `Pending` 或为其正常保留锚点不是清理失败。未开始成员保留未发送原因和所需锚点；已获 ACK 的效果不回滚。跨仓库无原子性。

### 11.3 退出与启动恢复

- 任一阶段重启，都**不恢复原批次派发**，包括已批准的 `ReadyToCommit` 或未走完的 `Committing`。`Preparing` 的部分结果不构成授权；未提交成员意图的保持未发送；意图已提交但效果未证实的按 §9–§10 对账，`Unknown` 保持不变。保留结果、快照及支持裁决的证据，不自动重发、应用、回滚或清除锚点。
- `Stopping` 只等当前任务收束、分类并收尾；无阻断且完成结算可 `Closed`，需人工裁决则 `NeedsReview`。UI 分开报告已准备、未开始、`RemoteNoOp`、`AckAccepted`、`AckRejected`、`Unknown`、本地状态、清理和阻断原因。可重新发起的成员须按 §7.5 由用户新建批次/事务，重新准备与批准；不得复用原批准、原意图或跳过 Fetch。

---

## 12. 快捷合并（Develop → Master）

固定参数实例，完全复用 §2–§8：
- 基线固定为 `RemoteBaseline`（`<remote>/<target>`），源固定为 `<remote>/develop`；
- **顺序修正为 Fetch 之后**再判定两个远端分支是否存在（不提前读旧跟踪引用）；
- 目标为 `master`/`main` 时显示受保护分支横幅；服务端保护拒绝按 `AckRejected` 原样转述；
- 设置可预选推送或仅准备。若所选操作要求推送，仍须通过 §7 全部门槛；门禁不可用时明确报告推送阻断，保留已准备结果，不把请求静默降级为成功。批量实例仍须 §11 的显式批准；
- 本地 master 的同步按 §8 另行结算；普通仓库有同步需求时只保留 `Pending` 和人工指引。

---

## 13. 命令清单（引擎实际发出）

| 阶段 | 命令（省略通用 `-c` 前缀） |
|---|---|
| 探测 | `--version`、`version --build-options`、`rev-parse --git-dir --git-common-dir --show-toplevel --is-bare-repository --is-shallow-repository` |
| 状态 | `status --porcelain=v2 -z --untracked-files=all --ignore-submodules=none`、`symbolic-ref --short HEAD`、`rev-parse HEAD` |
| 分支 | `for-each-ref --format=… refs/heads refs/remotes`、`rev-list --left-right --count A...B`、`merge-base --is-ancestor A B`、`merge-base A B` |
| Fetch | §4 的受限 Fetch：冻结读端点、显式 heads → 本事务 `refs/gfm/snap/<tx>/remote/*`，其他写入不得作为兼容回退 |
| 合并 | `merge-tree --write-tree -z --no-messages B S`、`commit-tree <tree> -p B -p S -m <msg>`、（经典）`worktree add --detach <path> B`、按形态 `merge`（§6.2）、仅在托管 Worktree 核验后 `merge --abort`（§9） |
| 私有引用 | `update-ref --no-deref refs/gfm/result/<tx> <result> <zero-oid>`、`update-ref --no-deref -d refs/gfm/... <known-old>` |
| 本地用户引用 | §8 受控排他：`update-ref --no-deref refs/heads/<t> <result> <old>`、`update-ref --no-deref -d refs/heads/<n> <old>` |
| 远端 | §7 的只读 `ls-remote`、单 ref `push --porcelain`（冻结写端点、同次请求门禁） |
| Worktree | `worktree list --porcelain -z`、`worktree remove <path>`（校验后） |

---

## 14. 红线落地位置

| 禁令 | 落地机制 |
|---|---|
| 不 stash/reset --hard/clean/checkout -- ./restore | 引擎无对应命令构造路径；白名单拒绝 |
| 不强推 | push 参数构造器拒绝 `+` refspec、`--force*`；无替代路径 |
| 不 rebase / 不自动解决冲突 / 不覆盖冲突文件 | 冲突即停；仅核验后的托管 Worktree 可 `merge --abort` |
| 不改用户工作区、不在普通仓库写用户引用 | §8：只在人工作业指引之外、满足受控排他时执行引用级 CAS |
| 不修改用户 Git 配置 | 只读配置检查与单条命令临时覆盖；不删除配置段 |
| 不删除 Git 锁文件 | 只提示 |
| 不广域 prune / 不删未知目录 | §6.2/§10 |
| 凭据不落盘 | 输出落盘前脱敏；日志不含 userinfo/Authorization/helper 输出 |
