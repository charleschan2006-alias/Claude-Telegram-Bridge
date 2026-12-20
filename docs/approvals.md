# 远程审批与双向问答架构规范（Telegram ↔ Claude Code）

**当前版本基线**：`v0.2.35`（一期权限审批、二三期单选/多选/自由文本问答、四期无头回合审批、以及交互终端 XTEST / 后台 fork `claude attach` 双向原生对话框均已上线并通过真机端到端验证）。

> [!NOTE]
> 本文档描述**当前生效**的整体架构、钩子契约、双向注入机制与安全不变量。自 `2026-08` 奠基调研至 `v0.2.35` 的逐版本演进细节、线上故障根因与审查记录见 **[approvals-changelog.md](approvals-changelog.md)**。

---

## 一、核心法则与安全不变量（不可妥协）

1. **双向推送，谁先抢答算谁的（「PC 永远能答」）**
   - `/away` 开启后，交互式权限确认与 `AskUserQuestion` 提问会同时呈现在**电脑端原生对话框**与 **Telegram 手机端**；哪一端先完成作答就采用哪一端的结果，另一端自动收起。
   - `/away` 是唯一的离座声明：桌面鼠标/键盘活动**不会**撤回单题审批或普通提问推送（早期按桌面空闲自动撤回的设计因鼠标漂移与前序按键误杀已被明确废止）。
2. **多题批次与多选勾选遵循「电脑优先抢答」**
   - 多选题的勾选键（数字切换）在对话框里是**相对翻转**，多题标签页也依赖光标与页签状态。因此凡多题批次（含放行到终端/fork 的单道多选题）发出后，只要 daemon 键盘监听器观测到**电脑实体键盘有过按键**（或监听器离线无法证明未动过），整组立即判定 **🖥️ 电脑已抢答**（`pc_won_at`），手机端对该组的后续点按、投票与文字回复一律失效并如实提示，杜绝手机盲打翻转用户在电脑上的选择。
3. **超时绝不自动允许，且两侧失败方向严格对偶**
   - **交互式会话（有终端兜底）**：超时或网关内部异常返回空对象 `{}`（等价 `no_opinion` / `ask`），回退由终端原生对话框接管。
   - **无头回合（`claude -p`，运行在 `bypassPermissions` 下且背后无终端）**：不表态等于直接执行，因此**超时或确认归属后的任何内部错误（配置、SQLite、入队失败）一律显式返回 `deny`（fail closed）**。
4. **严格授权边界：只有「对话框内」的显式动作才生效**

   | 来源 | 语义 | 处理规则 |
   |---|---|---|
   | 审批消息下的**内联按钮**（✅ / 🔁 / ❌） | 明确授权或拒绝 | **唯一能放行工具的途径**（文字永不构成授权） |
   | 问题消息下的**选项按钮 / 原生多选投票** | 选择对应选项 | 单选即选即答（批次内暂存/注入）；多选投票一次提交 |
   | 对**问题消息（或投票消息）**的 Reply 文本 | 在对话框内输入答案 | 作为该题答案（自由文本或 `A,C` 字母代号） |
   | 对**审批消息**的 Reply 文本 | 非授权对话 | **拒收**并提示改用按钮，**绝不作为普通消息注入会话** |
   | 未 Reply 任何对话框的普通消息 | 会话对话 | 走常规会话消息路由，挂起的问题/审批继续等待 |

   `dialog_messages` 表登记每条对话框的所有分片与投票消息，查找与状态解耦：即便对话框已作答或已关闭，对其 Reply 仍能精确识别并告知状态，绝不漏进普通会话注入。
5. **一次一答与原子状态转换**
   - 回调路由消费即记 `used_at`（需多次点按的批次/提交路由显式标记 `keepRoute` 并按行状态幂等判定）。
   - 超时过期与用户点按通过 `expire_or_take_decision` 在 SQLite 内做条件更新（CAS）竞争同一行：点按若已落库，过期分支必读回并遵守该决定，不会出现「手机显示已允许、终端却退回等待」的分裂状态。
6. **投递语义：at-least-once（宁可重复、绝不静默丢件）**
   - 网络发送与本地 SQLite 审计无法跨介质原子提交；daemon 崩溃在两者之间时恢复后会重发。重复消息在一次一答约束下是显眼且无害的，而静默丢失等同于会话无声卡死。

