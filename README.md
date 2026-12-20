# Claude-Telegram-Bridge

**Claude Code × Telegram away-mode Bridge (`tinyctb`).** A port of
[codex-telegram-bridge](https://github.com/HanifCarroll/codex-telegram-bridge)
that replaces the Codex backend with local **Claude Code** sessions.

[English](#how-it-works) | [简体中文](#原理简述) | [Design & Approvals Docs](docs/approvals.md)

The product rule is simple:

- **At your computer (`/back`)**: nothing about local sessions is sent remotely.
- **Stepping away (`/away`)**: every Claude Code session that finishes a turn,
  hits a permission prompt, or asks a question (`AskUserQuestion`) pushes an
  actionable notification to Telegram.
- **Bidirectional answering ("PC always answers")**: while away mode is on,
  permission prompts and `AskUserQuestion` choices remain directly answerable at
  your computer keyboard in Claude Code's native dialog *and* on Telegram (via
  inline buttons, native multi-select polls, or text reply). Whoever answers
  first wins, and the Telegram prompt automatically collapses to its settled
  state.
- **Reply to continue**: use Telegram's **Reply** action on any session message
  to send a follow-up into that exact session — injected directly into the live
  terminal session if it is still running (Linux), or continued via a detached
  `claude -p --resume`, with the answer pushed back to Telegram.
- **Telegram-initiated turns**: turns started from Telegram (a Reply or `/new`)
  always push their answer back and gate mutating tool calls via Telegram,
  whether or not away mode is on — `/away` only gates notifications for local
  sessions.
- **`/threads` & `/stop`**: `/threads` lists recent sessions (using your
  `/rename` title when set) and re-offers any open approval or question;
  `/stop` terminates all running headless turns (`/stop <session-id>` stops one).

Linux (Ubuntu, X11/GNOME, systemd user service) is the primary platform. macOS
(launchd user agent) has experimental support for basic notifications and
headless `--resume` turns (`daemon install` writes
`~/Library/LaunchAgents/tinyctb.plist` and `daemon start` reloads via
`launchctl bootout` + `bootstrap`), while live-session socket verification,
XTEST terminal keystroke injection, and cgroup v2 turn supervision are
Linux-only.

## How it works

There is no long-running model server to manage. `tinyctb` glues Claude Code's
local surfaces together:

1. **Hooks** — `tinyctb setup` (or `tinyctb hooks install`) registers hooks in
   `~/.claude/settings.json`:
   - `Stop`, `Notification`, `SessionStart` → `tinyctb hook-event` (spools JSON
     payloads into `~/.tinyctb/events/`).
   - `PermissionRequest` → `tinyctb approval-gate` (interactive tool permission
     approvals; auto-allows `AskUserQuestion` so it never double-prompts).
   - `PreToolUse` → `tinyctb question-gate` (`matcher: "AskUserQuestion"`) and
     `tinyctb headless-approval-gate` (`matcher` = configured
     `headlessApprovalTools` unioned with built-in defaults).
   - `PostToolUse` → `tinyctb question-answered-gate` (`matcher:
     "AskUserQuestion"`, records the authoritative answer from
     `tool_response.answers` and auto-closes daemon-popped `claude attach`
     windows).
   - `UserPromptSubmit` → `tinyctb prompt-context` (coaches away-mode sessions
     to ask choices via `AskUserQuestion` and records local X11 terminal
     presence).
2. **Session transcripts** — `~/.claude/projects/*/<session-id>.jsonl` are
   scanned defensively (the format is internal to Claude Code) for `/threads`
   and notification headers: session display name (user `/rename` / `--name`
   `custom-title` takes precedence over `ai-title`), working directory, and the
   last assistant answer.
3. **Live-session injection (Linux)** — if the target session is still running,
   a Telegram reply is written straight into its Unix messaging socket
   (`$XDG_RUNTIME_DIR/cc-socks/<pid>.sock`, one JSON line), appearing directly
   in the active terminal instead of forking the transcript with `--resume`.
   Hook subprocesses inherit `CLAUDE_CODE_MESSAGING_SOCKET` and record it;
   before writing, the daemon verifies `/proc` `boot_id` + PID `starttime`
   ticks so a recycled PID can never receive a message. Its next completion is
   pushed back to Telegram regardless of `/away` or event filters.
4. **Headless CLI (fallback & `/new`)** — when the target session is idle or
   closed (or on macOS), Telegram replies spawn a detached
   `claude -p "<text>" --resume <session-id> --output-format json
   --permission-mode <configured>` carrying `TINYCTB_BRIDGE_TURN=<turn_id>`.
   `/new` generates a session UUID up front (`--session-id`) so reply routing
   works immediately. Injected prompts are prefixed with `telegram：`. Each
   turn writes to `~/.tinyctb/logs/turns/`, and the answer pushed to Telegram is
   read from that dedicated turn log (never misattributed from concurrent
   terminal `Stop` hooks). While running, the chat shows a typing indicator; if
   the process crashes without a result, a loud failure notice with the log tail
   is pushed.

The daemon loop (systemd user service / macOS LaunchAgent): ingest spooled hook
events → refresh the session cache → process Telegram updates (commands,
inline button callbacks, multi-select `poll_answer` votes, and reply routing) →
check batch reminders & unconfirmed XTEST deliveries → collapse settled
Telegram prompts → refresh typing indicators → deliver queued notifications
(at-least-once outbox with retry/backoff and per-event dedupe in SQLite, plus
built-in 64 MB self-rotation for `daemon.out.log` / `daemon.err.log`).

### Remote approvals & bidirectional `AskUserQuestion`

- **Permission approvals (two non-overlapping gates)**:
  - *Interactive sessions (`PermissionRequest`)*: engaged only in away mode for
    non-`bypassPermissions` sessions. Claude Code renders its terminal
    permission dialog concurrently while the hook waits, and Telegram receives
    **✅ Approve** / **🔁 Approve for session** / **❌ Deny** buttons. Either
    surface can answer; `/back` or timeout returns `{}` to hand control back to
    the terminal dialog (**a timeout never auto-approves**).
  - *Headless Telegram turns (`PreToolUse`)*: `PermissionRequest` never fires in
    `-p` mode, so turns carrying `TINYCTB_BRIDGE_TURN` are gated on every tool
    in `headlessApprovalTools` (default: `Bash`, `Write`, `Edit`, `MultiEdit`,
    `NotebookEdit`) **regardless of away mode**. Because a headless turn runs
    under `bypassPermissions` with no terminal behind it, **timeout or any
    internal error denies outright (fail closed)**.
- **`AskUserQuestion` dialogs (three routes)**:
  - *Interactive terminal sessions (`Window` + known `pts`)*: single-select,
    multi-select (≤ 9 options), and multi-question tabbed batches are
    **released immediately** so Claude Code's native selector renders in the
    terminal for keyboard answering. When answered from Telegram, the daemon
    writes a temporary `OSC 2` title mark to the session's `pts`, verifies both
    `_NET_ACTIVE_WINDOW` and X11 `GetInputFocus` alongside an XInput2
    physical-keyboard fence, and types the selection via **XTEST** (with a 15s
    unconfirmed-delivery check that re-opens single-select prompts if no
    transcript progress occurred).
  - *Background forks (`claude --bg`)*: single-select, multi-select (≤ 8
    options), and multi-question batches (with plain measurable tab headers)
    are **released immediately**; `tinyctb` pops a focused `gnome-terminal`
    running `claude attach <short-id>` locally (marked with
    `TINYCTB_ATTACH_POPPED=1` so only daemon-popped windows auto-close on
    settlement) and drives a headless `claude attach` PTY with screen
    verification when answered from Telegram (compatible with both legacy
    `☐/☒` tab bars and Claude Code ≥ 2.1.340 `Ask` tab bars).
  - *Held fallback* (free-text questions without options, unverified `/proc` or
    missing `pts`, or option counts above the injection limit): `PreToolUse`
    holds the call and returns `allow` + `updatedInput.answers` when answered
    on Telegram. While any hook blocks (`approval-gate` or held
    `question-gate`), `tinyctb` draws a single-line reverse-video status bar on
    row 1 of the session's `pts` (`⏳ tinyCTB：...`) and clears it via a
    1-column `TIOCSWINSZ` resize repaint on exit.
- **Polls, batches & PC-first race rule**:
  - Multi-select questions (2–10 options) push a native Telegram multi-answer
    poll (`sendPoll`), so selections toggle locally on your phone before a
    single tap submits; comma-separated letter replies (`A,C`) also work.
  - Multi-question calls push one `【第 k/N 问】` message per tab (auto-submitting
    once all tabs are answered, plus a partial-submit button and a 60s
    unanswered-tab reminder).
  - **PC-first on batches**: the daemon monitors `xinput test-xi2 --root`
    (`RawKeyPress` only, with a live `input-listener.json` heartbeat). Any
    physical keystroke after a question batch (including 1-tab released
    multi-selects) is posed marks the batch **🖥️ Answered at PC** so relative
    phone toggles never corrupt a dialog being used at the keyboard.
  - Released questions keep a 24-hour Telegram answer window; once answered,
    claimed by PC, or expired, their Telegram inline keyboards collapse and
    polls stop automatically.

See [docs/approvals.md](docs/approvals.md) for the full architecture & safety
invariants, and [docs/approvals-changelog.md](docs/approvals-changelog.md) for
the version-by-version engineering & verification history.

## Install

**Prebuilt binary (Linux x86_64, recommended — no Rust toolchain needed):**

```bash
curl -fsSL https://raw.githubusercontent.com/charleschan2006-alias/Claude-Telegram-Bridge/main/scripts/install.sh | bash
```

Installs a static musl build (runs on any Linux x86_64, no system libraries)
to `~/.local/bin/tinyctb`, with sha256 verification. Then continue with
`tinyctb setup` below — it does the rest (Telegram pairing, Claude Code
hooks, daemon service).

**From source (Linux / macOS, Rust ≥ 1.81; live-session delivery, XTEST/attach
injection, and process-identity checks are Linux-only):**

```bash
cargo install --locked --git https://github.com/charleschan2006-alias/Claude-Telegram-Bridge
# or, from a checkout:
cargo install --locked --path .
```

**Releasing (maintainers):** push a version tag and CI builds, tests, and
publishes the release automatically:

```bash
git tag v0.2.36 && git push origin v0.2.36
```

## Quick start

```bash
# one-step setup: Telegram pairing + hooks + daemon service (systemd / launchd)
tinyctb setup --bot-token <telegram-bot-token>

# verify everything
tinyctb doctor
tinyctb telegram test --message "tinyCTB is ready"
```

Send `/start` to your bot during setup to pair the chat automatically (or pass
`--chat-id` / `--allowed-user-id` for non-interactive setup).

Restart any interactive Claude Code session that was already running so it
picks up the new hooks.

Then, when leaving your computer, send `/away` to the bot. When you return,
send `/back`.

### Telegram commands

| Command | Effect |
|---|---|
| `/away` | enable remote notifications (verifies/repairs hooks + `claude` binary first) |
| `/back` | disable local-session notifications, release held gates to terminal, clear pending queue |
| `/status` | away state, backend health, waiting sessions |
| `/threads [n]` | list recent sessions (re-offering open approvals/questions); reply to any message to continue |
| `/stop [id]` | stop every running headless turn, or just `<session-id>` |
| `/new <prompt>` | start a new headless session in the active project |
| `/project [id]` | list or switch the project directory used by `/new` |
| `/repair` | re-install hooks and re-check the `claude` binary |
| `/help` | show available bot commands |

### CLI surface

`setup`, `doctor`, `away on|off|status`, `threads`, `waiting`, `inbox`,
`show <id>`, `reply <id> --message ...`, `new --cwd ... <prompt>`,
`projects list|add|import|remove`, `hooks install|uninstall|status`,
`daemon run|install|uninstall|start|stop|status|logs`,
`telegram setup|status|test`, `reset`.

All state lives in `~/.tinyctb/` (`config.json` mode `0600`, `state.db`,
`events/` spool, `logs/`). `tinyctb reset` wipes runtime state while keeping
`config.json`.

## Configuration

`~/.tinyctb/config.json` — see
[examples/config.example.json](examples/config.example.json).

- `claude.permissionMode` — permission mode for headless turns started from
  Telegram: `bypassPermissions` (default), `acceptEdits`, `dontAsk`, `plan`,
  `default`. With anything stricter than `bypassPermissions`, a headless turn
  that hits an unapproved action is refused by Claude Code's non-interactive
  sandbox rather than prompting.
- `claude.approvalTools` — optional tool allowlist narrowing which interactive
  `PermissionRequest` prompts are forwarded to Telegram in away mode. Default
  `[]` means **forward every permission prompt Claude Code raises**.
- `claude.headlessApprovalTools` — tools a headless (Telegram-started) turn
  must get approved via Telegram before running (`PreToolUse`). Default:
  `["Bash", "Write", "Edit", "MultiEdit", "NotebookEdit"]`; `[]` turns the
  headless gate **off** (note the inverted empty-list semantics vs
  `approvalTools`). Re-run `tinyctb hooks install` (or send `/away` / `/repair`)
  after adding custom tools, as the `PreToolUse` matcher is written at install
  time.
- `claude.approvalTimeoutSeconds` — seconds a held gate waits before timing out
  (default `300`, clamped `5..=86400`). Held interactive gates fall back to the
  terminal dialog on timeout; headless turns deny on timeout; windowless
  background gates and released native-dialog questions keep a 24-hour Telegram
  window.
- `claude.sessionScanLimit` — how many recent session transcripts each daemon
  cycle rescans (default `50`).
- `CLAUDE_BIN` — authoritative override for `claude` binary resolution (if set
  and invalid, `tinyctb` errors instead of falling back to `PATH`).
- `TINYCTB_STATE_DIR` — overrides `~/.tinyctb` (primarily for isolated tests).

## Documentation

- [docs/approvals.md](docs/approvals.md) — Current architecture, hook
  contracts, bidirectional XTEST / `claude attach` dialog routing, PC-first
  fencing, and safety invariants.
- [docs/approvals-changelog.md](docs/approvals-changelog.md) — Detailed
  chronological evolution, live PTY findings, postmortems, and review history
  (`v0.1` → `v0.2.35`).

## 原理简述

- **通知与钩子**：`tinyctb setup` 在 `~/.claude/settings.json` 注册 6 类钩子：
  `Stop` / `Notification` / `SessionStart`（`hook-event` 写入
  `~/.tinyctb/events/` 供 daemon 轮询）、`PermissionRequest`（`approval-gate`
  交互式权限审批，对 `AskUserQuestion` 直接短路放行避免重复弹窗）、`PreToolUse`
  （`question-gate` 拦截 `AskUserQuestion`；`headless-approval-gate` 拦截无头回
  合写/执行类工具）、`PostToolUse`（`question-answered-gate` 从
  `tool_response.answers` 权威记账并自动关闭 daemon 弹出的 `claude attach` 窗
  口）以及 `UserPromptSubmit`（`prompt-context` 离座提示引导与本地终端窗口标记）。
  会话标题优先采用用户 `/rename` 或 `--name` 设置的 `custom-title`，其次回退到
  `ai-title`。
- **回复路由与直投**：在 Telegram 里对某条会话消息使用 **Reply**。若目标会话仍在
  运行（仅 Linux），daemon 核验 `/proc` 的 `boot_id` 与 PID `starttime` 后，直接
  把消息写进会话的 Unix 消息 socket（`$XDG_RUNTIME_DIR/cc-socks/<pid>.sock`），
  消息实时出现在你正在使用的终端里而不会分叉转录，该会话随后的下一次完成必推回
  Telegram；若会话已空闲/退出（或 macOS），则回退派生无头进程
  `claude -p --resume <会话ID>`（注入文本带 `telegram：` 前缀，答案从该回合专属
  `~/.tinyctb/logs/turns/` 读取，崩溃则推送带日志尾部的失败通知）。`/new` 使用本
  地预生成的 UUID（`--session-id`）启动新会话。
- **权限审批（双网关二分）**：
  - *交互式会话（`PermissionRequest`）*：仅在 `/away` 开启时生效。阻塞等待期间终
    端原生权限框已并发渲染，电脑按键与手机按钮（✅ 允许 / 🔁 本会话都允许 /
    ❌ 拒绝）谁先答算谁的；超时或 `/back` 退回终端对话框，**绝不自动放行**。
  - *无头回合（`PreToolUse`）*：由 `TINYCTB_BRIDGE_TURN` 环境令牌识别，**无视
    `/away` 开关**；`headlessApprovalTools`（默认 `Bash` / `Write` / `Edit` /
    `MultiEdit` / `NotebookEdit`）每次调用均须手机按钮放行。无头回合背后没有终
    端，**超时或任何内部错误一律拒绝（fail closed）**。改了
    `headlessApprovalTools` 后需跑 `tinyctb hooks install`（或发 `/away` /
    `/repair` 自动重装）。
- **双向问答（`AskUserQuestion`，「PC 永远能答」）**：
  - *交互终端会话（`Window` + 已知 `pts`）*：单选、多选（≤9 项）与多题标签页批次
    全部**直接放行**，终端立即弹出原生选择框供键盘作答；手机作答时，daemon 向该会
    话 `pts` 写入一次性 `OSC 2` 窗口标题记号定位唯一终端窗口，核验
    `_NET_ACTIVE_WINDOW` 与真实 `GetInputFocus` 焦点并挂上 XInput2 实体键围栏后，
    经 **XTEST** 自动键入选项（15 秒未确认推进则自动提示/重开单选）。
  - *后台 fork（`claude --bg`）*：单选、多选（≤8 项）与普通页名多题批次同样**直接
    放行**，本机自动弹出并聚焦 `claude attach <8位短ID>` 终端窗口（带
    `TINYCTB_ATTACH_POPPED=1` 标记，答完仅自动关闭自弹窗，不误关用户手开窗口），
    手机侧通过无头 `claude attach` PTY 读屏核验后送键（同时兼容 Claude Code
    ≤2.1.335 旧版 `☐/☒` 标签栏与 ≥2.1.340 新版 `Ask` 标签栏）。
  - *保留路径*（无选项自由文本、`/proc` 未核实/无 `pts`、超上限多选）：钩子阻塞并
    在手机作答后通过 `updatedInput.answers` 回填；任何钩子阻塞等待期间，仅在会话
    `pts` 第 1 行绘制反色单行状态条（`⏳ tinyCTB：...`），退出时通过 1 列
    `TIOCSWINSZ` 触发整屏重绘干净擦除。
  - *原生投票、多题批次与电脑优先抢答*：多选题（2–10 项）推送 Telegram 原生多选投
    票（`sendPoll`）；多题批次逐题推送、支持暂存自动提交/部分提交与 60 秒停顿提
    醒；daemon 常驻监听 `xinput test-xi2 --root`（仅计 `RawKeyPress`，带实时心跳），
    批次题发出后一旦检测到电脑实体按键即判定 **🖥️ 电脑已抢答**，防止手机盲打翻转
    勾选。题目结算后手机端按钮与投票自动收起。详见 [docs/approvals.md](docs/approvals.md)。

## Notes

- The session JSONL format is internal to Claude Code and may change between
  versions; the transcript parser skips unrecognized entries defensively, while
  documented hooks carry the load-bearing signals.
- **Process supervision (Linux)** places each headless turn in its own cgroup v2
  sub-tree under the `tinyctb` user service (`Delegate=yes`,
  `KillMode=process`): membership is `cgroup.procs`, termination is an atomic
  write to `cgroup.kill`, and teardown waits for `populated 0`, so turns survive
  daemon restarts without escaping `/stop` or timeouts. Reinstall the unit
  (`tinyctb daemon install`) after upgrading. If cgroup v2 delegation is
  unavailable, spawning fails closed unless
  `TINYCTB_LEGACY_PROCESS_SUPERVISION=1` is set (macOS uses legacy process-group
  supervision and avoids signalling unverified PIDs across daemon restarts).
- **Daemon logs** (`~/.tinyctb/logs/daemon.out.log` and `daemon.err.log`) record
  only noteworthy cycles and self-rotate in place at 64 MB (preserving the last
  16 MB in `.1`).
- The Telegram bot token is stored locally in `~/.tinyctb/config.json` (`0600`)
  and redacted from CLI output. Use a dedicated bot for this bridge.
- `tinyctb doctor` is the fastest way to verify `claude` binary resolution,
  hook matchers, config, and the daemon service.
