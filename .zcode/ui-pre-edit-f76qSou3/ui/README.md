# GitFlow Manager · 高保真 UI 设计稿说明

> 本目录是「完整高保真 UI 设计图」的可视化交付：**19 张基线 HTML** + **12 张状态变体 HTML**（浏览器直接打开，离线自包含）+ 画廊总览 `index.html`。`exports/` 中 **31 张 PNG 已按本轮 HTML 全量重导**（19 基线 + 12 变体，1440×900、DPR 1），可直接用于评审与交接。

## 查看

- **画廊总览**：浏览器打开 `index.html`（基线 19 页 + 状态变体 12 张，均为实时 iframe 缩略图）。
- **单页细看**：直接打开任意 `NN-*.html`，设计画布 1440×900。
- **离线**：所有页面自包含（内联 CSS / SVG / 脚本），无外部字体、脚本、图片或网络请求。
- **示例数据**：全部为设计稿示例数据，标注「示例数据 · 不执行真实 Git」；页面不调用 Git、不访问仓库、不写文件。危险操作（合并 / 推送 / 删除）仅演示可达性：确认对话框、勾选 + 逐字输入、禁用原因。

## 本轮修订（评审问题 → 页面）

| 评审问题 | 落点 |
|---|---|
| 06 源/目标下拉为白底浅字 | 06 为两张 `select` 补 `.select` 语义 + `color-scheme:dark` + option 深色底 |
| 08/09 在 1280/1120 裁切、横向溢出 | `grid-template-columns: minmax(248px,320px) minmax(0,1fr)`，子项 `min-width:0`，表格 `min-width` + `.tablewrap` 内部滚动，页头/操作条 `flex-wrap` |
| 08 批量合并把 Prepare 冲突画成“推送中” | 08 改为**阶段一冲突 → 零推送**；`08a` 单独画**阶段二推送部分成功**（确认 / 未接受 / 未知 / 未开始） |
| 19 缺少“结果未知” | 19 增第四区「结果未知（确认丢失 · 不自动重试）」，并区分服务器确认 / 当前观测 / 未知 |
| 批量选择与不可变计数 | 03/05/08/08a/09 增「全选 / 反选 / 已选 n」，预检/执行计数独立展示、不随勾选变化 |
| 二次确认不可达 | 06/07/08/09/13/05 均提供可达对话框；09 与 05 远程删除**逐字输入分支名**、确认不可关闭 |
| 本地自动快进暗示 | 06/07/10/19 改为「推送后本地待应用，不自动快进」；07 门禁不可用时禁用自动推送（`07a`） |
| 离线仍可合并的误导 | `06a` 离线阻断：合并前强制 Fetch 失败即禁用合并/推送，缓存值不冒充最新 |
| 未知结果自动重试 | `06b` 与 19：未知结果只读核验（ls-remote），不重试、不假定失败；01/06/11 明示 |
| 17 长路径换行抖动、功能全锁 | 17 探测行改 `grid` 三列 + `overflow-wrap:anywhere`（状态列固定右对齐）；新增「不需要 Git 的项目恢复操作」；`17a` 展示写操作锁定但记录可管理 |
| 恢复期间能否写 | 12 与 `12a`：恢复期只读，逐行校验通过才可写；校验失败项目保留记录并提供只读核验 |
| 空态缺失 | `03a` 项目空态、`05a` 分支空态（四种“空”的区分）、`10a` 历史空态 |
| 代表性浅色 | `06L` 单项目合并浅色主题（同一布局与令牌映射） |
| 设置扫描与 Worktree | 11 增全量扫描 / 重叠根 / Worktree 根；`11a` 展示扫描进度 + Worktree 归属校验与“仅清理已验证” |
| 数据库恢复三选 | 16 增「只读诊断（不写入）」选项；明确损坏文件不删除、备份先校验再发布 |
| 真实键盘焦点 | 全页统一 `:focus-visible` 2px accent 外圈；对话框 `role="dialog" aria-modal` + Tab 循环 + Esc 关闭 + 焦点归还 |

## 基线页（19）与文件名