---

## 二、底层可行性实测基线

以下代码注释（`src/approvals.rs`、`src/fork_dialog.rs`）所引用的承重事实均经真机隔离探针实测确认：

### 1. 为何不用会话 UDS 消息通道回答对话框

活跃会话的 `$XDG_RUNTIME_DIR/cc-socks/<pid>.sock` 仅接受 `type: "user"`（普通用户消息，用于直投跟进提问）和 `type: "control"`（仅 `rename` 与 `peer_message_status`）。它**不接受**权限或问题对话框控制指令，向正在等待模态框的会话注入普通用户消息也无法解除模态阻塞。因此远程审批与问答必须建立在 Claude Code 的同步 Hook 之上。

### 2. `PermissionRequest` 与 `PreToolUse` 的精确二分

| 实验场景（`claude` 真机实测，以标记文件是否生成为唯一判据） | 结果与结论 |
|---|---|
| 交互式会话 + `PermissionRequest` 返回 `{}` / `allow` / `deny` / 超时 | `{}` 退回终端原生权限框；`allow` 直接执行；`deny` 阻止执行且理由送达模型；超时丢弃迟到 `allow` 且不执行。且 **`PermissionRequest` 阻塞期间终端原生权限框已并发渲染**，只在真需要授权时才触发（已被 `permissions.allow` 放行的调用不触发）。 |
| 无头 `claude -p --resume X` 连续多轮 | **不分叉**：`session_id` 与单个 `.jsonl` 转录连续累积，与终端后续打开的是同一会话。 |
| 无头 `claude -p` + `--permission-mode default` | 需授权的工具调用被非交互沙箱**直接拒绝**（无弹窗可弹）——这就是 bridge 无头回合必须以 `bypassPermissions` 启动的原因。 |
| 无头 `claude -p` 下的 Hook 触发情况 | **`PermissionRequest` 完全不触发**，且 `AskUserQuestion` 工具在 `-p` 模式下根本不暴露；但 **`PreToolUse` 正常触发**并携带完整 `tool_name` / `tool_input` / `tool_use_id` / `permission_mode` / `session_id`。 |

由此得出双网关按 `bypassPermissions` 精确二分、互不重叠的设计：
- **交互式会话**（非 `bypassPermissions`）由 `PermissionRequest` 把关；
- **Telegram 发起的无头回合**（`bypassPermissions` + `TINYCTB_BRIDGE_TURN` 令牌）由 `PreToolUse`（带工具名 matcher）把关。

### 3. 为何不能用 `SIGSTOP` 接管终端，而采用原生放行 + XTEST / `claude attach`

- 对交互终端中的 Claude TUI 发送 `SIGSTOP` 会触发父 shell（bash）作业控制抢回前台进程组，恢复时 TUI 读终端立刻收到 `SIGTTIN` 永久冻死。
- `PreToolUse(AskUserQuestion)` 阻塞期间 Claude Code 只画转圈、不渲染选择框；一旦钩子返回 `{}`（`no_opinion`）**放行**，原生选择框立即渲染：
  - 对**本地 X11 终端会话**，人在键盘前可直接按键作答，手机端通过 **XTEST** 向该终端窗口注入选项数字与回车；
  - 对**后台 fork（`claude --bg`）**，`claude attach <8位短ID>` 不仅是查看器，更是**双向 PTY 通道**——本机弹出 `gnome-terminal` 运行 `claude attach` 即可键盘直答，手机端起无头 `claude attach` PTY 写入 1-based 选项数字与回车即可驱动同一个原生对话框，全程不发停止信号、零额外模型 token。

---

## 三、Hooks 全景与职责表

`tinyctb setup` / `tinyctb hooks install` 在 `~/.claude/settings.json` 中幂等维护以下 6 类钩子（`hooks status` 与 `/away` 会逐项核对 marker 与 matcher，不一致时提示或自动重装）：

| Hook 事件 | Matcher | 子命令 | 超时上限 | 核心职责 |
|---|---|---|---|---|
| `Stop` / `Notification` / `SessionStart` | — | `tinyctb hook-event` | `10s` | 将事件 JSON 落盘至 `~/.tinyctb/events/` spool，并上报会话 `CLAUDE_CODE_MESSAGING_SOCKET`。 |
| `PermissionRequest` | `*` | `tinyctb approval-gate` | `max(配置, 86400) + 15s` | 交互式会话离座权限审批；遇到 `tool_name == "AskUserQuestion"` 时立即短路返回 `allow`，避免与问答网关重复推送。 |
| `PreToolUse` | `AskUserQuestion` | `tinyctb question-gate` | `max(配置, 86400) + 15s` | 离座问答分流：能原生双向作答的建行推手机并立即放行（XTEST 或 `claude attach`）；其余保留阻塞并通过 `updatedInput.answers` 回填。 |
| `PreToolUse` | 内置写/执行工具 ∪ `headlessApprovalTools` | `tinyctb headless-approval-gate` | `max(配置, 86400) + 15s` | 无头 bridge 回合工具审批（无视 `/away`，fail closed）。 |
| `PostToolUse` | `AskUserQuestion` | `tinyctb question-answered-gate` | `10s` | 从 `tool_response.answers` 权威记录最终答案（无论键盘或手机作答），并自动关闭 daemon 弹出的 `claude attach` 窗口。 |
| `UserPromptSubmit` | — | `tinyctb prompt-context` | `10s` | `/away` 开启时注入系统提示引导模型优先使用 `AskUserQuestion`；本机键盘提交时记录 X11 终端会话标记。 |

---

## 四、权限审批双网关（`src/approvals.rs`）

### 1. 交互式权限网关（`approval-gate`）

- **准入条件**：`/away` 开启，且 `permission_mode != "bypassPermissions"`（若配置了非空 `claude.approvalTools` 则仅匹配列表内工具；默认空列表表示凡 Claude Code 要弹窗的均推送）。会话内已点过 **🔁 本会话都允许** 的 `(thread_id, tool_name)` 先于一切检查直接放行。
- **双端并发等待**：建 `pending_approvals` 行并入队带 **✅ 允许 / 🔁 本会话都允许 / ❌ 拒绝** 按钮的消息。等待期间终端原生权限框已并发显示：
  - 手机先点按钮 → 钩子以 100ms 轮询读到决定并返回 `allow` / `deny`；
  - 电脑终端先按键作答 → `TerminalAnswerWatch` 监测到转录推进，自动折叠手机侧待审行；
  - 用户发送 `/back` → 原子结算为 `expired` 并返回 `{}` 交还终端；
  - 等待窗口期满（有窗口会话按 `approvalTimeoutSeconds`，无窗口后台会话按 `24h`）→ 返回 `{}` 回落终端弹窗。

### 2. 无头回合权限网关（`headless-approval-gate`）

- **两级准入（热路径 ~0.5ms，零误伤用户自有终端）**：
  1. **环境令牌快筛**：检查进程环境变量 `TINYCTB_BRIDGE_TURN=<turn_id>`。非 `bypassPermissions` 或无此令牌的调用（包括用户自己在终端开的 `--dangerously-skip-permissions` 会话）**全程不读状态目录、不开 SQLite**，直接返回 `{}`。
  2. **数据库存活核验**：有令牌才开库核查 `bridge_turns` 中该 `turn_id` 是否仍为 `status = 'running'`。若该 turn 已超时或被 `/stop` 终止，残余子进程调用直接 `deny`。
- **进程身份与崩溃一致性闭环**：
  - `bridge_turns` 行在子进程 spawn **之前**预注册；spawn 后补写 PID/cgroup 身份失败会重试 3 次，仍失败则立即杀死刚起的进程并结算 `failed`，绝不留脱离监管的活进程。
  - daemon 判无头回合异常/超时采用 **CAS 条件更新 + 先杀进程（cgroup v2 `cgroup.kill` 幂等原子杀）后在单一 SQLite 事务内同时提交状态变更与 `thread_error` 通知**，消除「进程未死却隐藏」与「回合已死却漏发失败通知」两类崩溃窗口。

---

## 五、`AskUserQuestion` 双向问答三路分流

`question-gate` 在 `/away` 开启且非 `bypassPermissions` 时接管 `AskUserQuestion`，按会话宿主形态与题目结构分流：