| # | 文件 | 内容 | 关键状态 |
|---|---|---|---|
| 01 | `01-首次启动引导.html` | 三步向导：Git 检测 → 添加项目（扫描中）→ 完成 | 首次启动 |
| 02 | `02-主界面.html` | 统计条 + 项目总览 + 快速操作 + 最近操作 | 正常（含路径失效行） |
| 03 | `03-项目管理.html` | 根目录区 + 项目表 + 扫描进度 + 全选/反选 | 扫描中、路径失效行 |
| 04 | `04-项目详情.html` | 仓库信息 + Tabs + 最近提交 + 工作区 + 门禁/待应用 | 干净可预检 |
| 05 | `05-分支管理.html` | 本地/远程分区表 + ahead/behind + 批量删除 + 逐字确认对话框 | 未合并警示、远程删除确认 |
| 06 | `06-单项目合并.html` | 源→目标 + 预检 + 策略 + 强制 Fetch / 不自动快进 / 门禁 | 预检 4 通过 2 提示 |
| 07 | `07-快捷合并.html` | 一键 develop→master + Fetch 状态 + 受保护横幅 + 历史 | 受保护分支 |
| 08 | `08-批量合并.html` | 两阶段；阶段一冲突 → **零推送**（0 次远端写入） | 阶段一中止 |
| 09 | `09-批量删除.html` | 统一分支名 + 逐项目预检 + 风险横幅 + 逐字确认 | 预检各异、不可变计数 |
| 10 | `10-操作历史与进度结果.html` | 历史列表 + 阶段一零推送 / 阶段二串行推送 + 实时日志 | 推送进行中 |
| 11 | `11-设置.html` | Git 能力 / 扫描 / 合并推送 / 界面 / 数据备份 / 日志 / 关于 | 检测通过 |
| 12 | `12-状态-重启恢复.html` | 数据库秒开 + 后台逐行校验 | 恢复中、只读 |
| 13 | `13-状态-路径不可用.html` | 保留记录 + 重新定位（可达弹窗）/移除 | 异常态 |
| 14 | `14-状态-重新定位弹窗.html` | 旧→新路径 + 有效性校验 + 去重 | 弹窗 |
| 15 | `15-状态-数据库初始化.html` | 首次建库步骤日志 | 仅一次 |
| 16 | `16-状态-数据库异常.html` | 损坏检测 + 已验证备份 / 只读诊断 / 新建空库 | 异常态 |
| 17 | `17-状态-Git未安装.html` | 探测清单（稳定长路径）+ 手动指定 + 不需要 Git 的恢复 | 阻断态 |
| 18 | `18-状态-合并冲突提示.html` | 冲突文件表 + 「工作区未受影响」 | 失败态 |
| 19 | `19-状态-批量部分成功.html` | 服务器确认 / 确认失败 / 结果未知 / 未开始 | 部分成功 |

## 状态变体（12）

| # | 文件 | 内容 | 对应基线 |
|---|---|---|---|
| 03a | `03a-项目管理-空态.html` | 无项目/无根目录的双入口引导；空态不伪造示例项目 | 03 |
| 05a | `05a-分支管理-空态.html` | 尚未 Fetch / 离线 / 校验中 / 仓库无效 四种“空”区分 | 05 |
| 06a | `06a-单项目合并-离线阻断.html` | 合并前 Fetch 失败 → 合并/推送禁用，缓存不冒充最新 | 06 |
| 06b | `06b-单项目合并-未知结果只读核验.html` | 确认丢失 → 只读核验，确认/观测/未知分离 | 06 |
| 06L | `06L-单项目合并-浅色主题.html` | 代表性浅色令牌页面 | 06 |
| 07a | `07a-快捷合并-门禁不可用.html` | 旧值门禁不可证 → 自动推送禁用，不降级 | 07 |
| 08a | `08a-批量合并-推送部分成功.html` | 阶段一 5/5 就绪 → 阶段二串行推送中断 | 08 |
| 09a | `09a-批量删除-结果未知.html` | 远程删除未收到确认 → 只读核验，不自动重试 | 09 |
| 10a | `10a-操作历史-空态.html` | 无记录、无运行中任务；不生成演示条目 | 10 |
| 11a | `11a-设置-扫描与Worktree.html` | 扫描进度/重叠根/全量扫描 + Worktree 归属校验清理 | 11 |
| 12a | `12a-状态-恢复只读.html` | 逐行校验 + 写操作禁用 + 校验失败只读入口 | 12 |
| 17a | `17a-状态-Git不可用-项目恢复.html` | Git 锁定写操作时仍可浏览/重新定位/备份/导出 | 17 |

## 导出 PNG（31，均已生成）

```text
基线 19
exports/01-onboarding.png            exports/11-settings.png
exports/02-main.png                  exports/12-state-recovery.png
exports/03-projects.png              exports/13-state-path-invalid.png
exports/04-project-detail.png        exports/14-state-relocate.png
exports/05-branches.png              exports/15-state-db-init.png
exports/06-single-merge.png          exports/16-state-db-error.png
exports/07-quick-merge.png           exports/17-state-git-missing.png
exports/08-batch-merge.png           exports/18-state-merge-conflict.png
exports/09-batch-delete.png          exports/19-state-partial-batch.png
exports/10-history-progress.png

状态变体 12
exports/03a-projects-empty.png       exports/09a-batch-delete-unknown.png
exports/05a-branches-empty.png       exports/10a-history-empty.png
exports/06a-single-merge-offline.png exports/11a-settings-scan-worktree.png
exports/06b-single-merge-unknown.png exports/12a-state-recovery-readonly.png
exports/06L-single-merge-light.png   exports/17a-state-git-unavailable-recovery.png
exports/07a-quick-merge-gate-unavailable.png
exports/08a-batch-merge-partial-push.png
```