| 会话与题目形态 | 分流路径 | 电脑端体验 | 手机端体验与送达方式 | 手机窗口期 |
|---|---|---|---|---|
| **交互终端会话**（`/proc` 确认为 `Window` 且取得会话 `pts`）：单选、多选（≤9 项）、多题批次 | **放行 + XTEST 注入** | 终端立即弹出 Claude 原生选择框，键盘直答 | 单选按钮 / 多选原生投票；点按后通过 `pts` 标题记号寻窗 + XTEST 打字 | `24h` |
| **后台 fork 会话**（`Background`，如 `claude --bg`）：单选、多选（≤8 项）、页名可测量的多题批次 | **放行 + `claude attach` 注入** | 自动弹出并聚焦 `gnome-terminal` `claude attach <短ID>`，答完自动关窗 | 单选按钮 / 多选原生投票；点按后起无头 `claude attach` PTY 读屏核验并送键 | `24h` |
| **不可注入题 / 会话**：无选项自由文本、`/proc` 未核实或无 `pts`、多选超上限、后台 fork 含不可测量页名批次 | **保留阻塞（Held）** 或 **仅通知电脑答** | 阻塞期终端顶行显示反色单行状态条（`/back` 可收回）；fork 不可测页名批次仍弹 attach 窗 | Held 题由手机按钮/投票/Reply 作答后经 `updatedInput.answers` 回填；仅电脑可答题发 `notifyOnly` 提示 | Held 按 `approvalTimeoutSeconds`（无窗口 `24h`） |

### 1. 路径 A：交互终端会话 XTEST 注入（`src/xtest_answer.py`）

- **一次性 `pts` 标题记号动态寻窗（杜绝打错窗口）**：提问放行时在题行记录会话 PID、`starttime` ticks 与 `pts` 设备身份；手机点按时 daemon 打开并全程持有该 `pts` 描述符（复核 `st_rdev` 与进程 `starttime` 未变），写入 `CSI 22;2 t`（标题入栈）+ `OSC 2;tinyctb-<随机16进制>`，由 `xtest_answer.py find` 查找**唯一**标题匹配的终端顶层窗口；无论成败，`Drop` 守卫均发出 `CAN (0x18)`（若半写中断）与 `CSI 23;2 t` 恢复原标题。
- **跨工作区激活与双焦点核验**：激活请求携带通过私有窗口 `PropertyNotify` 取得的**真 X 服务器时间戳**发送 `_NET_ACTIVE_WINDOW`（`source=2`），使 Mutter 支持跨工作区切换聚焦；聚焦完成与**每一颗按键发出前**均同时核验：窗口标题仍为本次记号、`_NET_ACTIVE_WINDOW` 为目标窗口、且 X11 真实键盘焦点 **`GetInputFocus` 落在目标窗口内**（排除 WM 边框或焦点漂移）。
- **单进程 XInput2 实体键围栏（`xtest_answer.py batch`）**：认领投递前先订阅根窗口 XInput2 `RawKeyPress`，确认窗口与记号后与 Rust 握手（`ready` → 原子认领 `claim` → `go` → 逐键核验并检查无非 XTEST 实体键 → `typed` → 复核题行未结算 → `enter`）。途中一旦检测到实体键盘插手立即停键并移交电脑优先抢答。
- **未确认送达巡检与重开（`reopen_unconfirmed_deliveries`）**：若 XTEST 全套按键与回车已打出（盖有 `typed_at`），但 15 秒后题行仍未收到 `PostToolUse` 答案、期间电脑键盘可证未动且会话 `.jsonl` 转录自认领以来无任何新写入，daemon 自动推送未生效提示并将单选题目/单选批次重开供手机重发（含多选题的批次因相对翻转只提示不重开，避免勾反）。

### 2. 路径 B：后台 fork `claude attach` 弹窗与无头 PTY 注入（`src/fork_dialog.rs`）

- **本地弹窗与安全自动关窗**：放行时经内嵌 `src/focus_attach.py`（原子落盘至 `~/.cache/tinyctb/`）快照 `_NET_CLIENT_LIST`、拉起 `gnome-terminal -- env TINYCTB_ATTACH_POPPED=1 <claude> attach <8位短ID>` 并对新窗口发 `source=2` 聚焦请求。`PostToolUse` 结算时 `close_attach_windows` 严格匹配三段 `argv` **且** `/proc/<pid>/environ` 含 `TINYCTB_ATTACH_POPPED=1`，只关闭 daemon 自弹窗，绝不误关用户手开的 `claude attach` 窗口。
- **无头 PTY 重绘切帧与新旧画法兼容**：daemon 为无头 `claude attach <8位短ID>` 补齐 `TERM=xterm-256color` 与 `COLORTERM=truecolor`，等待期周期性通过 `TIOCSWINSZ`（窄一列停 150ms 再恢复）强制 TUI 整屏重画，以控制序列 `ESC[2J`（清屏）至其后首个 `ESC[行;列H`（绝对光标定位）切出**最后一次完整重画**：
  - **多题标签栏双解析**：优先按完整头部（横线分隔符 + 缩进两列 + 粗体 `Ask`，即 `ASK_HEADER`）识别 Claude Code `≥ 2.1.340` 的新版反色标签栏（按精确字符列宽与 `✔` 解析页签，对话框范围限定在 `Ask` 首行之后以排除上方对话正文里的 Markdown 清单；出题端 `bar_header_is_plain` 对含零宽/表情/自带 `✔` 等不可测量页名的 fork 批次自动降级为仅电脑作答）；未见新版头部时兼容 `≤ 2.1.335` 的 `← ☐/☒ … ✔ Submit →` 旧版标签栏。
  - **单道多选题专用注入（`inject_single_checked`）**：单道多选题无标签栏，注入器在单帧完整重画中确认全部选项行（`exact_box_rows`）初始为空且光标位于选项行（底行提示 `space to toggle` 且无 `←/→ to switch`），每打一个切换数字均重绘核对勾选集合与已打集合完全一致，最后 `→` 移至 `Submit` 核对光标与提示后回车；若回车前未确认提交，再次投票走 `inject_single_submit_only` 只补提交不重打数字。

### 3. 路径 C：保留阻塞路径与顶部单行状态条（`QuestionBanner`）

- 对自由文本（无选项）或无法安全注入的会话，`question-gate` 保持阻塞，拿到手机答案后按工具正式契约返回 `permissionDecision: "allow"` + `updatedInput: { questions, answers: { "<原始未 trim 问题文本>": "<答案>" } }`。
- **顶部单行反色状态条**：任何钩子阻塞等待期间（`approval-gate` 或保留路径 `question-gate`），为避免多行横幅破坏 TUI 光标簿记或窗口标题被 Claude 每秒转圈动画覆盖，`QuestionBanner` 使用 `ESC 7` 保存光标、在第 1 行绘制按终端列宽自适应长/中/短档的反色状态条（`⏳ tinyCTB：有提问在等手机作答（/back 收回到本终端）· 题目`），再用 `ESC 8` 恢复光标，每 5 秒补画一次；退出时（含 `Drop` 及 `SIGTERM`/`SIGINT`/`SIGHUP` 异步信号安全处理）执行一次 1 列 `TIOCSWINSZ` 缩放触发 Claude TUI 整屏重画，不留残影。

### 4. `PostToolUse` 权威记账（`question-answered-gate`）

- 放行路径的注入器**只负责送键、不自行猜测最终答案**。无论用户在电脑键盘作答还是由手机 XTEST / `claude attach` 送键，一旦 `AskUserQuestion` 完成，`PostToolUse` 钩子从 `tool_response.answers` 按题目原文精确写回真实答案并结算开放行（常态无开放 native 行时先以只读连接快速短路，避免争抢 SQLite 写锁）。

---

## 六、Telegram 交互形态、电脑优先围栏与状态收口