- 全部 1440×900、DPR 1；`docs/tools/export-png.mjs` 逐张校验 PNG 签名与尺寸。
- 命名映射固定在 `NAME_MAP`（基线）与 `VARIANT_MAP`（变体），修改文件名时两处必须同步。
- PNG 与 HTML 内容同源；若后续只改 HTML，必须重跑导出，不得引用旧图。

## 设计系统

- 令牌与《docs/06-UI-UX设计规范.md》同源（颜色/字号/圆角/间距为 CSS custom properties，`theme.slint` 使用同一套值）。
- 深色为默认主题；`06L` 提供代表性浅色映射（bg `#F5F6F8 / #FFFFFF`，text `#1A1D21 / #4E5663 / #68707E`，语义色加深）。
- 图标全部为内联 SVG（stroke 风格），无 emoji、无外部资源、无第三方字体；复选框状态也用 SVG。
- 焦点：`:focus-visible` 2px accent 外圈；对话框含 `aria-modal`、Esc 关闭、Tab 内循环与焦点归还。
- 布局：1440×900 基准；1280 / 1120 宽度下通过 `minmax(0,1fr)` + 子项 `min-width:0` + `.tablewrap` 内部滚动避免横向溢出。纵向内容超出时由内容区（或弹窗 `.body`）滚动承载，不属于裁切丢失；主稿以 1440×900 完整截图为准。

## 产品能力与证据边界

- **基线 Git 2.38**（内存合并）；**2.25–2.37** 为经过测试但能力受限的经典 Worktree 模式：不执行未经验证的 hooks / filters / drivers / LFS / 浅历史场景，**不自动回退**到快速模式。
- 本地写入仅在经验证的排他条件下执行；普通用户仓库无法证明排他时，结果标为**本地待应用**，不自动修改工作区，**不自动快进**。
- 远端写入仅针对单一已核验端点、完整 ref 和确认过的旧 OID；**无法证明旧值门禁时禁用自动写入**。
- **服务器确认**、**当前远端观测**、**结果未知** 三态分离；未知时**绝不自动重推或应用**。
- 远端删除确认**不可关闭**；强制删除本地未跟踪（未合并）分支须逐字输入分支名。
- 离线或 Fetch 失败时**阻断合并**，不使用缓存值冒充最新远端。
- UI 在 Git 不可用/未校验时仍允许**项目记录浏览、重新定位、备份与导出**。

## 质量审查记录（本轮）

- **PNG**：31/31 已按当前 HTML 全量重导（19 基线 + 12 变体），1440×900、DPR 1，签名与尺寸逐张校验。
- **1440×900 审计**：19 基线经 `audit-all.mjs` 批量执行、12 变体 + 画廊经 `audit-cdp.mjs` 分批执行，逐文件 `mustFix=0`；`advisory` 仅作建议，未当作通过证据。
- **窄视口**：05/07 在 1280×800 复跑 `mustFix=0`（此前真实的 18px 贴边已通过统一 24px padding 修复）。1120×720 抽查 08/11a/19/06：06 为 0；其余页的 `textCollision` 经 `docs/tools/probe-clip.mjs` 实测为滚动容器裁切误报（容器底边与状态栏/页脚顶边严格相等：692=692、622=622；`overflow-y:auto`；`scrollHeight > clientHeight`），**不是可见重叠**。
- **边界**：1120×720 只抽查 4 页、1920×1080 未逐页审计；不得对外表述为"全视口通过"。真实 DPI、原生滚动、点击/键盘/焦点行为仍需实现后验证。
- 历史记录：早期版本曾用 CDP 在 1440×900 逐页执行 must-fix 审查（辅助文本对比度、小字号、贴边、溢出等），相关工具保留在 `_tools/audit-cdp.mjs`。
- 复跑方式：`node docs/tools/validate-design.mjs`、`node docs/tools/export-png.mjs`、`node docs/tools/audit-all.mjs 1440 900`；窄视口与探针命令见《docs/14-定稿验证记录.md》§5。

## 与 Slint 实现的对应

每张设计稿即 Slint 页面的像素级对照基准；实现时按《06-UI-UX设计规范》§3 组件规范落成 `ui/widgets/*.slint`，颜色直接取各页 `:root` 中的 CSS 变量值。状态变体用于实现阶段的状态机验收（尤其 Prepare 冲突零推送、推送部分成功、结果未知、恢复只读、空态与浅色）。