- **单选按钮与答案保真**：单选提供最多 8 个彩色圆点字母内联按钮（`🔴A`、`🟠B`、`🟡C`、`🟢D`、`🔵E`、`🟣F`、`🟤G`、`⚫H`，按 CJK 2 列宽度贪心排布），点中后被选项圆点即时变为 `✅`。文本回复解析遵循**先精确匹配选项 label，再在整串全为有效字母代号时展开**，绝不篡改含逗号的自由文本（如 `A, but only locally` 或 `Washington, D.C.`）。
- **多选原生投票（`sendPoll`）**：2–10 个选项的多选题在题干消息下紧跟一条非匿名、允许多选的 Telegram 原生投票（选项带 `A ` 字母前缀），勾选在手机本地即时响应，点一次「投票」统一提交（交互批次暂存时支持撤回投票，且与 `A,C` 文本回复互斥保护，单次发送不盲目重试以防孤儿投票）。
- **多题批次编排**：一次 `AskUserQuestion` 含多道题时，同一 SQLite 事务建行并按 `ORDER BY created_at, rowid, event_id` 严格保序推送 `【第 k/N 问】`；支持任意顺序作答、全部答完自动提交、底部「📨 提交已答的」部分提交，以及停顿满 60 秒未答完时的单次「⏰ 还没答完」提醒。
- **XInput2 键盘监听与电脑优先抢答**：
  - daemon 常驻运行 `xinput test-xi2 --root`（设 `PR_SET_PDEATHSIG=SIGTERM`，启动时清理匹配 PID 记录或标准输出为无读者管道的孤儿 `xinput`），**仅采集 `RawKeyPress`**（彻底免疫鼠标传感器高频微动），节流期内的按键由每 250ms 一次的 `input-listener.json` 心跳精确补写时间戳并标记 `idle`。
  - 手机注入启动围栏后，通过 `keyboard_untouched_behind_fence` 等待一条围栏建立之后且读键线程处于 `idle` 的心跳，确保此前 X 已交付的按键全部落盘再核对时间戳；同时 daemon 每轮同步周期与 `PostToolUse` 也会主动巡检等待中的批次，一旦出题后电脑键盘动过即落库 `pc_won_at` 并推送「🖥️ 电脑已抢答」。
- **结算自动收起与自定义会话名**：
  - 关闭巡检（每轮 6s 总预算、单次 API 拿满 3s 超时、临时网络故障退避 10s，按 `closed_question_messages` 逐条消息记进度）自动将已结算题目的内联键盘收起为单行结局状态（`✅ 已作答：…` / `🖥️ 电脑已抢答` / `⌛ 手机答复窗口已关闭`）并 `stopPoll`。
  - 会话摘要优先采用用户通过 `/rename` 或 `--name` 设置的 `custom-title`（其次 `ai-title`），且网关推送在投递前自动从 `threads_cache` 补齐会话名。

---

## 七、已知平台与物理固有边界

以下边界属于 X11 / PTY / 外部包装器的物理或协议边界，已在多轮审查中确认为单机单用户场景下的已知前提而非代码缺陷：

1. **X11 毫秒级并发空档与桌面环境前提**：X11 不存在原子的「核对焦点/无实体键并同时注入按键」原语，最后一次查询与发出键之间仍有一次 X 往返的毫秒级窗口；跨工作区激活会把桌面切到目标终端所在工作区；XTEST 数字键注入假定单显示器与标准 US 键盘数字区布局（本机 `:1` / US 布局成立；若同一 `gnome-terminal` 窗口开多 tab 且目标会话 tab 不在前台，`OSC 2` 标题记号不显示，点按会零键安全失败并提示到电脑作答）。
2. **后台弹窗焦点抢占取舍**：`focus_attach.py` 弹出后台 fork 的 `claude attach` 窗口时会主动请求前台焦点以便回电脑直接作答；若弹窗瞬间用户恰在电脑高速打字，按键可能落入新对话框（按用户拍板保持抢焦点策略，批次题由电脑优先规则接管）。
3. **PTY 重绘流与题干特殊文本**：`fork_dialog` 按 `ESC[2J`…`ESC[r;cH` 切取最后一次整屏重画，不实现完整终端模拟器；若模型在 `Ask` 对话框题干自身内部写出与 TUI 选项行字节序列完全同构的带光标跳转 `[ ]` 清单，勾选框计数会因不匹配而安全拒绝注入（不误打键）。
4. **非常规 `CLAUDE_BIN` 包装器的自动关窗边界**：`close_attach_windows` 认领自弹窗要求运行时三段 `argv` 的 `argv[0]` 等于解析出的 `claude` 路径或 `basename == "claude"` 且环境变量保留 `TINYCTB_ATTACH_POPPED=1`；若用户自定义 wrapper 清洗了环境变量或 `exec -a` 改写了非 `claude` 进程名，自弹窗会安全降级为**漏关（绝不误杀）**。
