//! Remote approvals: answering Claude's permission prompts from Telegram.
//!
//! Two gates, split on `bypassPermissions`, because the sessions they serve
//! have nothing in common downstream.
//!
//! **Interactive** sessions are gated from `PermissionRequest` — the event
//! Claude Code raises right before it would show a permission prompt. That
//! timing is the whole point: the gate engages only for calls that genuinely
//! need an answer, so it never has to guess which tools are risky or
//! re-implement the `permissions.allow` rules.
//!
//! **Headless** turns — the ones the bridge starts for Telegram — get none of
//! that. `PermissionRequest` does not fire in `-p` mode, and the alternative
//! is worse than it sounds: with `--permission-mode default` a headless call
//! that would prompt is refused by the sandbox instead, which is why bridge
//! turns run under `bypassPermissions` in the first place. Measured, all
//! three, in docs/approvals.md. So they are gated from `PreToolUse`, which
//! does fire, with a matcher confining it to the tools that change something.
//!
//! The session's messaging socket cannot answer a permission prompt — it
//! accepts user messages only — so a blocking hook is the mechanism.
//!
//! Safety rules, all load-bearing:
//! - a timeout NEVER allows;
//! - what a timeout DOES do depends on what is downstream. An interactive
//!   session gets "no opinion" and its own terminal dialog. A headless turn
//!   has no dialog to fall back to and `bypassPermissions` behind it, so
//!   there "no opinion" would mean "run it" — silence has to deny outright;
//! - errors follow the same asymmetry: the interactive gate degrades to "no
//!   opinion" (the dialog catches it), the headless gate fails CLOSED once a
//!   running bridge turn is established (nothing would catch it);
//! - away gates the interactive side only. Telegram starts headless turns
//!   with away off too (`/new`, a Reply while at the keyboard), and those
//!   turns have no terminal regardless of where the user is sitting;
//! - a headless gate engages only for a session with a RUNNING bridge turn.
//!   A terminal `--dangerously-skip-permissions` session — even one that ran
//!   a Telegram turn in the past — is left exactly as the user configured it.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::io::Read;
use std::time::Duration;

use crate::claude::{generate_session_uuid, truncate_tool_detail};
use crate::config::load_daemon_config;
use crate::state::{
    approval_auto_allowed, approval_decision, create_state_db, enqueue_outbound_event,
    insert_telegram_callback_route, remote_mode_status_path, set_approval_auto_allow,
    state_db_path, TelegramCallbackAction, TelegramCallbackRoute,
};

/// How often a blocked gate re-reads its answer row and the away marker.
/// Measured 2026-08-17 on a waiting gate: 500ms cost 0.17 ms/s of CPU,
/// 100ms costs 1.50 ms/s — and the process only exists while an approval is
/// actually pending, so even an hour-long wait totals a few seconds of CPU.
/// Worth it for a Telegram tap and `/back` landing in a tenth of a second
/// instead of half of one. (What renders during the block differs by hook:
/// the PERMISSION dialog runs concurrently with `PermissionRequest` —
/// re-verified 2026-08-28 under a pty capture — while `PreToolUse` shows
/// only a spinner, verified 2026-08-22. The terminal-side answer path each
/// gate has follows from that split.)
const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a gate waits when its session has NO terminal window (Claude
/// Code's background pty host). While AWAY IS ON, nobody is assumed to be
/// at any screen, and a background session's dialog is the easiest of all
/// to lose track of (measured 2026-08-17: 7h09m of a blocked cchess
/// session) — so its Telegram window stays open for a day rather than an
/// hour. `/back` is unaffected: it hands background gates over immediately
/// like everyone else's, and the dialog then renders on the bg pty where
/// the parent session's task panel surfaces it.
///
/// Not literally forever: the hook it runs inside has a timeout, so an
/// unbounded wait would be a fiction the harness overrules. A day is the
/// most `approvalTimeoutSeconds` can be configured to, and the hook timeout
/// (see `hooks::approval_hook_timeout_seconds`) is provisioned to outlast
/// exactly this.
pub(crate) const WINDOWLESS_APPROVAL_WAIT: Duration = Duration::from_secs(86_400);

// PRESENCE DETECTION IS GONE — deliberately, and it must not come back.
// Keyboard activity used to hand a waiting prompt to the terminal within a
// poll tick ("the machine in front of them wins over the phone in their
// pocket"). The user overruled that design outright (2026-08-27): "我需要
// 双向推送，不管人是否在电脑前，只要 away 开着，就双向推送。谁先抢答算谁的。"
// And the same day's production log showed why: pressing Yes on one terminal
// dialog was itself the keystroke that killed the NEXT approval's phone
// buttons seconds after they were delivered. Away mode is the one
// declaration; desktop activity decides nothing. The daemon's keyboard
// listener still maintains its activity file, unconsumed — removing the
// producer rides the xinput-orphan cleanup (v0.2.9 backlog).

/// Left only so `reset` can sweep files an older build wrote.
pub(crate) const PRESENCE_STATE_FILE: &str = "presence-probe.json";
pub(crate) const PRESENCE_LOCK_FILE: &str = "presence-probe.lock";

/// How much of the transcript tail is scanned at gate start for the pending
/// tool_use this approval is about. The record is normally the LAST line;
/// the margin covers a burst of parallel calls and sidechain noise.
const TERMINAL_ANSWER_TAIL_BYTES: u64 = 512 * 1024;

const TERMINAL_ANSWER_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Watches the transcript for THE tool_result that settles THIS approval.
///
/// The terminal's permission dialog renders CONCURRENTLY with a blocking
/// `PermissionRequest` hook (re-verified 2026-08-28 under a pty capture: a
/// 60s sleeping hook, dialog on screen at 40s with `hook.end` never
/// written), so the user can answer at the terminal while the phone holds
/// live buttons. Without this watch the gate never learns that — it holds,
/// and RENEWS, dead buttons for a command that already ran (the original
/// 2026-08-17 measurement: 21 orphaned gates, 58 stale pushes in one
/// afternoon; renewal would now multiply that hourly).
///
/// An earlier watcher was removed for a false positive: it fired on ANY
/// main-chain assistant record, so an actively-talking session closed a
/// fresh approval within seconds (measured 2026-08-27: a 1-hour window
/// dead at 6 seconds). This one is precise — it fires only when a
/// tool_result arrives for a tool_use whose name AND input match the gated
/// call, pending at (or appearing after) the moment the gate started.
struct TerminalAnswerWatch {
    transcript: Option<std::path::PathBuf>,
    tool_name: String,
    tool_input: Value,
    /// When the gate started (wall clock, ms). A matching tool_use only
    /// counts as THIS call if its record timestamp is within
    /// `TERMINAL_ANSWER_MATCH_WINDOW_MS` of this — the discriminator that
    /// keeps a HISTORIC identical call in the tail from being adopted (and
    /// its long-settled result from folding a fresh gate).
    gate_now_ms: u64,
    /// The one tool_use this gate is about. Adopted once — the newest
    /// recent pending match at seed, or the first recent match to appear in
    /// the increments — and never re-bound after that: re-binding to a
    /// later overlapping identical call was how gate A ended up folding on
    /// call B's result.
    tracked_id: Option<String>,
    /// Sticky: the tracked tool_use got its tool_result. Consulted (and the
    /// gate folded) on the next poll.
    answered: bool,
    /// Next byte to read. Failure handling is fail-closed throughout: a
    /// failed SEED read disables the watch loudly, a rotation/truncation
    /// resyncs to the end, and a transient incremental read error just
    /// skips that poll — the watch never reads bytes it cannot vouch for.
    offset: u64,
    identity: Option<(u64, u64)>,
    partial: Vec<u8>,
    last_checked: std::time::Instant,
}

#[cfg(unix)]
fn watch_file_identity(meta: &std::fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt as _;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
fn watch_file_identity(_meta: &std::fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// How far back a matching tool_use may be stamped and still count as the
/// call this gate is about. Generous: the hook fires within milliseconds of
/// the tool_use record; two minutes absorbs clock skew and slow flushes
/// while still excluding yesterday's identical command.
const TERMINAL_ANSWER_MATCH_WINDOW_MS: u64 = 120_000;

/// What one bounded seed read yields: (file length, identity, complete
/// lines, trailing partial line).
type SeedRead = (u64, (u64, u64), Vec<Vec<u8>>, Vec<u8>);

impl TerminalAnswerWatch {
    fn new(payload: &Value, gate_now_ms: u64) -> Self {
        let tool_name = payload
            .get("tool_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let tool_input = payload.get("tool_input").cloned().unwrap_or(Value::Null);
        let mut watch = Self {
            transcript: payload
                .get("transcript_path")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .filter(|path| path.is_file()),
            tool_name,
            tool_input,
            gate_now_ms,
            tracked_id: None,
            answered: false,
            offset: 0,
            identity: None,
            partial: Vec::new(),
            last_checked: std::time::Instant::now(),
        };
        // Seed from the tail. The read is BOUNDED to the length just
        // measured: `read_to_end` would swallow bytes appended during the
        // read while `offset` stayed at the old length, so those bytes
        // would be consumed once here and then re-read as garbage.
        //
        // The seed BINDS ONLY A PENDING candidate. A recent matching call
        // that already has its result is ambiguous — it could be this call
        // answered impossibly fast, or simply the previous identical call —
        // and binding it once folded a fresh gate on a 30-second-old
        // answer. An unbound seed loses only the vanishing case where the
        // dialog was answered before this constructor ran; the reviewer
        // ruled that the acceptable residue.
        if let Some(path) = watch.transcript.clone() {
            use std::io::{Read as _, Seek as _};
            let seeded = (|| -> std::io::Result<SeedRead> {
                let mut file = std::fs::File::open(&path)?;
                let meta = file.metadata()?;
                let len = meta.len();
                let start = len.saturating_sub(TERMINAL_ANSWER_TAIL_BYTES);
                let mut tail = vec![0u8; (len - start) as usize];
                file.seek(std::io::SeekFrom::Start(start))?;
                file.read_exact(&mut tail)?;
                let mut skip_first = start > 0;
                let mut complete = Vec::new();
                let mut partial = Vec::new();
                for line in tail.split_inclusive(|byte| *byte == b'\n') {
                    if skip_first {
                        skip_first = false;
                        continue; // partial first line
                    }
                    if line.ends_with(b"\n") {
                        complete.push(line.to_vec());
                    } else {
                        partial = line.to_vec();
                    }
                }
                Ok((len, watch_file_identity(&meta), complete, partial))
            })();
            match seeded {
                Ok((len, identity, complete, partial)) => {
                    // Candidates in tail order: (id, answered-yet).
                    let mut candidates: Vec<(String, bool)> = Vec::new();
                    for line in &complete {
                        watch.scan_seed_line(line, &mut candidates);
                    }
                    // Newest PENDING match wins; an answered one binds nothing.
                    watch.tracked_id = candidates
                        .iter()
                        .rev()
                        .find(|(_, answered)| !answered)
                        .map(|(id, _)| id.clone());
                    watch.partial = partial;
                    watch.offset = len;
                    watch.identity = Some(identity);
                }
                Err(error) => {
                    // LOUD and fail-closed: pretending to watch a transcript
                    // that could not be read would silently swallow the
                    // terminal answer; the log line is the difference
                    // between "no fold happened" and "the watch was blind".
                    eprintln!(
                        "tinyctb approval-gate: transcript seed read failed for {} ({error}); \
                         terminal-answer detection is OFF for this gate",
                        path.display()
                    );
                    watch.transcript = None;
                }
            }
        }
        watch
    }

    /// Seed-phase line scan: collect matching tool_use candidates and mark
    /// the ones whose tool_result is already present. No binding happens
    /// here — the caller decides from the full picture.
    fn scan_seed_line(&self, line: &[u8], candidates: &mut Vec<(String, bool)>) {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let record_ts_ms = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(crate::claude::transcript_timestamp_ms);
        let Some(content) = entry.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    if self.matches_this_call(item, record_ts_ms) {
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            if !candidates.iter().any(|(known, _)| known == id) {
                                candidates.push((id.to_string(), false));
                            }
                        }
                    }
                }
                Some("tool_result") => {
                    if let Some(id) = item.get("tool_use_id").and_then(Value::as_str) {
                        for (known, answered) in candidates.iter_mut() {
                            if known == id {
                                *answered = true;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Is this tool_use item the call this gate is about? Name, input AND
    /// recency must all agree.
    fn matches_this_call(&self, item: &Value, record_ts_ms: Option<u64>) -> bool {
        if item.get("name").and_then(Value::as_str) != Some(self.tool_name.as_str())
            || item.get("input") != Some(&self.tool_input)
        {
            return false;
        }
        // No readable stamp: not adoptable. A guard that cannot date the
        // record must not bind the gate's fate to it.
        let Some(ts) = record_ts_ms else {
            return false;
        };
        ts.abs_diff(self.gate_now_ms) <= TERMINAL_ANSWER_MATCH_WINDOW_MS
    }

    /// Feed one incremental transcript line. Adoption is once-only: the
    /// first recent match binds an unbound gate, and the binding is final —
    /// a later overlapping identical call must not steal a bound gate.
    fn consume_line(&mut self, line: &[u8]) {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(entry) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let record_ts_ms = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(crate::claude::transcript_timestamp_ms);
        let Some(content) = entry.pointer("/message/content").and_then(Value::as_array) else {
            return;
        };
        for item in content {
            match item.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    if self.matches_this_call(item, record_ts_ms) {
                        if let Some(id) = item.get("id").and_then(Value::as_str) {
                            if self.tracked_id.is_none() {
                                self.tracked_id = Some(id.to_string());
                                self.answered = false;
                            }
                        }
                    }
                }
                Some("tool_result") => {
                    if let (Some(id), Some(tracked)) = (
                        item.get("tool_use_id").and_then(Value::as_str),
                        self.tracked_id.as_deref(),
                    ) {
                        if id == tracked {
                            self.answered = true;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Sticky once true: the tracked tool_use has its tool_result — set by
    /// `consume_line` DIRECTLY in the increments (the seed only collects
    /// candidates and binds a pending one; it never sets sticky state, so a
    /// finished historic call cannot fold a fresh gate). Never inferred
    /// from before/after set comparisons: a tool_use and its result
    /// arriving in one batch left those empty-to-empty and the fold was
    /// missed forever.
    fn answered_in_terminal(&mut self) -> bool {
        if self.answered {
            return true;
        }
        let Some(path) = self.transcript.clone() else {
            return false;
        };
        if self.last_checked.elapsed() < TERMINAL_ANSWER_CHECK_INTERVAL {
            return false;
        }
        self.last_checked = std::time::Instant::now();

        use std::io::{Read as _, Seek as _};
        let Ok(mut file) = std::fs::File::open(&path) else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        let len = meta.len();
        let identity = Some(watch_file_identity(&meta));
        if identity != self.identity || len < self.offset {
            // Rotated or truncated: resync to the end. Bytes written during
            // the gap are unseen — fail-closed, the watch just stops
            // vouching for that window.
            self.offset = len;
            self.identity = identity;
            self.partial.clear();
            return false;
        }
        if len == self.offset {
            return false;
        }
        if file.seek(std::io::SeekFrom::Start(self.offset)).is_err() {
            return false;
        }
        let mut fresh = Vec::new();
        let Ok(read) = file.read_to_end(&mut fresh) else {
            return false;
        };
        self.offset += read as u64;
        let mut buffer = std::mem::take(&mut self.partial);
        buffer.extend_from_slice(&fresh);
        let mut consumed = 0usize;
        let mut complete = Vec::new();
        for line in buffer.split_inclusive(|byte| *byte == b'\n') {
            if !line.ends_with(b"\n") {
                break;
            }
            consumed += line.len();
            complete.push(line.to_vec());
        }
        self.partial = buffer[consumed..].to_vec();
        for line in complete {
            self.consume_line(&line);
        }
        self.answered
    }
}

/// "No opinion": the normal permission flow decides. This is the answer for
/// every path that is not an explicit remote allow/deny.
fn no_opinion() -> Value {
    json!({})
}

/// Which hook is asking. Both gates run the same request/answer path and
/// differ only at the two edges: whose tool calls they engage for, and what
/// silence means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GateKind {
    /// A session the user launched. `PermissionRequest` fires only when a
    /// decision is genuinely needed, and an unanswered request falls through
    /// to the terminal dialog that was going to appear anyway.
    Interactive,
    /// A headless turn the bridge started for Telegram. `PermissionRequest`
    /// does not fire in `-p` mode at all, so the gate hangs off `PreToolUse`;
    /// and because the turn runs under `bypassPermissions` with no terminal
    /// behind it, silence must DENY — falling through would run the call.
    Headless,
}

impl GateKind {
    fn allow(self, reason: &str) -> Value {
        match self {
            GateKind::Interactive => json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": { "behavior": "allow" },
                    "permissionDecisionReason": reason
                }
            }),
            GateKind::Headless => json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "permissionDecisionReason": reason
                }
            }),
        }
    }

    fn deny(self, message: &str) -> Value {
        match self {
            GateKind::Interactive => json!({
                "hookSpecificOutput": {
                    "hookEventName": "PermissionRequest",
                    "decision": { "behavior": "deny", "message": message }
                }
            }),
            GateKind::Headless => json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": message
                }
            }),
        }
    }
}

/// Cheap away check that avoids opening the database: while the user is at
/// the keyboard the gate must cost almost nothing. The marker file is
/// written whenever away mode changes.
fn away_mode_active() -> bool {
    let Ok(path) = remote_mode_status_path() else {
        return false;
    };
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|value| value.get("away").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// UserPromptSubmit hook: while the user is AWAY, teach the session how to
/// ask them things. An interactive session must use the AskUserQuestion
/// TOOL (Telegram renders it as buttons); prose questions at the end of a
/// turn arrive as a plain notification nobody can tap. A headless turn has
/// no such tool at all (measured 2026-08-12) — it gets the opposite
/// instruction: list the options at the end and wait for the reply.
/// At the keyboard (away off) this prints nothing and costs nothing.
pub(crate) fn run_prompt_context<R: Read>(reader: &mut R) -> Value {
    // Drain stdin so the hook pipe closes cleanly. The payload carries the
    // session_id, which the window-capture below reads; the away/headless
    // decision keys only on away mode and the turn token.
    let mut raw = String::new();
    let _ = reader.take(1024 * 1024).read_to_string(&mut raw);
    // Opportunistically remember which terminal window this interactive session
    // runs in (v0.2.17), so a phone answer can later be XTEST-typed into its
    // native selector. Runs regardless of away — the window is captured during
    // ordinary local use and reused when the user goes away later. Best-effort:
    // any error is swallowed, the hook never fails for it.
    let _ = remember_session_window(&raw);
    if !away_mode_active() {
        return json!({});
    }
    let headless = std::env::var(crate::claude::BRIDGE_TURN_ENV)
        .map(|token| !token.is_empty())
        .unwrap_or(false);
    let context = if headless {
        "用户不在电脑前，正通过 Telegram 手机遥控本会话。本环境没有 AskUserQuestion 工具：需要用户决策时不要猜测——把问题放在回答结尾，清晰列出编号选项，用户会通过 Telegram 回复作答后你再继续。"
    } else {
        "用户不在电脑前，正通过 Telegram 手机遥控本会话。需要用户做选择、确认或决策时，必须调用 AskUserQuestion 工具提问（手机上会渲染成可点按钮），不要只在正文里问——正文里的提问在手机上没有按钮可点。是/否类确认同样请用该工具。"
    };
    json!({
        "hookSpecificOutput": {
            "hookEventName": "UserPromptSubmit",
            "additionalContext": context
        }
    })
}

/// Capture (and keep current) the session's terminal X window, at the only
/// moment it can be done reliably: this is a Window session, local keyboard input is fresh (so
/// the active window is provably this terminal — the user just typed here). It
/// runs on every such prompt and rewrites the binding only when it changed. Ordered so a session driven from the phone (no
/// fresh local input) never even opens the DB. The stored id is reused
/// indefinitely to XTEST a phone answer into this terminal (see
/// `fork_dialog::inject_option_via_xtest`).
fn remember_session_window(raw_payload: &str) -> Result<()> {
    if crate::claude::current_session_window() != crate::claude::SessionWindow::Window {
        return Ok(());
    }
    let now = crate::now_millis()?;
    // No fresh local input means either a phone-driven prompt (the active
    // window is not this terminal) or a stale one — either way, do not guess a
    // window, and do not even open the DB.
    if !local_input_fresh(now, 5000) {
        return Ok(());
    }
    let payload: Value = serde_json::from_str(raw_payload.trim()).unwrap_or(Value::Null);
    let session_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if session_id.is_empty() {
        return Ok(());
    }
    // CAUSAL, not timed: a message the daemon pushed in from the phone carries
    // the `telegram：` prefix in the prompt itself (`telegram.rs` adds it), and
    // THIS hook invocation is the one for THAT prompt — however long it sat in
    // the session's queue. Such a prompt says nothing about the desktop, so it
    // never captures. (The time-window mark below stays as a second fence.)
    if prompt_is_phone_driven(&payload) {
        return Ok(());
    }
    // Nor does a prompt nobody typed: Claude Code feeds background events
    // (`<task-notification>`, …) through UserPromptSubmit too, at any moment —
    // including while the user types in ANOTHER terminal, which is exactly
    // when "fresh input" vouches for the wrong window.
    if prompt_is_machine_generated(&payload) {
        return Ok(());
    }
    let path = state_db_path()?;
    // A PHONE-driven prompt is not proof of anything about the desktop: the
    // daemon stamps `mark_phone_prompt` BEFORE it writes a phone message into
    // this session's socket, so the mark is committed before this hook can run
    // for it (and an unreadable mark suppresses too). `local_input_fresh` is a GLOBAL
    // signal — if the user happens to be typing in ANOTHER terminal while the
    // phone submits here, the active window is that other terminal, and
    // capturing it would pollute a correct binding. So a recent injection for
    // this session skips the capture entirely.
    if crate::state::phone_prompt_suppresses_capture_readonly(&path, session_id, now, 15_000) {
        return Ok(());
    }
    // What we remember today — a READ-ONLY probe, so an unchanged mapping never
    // opens a writable connection (which runs schema/migration writes and takes
    // a busy-timeout write lock the daemon contends with).
    let stored = crate::state::session_terminal_window_readonly(&path, session_id);
    // Capture the active terminal on EVERY fresh-local prompt, not just the
    // first: a session that MOVED (`claude --resume` in a different terminal)
    // must re-bind to its new window instead of leaving the old XID
    // authoritative forever. The capture is a cheap read-only python probe.
    let Some(window) = crate::fork_dialog::capture_active_terminal_window() else {
        return Ok(());
    };
    // Unchanged → no write (never take the write lock for a no-op).
    if stored == Some(window) {
        return Ok(());
    }
    // New or moved: ONE atomic `INSERT OR REPLACE` (last-writer-wins). Two
    // capturers racing on the same session converge to the latest capture —
    // no lost update from a non-atomic SELECT-then-INSERT. This writable open
    // also creates the table on a DB upgraded from before this feature.
    let conn = create_state_db(&path)?;
    crate::state::set_session_terminal_window(&conn, session_id, window, now)?;
    Ok(())
}

/// True when this UserPromptSubmit payload's prompt was injected by the daemon
/// from Telegram — recognised by the `telegram：` prefix every such message is
/// given. An absent / non-string prompt reads as NOT phone-driven here; the
/// caller's other fences (fresh local input, the phone-prompt mark) still apply.
fn prompt_is_phone_driven(payload: &Value) -> bool {
    payload
        .get("prompt")
        .and_then(Value::as_str)
        .is_some_and(|prompt| prompt.trim_start().starts_with("telegram："))
}

/// True when this UserPromptSubmit prompt was produced by Claude Code itself,
/// not typed: its background events arrive wrapped in a tag
/// (`<task-notification>…`). A typed prompt starting with `<letter` is rare
/// and merely skips one capture — the next typed prompt captures.
fn prompt_is_machine_generated(payload: &Value) -> bool {
    payload
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim_start)
        .and_then(|prompt| prompt.strip_prefix('<'))
        .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// True when the desktop keyboard/pointer stamped `input-activity.json` within
/// `within_ms` of `now_ms` — the daemon's xinput listener writes it. Any error
/// (no file, no X listener, unparseable) reads as NOT fresh: never claim local
/// presence we cannot see.
fn local_input_fresh(now_ms: u64, within_ms: u64) -> bool {
    let Ok(dir) = crate::state::state_dir_path() else {
        return false;
    };
    let path = dir.join(crate::daemon::INPUT_ACTIVITY_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    match value.get("lastInputAtMs").and_then(Value::as_u64) {
        // A stamp in the FUTURE (clock skew, a wrong-clock write) must NOT read
        // as fresh: `saturating_sub` would clamp it to 0 and pass. Require the
        // stamp at-or-before now AND within the window.
        Some(last) => last <= now_ms && now_ms - last <= within_ms,
        None => false,
    }
}

/// How old the listener heartbeat may be (it beats every 250ms and is removed
/// the moment the stream ends).
#[cfg_attr(test, allow(dead_code))]
const LISTENER_FRESH_MS: u64 = 2_000;

/// Has the desktop keyboard been pressed at or after `since_ms`? `None` when
/// that cannot be told — no live listener (stale or missing heartbeat), one
/// that came up after `since_ms`, or an unreadable record. The daemon's listener writes
/// `input-activity.json` at most once per second, so callers wanting "since
/// T" pass `T - 1000` to be safe.
pub(crate) fn local_input_since(since_ms: u64) -> Option<bool> {
    // Tests never read the real desktop record: `TINYCTB_TEST_INPUT_SINCE`
    // is `untouched` / `touched`; unset = unknown.
    #[cfg(test)]
    {
        let _ = since_ms;
        match std::env::var("TINYCTB_TEST_INPUT_SINCE").as_deref() {
            Ok("untouched") => Some(false),
            Ok("touched") => Some(true),
            _ => None,
        }
    }
    #[cfg(not(test))]
    let dir = crate::state::state_dir_path().ok()?;
    #[cfg(not(test))]
    {
        // Only a LIVE listener's silence means anything (Sol r6): its
        // heartbeat must be fresh, and must cover the whole span since
        // `since_ms` — a listener that came up later could have missed keys.
        let now = crate::now_millis().ok()?;
        let beat = std::fs::read_to_string(dir.join(crate::daemon::INPUT_LISTENER_FILE)).ok()?;
        let beat = serde_json::from_str::<Value>(&beat).ok()?;
        let alive = beat.get("aliveAtMs").and_then(Value::as_u64)?;
        let up_since = beat.get("upSinceMs").and_then(Value::as_u64)?;
        if alive > now || now - alive > LISTENER_FRESH_MS || up_since > since_ms {
            return None;
        }
        let raw = std::fs::read_to_string(dir.join(crate::daemon::INPUT_ACTIVITY_FILE));
        let last = match raw {
            Ok(raw) => serde_json::from_str::<Value>(&raw)
                .ok()?
                .get("lastInputAtMs")
                .and_then(Value::as_u64)?,
            // A live listener that has never seen a key writes no record —
            // but ANY other read error proves nothing (Sol r7).
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => 0,
            Err(_) => return None,
        };
        Some(last >= since_ms)
    }
}

/// The PC keyboard provably untouched since `since_ms`, judged AFTER a
/// caller's own physical-key fence went up at `fence_up_ms` (Sol r9): waits
/// (≤3s) for a listener heartbeat taken while its reader sat idle in a read
/// at or after `fence_up_ms` — by then every key the X server delivered
/// before the fence has been read and published — and only then reads the
/// record. `false` on any doubt.
pub(crate) fn keyboard_untouched_behind_fence(since_ms: u64, fence_up_ms: u64) -> bool {
    #[cfg(test)]
    {
        let _ = fence_up_ms;
        matches!(local_input_since(since_ms), Some(false))
    }
    #[cfg(not(test))]
    {
        let Ok(dir) = crate::state::state_dir_path() else {
            return false;
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let drained = std::fs::read_to_string(dir.join(crate::daemon::INPUT_LISTENER_FILE))
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .is_some_and(|beat| {
                    beat.get("idle").and_then(Value::as_bool) == Some(true)
                        && beat
                            .get("aliveAtMs")
                            .and_then(Value::as_u64)
                            .is_some_and(|at| at >= fence_up_ms)
                });
            if drained {
                return matches!(local_input_since(since_ms), Some(false));
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

pub(crate) fn run_approval_gate<R: Read>(reader: &mut R, now: u64) -> Result<Value> {
    let payload = read_hook_payload(reader, "PermissionRequest")?;
    // AskUserQuestion is owned end to end by the question gates: PreToolUse
    // `question-gate` pushes the actual CHOICES to the phone and PostToolUse
    // `question-answered-gate` records the pick. A PermissionRequest for it is
    // pure noise — the tool only asks the user and has nothing to gate — yet it
    // used to walk the full approval path and push a SECOND "allow
    // AskUserQuestion?" message, already stale by the time the choice was
    // tapped ("这个按钮已经处理过了"; 116 such rows measured 2026-09-11). Allow it
    // outright, before away/watch/DB, so the phone gets ONE message (the
    // choices) and the pty renders the selector directly, with no
    // yes/always/no permission dialog in front of it.
    if payload.get("tool_name").and_then(Value::as_str) == Some("AskUserQuestion") {
        return Ok(GateKind::Interactive
            .allow("AskUserQuestion is answered through the question gate, not a permission"));
    }
    gate_tool_call(&payload, GateKind::Interactive, now)
}

/// Remote approvals for a headless turn — the calls the interactive gate can
/// never see.
///
/// Three measured facts force this second entry point (see docs/approvals.md):
/// `PermissionRequest` does not fire in `-p` mode; `--permission-mode default`
/// there does not prompt but has the sandbox refuse outright, which is why
/// bridge turns run under `bypassPermissions`; and `PreToolUse` *does* fire,
/// carrying the same `tool_name` / `tool_input` / `tool_use_id` payload.
///
/// So the very turns the user starts from their phone — the ones they are
/// least able to watch — were the only ones running with nothing in the way.
///
/// Infallible by design, and the error direction is the opposite of the
/// interactive gate's. There, an error degrading to "no opinion" hands the
/// call to the terminal dialog — safe. Here, "no opinion" IS execution: the
/// turn runs under `bypassPermissions` and nothing else will ask. So any
/// internal failure denies, loudly, with the error in the reason. The blast
/// radius of failing closed is confined by the checks that precede the
/// fallible work: a call that is not `bypassPermissions`, or that carries no
/// turn token in its environment, has already returned "no opinion" before
/// anything that can break (database, config, approvals, Telegram) is
/// touched.
pub(crate) fn run_headless_approval_gate<R: Read>(reader: &mut R, now: u64) -> Value {
    let attempt = read_hook_payload(reader, "PreToolUse")
        .and_then(|payload| gate_tool_call(&payload, GateKind::Headless, now));
    match attempt {
        Ok(value) => value,
        Err(err) => {
            // Loud on both channels: stderr for the hook debug log, and the
            // deny reason for the transcript the user will read.
            eprintln!("tinyctb headless-approval-gate failed closed: {err:#}");
            GateKind::Headless.deny(&format!(
                "tinyctb could not process this approval ({err:#}), so the call was \
                 blocked — a headless turn has no other check. Do not retry; tell \
                 the user what you were about to do and stop."
            ))
        }
    }
}

/// Timestamp for SETTLE stamps. The gate's `now` parameter is frozen at
/// hook start and reused across the whole window — fine for identifiers and
/// deadlines, but stamping a settle that happens minutes later with the
/// START time collapses the two instants: the 2026-08-22 forensics read a
/// hand-back as "expired the same millisecond it was born". The stamp is
/// `now` plus the MONOTONIC time this gate has actually been running — the
/// wall clock never re-enters, so a clock that jumps backwards mid-wait
/// cannot reorder the stamps — and the floor of 1ms keeps the ordering
/// strict even for a settle inside the first millisecond.
fn settle_stamp_ms(gate_started: u64, running_for: Duration) -> u64 {
    gate_started.saturating_add((running_for.as_millis() as u64).max(1))
}

fn read_hook_payload<R: Read>(reader: &mut R, event: &str) -> Result<Value> {
    let mut raw = String::new();
    reader
        .take(1024 * 1024)
        .read_to_string(&mut raw)
        .with_context(|| format!("failed to read {event} payload"))?;
    serde_json::from_str(raw.trim()).with_context(|| format!("{event} payload is not valid JSON"))
}

fn gate_tool_call(payload: &Value, kind: GateKind, now: u64) -> Result<Value> {
    // Away gates the INTERACTIVE side only: at the keyboard, the terminal
    // dialog is right there and remote approval would be noise. A headless
    // turn has no terminal wherever the user is sitting — Telegram can start
    // one with away off (`/new`, or a Reply while present) — so its gate
    // must not depend on away at all.
    //
    // Away is the ONE declaration, for BACKGROUND sessions too. The window
    // probe answers "how is this session hosted", not "is anyone watching":
    // a task forked into the daemon's bg-pty-host stays "windowless" forever
    // even while its parent session sits in an attended terminal whose task
    // panel surfaces and answers its dialogs. Exempting such sessions from
    // the away shortcut (the old rule) meant /back still pushed their
    // questions to the phone — measured 2026-08-28, reported by the user as
    // "back should behave as if tinyCTB were not running". With away off,
    // EVERY interactive gate steps aside; a background task then waits in
    // its own pty exactly as it would without tinyctb.
    //
    // The terminal-answer boundary is frozen FIRST — before the windowless
    // `/proc` walk, before config and the database. Everything after this
    // line takes time in which the concurrent terminal dialog can be
    // answered, and an answer landing before the boundary would be
    // invisible to the watch forever.
    let mut terminal_watch =
        (kind == GateKind::Interactive).then(|| TerminalAnswerWatch::new(payload, now));
    let session_window =
        (kind == GateKind::Interactive).then(crate::claude::current_session_window);
    let windowless = session_window == Some(crate::claude::SessionWindow::Background);
    if kind == GateKind::Interactive && !away_mode_active() {
        return Ok(no_opinion());
    }
    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if tool_name.is_empty() {
        return match kind {
            GateKind::Interactive => Ok(no_opinion()),
            // The matcher restricts this hook to gated tools; a payload with
            // no tool name is malformed, and malformed fails closed here.
            GateKind::Headless => Err(anyhow::anyhow!("PreToolUse payload has no tool_name")),
        };
    }
    // `bypassPermissions` splits the two gates cleanly. An interactive
    // session in that mode raises no permission prompt, so the interactive
    // gate would never hear about the call anyway; a headless turn is in
    // that mode by construction.
    let bypassing =
        payload.get("permission_mode").and_then(Value::as_str) == Some("bypassPermissions");
    if bypassing != (kind == GateKind::Headless) {
        return Ok(no_opinion());
    }
    let thread_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if thread_id.is_empty() {
        return match kind {
            GateKind::Interactive => Ok(no_opinion()),
            GateKind::Headless => Err(anyhow::anyhow!("PreToolUse payload has no session_id")),
        };
    }
    // The headless gate's admission check comes BEFORE config or any approval
    // work, deliberately early, and its first layer touches NO fallible
    // state at all: the turn token the bridge stamps into the environment of
    // every process it spawns (hooks inherit it through the claude process).
    //
    // - No token -> not a bridge process. A terminal
    //   `--dangerously-skip-permissions` session is waved past here even
    //   when tinyctb's own state directory is unreadable — an environment
    //   read cannot fail the way a database open can, so "bridge fails
    //   closed" can never spill onto a session the bridge does not own.
    // - The token names one turn, and it exists only inside that turn's
    //   process tree, so a session that ran a Telegram turn last week cannot
    //   be haunted by it either.
    // - Token holders ARE bridge processes: everything from here on fails
    //   closed. The database is consulted second, to check the named turn is
    //   still running — a straggler call from a turn the daemon has already
    //   settled (timed out, killed) gets a deny, not a fresh approval.
    // The spawn registers the turn before the process exists, so there is no
    // first-call race to lose.
    let mut admitted_conn = None;
    if kind == GateKind::Headless {
        let token = std::env::var(crate::claude::BRIDGE_TURN_ENV).unwrap_or_default();
        if token.is_empty() {
            return Ok(no_opinion());
        }
        let conn = create_state_db(&state_db_path()?)?;
        match crate::state::bridge_turn_status(&conn, &token)?.as_deref() {
            Some("running") => {}
            status => {
                return Ok(kind.deny(&format!(
                    "this bridge turn is {}, so its approval window is closed and \
                     {tool_name} was not run. Do not retry; stop.",
                    status.unwrap_or("unknown to the bridge")
                )))
            }
        }
        admitted_conn = Some(conn);
    }
    let config = match load_daemon_config() {
        Ok(config) => config,
        Err(err) => {
            return match kind {
                // Unconfigured bridge: stay out of the way entirely.
                GateKind::Interactive => Ok(no_opinion()),
                // A running bridge turn with unreadable config cannot be
                // waved through — that would execute the call unchecked.
                GateKind::Headless => {
                    Err(err.context("cannot load config while gating a headless call"))
                }
            };
        }
    };
    let claude = config.claude.clone().unwrap_or_default();
    let gated = match kind {
        // The event already means "this call needs an answer", so an empty
        // list gates everything that asks. A non-empty list is an explicit
        // narrowing for people who only want to be bothered about some tools.
        GateKind::Interactive => {
            claude.approval_tools.is_empty()
                || claude
                    .approval_tools
                    .iter()
                    .any(|gated| gated == &tool_name)
        }
        // `PreToolUse` fires for EVERY call, so the list is the whole filter
        // and an empty one is the off switch — the opposite reading, for the
        // opposite reason. See the config field's doc comment.
        GateKind::Headless => claude
            .headless_approval_tools
            .iter()
            .any(|gated| gated == &tool_name),
    };
    if !gated {
        return Ok(no_opinion());
    }
    let Some(telegram) = config.telegram.clone() else {
        return Ok(no_opinion());
    };

    // --- database-backed path ---------------------------------------------
    let conn = match admitted_conn {
        Some(conn) => conn,
        None => create_state_db(&state_db_path()?)?,
    };
    // Session-scoped auto-allow first: the user already granted this, and
    // nothing downstream may resurrect a prompt they paid a tap to silence.
    if approval_auto_allowed(&conn, &thread_id, &tool_name)? {
        // The session grant is standing, but its CONSUMPTION still passes
        // the final owner re-check: a `/stop` that already committed must
        // not have tools riding a pre-stop grant.
        if kind == GateKind::Headless && !consume_headless_authorization(&conn)? {
            return Ok(kind.deny(&format!(
                "this bridge turn was stopped, so the session grant for {tool_name} \
                 no longer applies and it was not run. Do not retry; stop."
            )));
        }
        return Ok(kind.allow(&format!(
            "{tool_name} was approved for this session from Telegram"
        )));
    }
    // While away is on, EVERY gated call gets its buttons pushed to
    // Telegram, and they stay live for the whole hold — desktop activity
    // decides nothing (see the presence-removal note at the top of this
    // file), and the terminal can answer its own concurrent dialog at any
    // time (the watch above folds the phone side when it does). Away OFF
    // means the terminal owns it outright, background sessions included —
    // the away shortcut at the top of this function already returned.

    // Monotonic gate age for settle stamps — see `settle_stamp_ms`.
    let gate_clock = std::time::Instant::now();
    // A stable id exists only for `PreToolUse` (headless): a real
    // `PermissionRequest` payload carries no tool_use_id, so an interactive
    // gate mints a fresh UUID on every run.
    let approval_id = payload
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| generate_session_uuid().unwrap_or_else(|_| now.to_string()));
    let summary = tool_call_summary(&tool_name, payload.get("tool_input"));
    let wait = if windowless {
        WINDOWLESS_APPROVAL_WAIT
    } else {
        Duration::from_secs(claude.approval_timeout_seconds.clamp(5, 86_400))
    };
    let owning_turn = std::env::var(crate::claude::BRIDGE_TURN_ENV).ok();
    // A windowed interactive gate whose hour runs out while away is still on
    // has NOT been answered — it has been ignored by a phone whose buttons
    // then died. Going quiet at that point wedged a session for seven hours
    // (measured 2026-08-27: dialog raised 03:07, buttons dead 04:07, user
    // back 11:18, zero messages in between). So the window RENEWS: each
    // round settles atomically — a tap that landed wins — and an unanswered
    // round while away is still on publishes a fresh request with live
    // buttons, which doubles as the periodic "this session is still blocked"
    // reminder that was missing. The overall budget matches the installed
    // hook timeout; past it the hook dies anyway and silence is honest.
    let renewal_deadline = std::time::Instant::now() + WINDOWLESS_APPROVAL_WAIT;
    // The hold can now last hours (renewals). The permission dialog itself
    // renders concurrently with this hook and stays answerable, but WHY the
    // session also has buttons on a phone deserves a line of its own — same
    // law, same paint machinery as the question gate.
    let banner = QuestionBanner::for_session(windowless);
    let mut round: u32 = 0;
    loop {
        // Round 0 keeps the bare id (the tool_use_id, so a hook re-run is
        // idempotent); every renewal gets a fresh `:rN` so its Telegram
        // message carries live buttons while the lapsed rounds report as
        // expired.
        let round_id = if round == 0 {
            approval_id.clone()
        } else {
            format!("{approval_id}:r{round}")
        };
        let round_summary = if round == 0 {
            summary.clone()
        } else {
            format!("{summary}\n（第 {} 次提醒，此前的按钮已过期）", round + 1)
        };
        let round_now = settle_stamp_ms(now, gate_clock.elapsed());
        match publish_approval_request(
            &conn,
            &telegram.chat_id,
            &round_id,
            &thread_id,
            &tool_name,
            &round_summary,
            kind == GateKind::Headless,
            session_window,
            owning_turn.as_deref(),
            payload.get("cwd").and_then(Value::as_str),
            round_now,
            round_now + wait.as_millis() as u64,
        )? {
            // Fresh, or already open from an interrupted run of this same
            // gate: either way the row is live and the wait below owns it.
            Publication::Published | Publication::AlreadyPublished => {}
            // Republished after a settled row: hand the decision to the
            // per-kind interpreter — a real answer is honoured (never
            // re-asked: reopening is how a stale sibling button once flipped
            // a deny into an allow), and `expired` resolves the way a
            // timeout does (headless: deny; interactive: the terminal's own
            // prompt). Only a re-run can land here, and only a HEADLESS
            // re-run can in practice: `PreToolUse` carries a stable
            // tool_use_id, while a real `PermissionRequest` payload has
            // none, so an interactive gate mints a fresh UUID every run and
            // never collides. (An earlier revision "advanced the renewal
            // chain" here instead — built on the wrong premise that
            // interactive re-runs share an id, and worse, its bail-out
            // returned `{}` even for headless, which bypassPermissions reads
            // as run-it.)
            Publication::AlreadyDecided(decision) => {
                return apply_decision(&conn, kind, &thread_id, &tool_name, &decision, now);
            }
            // The admission check saw `running`, but `/stop` committed in
            // between: publication re-verifies the owner INSIDE its
            // transaction, and a refusal means the stop won.
            Publication::OwnerNotRunning => {
                return Ok(kind.deny(&format!(
                    "this bridge turn is being stopped, so its approval window is closed and \
                     {tool_name} was not run. Do not retry; stop."
                )));
            }
        }
        // The title says an approval waits (every round; the stack push
        // happens once).
        banner.paint_approval(&tool_name);
        match wait_out_approval_window(
            &conn,
            kind,
            &thread_id,
            &tool_name,
            &round_id,
            wait,
            renewal_deadline,
            now,
            &gate_clock,
            terminal_watch.as_mut(),
            &|| banner.paint_approval(&tool_name),
        )? {
            WindowOutcome::Settled(value, _via) => {
                banner.finish();
                return Ok(value);
            }
            // This round ran out with nobody answering. Renewal is for the
            // one configuration that would otherwise go silent while its
            // terminal dialog blocks unseen: a WINDOWED INTERACTIVE session
            // with away still on. Everything else keeps its single window —
            // windowless already waits the whole budget, a headless timeout
            // must deny, and away-off means the terminal owns the prompt.
            WindowOutcome::Unanswered => {
                let renewable = kind == GateKind::Interactive
                    && !windowless
                    && away_mode_active()
                    && std::time::Instant::now() < renewal_deadline;
                if !renewable {
                    banner.finish();
                    return Ok(match kind {
                        // An interactive session still has its own prompt to
                        // fall back on, which is exactly what "no opinion"
                        // hands it.
                        GateKind::Interactive => no_opinion(),
                        // A headless turn (proved running by the admission
                        // check) has no dialog behind it and
                        // `bypassPermissions` underneath: falling through
                        // would RUN the call. Silence has to deny outright.
                        GateKind::Headless => kind.deny(&format!(
                            "Nobody approved this from Telegram in time, so {tool_name} was \
                             not run. Do not retry it; tell the user what you were about to \
                             do and stop."
                        )),
                    });
                }
                round += 1;
            }
        }
    }
}

/// What one approval window came to.
enum WindowOutcome {
    /// The gate is finished. The value is the hook's reply; `via` names the
    /// exit so the banner can say what actually happened.
    Settled(Value, SettledVia),
    /// The window expired with no answer anywhere. The caller decides
    /// whether that ends the gate or renews the request.
    Unanswered,
}

/// Which exit finished the gate — three genuinely different stories the
/// terminal banner must not conflate.
enum SettledVia {
    /// A recorded decision (a phone tap, or a decision another actor wrote).
    Decision,
    /// `/back`: the user reclaimed the terminal; the dialog appears next.
    HandBack,
    /// The user answered the CONCURRENT terminal dialog; the phone side was
    /// folded.
    TerminalAnswer,
}

/// Poll out one approval window. Every early exit settles atomically — a tap
/// that already landed always wins over the exit that raced it.
#[allow(clippy::too_many_arguments)]
fn wait_out_approval_window(
    conn: &rusqlite::Connection,
    kind: GateKind,
    thread_id: &str,
    tool_name: &str,
    approval_id: &str,
    wait: Duration,
    renewal_deadline: std::time::Instant,
    now: u64,
    gate_clock: &std::time::Instant,
    mut terminal_watch: Option<&mut TerminalAnswerWatch>,
    refresh_status: &dyn Fn(),
) -> Result<WindowOutcome> {
    let deadline = (std::time::Instant::now() + wait).min(renewal_deadline);
    let mut shown_at = std::time::Instant::now();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(POLL_INTERVAL);
        // Re-draw the status line now and then (Sol v0.2.27 r3): a resize
        // repaints the screen and would leave the rest of the round bare.
        if shown_at.elapsed() >= WAIT_TITLE_REFRESH {
            refresh_status();
            shown_at = std::time::Instant::now();
        }
        if let Some(decision) = approval_decision(conn, approval_id)? {
            if decision != "expired" {
                return apply_decision(conn, kind, thread_id, tool_name, &decision, now)
                    .map(|value| WindowOutcome::Settled(value, SettledVia::Decision));
            }
            // Someone else closed this window — for a headless turn that is
            // `/stop` sweeping the dialogs the turn owns. Polling out the
            // remaining window (up to a day) would hold the tool blocked
            // for a turn the user already ended; the honest ending is the
            // same one a timeout reaches, now.
            if kind == GateKind::Headless {
                return Ok(WindowOutcome::Settled(
                    kind.deny(&format!(
                        "this approval was closed by the bridge (the turn is being \
                         stopped), so {tool_name} was not run. Do not retry; stop."
                    )),
                    SettledVia::Decision,
                ));
            }
        }
        // The ONE hand-back: the user declared themselves back (`/back`
        // turned away off). Nothing else releases the phone — the user's
        // law (2026-08-27): "只要 away 开着，就双向推送，谁先抢答算谁的。"
        // Keyboard activity used to hand the prompt over here, and it
        // backfired in production the same day: the user pressed Yes on one
        // terminal dialog, and that very keystroke killed the NEXT
        // approval's phone buttons seconds after they were pushed. Desktop
        // activity is not a declaration; away is. Settling stays atomic —
        // a tap that already landed still wins.
        //
        // Background sessions hand back the same way: their dialog renders
        // on the bg pty and the parent session's task panel surfaces it —
        // away off means the terminal side owns everything (measured
        // 2026-08-28: exempting them here kept pushing questions to the
        // phone after /back).
        if kind == GateKind::Interactive && !away_mode_active() {
            // Settle AND withdraw the queued push in one step: approval
            // pushes ride origin="bridge", which the /back sweep leaves
            // alone by design, so an unsent retry would still reach the
            // phone after away turned off — the very silence /back declares.
            return match crate::state::settle_expired_and_cancel_push(
                conn,
                approval_id,
                settle_stamp_ms(now, gate_clock.elapsed()),
            )? {
                crate::state::SettleOutcome::Answered => {
                    let decision = crate::state::approval_decision(conn, approval_id)?
                        .unwrap_or_else(|| "expired".to_string());
                    apply_decision(conn, kind, thread_id, tool_name, &decision, now)
                        .map(|value| WindowOutcome::Settled(value, SettledVia::Decision))
                }
                crate::state::SettleOutcome::Expired => {
                    Ok(WindowOutcome::Settled(no_opinion(), SettledVia::HandBack))
                }
            };
        }
        // The user answered the CONCURRENT terminal dialog (it renders while
        // this hook blocks — re-verified 2026-08-28). The call is decided;
        // holding (and renewing) its phone buttons would ship dead buttons
        // for a command that already ran. Settling is atomic with any
        // in-flight tap, and cancelling the unsent push rides the same
        // transaction. INTERACTIVE ONLY: under `bypassPermissions` a
        // headless turn reads `{}` as "nobody objected" and runs the tool.
        if kind == GateKind::Interactive
            && terminal_watch
                .as_deref_mut()
                .is_some_and(TerminalAnswerWatch::answered_in_terminal)
        {
            return match crate::state::settle_expired_and_cancel_push(
                conn,
                approval_id,
                settle_stamp_ms(now, gate_clock.elapsed()),
            )? {
                crate::state::SettleOutcome::Answered => {
                    let decision = crate::state::approval_decision(conn, approval_id)?
                        .unwrap_or_else(|| "expired".to_string());
                    apply_decision(conn, kind, thread_id, tool_name, &decision, now)
                        .map(|value| WindowOutcome::Settled(value, SettledVia::Decision))
                }
                crate::state::SettleOutcome::Expired => Ok(WindowOutcome::Settled(
                    no_opinion(),
                    SettledVia::TerminalAnswer,
                )),
            };
        }
    }
    // The window ran out. Settling the record and taking a decision is one
    // atomic step: if a tap landed in the instant between the last poll and
    // here, that answer wins and must be honoured — otherwise Telegram would
    // show "已允许" while the session quietly fell back to its own prompt.
    match crate::state::expire_or_take_decision(
        conn,
        approval_id,
        settle_stamp_ms(now, gate_clock.elapsed()),
    )? {
        Some(decision) => apply_decision(conn, kind, thread_id, tool_name, &decision, now)
            .map(|value| WindowOutcome::Settled(value, SettledVia::Decision)),
        // Nobody answered anywhere. Whether that ends the gate or renews the
        // request is the caller's ruling, not this window's.
        None => Ok(WindowOutcome::Unanswered),
    }
}

/// `AskUserQuestion` asked from Telegram. Registered as a `PreToolUse` hook
/// with `matcher: "AskUserQuestion"`, because no hook can take over the
/// question dialog itself, and `PreToolUse` is the only event whose return can
/// carry the answer (`updatedInput`). `PermissionRequest` DOES also fire for
/// it — a background fork raises a permission prompt for the tool — but that
/// request carries no answer and is pure noise, so `run_approval_gate` allows
/// it outright without a push (measured 2026-09-11: 116 redundant approval rows
/// before that short-circuit; see the note there).
///
/// The answer goes back through the tool's own contract — `allow` plus an
/// `updatedInput` carrying an `answers` map — so the call completes with the
/// answer as its result. The `allow` grants nothing: asking has no side
/// effect, and permission still requires an approval button.
///
/// The tool's own dialog offers buttons AND a free-text box, so Telegram
/// mirrors both: one button per option, plus "reply with text" for anything
/// else — a custom answer, a skip, an ordering like `3,1,2`, or the
/// comma-separated form a multi-select question needs.
pub(crate) fn run_question_gate<R: Read>(reader: &mut R, now: u64) -> Result<Value> {
    let mut raw = String::new();
    reader
        .take(1024 * 1024)
        .read_to_string(&mut raw)
        .context("failed to read PreToolUse payload")?;
    let payload: Value =
        serde_json::from_str(raw.trim()).context("PreToolUse payload is not valid JSON")?;

    // Same rule as the approval gate: away is the one declaration, for
    // background sessions too (see the note there — the window probe
    // measures hosting, not attendance).
    let session_window = crate::claude::current_session_window();
    let windowless = session_window == crate::claude::SessionWindow::Background;
    if !away_mode_active() {
        return Ok(no_opinion());
    }
    if payload.get("tool_name").and_then(Value::as_str) != Some("AskUserQuestion") {
        return Ok(no_opinion());
    }
    if payload.get("permission_mode").and_then(Value::as_str) == Some("bypassPermissions") {
        return Ok(no_opinion());
    }
    let Ok(config) = load_daemon_config() else {
        return Ok(no_opinion());
    };
    let Some(telegram) = config.telegram.clone() else {
        return Ok(no_opinion());
    };
    let thread_id = payload
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if thread_id.is_empty() {
        return Ok(no_opinion());
    }
    let questions = payload
        .pointer("/tool_input/questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if questions.is_empty() {
        return Ok(no_opinion());
    }
    // SEVERAL questions in one call (0.2.16). The native dialog is ONE box with
    // a tab bar, one tab per question: a digit on a tab selects it and the
    // dialog moves on, and Enter on the final Submit tab returns ALL the
    // answers at once. This gate used to hand such calls to the terminal
    // silently — no row, no push, not even the attach window — which for a
    // remote user and a background fork was a silent stall (measured
    // 2026-09-12: two such calls, two tabs each, never reached the phone).
    // Now EVERY question is pushed, one message per tab; see
    // `release_question_batch`.
    if questions.len() > 1 {
        return release_question_batch(
            &payload,
            &questions,
            &thread_id,
            &telegram.chat_id,
            windowless,
            session_window,
            now,
        );
    }
    // The answers map is keyed by the question text EXACTLY as the tool sent
    // it; a trimmed key would not match and the tool would still consider the
    // question unanswered. Trimming is for display only.
    let question_raw = questions[0]
        .get("question")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let question_text = question_raw.trim().to_string();
    if question_text.is_empty() {
        return Ok(no_opinion());
    }
    // A multi-select question cannot be answered by a single tap — the first
    // button press would submit and lose the rest. Those are answered by a
    // comma-separated reply instead (which is the shape the tool wants).
    let multi_select = questions[0]
        .get("multiSelect")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let options = questions[0]
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(|option| option.get("label").and_then(Value::as_str))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let claude = config.claude.clone().unwrap_or_default();
    // A windowless session gets the long window for the same reason the
    // approval gate does: there is no terminal dialog to fall back to, so
    // expiring early hides the question instead of relocating it.
    let wait = if windowless {
        WINDOWLESS_APPROVAL_WAIT
    } else {
        Duration::from_secs(claude.approval_timeout_seconds.clamp(5, 86_400))
    };
    // Same rule as the approval gate: away on means the question is pushed
    // to Telegram and its buttons stay live for the whole hold — desktop
    // activity decides nothing. Away off means the terminal owns it,
    // background sessions included (the away shortcut at the top of this
    // function already returned).

    // Monotonic gate age for settle stamps — see `settle_stamp_ms`.
    let gate_clock = std::time::Instant::now();
    let conn = create_state_db(&state_db_path()?)?;
    let question_id = format!("q{}", generate_session_uuid()?.replace('-', ""));
    // The gate RELEASES a background fork's single-select, non-empty question
    // to its native dialog (below), so its answer is injected rather than
    // filled. Record that decision on the row now — the one source of truth
    // the phone side reads at tap time, instead of re-guessing from /proc.
    //
    // v0.2.33: a fork's single MULTI-select question is released too (the
    // user, 2026-12-13: 「在终端没有弹出问题。只能手机上面看到」 — v0.2.27 let
    // an interactive session's one out and left the fork's held, with no
    // attach window and so no way to answer at the PC). The row is a one-tab
    // batch (its batch key is set below), so every batch rule holds for it —
    // the 电脑优先 rule included — and a phone vote is typed into the dialog
    // by `fork_dialog::inject_single_checked`: the single question's dialog
    // has no tab bar (an option list ending in a `Submit` item), so it has
    // its own injector — verified toggles, `→` onto Submit, Return. Up to 8
    // options, the limit a fork batch's multi-select tabs already have.
    let native_attach = windowless && !options.is_empty() && (!multi_select || options.len() <= 8);
    // An INTERACTIVE (Window) session's single-select, non-empty question is
    // ALSO released — but into its OWN terminal's native selector, which the
    // person at the keyboard answers directly (the law: PC 永远能回答), and a
    // phone answer is XTEST-typed into that same terminal window. This needs a
    // REMEMBERED window (captured while local input was fresh); without one we
    // cannot address the terminal, so the question keeps the held path (the
    // phone fills it, exactly as before). Never for a windowless fork (it has
    // no terminal window — it uses `claude attach`), so the two are exclusive.
    // Requires a VERIFIED `Window` session — NOT merely `!windowless`, which
    // also admits `Unverified` (an unreadable /proc). We only XTEST into a
    // terminal we positively measured to be one; an unverified session with a
    // stale remembered window keeps the held path.
    //
    // v0.2.19: the remembered window is only the SWITCH ("this session runs in
    // an X terminal"). It is captured from the globally active window, which
    // has been another session's terminal (2026-10-09: a background
    // task-notification fired the capture while the user typed in a Codex
    // window, and a phone tap typed "1⏎" into Codex). The TARGET is found at
    // tap time from the session's own pts (a title mark), so the row also
    // needs that pts — no pts, no release.
    //
    // v0.2.27: a MULTI-select question is released too (the user: 终端永远可
    // 答 — a held one showed no dialog at the PC at all). Its native dialog
    // has one question tab and a Submit tab, so it is driven exactly like a
    // one-tab interactive batch: the phone's ticks are staged and typed in one
    // pass (toggle digits, `→` to Submit, Return), under the same 电脑优先 rule
    // (a toggle is relative, so a PC that touched the dialog wins).
    let xtest_target = if session_window == crate::claude::SessionWindow::Window
        && !options.is_empty()
        && (!multi_select || options.len() <= 9)
    {
        // v0.2.27: the remembered window is NOT required (the user: 不是已经
        // 让做标记记住窗口了嘛？). Since v0.2.19 the target is found at tap time
        // from the session's own pts (a title mark), so the pts is what makes
        // a phone answer typeable; the remembered id is kept only as the
        // row's interactive marker (0 when none was captured). If no window
        // shows the mark at tap time, the tap reports it and the terminal's
        // dialog stays the way to answer — never held off the terminal.
        crate::claude::session_terminal().map(|terminal| {
            let window = crate::state::session_terminal_window(&conn, &thread_id)
                .ok()
                .flatten()
                .unwrap_or(0);
            (window, terminal)
        })
    } else {
        None
    };
    // Either release path lets the NATIVE selector render (no held banner, the
    // real dialog is the visible surface); only the held path paints a banner.
    let released = native_attach || xtest_target.is_some();
    // Create the row, mark it native, and settle the fork's older open native
    // rows as ONE transaction: the "at most one open native row per fork"
    // invariant the phone side relies on must be durable, not a window between
    // three separate autocommits where a crash could leave two open rows. The
    // settle means the fork just moved to THIS question, so any OLDER open native
    // row for it is stale — closing it now makes its phone button read `Answered`
    // and BAIL, instead of a stale tap injecting an old option into this (or a
    // later) dialog.
    // A RELEASED question's phone window is the long one, as for a batch
    // (v0.2.29, the user's choice): nothing blocks on it — the terminal's
    // dialog is live — so the phone's buttons stay good until either side
    // answers, instead of closing after the hold timeout (「手机答复窗口已关
    // 闭」 an hour in while the dialog still waited). The hold timeout keeps
    // governing the HELD path, where the hook does block.
    let phone_window = if released {
        WINDOWLESS_APPROVAL_WAIT
    } else {
        wait
    };
    {
        let tx = conn.unchecked_transaction()?;
        crate::state::create_pending_question(
            &tx,
            &question_id,
            &thread_id,
            &question_text,
            &options,
            multi_select,
            now,
            now + phone_window.as_millis() as u64,
        )?;
        if released {
            match &xtest_target {
                Some((window, terminal)) => {
                    crate::state::mark_question_xtest_window(&tx, &question_id, *window, terminal)?
                }
                None => crate::state::mark_question_native_attach(&tx, &question_id)?,
            }
            // The key the stale-row settle below must KEEP: a one-tab batch's
            // batch_id, else the question's own id. Keeping the bare id for a
            // batched row settled the new question itself as "answered
            // elsewhere" at once (v0.2.27 live test: the poll closed in 3s).
            let mut keep_key = question_id.clone();
            if multi_select {
                // A one-tab batch — a fork's (see `native_attach`) or an
                // interactive session's (see `xtest_target`).
                let batch_id = match payload.get("tool_use_id").and_then(Value::as_str) {
                    Some(id) if !id.is_empty() => id.to_string(),
                    _ => format!("batch-{question_id}"),
                };
                crate::state::set_question_batch(&tx, &question_id, &batch_id, 0, 1)?;
                keep_key = batch_id;
            }
            // A session has AT MOST one live question at a time (the tool
            // blocks its own turn), so normally there is no stale sibling.
            // But if a PRIOR question's PostToolUse settle failed (a lock, a
            // timeout, a crash), its row stays Open and its old phone button
            // could type an old option into THIS new question. Settle any
            // older open native row now, so a stale tap reads Answered and
            // bails.
            crate::state::settle_stale_native_questions(&tx, &thread_id, &keep_key, now)?;
        }
        tx.commit()?;
    }

    // A multi-select question gets a Telegram poll (v0.2.21: ticks change on
    // the phone itself, one vote submits them); checkboxes + a submit button
    // (v0.2.20) only where a poll cannot carry it. The comma reply still
    // works alongside either.
    let poll = (multi_select && poll_fits(&options))
        .then(|| json!({ "question": question_text, "options": options }));
    let checkboxes = poll.is_none() && multi_select && !options.is_empty() && options.len() <= 8;
    let buttons = if checkboxes {
        checkbox_buttons(
            &conn,
            &telegram.chat_id,
            &thread_id,
            &question_id,
            &options,
            now,
        )?
    } else if multi_select {
        Vec::new()
    } else {
        question_answer_buttons(
            &conn,
            &telegram.chat_id,
            &thread_id,
            &question_id,
            &options,
            now,
        )?
    };

    let cwd = payload.get("cwd").and_then(Value::as_str);
    let body = question_body(
        &question_text,
        &options,
        multi_select && !checkboxes && poll.is_none(),
    );
    let event = json!({
        "type": "question_request",
        "threadId": thread_id,
        "questionId": question_id,
        "observedAt": now,
        "eventKey": format!("question:{question_id}"),
        "lastPreview": body,
        "buttons": buttons,
        "checkboxes": checkboxes,
        "poll": poll,
        // Measured here, first-hand, and carried to the phone: a background
        // session's terminal cannot show this question, so the message must
        // not let the reader assume a dialog is waiting for them at home.
        // A failed probe says so rather than defaulting to "window" — the
        // wait still follows the old policy, but the wording must not.
        "terminalVisibility": terminal_visibility(session_window),
        "thread": {
            "threadId": thread_id,
            "cwd": cwd,
            "project": crate::projects::derive_project_label(cwd),
            "lastPreview": body
        }
    });
    enqueue_outbound_event(&conn, &event, now, "bridge")?;
    // The push exists; now make the wait VISIBLE where the user's law says
    // it must be — in the terminal. `PreToolUse` (unlike the permission
    // hook) renders nothing while it blocks — spinner only, verified
    // 2026-08-22 — so the banner is the only trace a person at the screen
    // gets that anything is waiting, and /back is their answer path.
    let banner = QuestionBanner::for_session(windowless);
    // A RELEASED question renders its real native selector — painting a held
    // banner over it would just be noise. Only the held path (which shows no
    // selector) needs the banner to make the wait visible at the screen.
    if !released {
        banner.paint_question(&question_text, &options, multi_select);
    }
    // A background fork's single-select question is answered on its OWN
    // native dialog, from two surfaces at once (the user's law: 双向、谁
    //先抢答算谁的). Instead of holding the tool call and filling the
    // result, the gate LETS the native dialog render (returns no_opinion),
    // pops a `claude attach` window so a person at the screen can answer it
    // with the arrow keys, and leaves the phone push live — a phone tap is
    // injected into that same dialog by the daemon. A multi-select question
    // goes the same way since v0.2.33 (a one-tab batch; the phone's vote is
    // typed as verified toggles). The window is fire-and-forget; if it
    // cannot open, the phone remains the other surface.
    //
    // A question with NO options is free text: its native dialog is a text
    // field the injector cannot drive by option index, so releasing it would
    // strand the phone. Those keep the held path below, where a typed reply
    // fills the answer exactly as v0.2.10 did — `native_attach` is false for
    // them, so this branch is skipped.
    if native_attach {
        if let Err(err) = crate::fork_dialog::pop_attach_window(&thread_id) {
            eprintln!("tinyctb question-gate: attach window: {err:#}");
        }
        return Ok(no_opinion());
    }
    // An interactive session's released question needs NO window popped — its
    // terminal already exists and is rendering the selector. Return no_opinion
    // so that selector stays live for the keyboard, with the phone buttons the
    // other surface (the daemon XTEST-types a tap into this same terminal).
    if xtest_target.is_some() {
        return Ok(no_opinion());
    }
    let phone_answered = |answer: &str| {
        let resolved = resolve_answer(answer, &options);
        // The receipt lives in the hook's `systemMessage`; the banner goes.
        banner.finish();
        answered(&questions, &question_raw, &resolved)
    };
    let deadline = std::time::Instant::now() + wait;
    let mut title_shown_at = std::time::Instant::now();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(POLL_INTERVAL);
        // Re-assert the waiting title now and then (Sol v0.2.26 r4): the
        // session may set its own title meanwhile and hide the sign.
        if title_shown_at.elapsed() >= WAIT_TITLE_REFRESH {
            banner.paint_question(&question_text, &options, multi_select);
            title_shown_at = std::time::Instant::now();
        }
        if let Some(answer) = crate::state::question_answer(&conn, &question_id)? {
            if answer != crate::state::QUESTION_EXPIRED {
                return Ok(phone_answered(&answer));
            }
        }
        // The ONE hand-back: `/back` turned away off. A per-session
        // keypress reclaim was tried and is OFF THE TABLE for lack of a
        // signal: the pts atime does not move on real keyboard reads
        // (devpts probe, 2026-08-28) and typed bytes never queue in the
        // kernel (FIONREAD probe, same day — the TUI drains stdin even
        // while the hook blocks). The one signal that exists is the desktop
        // keyboard, and a global keystroke killing every session's buttons
        // is the exact bug the user outlawed. The exit honours any answer
        // that raced in first.
        if !away_mode_active() {
            return match crate::state::settle_expired_question_and_cancel_push(
                &conn,
                &question_id,
                settle_stamp_ms(now, gate_clock.elapsed()),
            )? {
                Some(answer) => Ok(phone_answered(&answer)),
                None => {
                    banner.finish();
                    Ok(no_opinion())
                }
            };
        }
    }
    match crate::state::settle_expired_question_and_cancel_push(
        &conn,
        &question_id,
        settle_stamp_ms(now, gate_clock.elapsed()),
    )? {
        Some(answer) => Ok(phone_answered(&answer)),
        None => {
            banner.finish();
            Ok(no_opinion())
        }
    }
}

/// The multi-question release (0.2.16): one push per tab of the fork's tabbed
/// dialog, then `no_opinion` so that dialog renders. On a background fork
/// every single-select tab is INJECTABLE — it gets a native row (sharing the
/// call's `batch_id`, with its tab index) and answer buttons, and the phone
/// may answer the tabs in ANY order: the injector navigates to the tab first
/// (`fork_dialog::inject_option_multi`). A tab the injector cannot drive —
/// multi-select needs space toggles, free text has no option number — gets a
/// notify-only message saying to answer that one at the PC; on an interactive
/// session every tab is notify-only (its own terminal shows the dialog).
/// Never silent: the user's law is that every question reaches the phone.
/// Rows are created only for injectable tabs, so nothing offers a button that
/// no hook is waiting on.
#[allow(clippy::too_many_arguments)]
fn release_question_batch(
    payload: &Value,
    questions: &[Value],
    thread_id: &str,
    chat_id: &str,
    windowless: bool,
    session_window: crate::claude::SessionWindow,
    now: u64,
) -> Result<Value> {
    let total = questions.len();
    let batch_id = match payload.get("tool_use_id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => id.to_string(),
        _ => format!("batch-{}", generate_session_uuid()?),
    };
    // The long window, as for any released question: no terminal dialog
    // expires the phone's buttons; the batch submit is what settles them.
    let wait = WINDOWLESS_APPROVAL_WAIT;
    let conn = create_state_db(&state_db_path()?)?;
    let cwd = payload.get("cwd").and_then(Value::as_str);
    let banner = QuestionBanner::for_session(windowless);
    // v0.2.20: an INTERACTIVE session's batch is phone-answerable too, under
    // the same switch as its single questions (a verified Window session with
    // its own pts — see `run_question_gate`). Its
    // tabs are STAGED on tap and typed in one pass at submit time
    // (`fork_dialog::inject_batch_via_xtest`); the keyboard keeps answering
    // the same dialog meanwhile.
    // v0.2.27: the pts is what a phone answer needs (the title mark finds
    // the window at tap time); a remembered window is not required.
    let xtest_target = if session_window == crate::claude::SessionWindow::Window {
        crate::claude::session_terminal().map(|terminal| {
            let window = crate::state::session_terminal_window(&conn, thread_id)
                .ok()
                .flatten()
                .unwrap_or(0);
            (window, terminal)
        })
    } else {
        None
    };
    let phone_drives = windowless || xtest_target.is_some();
    // v0.2.33 (Sol r4): a fork's tabs are typed after READING its tab bar,
    // and the bar Claude Code 2.1.346 draws is read by columns, an answered
    // tab by the ` ✔` after its name. A header that cannot be measured — or
    // that carries a `✔` itself — would be misread (a tab taken for answered
    // and the batch submitted without it). Such a call is not offered to the
    // phone at all: every tab says to answer at the PC, where the attach
    // window shows the dialog. An interactive session's batch is typed
    // blind, by keys alone, and is not affected.
    let bar_readable = !windowless
        || questions.iter().all(|question| {
            question
                .get("header")
                .and_then(Value::as_str)
                .map_or(true, crate::fork_dialog::bar_header_is_plain)
        });
    let mut anchor_question_id: Option<String> = None;
    let mut events = Vec::with_capacity(total + 1);
    {
        let tx = conn.unchecked_transaction()?;
        for (seq, question) in questions.iter().enumerate() {
            let question_text = question
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if question_text.is_empty() {
                continue;
            }
            let multi_select = question
                .get("multiSelect")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let options = question
                .get("options")
                .and_then(Value::as_array)
                .map(|options| {
                    options
                        .iter()
                        .filter_map(|option| option.get("label").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            // Injectable: a tab the daemon can answer by typing its number
            // (one digit — a second would land on the next tab).
            // A multi-select tab is driven too (v0.2.20): phone checkboxes,
            // then one toggle digit per ticked box.
            let injectable = phone_drives
                && bar_readable
                && !options.is_empty()
                && options.len() <= if multi_select { 8 } else { 9 };
            let (question_id, buttons) = if injectable {
                let question_id = format!("q{}", generate_session_uuid()?.replace('-', ""));
                crate::state::create_pending_question(
                    &tx,
                    &question_id,
                    thread_id,
                    &question_text,
                    &options,
                    multi_select,
                    now,
                    now + wait.as_millis() as u64,
                )?;
                crate::state::set_question_batch(&tx, &question_id, &batch_id, seq, total)?;
                match &xtest_target {
                    Some((window, terminal)) => crate::state::mark_question_xtest_window(
                        &tx,
                        &question_id,
                        *window,
                        terminal,
                    )?,
                    None => crate::state::mark_question_native_attach(&tx, &question_id)?,
                }
                anchor_question_id.get_or_insert_with(|| question_id.clone());
                let buttons = if multi_select && poll_fits(&options) {
                    Vec::new()
                } else if multi_select {
                    checkbox_buttons(&tx, chat_id, thread_id, &question_id, &options, now)?
                } else {
                    question_answer_buttons(&tx, chat_id, thread_id, &question_id, &options, now)?
                };
                (Some(question_id), buttons)
            } else {
                (None, Vec::new())
            };
            let label = format!("【第 {}/{} 问】", seq + 1, total);
            let body = if injectable {
                format!("{label}{}", question_body(&question_text, &options, false))
            } else if phone_drives && !bar_readable {
                format!(
                    "{label}{question_text}\n\n（这组题的页名里有手机端量不准宽度的字符或 ✔，手机按钮驱动不了，请在电脑的对话框里作答）"
                )
            } else if phone_drives {
                let kind = if multi_select {
                    "多选题"
                } else {
                    "自由文本题"
                };
                format!(
                    "{label}{question_text}\n\n（这是{kind}，手机按钮驱动不了，请在电脑的对话框里答这一题）"
                )
            } else {
                format!("{label}{question_text}\n\n（多题对话框，请在终端里作答）")
            };
            // An interactive session with a phone-driven batch shows its real
            // dialog; a held banner over it would only be noise.
            if xtest_target.is_none() {
                banner.paint_question(&question_text, &options, multi_select);
            }
            let mut event = json!({
                "type": "question_request",
                "threadId": thread_id,
                "observedAt": now,
                "eventKey": match &question_id {
                    Some(id) => format!("question:{id}"),
                    None => format!("question:{batch_id}:{seq}"),
                },
                "lastPreview": body,
                "buttons": buttons,
                "checkboxes": injectable && multi_select && !poll_fits(&options),
                "poll": (injectable && multi_select && poll_fits(&options)).then(|| json!({
                    "question": format!("第 {}/{} 问：{question_text}", seq + 1, total),
                    "options": options,
                })),
                "terminalVisibility": terminal_visibility(session_window),
                "thread": {
                    "threadId": thread_id,
                    "cwd": cwd,
                    "project": crate::projects::derive_project_label(cwd),
                    "lastPreview": body
                }
            });
            if let Some(id) = &question_id {
                event["questionId"] = json!(id);
            } else {
                // Notify-only: the renderer must not promise phone answering,
                // and a reply must not be routed into the session as a prompt.
                event["notifyOnly"] = json!(true);
            }
            events.push(event);
        }
        if let Some(anchor) = &anchor_question_id {
            // The batch-wide message under the tabs: everything answered
            // submits by itself; this button submits what is answered so far.
            let body = format!(
                "【共 {total} 问】每题点一个选项即可，可以只答其中几题。\n全部答完会自动提交；只想交已答的题，点下面的按钮——没答的题留空交给 Claude。"
            );
            events.push(batch_submit_event(
                &tx,
                chat_id,
                thread_id,
                &batch_id,
                anchor,
                &body,
                cwd,
                &format!("question-submit:{batch_id}"),
                now,
            )?);
        }
        if phone_drives {
            // This batch is the fork's current question set; any OLDER open
            // native rows — a previous batch, or a single — are stale. Same
            // invariant as the single-question release, keyed by batch so the
            // siblings just created survive.
            crate::state::settle_stale_native_questions(&tx, thread_id, &batch_id, now)?;
        }
        // The pushes ride in the SAME transaction as the rows and routes: a
        // crash between them must not leave a half-pushed batch, or rows
        // nobody was told about.
        for event in &events {
            enqueue_outbound_event(&tx, event, now, "bridge")?;
        }
        tx.commit()?;
    }
    if windowless {
        if let Err(err) = crate::fork_dialog::pop_attach_window(thread_id) {
            eprintln!("tinyctb question-gate: attach window: {err:#}");
        }
    }
    Ok(no_opinion())
}

/// The「提交已答的」message of a multi-question batch (v0.2.20): its body and
/// ONE button, routed to any row of the batch (`anchor_question_id`). Used by
/// the gate under the tabs, and by the daemon's「还没答完」reminder. It names
/// no `questionId`: a reply to it is not an answer to any tab.
#[allow(clippy::too_many_arguments)]
pub(crate) fn batch_submit_event(
    conn: &rusqlite::Connection,
    chat_id: &str,
    thread_id: &str,
    batch_id: &str,
    anchor_question_id: &str,
    body: &str,
    cwd: Option<&str>,
    event_key: &str,
    now: u64,
) -> Result<Value> {
    let callback_id = format!(
        "qs{}",
        generate_session_uuid()?
            .replace('-', "")
            .chars()
            .take(16)
            .collect::<String>()
    );
    insert_telegram_callback_route(
        conn,
        &TelegramCallbackRoute {
            callback_id: callback_id.clone(),
            chat_id: chat_id.to_string(),
            message_id: None,
            thread_id: thread_id.to_string(),
            action: TelegramCallbackAction::SubmitQuestionBatch,
            approval_id: None,
            question_id: Some(anchor_question_id.to_string()),
            answer: None,
        },
        now,
    )?;
    Ok(json!({
        "type": "question_request",
        "threadId": thread_id,
        "observedAt": now,
        "eventKey": event_key,
        "batchSubmit": true,
        "batchId": batch_id,
        "batchQuestionId": anchor_question_id,
        "lastPreview": body,
        "buttons": [{
            "text": "📨 提交已答的",
            "callbackId": callback_id,
            "action": TelegramCallbackAction::SubmitQuestionBatch.as_str()
        }],
        "thread": {
            "threadId": thread_id,
            "cwd": cwd,
            "project": crate::projects::derive_project_label(cwd),
            "lastPreview": body
        }
    }))
}

/// How long a half-answered batch may sit untouched before the phone gets a
/// 「还没答完」reminder (v0.2.20; the user's rule: a pause of over a minute).
pub(crate) const BATCH_REMINDER_QUIET_MS: u64 = 60_000;

/// Daemon sweep: one reminder per pause for every batch the phone started
/// answering and then left for [`BATCH_REMINDER_QUIET_MS`] with tabs still
/// unanswered and nothing submitted. The reminder lists the missing tabs and
/// carries its own「提交已答的」button. A new answer re-arms it. Returns how
/// many reminders were queued.
pub(crate) fn enqueue_batch_reminders(conn: &rusqlite::Connection, now: u64) -> Result<usize> {
    let Ok(config) = load_daemon_config() else {
        return Ok(0);
    };
    let Some(telegram) = config.telegram.as_ref() else {
        return Ok(0);
    };
    // Eligibility and enqueue in ONE write transaction (Astra r2): taken
    // IMMEDIATE, so a submit / PostToolUse settle cannot land between the
    // check and the push — the reminder is built from the same snapshot that
    // judged it due, or not at all.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<usize> {
        // 电脑优先 for every waiting batch, tapped or not (Sol r9): the PC
        // answering it at the keyboard (or no live listener to rule that
        // out) makes it the PC's, with one notice — the phone no longer owns
        // it, and it gets no reminder.
        for (anchor, thread_id, asked) in crate::state::live_batches(conn, now)? {
            if !matches!(local_input_since(asked), Some(false)) {
                crate::telegram::declare_pc_won(conn, &anchor, &thread_id, now)?;
            }
        }
        let due = crate::state::due_batch_reminders(conn, now, BATCH_REMINDER_QUIET_MS)?;
        let mut queued = 0;
        for reminder in due {
            // 电脑优先 (Sol r8): if the PC keyboard was touched since the batch
            // was asked (or that cannot be ruled out), the PC has it — say so
            // once, and never remind about a batch the phone no longer owns.
            if !matches!(local_input_since(reminder.created_at), Some(false)) {
                crate::telegram::declare_pc_won(
                    conn,
                    &reminder.anchor_question_id,
                    &reminder.thread_id,
                    now,
                )?;
                continue;
            }
            let names = |seqs: &[usize]| {
                seqs.iter()
                    .map(|seq| format!("第 {} 问", seq + 1))
                    .collect::<Vec<_>>()
                    .join("、")
            };
            let mut body = format!(
                "⏰ 这组 {} 道题还没答完：已答 {} 题",
                reminder.total, reminder.answered
            );
            if !reminder.missing.is_empty() {
                body.push_str(&format!(
                    "，还差{}（往上翻找到这些题点选项即可）",
                    names(&reminder.missing)
                ));
            }
            if !reminder.pc_only.is_empty() {
                body.push_str(&format!("；{}只能在电脑上答", names(&reminder.pc_only)));
            }
            body.push_str("。\n不想再答了，点下面的按钮只提交已答的。");
            let event = batch_submit_event(
                conn,
                &telegram.chat_id,
                &reminder.thread_id,
                &reminder.batch_id,
                &reminder.anchor_question_id,
                &body,
                None,
                &format!("question-remind:{}:{now}", reminder.batch_id),
                now,
            )?;
            enqueue_outbound_event(conn, &event, now, "bridge")?;
            crate::state::mark_batch_reminded(conn, &reminder.batch_id, &reminder.thread_id, now)?;
            queued += 1;
        }
        Ok(queued)
    })();
    match result {
        Ok(queued) => {
            conn.execute_batch("COMMIT")?;
            Ok(queued)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// Has `thread_id`'s transcript been written after `since_ms`? The dialog
/// taking an answer always writes one, so a write means the session may
/// have moved on. A transcript that cannot be found or read counts as moved
/// (never retype on what cannot be checked).
pub(crate) fn session_written_since(thread_id: &str, since_ms: u64) -> bool {
    !matches!(
        crate::claude::find_session_file(thread_id),
        Ok(Some(file)) if file.mtime_ms <= since_ms
    )
}

/// A reopened delivery about to be RETYPED (v0.2.30, Sol r3): the session
/// must still be silent since the sweep proved it so — a late answer, or a
/// move to another prompt, between the reopen and this tap would make the
/// retype land somewhere else. True when the retype must not happen.
pub(crate) fn reopened_session_moved(
    conn: &rusqlite::Connection,
    question_id: &str,
    thread_id: &str,
) -> bool {
    match crate::state::reopened_quiet_proof(conn, question_id) {
        Ok(None) => false,
        Ok(Some(proved)) => session_written_since(thread_id, proved),
        Err(_) => true,
    }
}

/// A phone answer typed into an interactive session's terminal that the
/// dialog never confirmed (v0.2.30; real machine 2026-12-05: the keys went
/// to a window that held the X focus while the WM named the terminal
/// active). [`crate::state::UNCONFIRMED_DELIVERY_MS`] after a pass that
/// typed everything, with no PostToolUse, and the PC keyboard provably
/// untouched since that pass ended (otherwise the PC is answering — leave
/// it), the phone is told it
/// probably did not land, and — when the session's transcript has stayed
/// silent since the pass too — the rows are REOPENED so a re-tap (or
/// `/threads`) types again instead of answering「已经送进对话框了」forever.
/// A batch with a multi-select tab is only reported, never reopened: a
/// retype would toggle its ticks back.
pub(crate) fn reopen_unconfirmed_deliveries(
    conn: &rusqlite::Connection,
    now: u64,
) -> Result<usize> {
    let found = crate::state::unconfirmed_xtest_deliveries(
        conn,
        now,
        crate::state::UNCONFIRMED_DELIVERY_MS,
    )?;
    if found.is_empty() {
        return Ok(0);
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<usize> {
        let mut handled = 0;
        for delivery in found {
            if !matches!(
                local_input_since(delivery.typed_at + crate::state::TYPED_PUBLISH_MS),
                Some(false)
            ) {
                continue;
            }
            // The session itself silent since the CLAIM — before the first
            // key (Sol r3: not the pass's end, which the dialog's own record
            // of a taken answer could precede): its transcript gets a record
            // the moment the dialog takes an answer. If anything was written
            // since, the dialog may have taken it (a late or lost
            // PostToolUse, Sol r2) and the session may have moved on to
            // another prompt a retype would answer — so only tell.
            let quiet = !session_written_since(&delivery.thread_id, delivery.delivered_at);
            let reopen = !delivery.multi_select && quiet && delivery.stamped;
            if !crate::state::mark_unconfirmed_delivery(conn, &delivery, reopen, now)? {
                continue;
            }
            let excerpt: String = delivery.question.chars().take(40).collect();
            let ellipsis = if delivery.question.chars().count() > 40 {
                "…"
            } else {
                ""
            };
            let what = if delivery.batched {
                "这组题"
            } else {
                "这题"
            };
            let next = if delivery.multi_select {
                "这组含多选题，重打会把勾选弄反，请到电脑上作答。".to_string()
            } else if !delivery.stamped {
                "没能确认按键是否全部打完，为免重打出错，请到电脑上确认。".to_string()
            } else if !reopen {
                "会话在那之后有新动静，可能已经收下了，为免重打进别的界面，请到电脑上确认。"
                    .to_string()
            } else if delivery.batched {
                format!("{what}已重新打开：再点一次任一题的选项即可重发，或用 /threads 重答。")
            } else {
                format!("{what}已重新打开：用 /threads 重新作答。")
            };
            let event = serde_json::json!({
                "type": "bridge_notice",
                "threadId": delivery.thread_id,
                "observedAt": now,
                "message": format!(
                    "⚠️ 手机的答案已打到电脑上，但对话框 15 秒内没确认，多半没打进去（键盘焦点可能不在那个终端）。\n「{excerpt}{ellipsis}」\n{next}"
                ),
                "eventKey": format!("xtest-unconfirmed:{}:{}", delivery.key, delivery.delivered_at)
            });
            enqueue_outbound_event(conn, &event, now, "bridge")?;
            handled += 1;
        }
        Ok(handled)
    })();
    match result {
        Ok(handled) => {
            conn.execute_batch("COMMIT")?;
            Ok(handled)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

/// PostToolUse(AskUserQuestion): the authoritative "this question is answered"
/// signal for a RELEASED background fork. It CLOSES the open row so the
/// open-prompt scan stops re-offering it and a stale phone tap dedups — even
/// when a person answered at the keyboard and the phone never probed the
/// dialog. Everything else is a no-op: this fires after EVERY AskUserQuestion
/// in every session, so the checks are the cheapest possible.
///
/// Whether PostToolUse fires for a `--bg` session answered via `claude attach`
/// is the one thing this rests on that could not be verified live (the API was
/// throttled at build time). If it does not fire, this is inert — the row then
/// falls back to expiring after its window, exactly as before this hook.
pub(crate) fn run_question_answered_gate<R: Read>(reader: &mut R, now: u64) -> Result<Value> {
    let mut raw = String::new();
    reader.take(1024 * 1024).read_to_string(&mut raw)?;
    let Ok(payload) = serde_json::from_str::<Value>(raw.trim()) else {
        return Ok(no_opinion());
    };
    if payload.get("tool_name").and_then(Value::as_str) != Some("AskUserQuestion") {
        return Ok(no_opinion());
    }
    let Some(thread_id) = payload.get("session_id").and_then(Value::as_str) else {
        return Ok(no_opinion());
    };
    if thread_id.is_empty() {
        return Ok(no_opinion());
    }
    let path = state_db_path()?;
    // READ-ONLY probe first: this hook fires after EVERY AskUserQuestion in
    // every session, almost none with a released fork. `create_state_db` WRITES
    // on init (WAL switch, migrations), so open only a READ-ONLY connection to
    // check — and take a writable connection (and the writer lock) ONLY when
    // there is actually an open native row to close.
    if !crate::state::session_has_open_native_question_readonly(&path, thread_id) {
        // Nothing native to settle — e.g. a multi-question batch whose tabs
        // were all notify-only has no row — but the gate still popped a
        // viewer window for it, and the question is answered now: close it.
        // Cheap (a /proc scan), and only ever a window carrying the daemon's
        // marker.
        crate::fork_dialog::close_attach_windows(thread_id);
        return Ok(no_opinion());
    }
    // The fork's OWN result is the AUTHORITATIVE answer. `tool_response.answers`
    // maps each question text to the option the fork actually returned (verified
    // on-machine 2026-09-03 — the key equals this row's stored `question`, for a
    // phone-inject AND a local-keyboard answer alike). Recording THAT — rather
    // than scraping the pty to guess which surface closed the dialog — is what
    // closes the "谁先抢答" causality gap: the row ends up with what the fork
    // truly took, overwriting any optimistic phone-inject guess. Rows we cannot
    // match (stale leftovers) are closed anonymously inside the state helper.
    // The `answers` key is the RAW question text; the row stores it `trim()`ed
    // (PreToolUse derives `question_text` from `question_raw.trim()`). Trim the
    // key here so a question with leading/trailing whitespace still matches its
    // row — otherwise its real answer would be lost to the anonymous settle.
    let answers: Vec<(String, String)> = payload
        .get("tool_response")
        .and_then(|tr| tr.get("answers"))
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(q, v)| v.as_str().map(|s| (q.trim().to_string(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let conn = create_state_db(&path)?;
    // Batches still waiting on the phone when the session's answer arrives
    // were answered at the PC: declare them the PC's, with the notice, even
    // if no sweep caught the keyboard in between (Sol r10). A batch the
    // phone submitted, or is typing right now, is excluded.
    let pc_answered = crate::state::waiting_batches_for_thread(&conn, thread_id, now)?;
    crate::state::record_native_answers_from_hook(&conn, thread_id, &answers, now)?;
    for anchor in pc_answered {
        if let Err(err) = crate::telegram::declare_pc_won(&conn, &anchor, thread_id, now) {
            eprintln!("tinyctb question-answered-gate: pc-won notice: {err:#}");
        }
    }
    // The question is settled, so the popped `claude attach` viewer window (if a
    // person answered locally, or it was popped and the phone answered) has done
    // its job — close it so it does not linger showing the fork's ongoing output.
    // Best-effort; only ever targets a `claude attach <this fork's short id>`
    // client, never the fork.
    crate::fork_dialog::close_attach_windows(thread_id);
    Ok(no_opinion())
}

/// Best-effort visibility for the blocked question window: ONE status line
/// at the top of the session's terminal says a question (or approval) is
/// waiting on the phone (v0.2.26: the user's choice of style).
///
/// While this gate blocks, Claude Code renders NOTHING for the pending
/// question — just a spinner (verified 2026-08-22 under tmux with a sleeping
/// `PreToolUse` hook), so a person at the screen needs some sign. History:
/// a cyan banner written at the cursor garbled with the spinner's repaints
/// (画面画花了) and stayed after the answer; the window title was tried next
/// and is overwritten by Claude Code's own animated title (◐◑, about once a
/// second, measured 2026-11-25). Now: the cursor is saved (`ESC 7`), row 1 is
/// cleared and written in reverse video, clipped to the terminal width so it
/// never wraps, and the cursor restored (`ESC 8`) — the TUI's own cursor
/// bookkeeping is untouched, so its repaints never collide with the line.
/// It is re-drawn every few seconds in case something scrolled it away, and
/// when the wait ends — on every way out, `Drop` and SIGTERM/SIGINT/SIGHUP
/// included — the TUI is made to repaint its whole screen (a one-column
/// resize), which takes the line off.
///
/// Every write is best-effort and LOUD on failure, but never fatal: the
/// Telegram window must survive a tty-less world (SSH, redirected fds), and
/// a write failure that silently killed the gate would trade a cosmetic gap
/// for a lost question.
struct QuestionBanner {
    tty: Option<std::path::PathBuf>,
    /// Something was drawn: the closing repaint is owed.
    painted: std::cell::Cell<bool>,
}

/// How often a long wait re-draws its status line.
const WAIT_TITLE_REFRESH: Duration = Duration::from_secs(5);

impl QuestionBanner {
    fn for_session(windowless: bool) -> Self {
        // A windowless session has no terminal anyone watches; writing its
        // hidden pty would be writing to nobody and the Telegram window is
        // already the only real dialog.
        let tty = if windowless {
            None
        } else {
            let tty = crate::claude::session_tty_path();
            if tty.is_none() {
                eprintln!(
                    "tinyctb question-gate: session tty not found; the terminal cannot show \
                     that a question waits on Telegram"
                );
            }
            tty
        };
        Self {
            tty,
            painted: std::cell::Cell::new(false),
        }
    }

    /// Draw the top status line: the longest of `notices` (longest first)
    /// that fits WHOLE in the terminal's width, then `detail` in what is
    /// left (Sol v0.2.27 r2: a narrow terminal must still show how to take
    /// the question back; only the detail is clipped).
    fn show(&self, notices: &[&str], detail: &str) {
        let Some(tty) = &self.tty else { return };
        let width = terminal_columns(tty).unwrap_or(80);
        let text = fit_status_text(notices, detail, width);
        let line = status_line_bytes(&text, width);
        if !self.painted.get() {
            if let Some(tty) = &self.tty {
                arm_redraw_on_signal(tty);
            }
        }
        self.painted.set(true);
        if let Err(err) = write_bounded(tty, &line, BANNER_WRITE_BUDGET) {
            eprintln!(
                "tinyctb question-gate: status line write to {} gave up: {err}",
                tty.display()
            );
        }
    }

    /// A held question waits on the phone.
    fn paint_question(&self, question: &str, _options: &[String], _multi_select: bool) {
        // What it is and how to take it back come FIRST (Sol v0.2.27 r1):
        // a narrow terminal clips the line from the end, so only the
        // question text is shortened.
        self.show(
            &[
                "⏳ tinyCTB：有提问在等手机作答（/back 收回到本终端）· ",
                "⏳ 提问在等手机（/back 收回）· ",
                "⏳ 等手机 /back",
                "/back",
            ],
            &terminal_safe(question),
        );
    }

    /// An approval waits on the phone (and its terminal dialog).
    fn paint_approval(&self, tool_name: &str) {
        self.show(
            &[
                "⏳ tinyCTB：有审批在等手机（手机按钮或本终端对话框均可）· ",
                "⏳ 审批在等手机（本终端也可答）· ",
                "⏳ 审批等手机",
            ],
            &terminal_safe(tool_name),
        );
    }

    /// The wait is over: make the TUI repaint, which takes the line off.
    fn finish(&self) {
        let Some(tty) = &self.tty else { return };
        if !self.painted.replace(false) {
            return;
        }
        disarm_redraw_on_signal();
        if let Err(err) = force_terminal_redraw(tty) {
            eprintln!(
                "tinyctb: could not redraw {} after the status line: {err}",
                tty.display()
            );
        }
    }
}

/// Display cells of `text` (wide CJK counted as 2, as `status_line_bytes`).
fn status_cells(text: &str) -> usize {
    text.chars()
        .map(|ch| {
            if (ch as u32) > 0x1100 && !ch.is_ascii() {
                2
            } else {
                1
            }
        })
        .sum()
}

/// The longest notice that fits whole in `width - 1` cells (with the line's
/// padding), followed by the detail; the shortest one when none fits.
fn fit_status_text(notices: &[&str], detail: &str, width: u16) -> String {
    let budget = usize::from(width.max(2)) - 1;
    let notice = notices
        .iter()
        .find(|notice| status_cells(notice) + 2 <= budget)
        .or(notices.last())
        .copied()
        .unwrap_or_default();
    // Only a notice ending in its `· ` separator takes the detail (Sol
    // v0.2.27 r3): the short ones stand alone, so `/back` is never glued to
    // the question text.
    if notice.ends_with("· ") {
        format!("{notice}{detail}")
    } else {
        notice.to_string()
    }
}

/// Row 1 of the screen, written without moving the TUI's cursor: save it,
/// go home, clear the line, the text in reverse video clipped to `width - 1`
/// columns (wide CJK cells counted as 2, so the line never wraps), restore.
fn status_line_bytes(text: &str, width: u16) -> Vec<u8> {
    let budget = usize::from(width.max(2)) - 1;
    let mut shown = String::new();
    let mut used = 0usize;
    for ch in format!(" {text} ").chars() {
        let cells = status_cells(&ch.to_string());
        if used + cells > budget {
            break;
        }
        used += cells;
        shown.push(ch);
    }
    format!("\x1b7\x1b[1;1H\x1b[2K\x1b[7m{shown}\x1b[0m\x1b8").into_bytes()
}

/// The terminal's width in columns, if `tty` is one.
fn terminal_columns(tty: &std::path::Path) -> Option<u16> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt as _;
    let device = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(tty)
        .ok()?;
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    (unsafe { libc::ioctl(device.as_raw_fd(), libc::TIOCGWINSZ, &mut size) } == 0
        && size.ws_col > 0)
        .then_some(size.ws_col)
}

/// The tty a signal handler repaints (-1: none armed).
static REDRAW_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// A cancelled turn (Ctrl+C) may end this hook with a signal before any
/// `Drop` runs (Sol v0.2.26 r3): while the status line is up, SIGTERM /
/// SIGINT / SIGHUP first force the repaint on a descriptor opened
/// beforehand (two `ioctl`s and a `nanosleep`, raw syscalls), then exit.
/// SIGKILL cannot be caught — then the line stays until the next repaint.
fn arm_redraw_on_signal(tty: &std::path::Path) {
    use std::os::fd::IntoRawFd;
    use std::os::unix::fs::OpenOptionsExt as _;
    let Ok(device) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(tty)
    else {
        return;
    };
    let fd = device.into_raw_fd();
    let previous = REDRAW_FD.swap(fd, std::sync::atomic::Ordering::SeqCst);
    if previous >= 0 {
        unsafe {
            libc::close(previous);
        }
    }
    extern "C" fn redraw_and_exit(signal: libc::c_int) {
        let fd = REDRAW_FD.load(std::sync::atomic::Ordering::SeqCst);
        if fd >= 0 {
            unsafe {
                let mut size: libc::winsize = std::mem::zeroed();
                if libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) == 0 && size.ws_col >= 2 {
                    let mut narrower = size;
                    narrower.ws_col -= 1;
                    libc::ioctl(fd, libc::TIOCSWINSZ, &narrower);
                    let pause = libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 120_000_000,
                    };
                    libc::nanosleep(&pause, std::ptr::null_mut());
                    libc::ioctl(fd, libc::TIOCSWINSZ, &size);
                }
            }
        }
        unsafe {
            libc::_exit(128 + signal);
        }
    }
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            libc::signal(signal, redraw_and_exit as *const () as libc::sighandler_t);
        }
    }
}

/// The repaint is done normally: back to default signal handling.
fn disarm_redraw_on_signal() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
        }
    }
    let fd = REDRAW_FD.swap(-1, std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        unsafe {
            libc::close(fd);
        }
    }
}

/// Every way out of a gate takes the line down — an error propagated with
/// `?` included (Sol v0.2.25 r1). The explicit `finish()` calls run first on
/// the normal exits; this is the backstop (a no-op once finished).
impl Drop for QuestionBanner {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Make the session's TUI repaint its whole screen, as a window resize does:
/// narrow the pty by one column, give the TUI a moment, restore the size.
/// The kernel sends SIGWINCH to the tty's foreground process group on each
/// change. The terminal emulator is not involved (it keeps its own size, and
/// the pty is back to it at once). No-op on a tty narrower than 2 columns.
#[cfg(unix)]
fn force_terminal_redraw(tty: &std::path::Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt as _;
    let device = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(tty)?;
    let fd = device.as_raw_fd();
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    if size.ws_col < 2 {
        return Ok(());
    }
    let mut narrower = size;
    narrower.ws_col -= 1;
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &narrower) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    std::thread::sleep(Duration::from_millis(120));
    // Restored whatever happens above: never leave the pty a column short.
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(unix))]
fn force_terminal_redraw(_tty: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// Total time one banner write may spend before giving up. Generous for a
/// live terminal (a full banner is a few hundred bytes against a multi-KiB
/// tty output queue) and small against the gate's real job: even a wedged
/// tty costs half a second, not the approval window.
const BANNER_WRITE_BUDGET: Duration = Duration::from_millis(500);

/// Bounded, non-blocking tty write. A plain blocking `write_all` here can
/// hang FOREVER — ^S/XOFF flow control, a stopped tmux client, or a full
/// output queue all park the writer in the kernel with no error to catch —
/// and "best-effort" that never returns would freeze the gate itself: an
/// initial banner would stall the poll loop before it starts (the phone
/// answer never consumed), a receipt line would stall the answer's return
/// (phone shows answered, tool never proceeds). `O_NONBLOCK` turns those
/// stalls into `WouldBlock`, which is retried only inside `budget`; whatever
/// does not fit is dropped, reported, and the gate moves on. `O_NOCTTY`
/// keeps the open from ever adopting the tty as this process's controlling
/// terminal.
#[cfg(unix)]
pub(crate) fn write_bounded(
    tty: &std::path::Path,
    bytes: &[u8],
    budget: Duration,
) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let device = std::fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(tty)?;
    write_all_within(device, bytes, budget)
}

/// The budget is STRICT and checked at the top of every lap — not only on
/// `WouldBlock`. The other two loop states have their own unbounded modes:
/// an `Interrupted` storm (a signal-happy process) would otherwise spin
/// forever, and a tty dribbling one byte per write would pass every
/// per-error check while never finishing. `Ok(0)` is an error, not quiet
/// success — pretending a zero-length write "worked" silently drops the
/// rest of the banner.
pub(crate) fn write_all_within<W: std::io::Write>(
    mut device: W,
    bytes: &[u8],
    budget: Duration,
) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + budget;
    let mut written = 0usize;
    while written < bytes.len() {
        if std::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("tty not draining; dropped {} bytes", bytes.len() - written),
            ));
        }
        match device.write(&bytes[written..]) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    format!("tty accepted 0 bytes; dropped {}", bytes.len() - written),
                ))
            }
            Ok(count) => written += count,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn write_bounded(_tty: &std::path::Path, _bytes: &[u8], _budget: Duration) -> std::io::Result<()> {
    Ok(())
}

/// Strip everything that could steer a terminal out of model-authored text.
///
/// Question and option text comes from the model — which may have absorbed
/// untrusted repo or web content — and a JSON-legal string carries ESC, BEL,
/// CR or C1 bytes just fine. Embedded raw, those become CSI screen wipes,
/// OSC title or clipboard writes, or CR overprints of the surrounding
/// banner. CR/LF/TAB become a plain space (word boundaries survive); every
/// other C0 control, DEL, and the C1 range are dropped outright — killing
/// the ESC that introduces any escape sequence while leaving its printable
/// tail as harmless visible text. The banner's own fixed ANSI is added
/// around the sanitized text afterwards, never through it.
fn terminal_safe(text: &str) -> String {
    text.chars()
        .filter_map(|ch| match ch {
            '\r' | '\n' | '\t' => Some(' '),
            ch if (ch as u32) < 0x20 || ch == '\u{7F}' => None,
            ch if ('\u{80}'..='\u{9F}').contains(&ch) => None,
            ch => Some(ch),
        })
        .collect()
}

/// Hand the user's choice back through the tool's own contract: the question
/// tool accepts an `answers` map (question text -> answer string), so the
/// call is allowed to complete WITH the answer already filled in. The model
/// then receives it as a tool result rather than having to infer it from a
/// refusal message.
///
/// The `allow` here is not a permission grant — asking a question has no side
/// effect. Granting permission still requires an approval button.
/// Let the user answer with option letters ("A", "a,c") as well as full
/// labels — the letters are what the message shows, so typing them is the
/// obvious thing to do. Multi-part answers come back comma-separated, the
/// shape the tool documents for multi-select.
///
/// Everything else must survive **byte for byte**. Two ways an earlier
/// version corrupted answers, both guarded below: a tapped label that itself
/// contains a comma (`Washington, D.C.`) got split and rejoined without the
/// space, and a sentence that merely opens with a letter (`A, but only
/// locally`) had that letter swapped for an option label.
pub(crate) fn resolve_answer(answer: &str, options: &[String]) -> String {
    let trimmed = answer.trim();
    // A tapped button sends its label verbatim, and a typed answer may equally
    // well be one. Labels are free text, commas included, so recognise them
    // before any splitting happens.
    if options.iter().any(|option| option == trimmed) {
        return trimmed.to_string();
    }
    let parts = trimmed
        .split([',', '，', '、'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    // Expand letter codes only when the answer is *nothing but* codes.
    // Rewriting one token of a sentence would put words in the user's mouth.
    let resolved = parts
        .iter()
        .map(|part| letter_option(part, options))
        .collect::<Option<Vec<_>>>();
    match resolved {
        Some(labels) if !labels.is_empty() => labels.join(","),
        _ => trimmed.to_string(),
    }
}

/// `"a"` / `"C"` -> the option at that position, when there is one.
fn letter_option(part: &str, options: &[String]) -> Option<String> {
    let mut chars = part.chars();
    let letter = match (chars.next(), chars.next()) {
        (Some(letter), None) if letter.is_ascii_alphabetic() => letter,
        _ => return None,
    };
    let index = usize::from(letter.to_ascii_uppercase() as u8 - b'A');
    options.get(index).cloned()
}

fn answered(questions: &[Value], question_text: &str, answer: &str) -> Value {
    json!({
        // The durable in-terminal receipt: `systemMessage` travels through
        // Claude Code's own rendering (and the transcript), unlike the tty
        // banner, which the post-hook repaint chews. Between the two, a
        // person at the screen can always reconstruct what was asked and
        // who answered it.
        // Display copies are sanitized; `updatedInput` below is NOT — the
        // answers map must reach the tool byte-exact or the question counts
        // as unanswered.
        "systemMessage": format!("tinyCTB：已由手机作答「{}」", terminal_safe(answer)),
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "permissionDecisionReason": "Answered from Telegram",
            "updatedInput": {
                "questions": questions,
                "answers": { question_text: answer }
            }
        }
    })
}

/// Turn a recorded answer into the hook's reply. Kept in one place so the
/// polling loop and the timeout race resolve an answer identically.
/// The FINAL consumption of any authorization by a HEADLESS gate:
/// re-verifies, in one IMMEDIATE transaction, that the owning turn is
/// still `running`. `/stop` commits `stopping` and its dialog sweep
/// atomically, so whichever transaction commits second sees the other — a
/// stop that landed first turns this into a deny; one that lands after
/// has its group kill already aimed at whatever the tool starts. The
/// admission check alone was a single look at entry; a session auto-allow
/// or an already-recorded `allow` could otherwise ride past a stop that
/// committed while the gate was waiting.
fn consume_headless_authorization(conn: &rusqlite::Connection) -> Result<bool> {
    let Some(turn_id) = std::env::var(crate::claude::BRIDGE_TURN_ENV)
        .ok()
        .filter(|token| !token.is_empty())
    else {
        // No owner token: not a bridge turn; nothing to re-verify.
        return Ok(true);
    };
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let row: Option<(String, i64)> = {
        use rusqlite::OptionalExtension as _;
        tx.query_row(
            "SELECT status, cleanup_pending FROM bridge_turns WHERE turn_id = ?1",
            rusqlite::params![turn_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
    };
    tx.commit()?;
    // `running` alone is not enough: a row still in birth debt, or one
    // whose cleanup marker landed while the stopping CAS has not yet, must
    // not have tools riding through the window. The identity handshake at
    // admission pays a healthy newborn's debt BEFORE any consumption, so
    // this never blocks the ordinary path.
    Ok(matches!(row, Some((status, marker)) if status == "running" && marker == 0))
}

fn apply_decision(
    conn: &rusqlite::Connection,
    kind: GateKind,
    thread_id: &str,
    tool_name: &str,
    decision: &str,
    now: u64,
) -> Result<Value> {
    // Every allow-shaped decision for a headless turn passes the final
    // owner re-check, whatever path delivered it here (a fresh tap, a
    // pre-recorded decision, a replayed publication).
    if kind == GateKind::Headless
        && matches!(decision, "allow" | "allow_session")
        && !consume_headless_authorization(conn)?
    {
        return Ok(kind.deny(&format!(
            "this bridge turn was stopped before the authorization for {tool_name} \
             could be used, so it was not run. Do not retry; stop."
        )));
    }
    match decision {
        "allow" => Ok(kind.allow("Approved from Telegram")),
        "allow_session" => {
            set_approval_auto_allow(conn, thread_id, tool_name, now)?;
            Ok(kind.allow(&format!(
                "Approved from Telegram; {tool_name} is allowed for this session"
            )))
        }
        "deny" => Ok(kind.deny("Denied from Telegram")),
        // Unknown value: refuse to guess. What "not guessing" means differs
        // per gate — the interactive session falls back to its terminal
        // prompt, while for a headless turn an empty reply would BE the
        // guess (it executes), so only deny refuses anything there.
        _ => match kind {
            GateKind::Interactive => Ok(no_opinion()),
            GateKind::Headless => Ok(kind.deny(&format!(
                "the recorded decision {decision:?} is not one this gate recognises, \
                 so {tool_name} was not run"
            ))),
        },
    }
}

/// Fresh answer buttons for an OPEN approval, with their callback routes
/// registered. Shared by the gate's original push and by /threads reoffers:
/// the blocked hook polls the ROW, so any registered button that writes the
/// row answers it — whichever message the user happens to have in front of
/// them. One-answer-per-approval is enforced by the row, not the message.
/// Publish an approval request ATOMICALLY: the owner re-verification, the
/// approval row, its callback routes, and the outbox button commit — or
/// vanish — together. Published piecemeal, a `/stop` that landed between
/// the row and the button found nothing to withdraw yet, and the stopped
/// turn still received a live-looking button.
///
/// IMMEDIATE, so the owner check and every write serialise against the
/// stop's intent transaction: whichever commits second sees the other's
/// work in full — a stop after this commit sweeps everything published
/// here; a stop before it makes this refuse.
///
/// It is also idempotent by APPROVAL ID: the same `tool_use_id`
/// republished (an interrupted gate re-run, a redelivered hook) must not
/// reopen a decided prompt — REPLACE semantics here once reset a recorded
/// `deny` to NULL, pushed no new message (the outbox key already existed),
/// and left a stale sibling button able to flip the answer to allow. An
/// existing OPEN row keeps its routes and button untouched; an existing
/// decision is handed back to be honoured, never re-asked.
///
/// `headless` doubles as the event's blocking flag: whether silence will
/// deny is part of the request, not a footnote. `session_window` is the same
/// kind of fact for an INTERACTIVE gate: its terminal fallback may exist but
/// be invisible, so the message must not promise one. `None` = a headless
/// turn, which never probes; the field is then OMITTED rather than guessed,
/// because `headless` already says there is no terminal behind this at all.
#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_approval_request(
    conn: &rusqlite::Connection,
    chat_id: &str,
    approval_id: &str,
    thread_id: &str,
    tool_name: &str,
    summary: &str,
    headless: bool,
    session_window: Option<crate::claude::SessionWindow>,
    owning_turn: Option<&str>,
    cwd: Option<&str>,
    now: u64,
    expires_at: u64,
) -> Result<Publication> {
    use rusqlite::OptionalExtension as _;
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    if let Some(turn_id) = owning_turn {
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM bridge_turns WHERE turn_id = ?1",
                rusqlite::params![turn_id],
                |row| row.get(0),
            )
            .optional()?;
        if status.as_deref() != Some("running") {
            return Ok(Publication::OwnerNotRunning);
        }
    }
    let existing: Option<(Option<String>, i64)> = tx
        .query_row(
            "SELECT decision, expires_at FROM pending_approvals WHERE approval_id = ?1",
            rusqlite::params![approval_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((decision, expires_at)) = existing {
        return Ok(match decision {
            Some(decision) => Publication::AlreadyDecided(decision),
            // Un-decided, but only LIVE if its deadline has not passed. An
            // interrupted gate leaves its row NULL with a lapsed expires_at;
            // waiting on that row again would hold the tool a full window
            // behind buttons whose taps already report "已过期". Settle it
            // here, inside the same transaction, and let the caller resolve
            // it the way any expired row resolves.
            None if (expires_at as u64) < now => {
                // Settling and withdrawing its queued push are ONE step (the
                // shared helper): the raw UPDATE that stood here settled the
                // row but left the interrupted run's push on the retry
                // schedule, so buttons already known to be dead could still
                // ship minutes later.
                let outcome =
                    crate::state::settle_expired_and_cancel_push_inner(&tx, approval_id, now)?;
                let decision = match outcome {
                    // No answer can have landed — the row was NULL a moment
                    // ago inside this same IMMEDIATE transaction — but if
                    // one somehow did, it is the truth to hand back.
                    crate::state::SettleOutcome::Answered => {
                        crate::state::approval_decision(&tx, approval_id)?
                            .unwrap_or_else(|| "expired".to_string())
                    }
                    crate::state::SettleOutcome::Expired => "expired".to_string(),
                };
                tx.commit()?;
                return Ok(Publication::AlreadyDecided(decision));
            }
            None => Publication::AlreadyPublished,
        });
    }
    crate::state::create_pending_approval(
        &tx,
        approval_id,
        thread_id,
        tool_name,
        summary,
        headless,
        now,
        expires_at,
    )?;
    if let Some(turn_id) = owning_turn {
        crate::state::record_approval_turn_owner(&tx, approval_id, turn_id)?;
    }
    // Buttons register their callback routes as rows, which is exactly why
    // they must share this transaction.
    let buttons = approval_answer_buttons(&tx, chat_id, thread_id, approval_id, now)?;
    let mut event = json!({
        "type": "approval_request",
        "threadId": thread_id,
        "approvalId": approval_id,
        "toolName": tool_name,
        "observedAt": now,
        "eventKey": format!("approval:{approval_id}"),
        "lastPreview": summary,
        "buttons": buttons,
        "headless": headless,
        "thread": {
            "threadId": thread_id,
            "cwd": cwd,
            "project": crate::projects::derive_project_label(cwd),
            "lastPreview": summary
        }
    });
    if let Some(window) = session_window {
        event["terminalVisibility"] = json!(terminal_visibility(window));
    }
    // origin "bridge": an approval request is something the user asked for
    // by going away, and it must survive /back's away-backlog cleanup.
    enqueue_outbound_event(&tx, &event, now, "bridge")?;
    tx.commit()?;
    Ok(Publication::Published)
}

/// A gate's own reading of its session, in the vocabulary the renderer
/// speaks. Straight through — including the shrug: the probe walks /proc and
/// can fail, and "could not tell" must not be rounded to "has a window".
fn terminal_visibility(window: crate::claude::SessionWindow) -> &'static str {
    match window {
        crate::claude::SessionWindow::Background => {
            crate::telegram::render::TERMINAL_VISIBILITY_BACKGROUND
        }
        crate::claude::SessionWindow::Window => crate::telegram::render::TERMINAL_VISIBILITY_WINDOW,
        crate::claude::SessionWindow::Unverified => {
            crate::telegram::render::TERMINAL_VISIBILITY_UNVERIFIED
        }
    }
}

/// What publishing an approval request actually did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Publication {
    /// Row, owner, routes and outbox button all committed together.
    Published,
    /// The same approval id is already OPEN — its routes and button stand;
    /// nothing was touched, and the caller should simply wait on it.
    AlreadyPublished,
    /// The same approval id was already decided. The decision must be
    /// honoured, never re-asked.
    AlreadyDecided(String),
    /// The owner turn is no longer `running` — `/stop` got there first.
    /// Nothing was written.
    OwnerNotRunning,
}

pub(crate) fn approval_answer_buttons(
    conn: &rusqlite::Connection,
    chat_id: &str,
    thread_id: &str,
    approval_id: &str,
    now: u64,
) -> Result<Vec<Value>> {
    let mut buttons = Vec::new();
    for (action, label) in [
        (TelegramCallbackAction::Approve, "✅ 允许"),
        (TelegramCallbackAction::ApproveSession, "🔁 本会话都允许"),
        (TelegramCallbackAction::Deny, "❌ 拒绝"),
    ] {
        let callback_id = format!(
            "ap{}",
            generate_session_uuid()?
                .replace('-', "")
                .chars()
                .take(16)
                .collect::<String>()
        );
        insert_telegram_callback_route(
            conn,
            &TelegramCallbackRoute {
                callback_id: callback_id.clone(),
                chat_id: chat_id.to_string(),
                message_id: None,
                thread_id: thread_id.to_string(),
                action,
                approval_id: Some(approval_id.to_string()),
                question_id: None,
                answer: None,
            },
            now,
        )?;
        buttons
            .push(json!({ "text": label, "callbackId": callback_id, "action": action.as_str() }));
    }
    Ok(buttons)
}

/// Fresh option buttons for an OPEN question (single-select only — a
/// multi-select tap would submit one choice and drop the rest). Same shared
/// contract as `approval_answer_buttons`.
pub(crate) fn question_answer_buttons(
    conn: &rusqlite::Connection,
    chat_id: &str,
    thread_id: &str,
    question_id: &str,
    options: &[String],
    now: u64,
) -> Result<Vec<Value>> {
    let mut buttons = Vec::new();
    for (index, label) in options.iter().enumerate().take(8) {
        let callback_id = format!(
            "qa{}",
            generate_session_uuid()?
                .replace('-', "")
                .chars()
                .take(16)
                .collect::<String>()
        );
        insert_telegram_callback_route(
            conn,
            &TelegramCallbackRoute {
                callback_id: callback_id.clone(),
                chat_id: chat_id.to_string(),
                message_id: None,
                thread_id: thread_id.to_string(),
                action: TelegramCallbackAction::AnswerQuestion,
                approval_id: None,
                question_id: Some(question_id.to_string()),
                answer: Some(label.clone()),
            },
            now,
        )?;
        buttons.push(json!({
            "text": option_button_text(index, label, false),
            "callbackId": callback_id,
            "action": TelegramCallbackAction::AnswerQuestion.as_str(),
            "answer": label
        }));
    }
    Ok(buttons)
}

/// A single-select option button: a coloured dot and the letter (`🔴A 猫`),
/// or — once chosen on the phone (v0.2.21) — a tick in the dot's place
/// (`✅A 猫`), so the message itself shows what was picked.
pub(crate) fn option_button_text(index: usize, label: &str, chosen: bool) -> String {
    // Colour makes a row read as a button; the letter makes options
    // distinguishable at a glance (and is what a text reply can name).
    // Unicode has no full A–Z coloured-letter set — 🅰️🅱️ stop at B and
    // regional indicators (🇦🇧🇨) render flat on some clients — so a
    // saturated dot supplies the colour and the letter follows it.
    const MARKERS: [&str; 8] = ["🔴", "🟠", "🟡", "🟢", "🔵", "🟣", "🟤", "⚫"];
    let marker = if chosen {
        "✅"
    } else {
        MARKERS[index.min(MARKERS.len() - 1)]
    };
    let letter = (b'A' + index as u8) as char;
    format!("{marker}{letter} {}", truncate_tool_detail(label))
}

/// Can a Telegram poll carry these options (2–10 of them)? (v0.2.21)
pub(crate) fn poll_fits(options: &[String]) -> bool {
    (2..=10).contains(&options.len())
}

/// A checkbox button's label (v0.2.20): `⬜ A 奶酪` / `✅ A 奶酪`. Shared by
/// the first push and every later redraw of the keyboard.
pub(crate) fn checkbox_text(index: usize, label: &str, checked: bool) -> String {
    let letter = (b'A' + index as u8) as char;
    let mark = if checked { "✅" } else { "⬜" };
    format!("{mark} {letter} {}", truncate_tool_detail(label))
}

/// The submit button under a multi-select question's checkboxes.
pub(crate) const CHECKBOX_SUBMIT_TEXT: &str = "📨 提交这题";

/// A multi-select question's phone keyboard (v0.2.20): one checkbox per
/// option (tap to tick / untick — the message redraws itself) and a submit
/// button under them. The routes are never consumed by a tick.
pub(crate) fn checkbox_buttons(
    conn: &rusqlite::Connection,
    chat_id: &str,
    thread_id: &str,
    question_id: &str,
    options: &[String],
    now: u64,
) -> Result<Vec<Value>> {
    let new_id = |prefix: &str| -> Result<String> {
        Ok(format!(
            "{prefix}{}",
            generate_session_uuid()?
                .replace('-', "")
                .chars()
                .take(16)
                .collect::<String>()
        ))
    };
    let mut buttons = Vec::new();
    for (index, label) in options.iter().enumerate().take(8) {
        let callback_id = new_id("qt")?;
        insert_telegram_callback_route(
            conn,
            &TelegramCallbackRoute {
                callback_id: callback_id.clone(),
                chat_id: chat_id.to_string(),
                message_id: None,
                thread_id: thread_id.to_string(),
                action: TelegramCallbackAction::ToggleOption,
                approval_id: None,
                question_id: Some(question_id.to_string()),
                answer: Some(label.clone()),
            },
            now,
        )?;
        buttons.push(json!({
            "text": checkbox_text(index, label, false),
            "callbackId": callback_id,
            "action": TelegramCallbackAction::ToggleOption.as_str(),
            "answer": label
        }));
    }
    let callback_id = new_id("qc")?;
    insert_telegram_callback_route(
        conn,
        &TelegramCallbackRoute {
            callback_id: callback_id.clone(),
            chat_id: chat_id.to_string(),
            message_id: None,
            thread_id: thread_id.to_string(),
            action: TelegramCallbackAction::SubmitChecked,
            approval_id: None,
            question_id: Some(question_id.to_string()),
            answer: None,
        },
        now,
    )?;
    buttons.push(json!({
        "text": CHECKBOX_SUBMIT_TEXT,
        "callbackId": callback_id,
        "action": TelegramCallbackAction::SubmitChecked.as_str()
    }));
    Ok(buttons)
}

/// The question message's body. When the options ARE the buttons, listing
/// them in the body too makes the buttons read as a duplicate block of
/// text — only the no-button paths (multi-select) spell the options out.
pub(crate) fn question_body(question: &str, options: &[String], multi_select: bool) -> String {
    if multi_select && !options.is_empty() {
        let listed = options
            .iter()
            .enumerate()
            .map(|(index, label)| format!("{}. {label}", (b'A' + index as u8) as char))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{question}\n\n{listed}\n\n（多选）回复本消息，逗号分隔，例如 A,C")
    } else {
        question.to_string()
    }
}

/// One line describing what is about to happen, so the Telegram message shows
/// the actual command or file rather than just a tool name.
pub(crate) fn tool_call_summary(tool_name: &str, tool_input: Option<&Value>) -> String {
    let Some(input) = tool_input else {
        return tool_name.to_string();
    };
    let detail = match tool_name {
        "Bash" => input
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_string),
        "Write" | "Edit" | "NotebookEdit" | "Read" => input
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::to_string),
        "WebFetch" => input.get("url").and_then(Value::as_str).map(str::to_string),
        _ => serde_json::to_string(input)
            .ok()
            .filter(|raw| raw != "{}" && raw != "null"),
    };
    match detail {
        Some(detail) if !detail.trim().is_empty() => {
            format!("{tool_name}: {}", truncate_tool_detail(detail.trim()))
        }
        _ => tool_name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The final consumption of an allow re-checks the owner: the SAME
    /// recorded decision that was honoured while the turn ran must turn
    /// into a deny once `/stop` has committed — a session grant or a
    /// pre-recorded allow must not ride past the stop.
    #[test]
    fn an_allow_is_not_consumable_after_the_stop_committed() {
        let _guard = crate::state::test_env_lock();
        let conn = crate::state::create_state_db_in_memory().expect("db");
        crate::state::register_bridge_turn(
            &conn,
            "turn-g",
            "sess-g",
            "/tmp/t.log",
            Some(4_500),
            None,
            None,
            Some(4_500),
            None,
            None,
            1000,
        )
        .expect("register");
        let _token = crate::state::EnvVarGuard::set(crate::claude::BRIDGE_TURN_ENV, "turn-g");

        let allowed = apply_decision(&conn, GateKind::Headless, "sess-g", "Bash", "allow", 2000)
            .expect("apply");
        assert_eq!(
            allowed["hookSpecificOutput"]["permissionDecision"], "allow",
            "while the turn runs, the allow is honoured: {allowed}"
        );

        crate::state::mark_bridge_turn_stopping(&conn, "turn-g", 3000).expect("stop");
        let denied = apply_decision(&conn, GateKind::Headless, "sess-g", "Bash", "allow", 4000)
            .expect("apply");
        assert_eq!(
            denied["hookSpecificOutput"]["permissionDecision"], "deny",
            "after the stop committed, the same allow must deny: {denied}"
        );
        let session = apply_decision(
            &conn,
            GateKind::Headless,
            "sess-g",
            "Bash",
            "allow_session",
            5000,
        )
        .expect("apply");
        assert_eq!(
            session["hookSpecificOutput"]["permissionDecision"], "deny",
            "a session grant must not ride past the stop either: {session}"
        );
    }

    /// The consumption predicate demands a PAID debt, not just `running`:
    /// an unresolved birth-debt row must not have tools riding through,
    /// and the handshake — which pays the debt — is what re-opens the way.
    #[test]
    fn an_allow_waits_for_the_identity_debt() {
        let _guard = crate::state::test_env_lock();
        let conn = crate::state::create_state_db_in_memory().expect("db");
        crate::state::register_bridge_turn(
            &conn,
            "turn-d",
            "sess-d",
            "/tmp/t.log",
            None,
            None,
            None,
            None,
            None,
            None,
            1000,
        )
        .expect("register");
        let _token = crate::state::EnvVarGuard::set(crate::claude::BRIDGE_TURN_ENV, "turn-d");

        let denied = apply_decision(&conn, GateKind::Headless, "sess-d", "Bash", "allow", 2000)
            .expect("apply");
        assert_eq!(
            denied["hookSpecificOutput"]["permissionDecision"], "deny",
            "an unpaid birth debt must not be ridden through: {denied}"
        );

        crate::state::record_bridge_turn_spawn(
            &conn,
            "turn-d",
            Some(4_600),
            None,
            None,
            Some(4_600),
            Some("777"),
            Some("boot-y"),
        )
        .expect("identity write");
        let allowed = apply_decision(&conn, GateKind::Headless, "sess-d", "Bash", "allow", 3000)
            .expect("apply");
        assert_eq!(
            allowed["hookSpecificOutput"]["permissionDecision"], "allow",
            "the identity write pays the debt and re-opens the way: {allowed}"
        );
    }
    use crate::config::{ClaudeConfig, DaemonConfig, TelegramConfig};
    use crate::state::{record_approval_decision, write_away_marker_for_test};
    use std::fs;
    use std::path::PathBuf;

    struct GateEnv {
        root: PathBuf,
        /// Held, not read: dropping these restores the environment.
        #[allow(dead_code)]
        env: Vec<crate::state::EnvVarGuard>,
    }

    impl GateEnv {
        fn new(name: &str, away: bool, timeout_seconds: u64) -> Self {
            Self::with_tools(name, away, timeout_seconds, Vec::new())
        }

        fn with_tools(
            name: &str,
            away: bool,
            timeout_seconds: u64,
            approval_tools: Vec<String>,
        ) -> Self {
            let root =
                std::env::temp_dir().join(format!("tinyctb-gate-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("gate dir");
            // EVERY environment variable this fixture touches is held by a
            // guard, so a panicking assertion cannot leak one into the next
            // test — the manual save/restore this replaced only covered the
            // state dir, and the seams it merely cleared were left cleared.
            let env = vec![
                crate::state::EnvVarGuard::set("TINYCTB_STATE_DIR", &root),
                // A leftover turn token from a previous test would make this
                // one look like a bridge process; every test starts tokenless.
                crate::state::EnvVarGuard::clear(crate::claude::BRIDGE_TURN_ENV),
                // The window probe is PINNED, never left to the host: a test
                // process inherits the developer's own CLAUDE_CODE_MESSAGING_
                // SOCKET, so an unset seam reads whatever session happens to
                // be running the suite — "window" on my machine, "unverified"
                // in a clean CI shell. Every gate test starts as a session
                // that HAS a terminal window, and says so explicitly.
                crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_WINDOWLESS", "0"),
                // And without a fake session tty: banner painting is opt-in
                // per test, and a leftover path would spray banners into a
                // dead temp file (or worse, a reused one another test
                // asserts on).
                crate::state::EnvVarGuard::clear("TINYCTB_TEST_SESSION_TTY"),
                // No known pts by default: since v0.2.27 a Window session
                // with its pts RELEASES every question to its terminal, so the
                // held-path tests run as a session whose pts is unknown;
                // tests of the release set the seam themselves.
                crate::state::EnvVarGuard::clear("TINYCTB_TEST_SESSION_TERMINAL"),
            ];
            crate::config::write_daemon_config(&DaemonConfig {
                version: 1,
                bridge_command: "tinyctb".to_string(),
                events: crate::DEFAULT_NOTIFICATION_EVENTS.to_string(),
                telegram: Some(TelegramConfig {
                    bot_token: "123:secret".to_string(),
                    chat_id: "456".to_string(),
                    allowed_user_id: None,
                }),
                claude: Some(ClaudeConfig {
                    approval_timeout_seconds: timeout_seconds,
                    approval_tools,
                    ..ClaudeConfig::default()
                }),
                projects: Vec::new(),
            })
            .expect("config");
            write_away_marker_for_test(away).expect("away marker");
            Self { root, env }
        }
    }

    impl Drop for GateEnv {
        fn drop(&mut self) {
            // `env` restores itself; only the directory needs sweeping.
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn gate(payload: Value) -> Value {
        let mut reader = std::io::Cursor::new(payload.to_string());
        run_approval_gate(&mut reader, 1000).expect("gate")
    }

    /// `gate`, but a hang is a clean FAILED instead of a wedged suite. Used
    /// by the renewal tests, whose revert-verification mutations can turn
    /// the renewal loop into an infinite spin — measured 2026-08-27: one
    /// such mutation held three overlapping verification runs and a full
    /// suite hostage for hours. The spinning thread is leaked on timeout;
    /// libtest's process exit sweeps it.
    fn gate_with_timeout(payload: Value, limit: Duration) -> Value {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(gate(payload));
        });
        rx.recv_timeout(limit)
            .expect("the gate must return within the harness limit, not spin")
    }

    /// The real `PermissionRequest` input shape: no `tool_use_id` (that is a
    /// PreToolUse field), and it carries permission suggestions instead.
    fn bash_payload() -> Value {
        json!({
            "hook_event_name": "PermissionRequest",
            "session_id": "sess-gate",
            "transcript_path": "/home/user/.claude/projects/x/sess-gate.jsonl",
            "tool_name": "Bash",
            "permission_mode": "default",
            "cwd": "/home/user/project",
            "tool_input": { "command": "rm -rf build/" },
            "permission_suggestions": []
        })
    }

    #[test]
    fn gate_stays_out_of_the_way_when_not_away() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("not-away", false, 5);
        assert_eq!(gate(bash_payload()), json!({}), "no opinion while present");
    }

    #[test]
    fn gate_skips_bridge_initiated_turns() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("bypass", true, 5);
        let mut payload = bash_payload();
        payload["permission_mode"] = json!("bypassPermissions");
        assert_eq!(
            gate(payload),
            json!({}),
            "a Telegram-started turn must not block on its own approval"
        );
    }

    /// AskUserQuestion must never reach the approval path: the question gate
    /// already pushes the CHOICES, so a second "allow AskUserQuestion?" message
    /// is redundant and stale by the time the choice is tapped (116 such rows
    /// measured 2026-09-11). Even with away ON — where every other gated tool
    /// WOULD be pushed — it is allowed immediately and creates no approval.
    #[test]
    fn ask_user_question_is_allowed_without_a_permission_push() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("askq", true, 5);
        let mut payload = bash_payload();
        payload["tool_name"] = json!("AskUserQuestion");
        payload["tool_input"] = json!({ "questions": [] });

        let started = std::time::Instant::now();
        let out = gate(payload);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must be immediate, never a held approval"
        );
        assert_eq!(
            out["hookSpecificOutput"]["decision"]["behavior"],
            json!("allow"),
            "{out}"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let approvals: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(
            approvals, 0,
            "no permission request may be pushed for AskUserQuestion"
        );
    }

    /// With an explicit narrowing list, a tool outside it must be waved
    /// through IMMEDIATELY — not merely end up returning `{}` after sitting
    /// out the whole approval timeout, which looks identical from the
    /// return value alone.
    #[test]
    fn gate_ignores_tools_outside_the_configured_list() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::with_tools("ungated-tool", true, 30, vec!["Bash".to_string()]);
        let mut payload = bash_payload();
        payload["tool_name"] = json!("Read");

        let started = std::time::Instant::now();
        assert_eq!(gate(payload), json!({}));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a narrowed-out tool must not wait for an answer"
        );

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let approvals: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(approvals, 0, "and must not create an approval");
        assert_eq!(
            crate::state::pending_outbound_count(&conn).expect("pending"),
            0,
            "nor push anything to Telegram"
        );
    }

    fn headless_gate(payload: Value) -> Value {
        let mut reader = std::io::Cursor::new(payload.to_string());
        run_headless_approval_gate(&mut reader, 1000)
    }

    /// The real `PreToolUse` shape, copied from a payload captured off a live
    /// `claude -p` run (docs/approvals.md records the experiment).
    fn headless_payload() -> Value {
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "sess-headless",
            "transcript_path": "/home/user/.claude/projects/x/sess-headless.jsonl",
            "tool_name": "Bash",
            "tool_use_id": "toolu_headless_1",
            "permission_mode": "bypassPermissions",
            "cwd": "/home/user/project",
            "prompt_id": "p1",
            "tool_input": { "command": "rm -rf build/" }
        })
    }

    /// Register the turn AND assume its identity: the env token is what the
    /// gate trusts first, the row is what it verifies second.
    fn enter_bridge_turn(conn: &rusqlite::Connection, thread_id: &str) {
        register_turn_for(conn, thread_id);
        std::env::set_var(crate::claude::BRIDGE_TURN_ENV, "turn-1");
    }

    fn register_turn_for(conn: &rusqlite::Connection, thread_id: &str) {
        // With a pid: this helper models an ESTABLISHED running turn, whose
        // identity write (or cgroup binding) already paid the birth debt —
        // a debtor row is deliberately denied consumption, and has its own
        // tests.
        crate::state::register_bridge_turn(
            conn,
            "turn-1",
            thread_id,
            "/tmp/turn.log",
            Some(4_700),
            None,
            None,
            Some(4_700),
            None,
            None,
            900,
        )
        .expect("register bridge turn");
    }

    /// The safety rule that had no owner until now. An interactive gate can
    /// answer "no opinion" and let the terminal dialog handle it; a headless
    /// turn has no terminal, runs under `bypassPermissions`, and would take
    /// "no opinion" as permission to proceed. So silence must deny.
    #[test]
    fn headless_gate_denies_when_nobody_answers() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-timeout", true, 5); // clamped minimum
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);

        let started = std::time::Instant::now();
        let result = headless_gate(headless_payload());
        assert!(
            started.elapsed() >= Duration::from_secs(4),
            "the gate must actually wait for an answer"
        );
        let out = &result["hookSpecificOutput"];
        assert_eq!(out["hookEventName"], "PreToolUse", "{result}");
        assert_eq!(out["permissionDecision"], "deny", "{result}");
        assert!(
            out["permissionDecisionReason"]
                .as_str()
                .expect("reason")
                .contains("not run"),
            "the model must be told the call did not happen: {result}"
        );

        // And the request that went out says silence will stop the task, so
        // ignoring it is an informed choice.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let payload_json: String = conn
            .query_row("SELECT payload_json FROM outbound_events", [], |row| {
                row.get(0)
            })
            .expect("outbound row");
        let event: Value = serde_json::from_str(&payload_json).expect("json");
        assert_eq!(event["headless"], true, "{event}");
        assert!(payload_json.contains("rm -rf build/"), "{payload_json}");
    }

    /// The same `bypassPermissions` payload from a session the USER started
    /// (`--dangerously-skip-permissions` in a terminal) is not a bridge turn.
    /// The gate must step aside IMMEDIATELY — no approval row, no Telegram
    /// push, no wait. The old shape of this bug: the gate created an approval
    /// first and checked membership last, so a terminal bypass session got a
    /// Telegram request promising a fallback dialog that bypass mode does not
    /// have, and sat out the full timeout.
    #[test]
    fn headless_gate_leaves_an_unregistered_session_its_terminal() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-unregistered", true, 30);
        let started = std::time::Instant::now();
        let result = headless_gate(headless_payload());
        assert_eq!(
            result,
            json!({}),
            "no bridge turn behind it: do not deny on the user's behalf"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "and do not make the user's own session wait"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let approvals: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(approvals, 0, "no approval may be created before admission");
        assert_eq!(
            crate::state::pending_outbound_count(&conn).expect("pending"),
            0,
            "and nothing may be pushed to Telegram"
        );
    }

    /// A token whose turn the daemon has already settled (timed out and
    /// killed, say) marks a straggler process. Its calls get an immediate
    /// deny — not a fresh approval with buttons pointing at a closed window,
    /// and certainly not a pass.
    #[test]
    fn headless_gate_denies_stragglers_of_a_settled_turn() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-straggler", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        crate::state::mark_bridge_turn_finished(&conn, "turn-1", "expired", 950).expect("settle");
        drop(conn);

        let started = std::time::Instant::now();
        let result = headless_gate(headless_payload());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a straggler must be refused immediately, not offered an approval"
        );
        let out = &result["hookSpecificOutput"];
        assert_eq!(out["permissionDecision"], "deny", "{result}");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let approvals: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(approvals, 0, "no approval row for a closed window");
    }

    /// The first admission layer must not be the database. A user's own
    /// bypass-mode terminal session (no turn token) has to sail through even
    /// when tinyctb's state directory is a smoking crater — if admission
    /// opened SQLite first, that breakage would surface as fail-closed
    /// denials inside sessions the bridge does not own.
    #[test]
    fn headless_gate_spares_tokenless_sessions_even_with_broken_state() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-broken-state", true, 30);
        // Point the state dir at a regular FILE: any database open under it
        // fails. The away marker is unreadable too, which must not matter —
        // the headless gate does not consult away at all.
        let blocker =
            std::env::temp_dir().join(format!("tinyctb-state-blocker-{}", std::process::id()));
        fs::write(&blocker, "not a directory").expect("blocker file");
        std::env::set_var("TINYCTB_STATE_DIR", &blocker);

        let result = headless_gate(headless_payload());
        let _ = fs::remove_file(&blocker);
        assert_eq!(
            result,
            json!({}),
            "a tokenless session must never see the bridge's own failures"
        );
    }

    /// An unknown persisted decision must not become execution. For the
    /// interactive gate "refuse to guess" falls back to the terminal prompt;
    /// for a headless turn the empty object IS the guess, so only deny works.
    #[test]
    fn unknown_decision_resolves_per_gate() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("unknown-decision", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let interactive = apply_decision(
            &conn,
            GateKind::Interactive,
            "sess",
            "Bash",
            "garbled",
            1000,
        )
        .expect("interactive");
        assert_eq!(interactive, json!({}), "terminal prompt catches it");
        let headless = apply_decision(&conn, GateKind::Headless, "sess", "Bash", "garbled", 1000)
            .expect("headless");
        assert_eq!(
            headless["hookSpecificOutput"]["permissionDecision"], "deny",
            "nothing catches it downstream: {headless}"
        );
    }

    /// Away gates the interactive side only. Telegram starts headless turns
    /// with away off too (`/new`, a Reply sent while at the keyboard), and
    /// those turns have no terminal regardless of where the user sits — with
    /// an away check in front, every such turn would run its gated calls
    /// unchecked. This is the regression test for exactly that bug.
    #[test]
    fn headless_gate_engages_with_away_off() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-away-off", false, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(approval_id) = conn.query_row(
                    "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    record_approval_decision(&conn, &approval_id, "allow", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("approval row never appeared — the gate did not engage");
        });
        let result = headless_gate(headless_payload());
        handle.join().expect("answering thread");
        assert_eq!(
            result["hookSpecificOutput"]["permissionDecision"], "allow",
            "{result}"
        );
    }

    /// Once a running bridge turn is established, an internal error must
    /// DENY, not fall through: under `bypassPermissions` an empty reply is
    /// execution, and "the config was unreadable" is not an approval.
    #[test]
    fn headless_gate_fails_closed_when_config_is_unreadable() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-bad-config", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);
        let config_path = crate::config::daemon_config_path().expect("config path");
        fs::write(&config_path, "{ not json").expect("corrupt config");

        let started = std::time::Instant::now();
        let result = headless_gate(headless_payload());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "failing closed must not wait for anything"
        );
        let out = &result["hookSpecificOutput"];
        assert_eq!(out["permissionDecision"], "deny", "{result}");
        assert!(
            out["permissionDecisionReason"]
                .as_str()
                .expect("reason")
                .contains("blocked"),
            "the reason must say the call was blocked, with the error: {result}"
        );
    }

    /// `PreToolUse` fires for every tool call, so the tool filter is the only
    /// thing keeping this gate off the hot path. A read must be waved through
    /// IMMEDIATELY — not after sitting out the timeout, which would look the
    /// same from the return value alone.
    #[test]
    fn headless_gate_does_not_touch_read_only_tools() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-read", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);
        let mut payload = headless_payload();
        payload["tool_name"] = json!("Read");
        payload["tool_input"] = json!({ "file_path": "/home/user/project/src/main.rs" });

        let started = std::time::Instant::now();
        assert_eq!(headless_gate(payload), json!({}));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "an ungated tool must not wait for an answer"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let approvals: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(approvals, 0, "and must not create an approval");
        assert_eq!(
            crate::state::pending_outbound_count(&conn).expect("pending"),
            0,
            "nor push anything to Telegram"
        );
    }

    /// A tap answers in the PreToolUse contract, not the PermissionRequest
    /// one. The two shapes are different objects, and returning the wrong one
    /// would be read as "no opinion" — which for a headless turn means the
    /// call runs despite the user having denied it.
    #[test]
    fn headless_gate_answers_in_the_pretooluse_contract() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-answered", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(approval_id) = conn.query_row(
                    "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    record_approval_decision(&conn, &approval_id, "deny", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("approval row never appeared");
        });
        let result = headless_gate(headless_payload());
        handle.join().expect("answering thread");

        let out = &result["hookSpecificOutput"];
        assert_eq!(out["hookEventName"], "PreToolUse", "{result}");
        assert_eq!(out["permissionDecision"], "deny", "{result}");
        assert!(
            out.get("decision").is_none(),
            "the PermissionRequest shape must not leak into a PreToolUse reply: {result}"
        );
    }

    /// The two gates partition tool calls on `bypassPermissions` alone. If
    /// both engaged for the same call the user would get two Telegram
    /// requests for it; if neither did, it would run unchecked.
    #[test]
    fn the_two_gates_do_not_overlap() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("gate-split", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);

        // A normal interactive call is not the headless gate's business.
        let mut interactive = headless_payload();
        interactive["permission_mode"] = json!("default");
        let started = std::time::Instant::now();
        assert_eq!(headless_gate(interactive), json!({}));
        // A bypassing call is not the interactive gate's business (covered by
        // `gate_skips_bridge_initiated_turns`, asserted here as the other half
        // of the same partition).
        let mut bypassing = bash_payload();
        bypassing["permission_mode"] = json!("bypassPermissions");
        assert_eq!(gate(bypassing), json!({}));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "both must decline immediately, not after a timeout"
        );
    }

    /// The away-mode prompt coaching: silent at the keyboard, tool-pushing
    /// for interactive sessions, options-at-the-end for headless turns
    /// (which have no AskUserQuestion tool at all).
    #[test]
    fn prompt_context_matches_where_the_user_is() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("prompt-context", false, 30);
        let run = || {
            let mut reader = std::io::Cursor::new(r#"{"hook_event_name":"UserPromptSubmit"}"#);
            run_prompt_context(&mut reader)
        };

        // At the keyboard: no injection at all.
        assert_eq!(run(), json!({}), "away off must cost nothing");

        // Away, interactive: push the tool.
        write_away_marker_for_test(true).expect("away on");
        let value = run();
        let context = value
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .expect("context");
        assert!(context.contains("AskUserQuestion"), "{context}");
        assert!(context.contains("必须调用"), "{context}");
        assert_eq!(
            value.pointer("/hookSpecificOutput/hookEventName"),
            Some(&json!("UserPromptSubmit"))
        );

        // Away, headless turn: the tool does not exist there — options at
        // the end instead.
        std::env::set_var(crate::claude::BRIDGE_TURN_ENV, "turn-x");
        let value = run();
        std::env::remove_var(crate::claude::BRIDGE_TURN_ENV);
        let context = value
            .pointer("/hookSpecificOutput/additionalContext")
            .and_then(Value::as_str)
            .expect("context");
        assert!(context.contains("没有 AskUserQuestion"), "{context}");
        assert!(context.contains("列出编号选项"), "{context}");
    }

    /// The user's law (2026-08-27): while away is on, keyboard activity
    /// decides NOTHING — the buttons stay live and the first answer wins.
    /// The old design handed the prompt to the terminal within a poll tick
    /// of a keystroke, and pressing Yes on one dialog was itself the
    /// keystroke that killed the next approval's buttons. This test writes
    /// the REAL activity file — fresh at gate start and refreshed mid-wait —
    /// and the phone tap must still be the answer that lands.
    #[test]
    fn keystrokes_never_take_the_buttons_away() {
        let _guard = crate::state::test_env_lock();
        let env = GateEnv::new("present-user", true, 30);
        let activity = env.root.join(crate::daemon::INPUT_ACTIVITY_FILE);
        let stamp = |path: &std::path::Path| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_millis() as u64;
            fs::write(path, json!({ "lastInputAtMs": now }).to_string()).expect("stamp");
        };
        stamp(&activity);

        let tapper = {
            let activity = activity.clone();
            std::thread::spawn(move || {
                let conn = create_state_db(&state_db_path().expect("path")).expect("db");
                let deadline = std::time::Instant::now() + Duration::from_secs(20);
                loop {
                    // Typing continues the whole time the gate waits.
                    stamp(&activity);
                    if let Ok(id) = conn.query_row(
                        "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                        [],
                        |row| row.get::<_, String>(0),
                    ) {
                        // Hold the buttons through a few more keystrokes
                        // before tapping — under the old design they would
                        // already be dead by now.
                        std::thread::sleep(Duration::from_millis(1500));
                        stamp(&activity);
                        crate::state::record_approval_decision(&conn, &id, "allow", 2000)
                            .expect("tap");
                        return;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "approval row never appeared"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            })
        };
        let result = gate(bash_payload());
        tapper.join().expect("tapper");
        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "the tap must decide it — keystrokes are not a declaration: {result}"
        );
    }

    /// A tap landing while the transcript also moves on must still decide
    /// the call. This exercises the ordinary decision poll (the tap is seen
    /// first); the settle-vs-tap contract on the evidence path itself is
    /// pinned at the state layer by
    /// `settling_honours_a_tap_and_only_withdraws_withdrawable_pushes`.
    #[test]
    fn a_tap_during_the_wait_decides_even_as_the_transcript_moves_on() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("tap-wins-race", true, 120);
        let transcript =
            std::env::temp_dir().join(format!("tinyctb-tap-race-{}.jsonl", std::process::id()));
        // Real shape at gate time: the transcript already ends with the
        // assistant record carrying THIS tool_use. Seeding only a user line
        // made the test easier than production, where the boundary always
        // has an assistant record immediately behind it.
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                json!({"type": "user", "message": {"role": "user", "content": "go"}}),
                json!({"type": "assistant", "timestamp": "1970-01-01T00:00:01.000Z",
                       "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_probe", "name": "Bash",
                     "input": {"command": "rm -rf build/"}}
                ]}})
            ),
        )
        .expect("seed transcript");
        let mut payload = bash_payload();
        payload["transcript_path"] = json!(transcript.display().to_string());

        let writer = {
            let transcript = transcript.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1200));
                // The tap lands FIRST...
                let conn = create_state_db(&state_db_path().expect("path")).expect("db");
                let id: String = conn
                    .query_row("SELECT approval_id FROM pending_approvals", [], |row| {
                        row.get(0)
                    })
                    .expect("approval row");
                crate::state::record_approval_decision(&conn, &id, "allow", 2000).expect("tap");
                // ...and only then does the transcript move on.
                use std::io::Write as _;
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&transcript)
                    .expect("append");
                writeln!(
                    file,
                    "{}",
                    json!({"type": "assistant", "message": {"role": "assistant",
                            "content": [{"type": "text", "text": "moved on"}]}})
                )
                .expect("write");
            })
        };
        let mut reader = std::io::Cursor::new(payload.to_string());
        let result = run_approval_gate(&mut reader, 1000).expect("gate");
        writer.join().expect("writer");
        let _ = fs::remove_file(&transcript);

        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "the tap the user already saw accepted must be what the hook returns: {result}"
        );
    }

    /// Regression for the 2026-08-27 production bug: an active interactive
    /// session keeps writing main-chain assistant records (it is talking to
    /// its user while a background tool's approval waits). The removed
    /// transcript-`decided_elsewhere` heuristic read that growth as "the
    /// call was decided" and settled the approval to `expired` within
    /// seconds — killing the phone buttons before the user ever saw them
    /// (measured: a 1-hour window closed at 6 seconds). The gate must ignore
    /// transcript movement entirely: away on means the buttons stay live
    /// until a real answer or `/back`.
    #[test]
    fn transcript_growth_does_not_close_a_waiting_approval() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("transcript-growth", true, 30);
        let transcript =
            std::env::temp_dir().join(format!("tinyctb-growth-{}.jsonl", std::process::id()));
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                json!({"type": "user", "message": {"role": "user", "content": "go"}}),
                json!({"type": "assistant", "timestamp": "1970-01-01T00:00:01.000Z",
                       "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_probe", "name": "Bash",
                     "input": {"command": "rm -rf build/"}}
                ]}})
            ),
        )
        .expect("seed transcript");
        let mut payload = bash_payload();
        payload["transcript_path"] = json!(transcript.display().to_string());

        let driver = {
            let transcript = transcript.clone();
            std::thread::spawn(move || {
                use std::io::Write as _;
                // The session keeps talking: main-chain assistant records
                // land past the approval boundary, again and again.
                for i in 0..8 {
                    std::thread::sleep(Duration::from_millis(400));
                    let mut file = fs::OpenOptions::new()
                        .append(true)
                        .open(&transcript)
                        .expect("append");
                    writeln!(
                        file,
                        "{}",
                        json!({"type": "assistant", "message": {"role": "assistant",
                                "content": [{"type": "text", "text": format!("chatter {i}")}]}})
                    )
                    .expect("write");
                    // A tool_result for a DIFFERENT call must be as inert as
                    // chatter: only THIS call's result may fold the gate.
                    writeln!(
                        file,
                        "{}",
                        json!({"type": "user", "message": {"role": "user",
                                "content": [{"type": "tool_result",
                                             "tool_use_id": format!("toolu_other_{i}"),
                                             "content": "done"}]}})
                    )
                    .expect("write");
                }
                // The buttons must STILL be live after all that growth — a
                // premature close would have settled the row to `expired`.
                let conn = create_state_db(&state_db_path().expect("path")).expect("db");
                let live: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM pending_approvals WHERE decision IS NULL",
                        [],
                        |row| row.get(0),
                    )
                    .expect("query");
                assert_eq!(
                    live, 1,
                    "the approval row must still be un-decided (live buttons) despite \
                     transcript growth"
                );
                // Only now does the real answer arrive — from the phone.
                let id: String = conn
                    .query_row(
                        "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                        [],
                        |row| row.get(0),
                    )
                    .expect("live approval row");
                crate::state::record_approval_decision(&conn, &id, "allow", 9000).expect("tap");
            })
        };
        let mut reader = std::io::Cursor::new(payload.to_string());
        let result = run_approval_gate(&mut reader, 1000).expect("gate");
        driver.join().expect("driver");
        let _ = fs::remove_file(&transcript);

        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "transcript growth must not close the gate; only the tap decides: {result}"
        );
    }

    /// A RECENT but already-COMPLETED identical call in the seed must not
    /// fold a fresh gate: the reviewer's repro was a call finishing well
    /// inside the ±120s window (here stamped 300-500ms before the gate)
    /// while the current call's PermissionRequest starts before its own
    /// tool_use flushes. The seed must bind only PENDING candidates, so the
    /// gate stays live and the phone tap remains the decider.
    #[test]
    fn a_recent_completed_call_in_the_seed_does_not_fold_a_fresh_gate() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("seed-completed", true, 120);
        let transcript = std::env::temp_dir().join(format!(
            "tinyctb-seed-completed-{}.jsonl",
            std::process::id()
        ));
        // 30 "seconds" before the gate's now=1000ms — within the ±120s
        // window, so only the pending-only rule keeps it from binding.
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                json!({"type": "assistant", "timestamp": "1970-01-01T00:00:00.500Z",
                       "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_old", "name": "Bash",
                     "input": {"command": "rm -rf build/"}}
                ]}}),
                json!({"type": "user", "timestamp": "1970-01-01T00:00:00.700Z",
                       "message": {"role": "user",
                        "content": [{"type": "tool_result",
                                     "tool_use_id": "toolu_old",
                                     "content": "done earlier"}]}})
            ),
        )
        .expect("seed transcript");
        let mut payload = bash_payload();
        payload["transcript_path"] = json!(transcript.display().to_string());

        let tapper = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            loop {
                // The row must still be LIVE well past the first poll — an
                // early fold would have settled it to expired already.
                std::thread::sleep(Duration::from_millis(100));
                if let Ok(id) = conn.query_row(
                    "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) {
                    std::thread::sleep(Duration::from_millis(2500));
                    match record_approval_decision(&conn, &id, "allow", 9000).expect("tap") {
                        crate::state::ApprovalAnswer::Recorded => return,
                        other => panic!(
                            "the old call's result must not have settled the fresh gate: {other:?}"
                        ),
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "approval row never appeared"
                );
            }
        });
        let result = gate_with_timeout(payload, Duration::from_secs(60));
        tapper.join().expect("tapper");
        let _ = fs::remove_file(&transcript);
        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "the phone tap must decide it; a 30s-old identical call must not: {result}"
        );
    }

    /// Several PENDING matching candidates in the seed: the NEWEST is the
    /// bound one. The older sibling's result must not fold the gate; the
    /// newest's must.
    #[test]
    fn the_newest_of_several_pending_candidates_is_bound() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("seed-newest", true, 120);
        let transcript =
            std::env::temp_dir().join(format!("tinyctb-seed-newest-{}.jsonl", std::process::id()));
        let tool_use = |id: &str, ts: &str| {
            json!({"type": "assistant", "timestamp": ts,
                   "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": id, "name": "Bash",
                 "input": {"command": "rm -rf build/"}}
            ]}})
        };
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                tool_use("toolu_older", "1970-01-01T00:00:00.400Z"),
                tool_use("toolu_newest", "1970-01-01T00:00:00.900Z"),
            ),
        )
        .expect("seed transcript");
        let mut payload = bash_payload();
        payload["transcript_path"] = json!(transcript.display().to_string());

        let writer = {
            let transcript = transcript.clone();
            std::thread::spawn(move || {
                use std::io::Write as _;
                let append = |value: Value| {
                    let mut file = fs::OpenOptions::new()
                        .append(true)
                        .open(&transcript)
                        .expect("append");
                    writeln!(file, "{value}").expect("write");
                };
                std::thread::sleep(Duration::from_millis(1500));
                // The OLDER sibling finishes: must not fold the gate.
                append(json!({"type": "user", "message": {"role": "user",
                        "content": [{"type": "tool_result",
                                     "tool_use_id": "toolu_older",
                                     "content": "older done"}]}}));
                std::thread::sleep(Duration::from_millis(2500));
                {
                    let conn = create_state_db(&state_db_path().expect("path")).expect("db");
                    let live: i64 = conn
                        .query_row(
                            "SELECT COUNT(*) FROM pending_approvals WHERE decision IS NULL",
                            [],
                            |row| row.get(0),
                        )
                        .expect("count");
                    assert_eq!(live, 1, "the older sibling's result must not fold the gate");
                }
                // The NEWEST (the bound one) finishes: folds.
                append(json!({"type": "user", "message": {"role": "user",
                        "content": [{"type": "tool_result",
                                     "tool_use_id": "toolu_newest",
                                     "content": "newest done"}]}}));
            })
        };
        let result = gate_with_timeout(payload, Duration::from_secs(60));
        writer.join().expect("writer");
        let _ = fs::remove_file(&transcript);
        assert_eq!(result, json!({}), "the newest candidate's answer folds it");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let decision: Option<String> = conn
            .query_row("SELECT decision FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("row");
        assert_eq!(decision.as_deref(), Some("expired"), "row settled");
    }

    /// An EMPTY seed (the call's tool_use not flushed when the hook fires):
    /// the increments adopt the first recent match and its result folds the
    /// gate.
    #[test]
    fn an_empty_seed_adopts_from_increments_and_folds() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("seed-empty", true, 120);
        let transcript =
            std::env::temp_dir().join(format!("tinyctb-seed-empty-{}.jsonl", std::process::id()));
        fs::write(
            &transcript,
            format!(
                "{}\n",
                json!({"type": "user", "message": {"role": "user", "content": "go"}})
            ),
        )
        .expect("seed transcript");
        let mut payload = bash_payload();
        payload["transcript_path"] = json!(transcript.display().to_string());

        let writer = {
            let transcript = transcript.clone();
            std::thread::spawn(move || {
                use std::io::Write as _;
                std::thread::sleep(Duration::from_millis(1500));
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&transcript)
                    .expect("append");
                // The tool_use flushes late, then its result lands.
                writeln!(
                    file,
                    "{}",
                    json!({"type": "assistant", "timestamp": "1970-01-01T00:00:01.200Z",
                           "message": {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "toolu_late", "name": "Bash",
                         "input": {"command": "rm -rf build/"}}
                    ]}})
                )
                .expect("write");
                writeln!(
                    file,
                    "{}",
                    json!({"type": "user", "message": {"role": "user",
                            "content": [{"type": "tool_result",
                                         "tool_use_id": "toolu_late",
                                         "content": "done"}]}})
                )
                .expect("write");
            })
        };
        let started = std::time::Instant::now();
        let result = gate_with_timeout(payload, Duration::from_secs(60));
        writer.join().expect("writer");
        let _ = fs::remove_file(&transcript);
        assert_eq!(result, json!({}), "the late-adopted answer folds it");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the fold must come from the increments, not a window timeout: {:?}",
            started.elapsed()
        );
    }

    /// The terminal's permission dialog renders CONCURRENTLY with the
    /// blocking hook (re-verified 2026-08-28 under a pty capture), so the
    /// user can answer it there while the phone holds buttons. When THIS
    /// call's tool_result lands in the transcript, the gate must fold the
    /// phone side — settle the row and withdraw its queued push — instead of
    /// holding (and renewing) dead buttons for a command that already ran.
    #[test]
    fn an_answer_at_the_concurrent_dialog_folds_the_phone_side() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("terminal-answer", true, 120);
        let transcript = std::env::temp_dir().join(format!(
            "tinyctb-terminal-answer-{}.jsonl",
            std::process::id()
        ));
        fs::write(
            &transcript,
            format!(
                "{}\n{}\n",
                json!({"type": "user", "message": {"role": "user", "content": "go"}}),
                json!({"type": "assistant", "timestamp": "1970-01-01T00:00:01.000Z",
                       "message": {"role": "assistant", "content": [
                    {"type": "tool_use", "id": "toolu_probe", "name": "Bash",
                     "input": {"command": "rm -rf build/"}}
                ]}})
            ),
        )
        .expect("seed transcript");
        let mut payload = bash_payload();
        payload["transcript_path"] = json!(transcript.display().to_string());

        let writer = {
            let transcript = transcript.clone();
            std::thread::spawn(move || {
                use std::io::Write as _;
                std::thread::sleep(Duration::from_millis(1500));
                // The user answers the terminal dialog; the tool runs and
                // its result lands in the transcript.
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&transcript)
                    .expect("append");
                writeln!(
                    file,
                    "{}",
                    json!({"type": "user", "message": {"role": "user",
                            "content": [{"type": "tool_result",
                                         "tool_use_id": "toolu_probe",
                                         "content": "removed"}]}})
                )
                .expect("write");
            })
        };
        let started = std::time::Instant::now();
        let result = gate_with_timeout(payload, Duration::from_secs(60));
        writer.join().expect("writer");
        let _ = fs::remove_file(&transcript);

        assert_eq!(result, json!({}), "the terminal already decided it");
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the gate must fold on the tool_result, not sit out its window: {:?}",
            started.elapsed()
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let decision: Option<String> = conn
            .query_row("SELECT decision FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("row");
        assert_eq!(
            decision.as_deref(),
            Some("expired"),
            "the row must settle so /threads stops offering a dead button"
        );
        let stale_pushes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events WHERE status IN ('pending', 'failed')",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(stale_pushes, 0, "the queued push must be withdrawn");
    }

    /// An interrupted gate leaves its row un-decided with a lapsed
    /// expires_at. A re-run (only headless re-runs share an id — PreToolUse
    /// carries tool_use_id, PermissionRequest does not) must NOT sit out a
    /// fresh window waiting behind buttons whose taps already report
    /// "已过期": publication settles the lapsed row in its own transaction
    /// and the gate resolves it the way a timeout does — for headless, an
    /// immediate deny.
    #[test]
    fn a_rerun_onto_a_lapsed_row_denies_immediately() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("lapsed-rerun", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        // The row a killed gate left behind: same tool_use_id, never
        // decided, deadline long past.
        crate::state::create_pending_approval(
            &conn,
            "toolu_headless_1",
            "sess-headless",
            "Bash",
            "Bash: rm -rf build/",
            true,
            10,
            20,
        )
        .expect("stale row");
        // …and its push still sitting on the retry schedule. Settling the
        // row without withdrawing this would ship buttons already known to
        // be dead.
        assert!(crate::state::enqueue_outbound_event(
            &conn,
            &json!({
                "type": "approval_request",
                "threadId": "sess-headless",
                "eventKey": "approval:toolu_headless_1",
                "lastPreview": "Bash: rm -rf build/"
            }),
            15,
            "bridge",
        )
        .expect("stale push"));
        drop(conn);

        let started = std::time::Instant::now();
        let result = headless_gate(headless_payload());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a lapsed row must resolve immediately, not hold a fresh window: {:?}",
            started.elapsed()
        );
        let out = &result["hookSpecificOutput"];
        assert_eq!(out["permissionDecision"], "deny", "{result}");
        // And the row is now settled, so its buttons answer honestly.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        assert_eq!(
            crate::state::approval_decision(&conn, "toolu_headless_1")
                .expect("decision")
                .as_deref(),
            Some("expired"),
            "publication must settle the lapsed row"
        );
        let stale_pushes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events
                 WHERE json_extract(payload_json, '$.eventKey') = 'approval:toolu_headless_1'
                   AND status IN ('pending', 'failed')",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(
            stale_pushes, 0,
            "settling the lapsed row must also withdraw its queued push"
        );
    }

    /// A windowed interactive gate whose window lapses while away is still
    /// on must stay LOUD, not go quiet: the lapsed request settles, a fresh
    /// one is published with live buttons, the dead button honestly reports
    /// expired, and the fresh button still decides the tool. (Measured
    /// 2026-08-27 before this: buttons died after one hour and the blocked
    /// session then sat silent for seven.)
    #[test]
    fn a_lapsed_window_renews_and_the_fresh_button_decides() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("renewal", true, 5);
        let tapper = std::thread::spawn(move || {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            // The first window is 5 seconds; wait for the renewal to appear.
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let (lapsed_id, renewed_id) = loop {
                let mut stmt = conn
                    .prepare("SELECT approval_id FROM pending_approvals ORDER BY created_at")
                    .expect("prepare");
                let ids = stmt
                    .query_map([], |row| row.get::<_, String>(0))
                    .expect("query")
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .expect("ids");
                if ids.len() >= 2 {
                    break (ids[0].clone(), ids[1].clone());
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "no renewed approval appeared; rows: {ids:?}"
                );
                std::thread::sleep(Duration::from_millis(100));
            };
            assert_eq!(
                renewed_id,
                format!("{lapsed_id}:r1"),
                "the renewal must be a fresh round of the same request"
            );
            // The dead button from the lapsed window must not decide anything.
            assert_eq!(
                crate::state::record_approval_decision(&conn, &lapsed_id, "allow", 9000)
                    .expect("dead tap"),
                crate::state::ApprovalAnswer::Expired,
                "a lapsed round's button must report expired"
            );
            // The fresh button is live and decides the tool.
            assert_eq!(
                crate::state::record_approval_decision(&conn, &renewed_id, "allow", 9000)
                    .expect("live tap"),
                crate::state::ApprovalAnswer::Recorded,
                "the renewed round's button must accept the answer"
            );
        });
        let result = gate_with_timeout(bash_payload(), Duration::from_secs(60));
        tapper.join().expect("tapper");

        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "the answer given on the renewed buttons must decide the tool: {result}"
        );
        // Each round shipped its own message: two pushes, not one.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let pushes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events WHERE event_type = 'approval_request'",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(pushes, 2, "the renewal must publish a fresh push");
    }

    /// A HEADLESS turn must never be waved through by transcript evidence.
    /// Under `bypassPermissions` a `{}` reply means "run it", so a foreign
    /// assistant record — a parallel branch, a subagent's parent turn moving
    /// on — landing while the gate waits must NOT become permission. The
    /// only honest endings stay: an explicit Telegram decision, or deny.
    #[test]
    fn headless_gate_is_not_released_by_a_foreign_assistant_record() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-foreign-assistant", true, 5);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);
        let transcript = std::env::temp_dir().join(format!(
            "tinyctb-headless-foreign-{}.jsonl",
            std::process::id()
        ));
        fs::write(&transcript, "").expect("seed");
        let mut payload = headless_payload();
        payload["transcript_path"] = json!(transcript.display().to_string());

        let writer = {
            let transcript = transcript.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                use std::io::Write as _;
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&transcript)
                    .expect("append");
                writeln!(
                    file,
                    "{}",
                    json!({"type": "assistant", "message": {"role": "assistant",
                            "content": [{"type": "text", "text": "some other branch"}]}})
                )
                .expect("write");
            })
        };
        let started = std::time::Instant::now();
        let result = headless_gate(payload);
        writer.join().expect("writer");
        let _ = fs::remove_file(&transcript);

        assert_eq!(
            result["hookSpecificOutput"]["permissionDecision"], "deny",
            "transcript evidence must never authorise a headless call: {result}"
        );
        assert!(
            started.elapsed() >= Duration::from_secs(4),
            "and it must wait out its window rather than exit on the record: {:?}",
            started.elapsed()
        );
    }

    /// away OFF silences BACKGROUND sessions too. The window probe answers
    /// "how is this session hosted", not "is anyone watching": a task forked
    /// into the daemon's bg-pty-host is answerable through its parent
    /// session's task panel, so with away off it must wait in its own pty
    /// exactly as it would without tinyctb — no row minted, no push, for
    /// both gates. (The old rule exempted background sessions from the away
    /// shortcut; measured 2026-08-28, /back still pushed a background
    /// task's question to the phone and the user rightly called it a bug.)
    #[test]
    fn background_sessions_go_silent_with_away_off_too() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("windowless-away-off", false, 5);
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "1");

        let started = std::time::Instant::now();
        let approval = gate(bash_payload());
        let question = question_gate(question_payload());
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");
        assert_eq!(approval, json!({}), "the terminal side owns it");
        assert_eq!(question, json!({}), "the terminal side owns it");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "away off must step aside immediately, not wait any window: {:?}",
            started.elapsed()
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let minted: i64 = conn
            .query_row(
                "SELECT (SELECT COUNT(*) FROM pending_approvals)
                      + (SELECT COUNT(*) FROM pending_questions)
                      + (SELECT COUNT(*) FROM outbound_events)",
                [],
                |row| row.get(0),
            )
            .expect("count");
        assert_eq!(
            minted, 0,
            "away off must mint no rows and push nothing, background or not"
        );
    }

    /// The mirror: a session that DOES have a terminal window, with away off,
    /// belongs to the terminal outright — no row, no push, no wait.
    #[test]
    fn windowed_question_with_away_off_returns_immediately() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("windowed-away-off", false, 30);

        let started = std::time::Instant::now();
        let result = question_gate(question_payload());
        assert_eq!(result, json!({}));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the terminal owns it, so the gate must not wait: {:?}",
            started.elapsed()
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let asked: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_questions", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(asked, 0, "and must not mint a question row");
    }

    /// A windowless single-select question is answered on the fork's OWN
    /// native dialog now (2026-09-02, Option 2): the gate does NOT hold and
    /// fill — it returns no_opinion so the dialog renders, pops a `claude
    /// attach` window, and leaves the phone push live for the daemon to
    /// inject. The gate returns at once (no 24h block), and the row it
    /// minted — which the daemon injects against — carries the day-long
    /// window so the phone buttons stay answerable while the fork waits.
    #[test]
    fn windowless_single_select_renders_natively_without_holding() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("windowless-question", true, 30);
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "1");

        let started = std::time::Instant::now();
        let result = question_gate(question_payload());
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");

        assert_eq!(
            result,
            json!({}),
            "windowless single-select must render natively, not be filled by the gate: {result}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the gate must not block: {:?}",
            started.elapsed()
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (created_at, expires_at): (i64, i64) = conn
            .query_row(
                "SELECT created_at, expires_at FROM pending_questions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("question row");
        assert_eq!(
            expires_at - created_at,
            WINDOWLESS_APPROVAL_WAIT.as_millis() as i64,
            "a windowless question must get the day-long window, not the configured 30s"
        );
    }

    /// v0.2.33 (终端永远可答, the user 2026-12-13: 「在终端没有弹出问题。只能手机
    /// 上面看到」): a background fork's single MULTI-select question is
    /// released like its single-select one — the gate does not hold, the
    /// native dialog renders (and the attach window pops) — as a one-tab
    /// batch the phone's poll vote is typed into. The stale-row settle must
    /// keep the new row (it is keyed by the batch id, not the question id).
    #[test]
    fn a_background_fork_releases_a_single_multi_select_question() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("windowless-multi", true, 30);
        let _windowless = crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_WINDOWLESS", "1");
        // An older question of this fork whose PostToolUse was missed.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::create_pending_question(
            &conn,
            "q-stale",
            "sess-q",
            "旧题？",
            &["甲".to_string(), "乙".to_string()],
            false,
            1000,
            u64::MAX / 4,
        )
        .expect("stale");
        crate::state::mark_question_native_attach(&conn, "q-stale").expect("native");
        drop(conn);

        let mut payload = question_payload();
        payload["tool_use_id"] = json!("toolu-multi-bg");
        payload["tool_input"]["questions"][0]["multiSelect"] = json!(true);
        let started = std::time::Instant::now();
        assert_eq!(question_gate(payload), json!({}), "the real dialog renders");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "not held waiting for the phone: {:?}",
            started.elapsed()
        );

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        #[allow(clippy::type_complexity)]
        let (native, window, batch, seq, total, answer, created_at, expires_at): (
            Option<i64>,
            Option<i64>,
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<String>,
            i64,
            i64,
        ) = conn
            .query_row(
                "SELECT native_attach, inject_window, batch_id, batch_seq, batch_total, answer,
                        created_at, expires_at
                 FROM pending_questions WHERE thread_id = 'sess-q' AND question_id != 'q-stale'",
                [],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .expect("row");
        assert_eq!(native, Some(1), "answered through the fork's native dialog");
        assert_eq!(window, None, "a fork has no terminal window to type into");
        assert_eq!(batch.as_deref(), Some("toolu-multi-bg"));
        assert_eq!((seq, total), (Some(0), Some(1)), "a one-tab batch");
        assert_eq!(answer, None, "the new question must stay open");
        assert_eq!(
            expires_at - created_at,
            WINDOWLESS_APPROVAL_WAIT.as_millis() as i64,
            "the phone keeps the day-long window"
        );
        let stale: Option<String> = conn
            .query_row(
                "SELECT answer FROM pending_questions WHERE question_id = 'q-stale'",
                [],
                |r| r.get(0),
            )
            .expect("stale answer");
        assert!(stale.is_some(), "the fork's older open question is settled");
        let payload_json: String = conn
            .query_row(
                "SELECT payload_json FROM outbound_events WHERE event_type = 'question_request'",
                [],
                |r| r.get(0),
            )
            .expect("event");
        assert!(payload_json.contains("\"poll\":{"), "{payload_json}");
        assert!(
            !payload_json.contains("batchSubmit"),
            "one question: no 「提交已答的」 message"
        );
    }

    /// A session with NO terminal window (background pty host) has nowhere
    /// to hand anything TO: the dialog would land in a pty nobody is
    /// watching and the tool would stay blocked. Measured 2026-08-17:
    /// exactly this froze a cchess session for 7h09m. The push goes out and
    /// the remote window stays open for a full day, which is also what
    /// makes /threads able to re-offer the buttons.
    #[test]
    fn windowless_session_keeps_the_remote_window_open() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("windowless-present", true, 30);
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "1");

        let answerer = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1500));
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let id: String = conn
                .query_row("SELECT approval_id FROM pending_approvals", [], |row| {
                    row.get(0)
                })
                .expect("an approval row");
            crate::state::record_approval_decision(&conn, &id, "allow", 1000).expect("tap");
        });
        let result = gate(bash_payload());
        answerer.join().expect("answerer");
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");

        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "the remote tap must decide it, not a terminal that does not exist: {result}"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (created_at, expires_at): (i64, i64) = conn
            .query_row(
                "SELECT created_at, expires_at FROM pending_approvals",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("approval row");
        assert_eq!(
            expires_at - created_at,
            WINDOWLESS_APPROVAL_WAIT.as_millis() as i64,
            "a windowless session must get the long window, not the configured 30s"
        );
    }

    /// Session-scoped auto-allow: a grant the user paid a tap for keeps
    /// firing without a fresh prompt anywhere.
    #[test]
    fn auto_allow_short_circuits_the_gate() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("auto-allow-present", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::set_approval_auto_allow(&conn, "sess-gate", "Bash", 900).expect("auto allow");
        drop(conn);

        let result = gate(bash_payload());
        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "the existing session grant must fire: {result}"
        );
    }

    /// `/back` mid-wait hands the prompt to the terminal within a poll tick
    /// instead of holding it for the rest of the remote window. This is the
    /// ONE hand-back left — the user's declaration, not a guess — and it is
    /// what makes a long remote window safe to configure.
    #[test]
    fn gate_releases_to_the_terminal_on_back() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("user-returns", true, 30);

        let returner = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1200));
            write_away_marker_for_test(false).expect("back");
        });
        let started = std::time::Instant::now();
        let result = gate(bash_payload());
        returner.join().expect("returner");

        assert_eq!(result, json!({}), "the prompt must fall to the terminal");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "released by /back, not the 30s window: {:?}",
            started.elapsed()
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let decision: Option<String> = conn
            .query_row("SELECT decision FROM pending_approvals", [], |row| {
                row.get(0)
            })
            .expect("row");
        assert_eq!(decision.as_deref(), Some("expired"));
        assert_eq!(
            crate::state::pending_outbound_count(&conn).expect("pending"),
            0,
            "the hand-back must withdraw the queued push — an unsent retry \
             delivering after /back would break the silence /back declares"
        );
    }

    /// A tap that lands just before `/back` still wins — the settle is
    /// atomic, not a blind expiry. Telegram already told the user the tap
    /// was accepted, so discarding it at the hand-back would show "已允许"
    /// while the session quietly re-asked in the terminal.
    #[test]
    fn a_tap_racing_the_hand_back_still_wins() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("tap-vs-return", true, 30);

        let worker = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(approval_id) = conn.query_row(
                    "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                // Tap first, /back right after.
                if matches!(
                    record_approval_decision(&conn, &approval_id, "allow", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    write_away_marker_for_test(false).expect("back");
                    return;
                }
            }
            panic!("approval row never appeared");
        });
        let result = gate(bash_payload());
        worker.join().expect("worker");
        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "allow",
            "the recorded tap must be honoured, not discarded by the hand-back: {result}"
        );
    }

    /// The safety rule: waiting out the clock is NOT consent.
    #[test]
    fn gate_timeout_never_allows() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("timeout", true, 5); // clamped minimum
        let started = std::time::Instant::now();
        // While away stays on, an unanswered window RENEWS instead of ending
        // the gate (silence once wedged a session for seven hours), so the
        // test observes the first window lapse — never allowing — and then
        // turns away off, which is one of the endings a real gate has.
        let watcher = std::thread::spawn(move || {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let rows: i64 = conn
                    .query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                        row.get(0)
                    })
                    .expect("count");
                if rows >= 2 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the lapsed window must renew, not end the gate"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            // The first round lapsed with nobody answering — and settled as
            // exactly that, never as any form of allow.
            let first: Option<String> = conn
                .query_row(
                    "SELECT decision FROM pending_approvals ORDER BY created_at LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .expect("first round");
            assert_eq!(first.as_deref(), Some("expired"));
            write_away_marker_for_test(false).expect("away off");
        });
        let result = gate_with_timeout(bash_payload(), Duration::from_secs(60));
        watcher.join().expect("watcher");
        assert_eq!(
            result,
            json!({}),
            "an unanswered gate must yield no opinion"
        );
        assert!(
            started.elapsed() >= Duration::from_secs(4),
            "the gate must actually wait for an answer"
        );

        // The request that was pushed carries the real command, not just a
        // tool name, and rides the bridge origin so /back cannot drop it.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (payload_json, origin): (String, String) = conn
            .query_row(
                "SELECT payload_json, origin FROM outbound_events ORDER BY created_at LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("outbound row");
        assert_eq!(origin, "bridge");
        assert!(payload_json.contains("rm -rf build/"), "{payload_json}");
        assert!(payload_json.contains("approval_request"));
    }

    #[test]
    fn gate_returns_the_answer_given_from_telegram() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("answered", true, 30);
        // Answer asynchronously, as the daemon would on a button tap.
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(approval_id) = conn.query_row(
                    "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    record_approval_decision(&conn, &approval_id, "deny", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("approval row never appeared");
        });
        let result = gate(bash_payload());
        handle.join().expect("answering thread");

        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"], "deny",
            "{result}"
        );
        assert_eq!(
            result["hookSpecificOutput"]["hookEventName"],
            "PermissionRequest"
        );
        assert!(result["hookSpecificOutput"]["decision"]["message"]
            .as_str()
            .expect("message")
            .contains("Telegram"));
    }

    /// P2 regression: once the gate has given up, the session has already
    /// fallen back to its own prompt. A late tap must be refused — and must
    /// not claim success, least of all for "allow for this session" (whose
    /// side effect the exited hook can no longer perform).
    #[test]
    fn late_tap_after_timeout_is_refused() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("late-tap", true, 5);
        // Same ending as `gate_timeout_never_allows`: observe the first
        // window lapse (and renew), then end the gate by turning away off.
        let watcher = std::thread::spawn(move || {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                let rows: i64 = conn
                    .query_row("SELECT COUNT(*) FROM pending_approvals", [], |row| {
                        row.get(0)
                    })
                    .expect("count");
                if rows >= 2 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the lapsed window must renew, not end the gate"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            write_away_marker_for_test(false).expect("away off");
        });
        let result = gate_with_timeout(bash_payload(), Duration::from_secs(60));
        watcher.join().expect("watcher");
        assert_eq!(result, json!({}), "an unanswered gate yields no opinion");

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        // The LAPSED round is the one whose buttons the phone has been
        // holding the longest — the late taps below all land on it.
        let approval_id: String = conn
            .query_row(
                "SELECT approval_id FROM pending_approvals ORDER BY created_at LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("first round");
        let decision_now: Option<String> =
            crate::state::approval_decision(&conn, &approval_id).expect("decision");
        assert_eq!(
            decision_now.as_deref(),
            Some("expired"),
            "the timed-out request must be settled, not left answerable"
        );

        for action in ["allow", "allow_session", "deny"] {
            assert_eq!(
                crate::state::record_approval_decision(&conn, &approval_id, action, 9_000_000)
                    .expect("late tap"),
                crate::state::ApprovalAnswer::Expired,
                "a late {action} must be reported as timed out, not as handled"
            );
        }
        assert!(
            !crate::state::approval_auto_allowed(&conn, "sess-gate", "Bash").expect("auto allow"),
            "a late 'allow for session' must not silently grant the session"
        );
    }

    /// The race the timeout used to lose silently: an answer that lands
    /// between the final poll and the expiry must be honoured by the hook,
    /// because Telegram has already told the user it was accepted.
    #[test]
    fn answer_landing_at_the_deadline_is_honoured_not_expired() {
        let conn = crate::state::create_state_db_in_memory().expect("db");
        crate::state::create_pending_approval(
            &conn,
            "race-1",
            "sess-race",
            "Bash",
            "Bash: ls",
            false,
            1000,
            5000,
        )
        .expect("create");
        // The tap wins the row first (still inside the deadline)…
        assert_eq!(
            crate::state::record_approval_decision(&conn, "race-1", "allow", 4000).expect("tap"),
            crate::state::ApprovalAnswer::Recorded
        );
        // …so the hook's expiry attempt must not overwrite it, and must hand
        // the decision back instead of reporting a timeout.
        assert_eq!(
            crate::state::expire_or_take_decision(&conn, "race-1", 5001).expect("expire"),
            Some("allow".to_string()),
            "a decision that beat the expiry must be returned to the hook"
        );
        assert_eq!(
            crate::state::approval_decision(&conn, "race-1").expect("decision"),
            Some("allow".to_string()),
            "the expiry must not clobber a recorded answer"
        );
    }

    /// The interleaving the sequential tests cannot reach: the callback reads
    /// "unanswered", the hook expires the row, then the callback's update
    /// fails. Classifying that as "already handled" would tell the user their
    /// tap was redundant when it actually timed out. Raced repeatedly so the
    /// window is genuinely hit.
    #[test]
    fn racing_expiry_and_tap_never_misreports_the_outcome() {
        let dir = std::env::temp_dir().join(format!("tinyctb-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let db_path = dir.join("state.db");

        for round in 0..60u64 {
            let approval_id = format!("race-{round}");
            {
                let conn = create_state_db(&db_path).expect("db");
                crate::state::create_pending_approval(
                    &conn,
                    &approval_id,
                    "sess-race",
                    "Bash",
                    "Bash: ls",
                    false,
                    1000,
                    5000,
                )
                .expect("create");
            }
            let expire_path = db_path.clone();
            let expire_id = approval_id.clone();
            let expirer = std::thread::spawn(move || {
                let conn = create_state_db(&expire_path).expect("db");
                crate::state::expire_or_take_decision(&conn, &expire_id, 4000).expect("expire")
            });
            let tap_path = db_path.clone();
            let tap_id = approval_id.clone();
            let tapper = std::thread::spawn(move || {
                let conn = create_state_db(&tap_path).expect("db");
                crate::state::record_approval_decision(&conn, &tap_id, "allow", 4000).expect("tap")
            });
            let taken = expirer.join().expect("expirer");
            let outcome = tapper.join().expect("tapper");

            let conn = create_state_db(&db_path).expect("db");
            let final_decision = crate::state::approval_decision(&conn, &approval_id)
                .expect("decision")
                .expect("settled");
            match final_decision.as_str() {
                // The tap won: the hook must have been handed that decision.
                "allow" => {
                    assert_eq!(outcome, crate::state::ApprovalAnswer::Recorded);
                    assert_eq!(taken.as_deref(), Some("allow"));
                }
                // The expiry won: the tap must be told it timed out, never
                // "already handled".
                "expired" => {
                    assert_eq!(
                        outcome,
                        crate::state::ApprovalAnswer::Expired,
                        "round {round}: a tap that lost to the expiry must report a timeout"
                    );
                    assert_eq!(taken, None);
                }
                other => panic!("unexpected final state {other}"),
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// And the other way round: when the hook expires first, the button is
    /// told it timed out — not "already handled".
    #[test]
    fn expiry_winning_the_race_tells_the_user_it_timed_out() {
        let conn = crate::state::create_state_db_in_memory().expect("db");
        crate::state::create_pending_approval(
            &conn,
            "race-2",
            "sess-race",
            "Bash",
            "Bash: ls",
            false,
            1000,
            5000,
        )
        .expect("create");
        assert_eq!(
            crate::state::expire_or_take_decision(&conn, "race-2", 5001).expect("expire"),
            None,
            "no answer had landed, so the hook expires it"
        );
        assert_eq!(
            crate::state::record_approval_decision(&conn, "race-2", "allow", 5002)
                .expect("late tap"),
            crate::state::ApprovalAnswer::Expired
        );
    }

    fn question_payload() -> Value {
        json!({
            "hook_event_name": "PreToolUse",
            "session_id": "sess-q",
            "tool_name": "AskUserQuestion",
            "permission_mode": "default",
            "cwd": "/home/user/project",
            "tool_input": { "questions": [{
                "question": "这个项目用哪个数据库？",
                "options": [
                    {"label": "Postgres", "description": "关系型"},
                    {"label": "SQLite", "description": "嵌入式"}
                ]
            }]}
        })
    }

    fn question_gate(payload: Value) -> Value {
        let mut reader = std::io::Cursor::new(payload.to_string());
        run_question_gate(&mut reader, 1000).expect("question gate")
    }

    /// v0.2.33 (Sol r4): a fork's multi-question call whose tab names cannot
    /// be read off the 2.1.346 bar without doubt — here one ends in the `✔`
    /// that marks a tab answered — is not offered to the phone: no rows, no
    /// buttons, every tab says to answer at the PC. The dialog is still
    /// released (and the attach window popped), and the fork's older open
    /// question is still settled.
    #[test]
    fn a_fork_batch_with_an_unreadable_tab_name_is_answered_at_the_pc() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("windowless-batch-odd", true, 30);
        let _windowless = crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_WINDOWLESS", "1");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::create_pending_question(
            &conn,
            "q-stale",
            "sess-q",
            "旧题？",
            &["甲".to_string(), "乙".to_string()],
            false,
            1000,
            u64::MAX / 4,
        )
        .expect("stale");
        crate::state::mark_question_native_attach(&conn, "q-stale").expect("native");
        drop(conn);
        let mut payload = question_payload();
        payload["tool_use_id"] = json!("toolu-batch-odd");
        payload["tool_input"] = json!({ "questions": [
            { "question": "颜色？", "header": "Color",
              "options": [{"label": "RED"}, {"label": "GREEN"}] },
            { "question": "验收？", "header": "验收 \u{2714}",
              "options": [{"label": "过"}, {"label": "不过"}] }
        ]});
        assert_eq!(
            question_gate(payload),
            json!({}),
            "the dialog still renders"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pending_questions WHERE question_id != 'q-stale'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(rows, 0, "no tab is offered to the phone");
        let stale: Option<String> = conn
            .query_row(
                "SELECT answer FROM pending_questions WHERE question_id = 'q-stale'",
                [],
                |r| r.get(0),
            )
            .expect("stale");
        assert!(
            stale.is_some(),
            "the older open question is settled all the same"
        );
        let mut stmt = conn
            .prepare(
                "SELECT payload_json FROM outbound_events WHERE event_type = 'question_request'",
            )
            .expect("prepare");
        let payloads: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<rusqlite::Result<_>>()
            .expect("rows");
        assert_eq!(payloads.len(), 2, "one notice per tab, no submit message");
        for payload in &payloads {
            assert!(payload.contains("\"notifyOnly\":true"), "{payload}");
            assert!(payload.contains("请在电脑的对话框里作答"), "{payload}");
            assert!(!payload.contains("callbackId"), "no buttons: {payload}");
        }
    }

    /// A call with SEVERAL questions (0.2.16) on a background fork: the gate
    /// no longer steps aside silently. Every question is pushed — one message
    /// per tab — and each single-select tab gets its own native row sharing
    /// the call's batch (its tool_use_id) with its tab index; a tab the
    /// injector cannot drive (multi-select) is pushed notify-only, with no
    /// row. The call itself is released (`{}`) so the tabbed dialog renders.
    #[test]
    fn a_multi_question_call_on_a_background_fork_pushes_every_tab() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("windowless-batch", true, 30);
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "1");
        let mut payload = question_payload();
        payload["tool_use_id"] = json!("toolu-batch-1");
        payload["tool_input"] = json!({ "questions": [
            { "question": "颜色？", "header": "Color",
              "options": [{"label": "RED"}, {"label": "GREEN"}] },
            { "question": "备注？", "header": "Note", "options": [] },
            { "question": "尺寸？", "header": "Size",
              "options": [{"label": "SMALL"}, {"label": "LARGE"}] }
        ]});
        let started = std::time::Instant::now();
        let result = question_gate(payload);
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");
        assert_eq!(result, json!({}), "released to the native tabbed dialog");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "released, not held"
        );

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        // Rows: the two single-select tabs, sharing the batch, tab indexes 0
        // and 2 of 3 — the free-text tab in between gets no row.
        type Row = (
            String,
            Option<String>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
        );
        let mut rows: Vec<Row> = conn
            .prepare(
                "SELECT question, batch_id, batch_seq, batch_total, native_attach
                 FROM pending_questions WHERE thread_id = 'sess-q' ORDER BY batch_seq",
            )
            .expect("prepare")
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .expect("query")
            .collect::<std::result::Result<_, _>>()
            .expect("rows");
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(
            rows.remove(0),
            (
                "颜色？".to_string(),
                Some("toolu-batch-1".to_string()),
                Some(0),
                Some(3),
                Some(1)
            )
        );
        assert_eq!(
            rows.remove(0),
            (
                "尺寸？".to_string(),
                Some("toolu-batch-1".to_string()),
                Some(2),
                Some(3),
                Some(1)
            )
        );
        // Pushes: one message per tab, the multi-select one included, plus
        // the batch's「提交已答的」message (v0.2.20).
        let pushes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events WHERE event_type = 'question_request'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(pushes, 4);
        let submit: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events
                 WHERE event_type = 'question_request' AND payload_json LIKE '%\"batchSubmit\":true%'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(submit, 1, "one submit message under the tabs");
        let notify_only: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events
                 WHERE event_type = 'question_request' AND payload_json LIKE '%自由文本题%'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(
            notify_only, 1,
            "the free-text tab is pushed as a notice to answer at the PC"
        );
    }

    /// v0.2.20: the daemon's sweep queues ONE「还没答完」reminder for a batch
    /// left half-answered for a minute — naming the missing tabs and carrying
    /// its own submit button — and none again until a new answer.
    #[test]
    fn a_paused_batch_gets_one_reminder_with_a_submit_button() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("batch-remind", true, 30);
        let _untouched = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "untouched");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        for (id, seq) in [("m0", 0usize), ("m1", 1)] {
            crate::state::create_pending_question(
                &conn,
                id,
                "sess-r",
                "q",
                &["a".into(), "b".into()],
                false,
                0,
                10_000_000,
            )
            .expect("create");
            crate::state::set_question_batch(&conn, id, "toolu-r", seq, 2).expect("batch");
            crate::state::mark_question_native_attach(&conn, id).expect("native");
        }
        crate::state::mark_question_delivered(&conn, "m0", 1_000).expect("delivered");
        crate::state::mark_question_tapped(&conn, "m0", 1_000).expect("tapped");
        assert_eq!(enqueue_batch_reminders(&conn, 30_000).expect("early"), 0);
        assert_eq!(enqueue_batch_reminders(&conn, 61_000).expect("due"), 1);
        assert_eq!(enqueue_batch_reminders(&conn, 200_000).expect("again"), 0);
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM outbound_events WHERE event_type = 'question_request'",
                [],
                |r| r.get(0),
            )
            .expect("reminder");
        assert!(payload.contains("还差第 2 问"), "{payload}");
        assert!(payload.contains("\"batchSubmit\":true"), "{payload}");
        let routes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM telegram_callback_routes
                 WHERE action = 'submit_question_batch' AND question_id = 'm0'",
                [],
                |r| r.get(0),
            )
            .expect("routes");
        assert_eq!(routes, 1);
    }

    /// Rows of an interactive (XTEST) question in `thread`: a batch of
    /// `total` tabs under `batch`, or one plain row when `batch` is None.
    fn seed_xtest_rows(
        conn: &rusqlite::Connection,
        thread: &str,
        batch: Option<&str>,
        ids: &[&str],
        multi_select: bool,
    ) {
        let terminal = crate::claude::SessionTerminal {
            pid: 4242,
            start: "77".into(),
            tty: std::path::PathBuf::from("/dev/pts/9"),
        };
        for (seq, id) in ids.iter().enumerate() {
            crate::state::create_pending_question(
                conn,
                id,
                thread,
                "第六臂下一步怎么做？",
                &["a".into(), "b".into()],
                multi_select,
                0,
                10_000_000,
            )
            .expect("create");
            if let Some(batch) = batch {
                crate::state::set_question_batch(conn, id, batch, seq, ids.len()).expect("batch");
            }
            crate::state::mark_question_xtest_window(conn, id, 77, &terminal).expect("xtest");
        }
    }

    /// Give `thread` a transcript last written at `mtime_ms` (the sweep
    /// reopens only when the session stayed silent since the pass).
    fn transcript_at(projects: &std::path::Path, thread: &str, mtime_ms: u64) {
        let dir = projects.join("-home-user-x");
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join(format!("{thread}.jsonl"));
        let file = std::fs::File::create(&path).expect("transcript");
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_millis(mtime_ms))
            .expect("mtime");
    }

    fn unconfirmed_notices(conn: &rusqlite::Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT payload_json FROM outbound_events
                 WHERE event_type = 'bridge_notice' AND payload_json LIKE '%15 秒内没确认%'
                 ORDER BY rowid",
            )
            .expect("prepare");
        stmt.query_map([], |r| r.get::<_, String>(0))
            .expect("query")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("rows")
    }

    /// v0.2.30 (real machine 2026-12-05): a batch typed into the terminal
    /// that the dialog never confirmed is reopened after 15s — the phone is
    /// told once, a re-tap may type again, and 电脑优先 restarts from the
    /// reopen (the failed pass's own XTEST keys came before it).
    #[test]
    fn an_unconfirmed_batch_delivery_is_reopened_for_a_retype() {
        let _guard = crate::state::test_env_lock();
        let env = GateEnv::new("unconfirmed-batch", true, 30);
        let projects = env.root.join("projects");
        let _projects = crate::state::EnvVarGuard::set("TINYCTB_CLAUDE_PROJECTS_DIR", &projects);
        transcript_at(&projects, "sess-x", 500);
        let _untouched = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "untouched");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        seed_xtest_rows(&conn, "sess-x", Some("toolu-x"), &["x0", "x1"], false);
        crate::state::stage_batch_answer(&conn, "x0", "a", 1_000).expect("stage");
        crate::state::stage_batch_answer(&conn, "x1", "b", 1_100).expect("stage");
        assert!(
            crate::state::claim_batch_delivery(&conn, "toolu-x", "sess-x", 2, 2_000)
                .expect("claim")
        );
        crate::state::mark_delivery_typed(&conn, "x0", 2_500).expect("typed");
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 17_000).expect("early"),
            0
        );
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 17_600).expect("due"),
            1
        );
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 40_000).expect("again"),
            0
        );
        let notices = unconfirmed_notices(&conn);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].contains("再点一次任一题的选项"),
            "{}",
            notices[0]
        );
        assert!(notices[0].contains("第六臂下一步怎么做"), "{}", notices[0]);
        let batch = crate::state::batch_rows(&conn, "x0", 40_000)
            .expect("rows")
            .expect("batch");
        assert!(!batch.submitted && batch.tabs.iter().all(|t| !t.delivered));
        assert_eq!(
            batch.created_at, 4_000,
            "电脑优先 counts from the failed pass's end (+ publish lag), not the reopen"
        );
        assert!(
            batch.tabs.iter().all(|t| t.staged_answer.is_some()),
            "the staged answers survive, so one tap retypes the whole batch"
        );
        assert_eq!(
            crate::state::pending_question_status(&conn, "x0", 40_000).expect("status"),
            crate::state::QuestionStatus::Open
        );
        // A retype is allowed only while the session stays silent since the
        // reopen proved it so (Sol r3).
        assert!(!reopened_session_moved(&conn, "x1", "sess-x"));
        transcript_at(&projects, "sess-x", 20_000);
        assert!(reopened_session_moved(&conn, "x1", "sess-x"));
        transcript_at(&projects, "sess-x", 500);
        // The retype claims again; ITS lack of confirmation is reported anew.
        assert!(
            crate::state::claim_batch_delivery(&conn, "toolu-x", "sess-x", 2, 50_000)
                .expect("reclaim")
        );
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 70_000).expect("not typed yet"),
            0,
            "a pass that has not (fully) typed is never reported"
        );
        crate::state::mark_delivery_typed(&conn, "x1", 50_500).expect("typed");
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 66_000).expect("second"),
            1
        );
        assert_eq!(unconfirmed_notices(&conn).len(), 2);
    }

    /// A single question's unconfirmed digit is reopened too (answer again
    /// from /threads); one the PC keyboard touched after the pass, or one the
    /// dialog confirmed, is left alone.
    #[test]
    fn an_unconfirmed_single_reopens_unless_the_pc_moved_or_it_was_answered() {
        let _guard = crate::state::test_env_lock();
        let env = GateEnv::new("unconfirmed-single", true, 30);
        let projects = env.root.join("projects");
        let _projects = crate::state::EnvVarGuard::set("TINYCTB_CLAUDE_PROJECTS_DIR", &projects);
        transcript_at(&projects, "sess-s", 500);
        transcript_at(&projects, "sess-t", 500);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        seed_xtest_rows(&conn, "sess-s", None, &["s0"], false);
        seed_xtest_rows(&conn, "sess-t", None, &["t0"], false);
        assert!(crate::state::claim_question_delivery(&conn, "s0", 1_000).expect("claim"));
        assert!(crate::state::claim_question_delivery(&conn, "t0", 1_000).expect("claim"));
        crate::state::mark_delivery_typed(&conn, "s0", 1_200).expect("typed");
        crate::state::mark_delivery_typed(&conn, "t0", 1_200).expect("typed");
        crate::state::record_question_answer(&conn, "t0", "a", 1_500).expect("answered");
        {
            let _typed = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "touched");
            assert_eq!(reopen_unconfirmed_deliveries(&conn, 20_000).expect("pc"), 0);
        }
        let _untouched = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "untouched");
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 21_000).expect("due"),
            1
        );
        assert_eq!(
            crate::state::pending_question_status(&conn, "s0", 21_000).expect("status"),
            crate::state::QuestionStatus::Open
        );
        let notices = unconfirmed_notices(&conn);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("/threads 重新作答"), "{}", notices[0]);
        assert_eq!(
            crate::state::pending_question_status(&conn, "t0", 21_000).expect("status"),
            crate::state::QuestionStatus::Answered
        );
    }

    /// Sol v0.2.30 r2: a session that wrote to its transcript after the pass
    /// may have taken the answer (a late or lost PostToolUse) and moved on —
    /// told, never reopened, since a retype could answer another prompt. A
    /// pass whose end was never stamped counts as ended 10s after its claim.
    #[test]
    fn an_unconfirmed_delivery_is_not_reopened_once_the_session_moved() {
        let _guard = crate::state::test_env_lock();
        let env = GateEnv::new("unconfirmed-moved", true, 30);
        let projects = env.root.join("projects");
        let _projects = crate::state::EnvVarGuard::set("TINYCTB_CLAUDE_PROJECTS_DIR", &projects);
        let _untouched = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "untouched");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        seed_xtest_rows(&conn, "sess-v", None, &["v0"], false);
        seed_xtest_rows(&conn, "sess-w", None, &["w0"], false);
        transcript_at(&projects, "sess-v", 3_000);
        transcript_at(&projects, "sess-w", 500);
        assert!(crate::state::claim_question_delivery(&conn, "v0", 1_000).expect("claim"));
        crate::state::mark_delivery_typed(&conn, "v0", 1_200).expect("typed");
        // w0's pass end was never stamped: it counts as typed at 1_000 + 10s.
        assert!(crate::state::claim_question_delivery(&conn, "w0", 1_000).expect("claim"));
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 20_000).expect("v only"),
            1
        );
        assert_eq!(
            crate::state::pending_question_status(&conn, "v0", 20_000).expect("status"),
            crate::state::QuestionStatus::Delivered,
            "the session moved after the pass: never reopened"
        );
        let notices = unconfirmed_notices(&conn);
        assert!(notices[0].contains("请到电脑上确认"), "{}", notices[0]);
        assert_eq!(
            crate::state::pending_question_status(&conn, "w0", 20_000).expect("status"),
            crate::state::QuestionStatus::Delivered,
            "not yet due by the fallback"
        );
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 26_000).expect("w due"),
            1
        );
        assert_eq!(
            crate::state::pending_question_status(&conn, "w0", 26_000).expect("status"),
            crate::state::QuestionStatus::Delivered,
            "an unstamped pass is reported, never reopened (Sol r3)"
        );
        assert!(unconfirmed_notices(&conn)
            .iter()
            .any(|n| n.contains("没能确认按键是否全部打完")),);
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 90_000).expect("none"),
            0
        );
    }

    /// A multi-select tab would be TOGGLED back by a retype: such a delivery
    /// is reported once and stays delivered (answer at the PC).
    #[test]
    fn an_unconfirmed_multi_select_delivery_is_reported_not_reopened() {
        let _guard = crate::state::test_env_lock();
        let env = GateEnv::new("unconfirmed-multi", true, 30);
        let projects = env.root.join("projects");
        let _projects = crate::state::EnvVarGuard::set("TINYCTB_CLAUDE_PROJECTS_DIR", &projects);
        transcript_at(&projects, "sess-m", 500);
        let _untouched = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "untouched");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        seed_xtest_rows(&conn, "sess-m", Some("toolu-m"), &["mm0"], true);
        assert!(
            crate::state::claim_batch_delivery(&conn, "toolu-m", "sess-m", 1, 1_000)
                .expect("claim")
        );
        crate::state::mark_delivery_typed(&conn, "mm0", 1_500).expect("typed");
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 20_000).expect("due"),
            1
        );
        assert_eq!(
            reopen_unconfirmed_deliveries(&conn, 60_000).expect("again"),
            0
        );
        let notices = unconfirmed_notices(&conn);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("请到电脑上作答"), "{}", notices[0]);
        assert_eq!(
            crate::state::pending_question_status(&conn, "mm0", 60_000).expect("status"),
            crate::state::QuestionStatus::Delivered
        );
    }

    /// 电脑优先 (Sol r9): a batch the phone NEVER touched is still declared
    /// the PC's — with its notice — once the PC keyboard moves; untouched it
    /// is left alone.
    #[test]
    fn an_untapped_batch_answered_at_the_pc_is_declared() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("batch-sweep-pc", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        for (id, seq) in [("u0", 0usize), ("u1", 1)] {
            crate::state::create_pending_question(
                &conn,
                id,
                "sess-u",
                "q",
                &["a".into(), "b".into()],
                false,
                0,
                10_000_000,
            )
            .expect("create");
            crate::state::set_question_batch(&conn, id, "toolu-u", seq, 2).expect("batch");
            crate::state::mark_question_native_attach(&conn, id).expect("native");
        }
        {
            let _quiet = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "untouched");
            enqueue_batch_reminders(&conn, 5_000).expect("sweep");
            assert!(!crate::state::batch_pc_won(&conn, "u0").expect("not won"));
        }
        let _typed = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "touched");
        enqueue_batch_reminders(&conn, 6_000).expect("sweep");
        enqueue_batch_reminders(&conn, 7_500).expect("sweep again");
        assert!(crate::state::batch_pc_won(&conn, "u1").expect("won"));
        let notices: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events
                 WHERE event_type = 'bridge_notice' AND payload_json LIKE '%电脑已抢答%'",
                [],
                |r| r.get(0),
            )
            .expect("notices");
        assert_eq!(notices, 1);
    }

    /// 电脑优先 (Sol r8): a paused batch whose PC keyboard was touched since
    /// it was asked is NOT reminded — it is declared the PC's, once, with a
    /// notice, and the phone no longer owns it.
    #[test]
    fn a_paused_batch_touched_at_the_pc_is_declared_not_reminded() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("batch-remind-pc", true, 30);
        let _touched = crate::state::EnvVarGuard::set("TINYCTB_TEST_INPUT_SINCE", "touched");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        for (id, seq) in [("n0", 0usize), ("n1", 1)] {
            crate::state::create_pending_question(
                &conn,
                id,
                "sess-r",
                "q",
                &["a".into(), "b".into()],
                false,
                0,
                10_000_000,
            )
            .expect("create");
            crate::state::set_question_batch(&conn, id, "toolu-n", seq, 2).expect("batch");
            crate::state::mark_question_native_attach(&conn, id).expect("native");
        }
        crate::state::mark_question_delivered(&conn, "n0", 1_000).expect("delivered");
        crate::state::mark_question_tapped(&conn, "n0", 1_000).expect("tapped");
        assert_eq!(enqueue_batch_reminders(&conn, 61_000).expect("sweep"), 0);
        assert_eq!(enqueue_batch_reminders(&conn, 200_000).expect("again"), 0);
        assert!(crate::state::batch_pc_won(&conn, "n1").expect("won"));
        let (reminders, notices): (i64, i64) = conn
            .query_row(
                "SELECT
                   SUM(event_type = 'question_request'),
                   SUM(event_type = 'bridge_notice' AND payload_json LIKE '%电脑已抢答%')
                 FROM outbound_events",
                [],
                |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?.unwrap_or(0),
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    ))
                },
            )
            .expect("counts");
        assert_eq!((reminders, notices), (0, 1));
    }

    /// v0.2.20: an interactive (Window) session with a remembered terminal
    /// and its own pts releases a multi-question call with every tab
    /// phone-answerable (XTEST rows sharing the batch; the multi-select one
    /// with checkboxes), and the「提交已答的」message under them.
    #[test]
    fn a_multi_question_call_on_a_window_session_is_phone_answerable() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("window-batch", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::set_session_terminal_window(&conn, "sess-q", 0x2a526d7, 1000)
            .expect("seed window");
        drop(conn);
        let _terminal =
            crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_TERMINAL", "4242:777:/dev/pts/99");
        let mut payload = question_payload();
        payload["tool_use_id"] = json!("toolu-batch-w");
        payload["tool_input"] = json!({ "questions": [
            { "question": "颜色？", "options": [{"label": "RED"}, {"label": "GREEN"}] },
            { "question": "配料？", "multiSelect": true,
              "options": [{"label": "A"}, {"label": "B"}] },
            { "question": "尺寸？", "options": [{"label": "SMALL"}, {"label": "LARGE"}] }
        ]});
        assert_eq!(question_gate(payload), json!({}), "the real dialog renders");

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let rows: Vec<(i64, Option<i64>, Option<String>)> = conn
            .prepare(
                "SELECT batch_seq, inject_window, inject_tty FROM pending_questions
                 WHERE thread_id = 'sess-q' ORDER BY batch_seq",
            )
            .expect("prepare")
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .expect("query")
            .collect::<std::result::Result<_, _>>()
            .expect("rows");
        // v0.2.20: the multi-select tab is phone-driven too (checkboxes).
        assert_eq!(
            rows,
            vec![
                (0, Some(0x2a526d7), Some("/dev/pts/99".to_string())),
                (1, Some(0x2a526d7), Some("/dev/pts/99".to_string())),
                (2, Some(0x2a526d7), Some("/dev/pts/99".to_string()))
            ]
        );
        let payloads: Vec<String> = conn
            .prepare(
                "SELECT payload_json FROM outbound_events WHERE event_type = 'question_request'",
            )
            .expect("prepare")
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<std::result::Result<_, _>>()
            .expect("payloads");
        assert_eq!(payloads.len(), 4, "{payloads:?}");
        assert_eq!(
            payloads
                .iter()
                .filter(|p| p.contains("\"batchSubmit\":true"))
                .count(),
            1
        );
        assert_eq!(payloads.iter().filter(|p| p.contains("多选题")).count(), 0);
        assert_eq!(
            payloads
                .iter()
                .filter(|p| p.contains("\"poll\":{") && p.contains("第 "))
                .count(),
            1,
            "the multi-select tab carries its own poll"
        );
        assert_eq!(
            payloads
                .iter()
                .filter(|p| p.contains("请在终端里作答"))
                .count(),
            0
        );
    }

    /// v0.2.27 (终端永远可答): an interactive session's single MULTI-select
    /// question is released too — the native dialog renders at once — as a
    /// one-tab batch with a poll on the phone.
    #[test]
    fn a_window_session_releases_a_single_multi_select_question() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("window-multi", true, 30);
        let _terminal =
            crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_TERMINAL", "4242:777:/dev/pts/99");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::set_session_terminal_window(&conn, "sess-q", 0x2a526d7, 1000)
            .expect("seed window");
        drop(conn);
        let mut payload = question_payload();
        payload["tool_use_id"] = json!("toolu-multi-w");
        payload["tool_input"]["questions"][0]["multiSelect"] = json!(true);
        let started = std::time::Instant::now();
        assert_eq!(question_gate(payload), json!({}), "the real dialog renders");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "not held waiting for the phone"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (window, batch, seq, total): (Option<i64>, Option<String>, Option<i64>, Option<i64>) =
            conn.query_row(
                "SELECT inject_window, batch_id, batch_seq, batch_total FROM pending_questions
                 WHERE thread_id = 'sess-q'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("row");
        assert_eq!(window, Some(0x2a526d7));
        assert_eq!(batch.as_deref(), Some("toolu-multi-w"));
        assert_eq!((seq, total), (Some(0), Some(1)));
        // Still OPEN for the phone: the stale-row settle must not take the
        // new question itself (v0.2.27 live bug).
        let answer: Option<String> = conn
            .query_row(
                "SELECT answer FROM pending_questions WHERE thread_id = 'sess-q'",
                [],
                |r| r.get(0),
            )
            .expect("answer");
        assert_eq!(answer, None, "the new question must stay open");
        let payload_json: String = conn
            .query_row(
                "SELECT payload_json FROM outbound_events WHERE event_type = 'question_request'",
                [],
                |r| r.get(0),
            )
            .expect("event");
        assert!(payload_json.contains("\"poll\":{"), "{payload_json}");
    }

    /// v0.2.17: an interactive (Window) session whose terminal window is
    /// REMEMBERED releases its single-select question to that terminal's native
    /// selector (no_opinion, no held banner) and marks the row so a phone tap is
    /// XTEST-typed into the window — the PC keyboard and the phone both answer.
    #[test]
    fn a_window_session_with_a_remembered_window_releases_and_marks_it_for_xtest() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("xtest-release", true, 30);
        let _terminal =
            crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_TERMINAL", "4242:777:/dev/pts/99");
        // A Window session (the GateEnv default) that we have already captured
        // a terminal window for.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::set_session_terminal_window(&conn, "sess-q", 0x2a526d7, 1000)
            .expect("seed window");
        drop(conn);

        let started = std::time::Instant::now();
        let result = question_gate(question_payload());
        assert_eq!(
            result,
            json!({}),
            "released to the terminal's native selector"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "released, not held"
        );

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (native, inject_window): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT native_attach, inject_window FROM pending_questions
                 WHERE thread_id = 'sess-q'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("row");
        assert_eq!(
            native,
            Some(1),
            "routed through the native-attach phone path"
        );
        assert_eq!(
            inject_window,
            Some(0x2a526d7),
            "the remembered window is stamped for XTEST"
        );
        let (pid, start, tty): (Option<i64>, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT inject_pid, inject_pid_start, inject_tty FROM pending_questions
                 WHERE thread_id = 'sess-q'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .expect("row");
        assert_eq!(
            (pid, start.as_deref(), tty.as_deref()),
            (Some(4242), Some("777"), Some("/dev/pts/99")),
            "the asking session's process and pts are recorded for the title mark"
        );
        let pushes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM outbound_events
                 WHERE event_type = 'question_request' AND payload_json LIKE '%\"buttons\"%'",
                [],
                |r| r.get(0),
            )
            .expect("count");
        assert_eq!(pushes, 1, "one push, with tappable buttons");
    }

    /// v0.2.17: a prompt the daemon injected from Telegram is recognised by its
    /// own `telegram：` prefix — causally, with no time window — and a locally
    /// typed one is not.
    #[test]
    fn a_phone_injected_prompt_is_recognised_by_its_prefix() {
        assert!(prompt_is_phone_driven(&json!({"prompt": "telegram：继续"})));
        assert!(prompt_is_phone_driven(&json!({"prompt": "  telegram：x"})));
        assert!(!prompt_is_phone_driven(
            &json!({"prompt": "继续 telegram：x"})
        ));
        assert!(!prompt_is_phone_driven(&json!({"prompt": "local text"})));
        assert!(!prompt_is_phone_driven(&json!({"session_id": "s"})));
    }

    /// v0.2.19: Claude Code's own background events (a Monitor expiring, a
    /// task finishing) arrive tag-wrapped through UserPromptSubmit and must
    /// not capture a window; typed text, a slash command, or a bare `<` does.
    #[test]
    fn a_machine_generated_prompt_is_recognised_by_its_tag() {
        assert!(prompt_is_machine_generated(&json!({
            "prompt": "<task-notification>\n<task-id>b1</task-id>"
        })));
        assert!(prompt_is_machine_generated(
            &json!({"prompt": "  <teammate-message x>"})
        ));
        assert!(!prompt_is_machine_generated(&json!({"prompt": "继续"})));
        assert!(!prompt_is_machine_generated(&json!({"prompt": "/review"})));
        assert!(!prompt_is_machine_generated(
            &json!({"prompt": "< 3 是对的"})
        ));
        assert!(!prompt_is_machine_generated(&json!({"session_id": "s"})));
    }

    /// v0.2.19 guard: a remembered window is only a switch. Without the
    /// session's own pts there is no way to find its window at tap time, so
    /// the question keeps the HELD path (the phone fills it) instead of being
    /// released to a selector the phone could never type into.
    #[test]
    fn a_window_session_without_a_known_pts_still_holds() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("no-pts-holds", true, 120);
        let _terminal = crate::state::EnvVarGuard::clear("TINYCTB_TEST_SESSION_TERMINAL");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::set_session_terminal_window(&conn, "sess-q", 0x2a526d7, 1000)
            .expect("seed window");
        drop(conn);

        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let id: String = conn
                .query_row(
                    "SELECT question_id FROM pending_questions WHERE thread_id = 'sess-q'",
                    [],
                    |row| row.get(0),
                )
                .expect("question row");
            crate::state::record_question_answer(&conn, &id, "Postgres", 2000).expect("tap");
        });
        let result = question_gate(question_payload());
        writer.join().expect("writer");

        assert!(
            result["systemMessage"]
                .as_str()
                .unwrap_or_default()
                .contains("已由手机作答"),
            "no pts keeps the held path: {result}"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let inject_window: Option<i64> = conn
            .query_row(
                "SELECT inject_window FROM pending_questions WHERE thread_id = 'sess-q'",
                [],
                |r| r.get(0),
            )
            .expect("row");
        assert_eq!(inject_window, None, "never marked for XTEST");
    }

    /// v0.2.27 (终端永远可答): a Window session with its pts known releases
    /// the question to its terminal even when no window was ever remembered
    /// — the title mark finds the window at tap time. The row is marked for
    /// XTEST with window 0 (the marker only).
    #[test]
    fn a_window_session_without_a_remembered_window_is_released() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("no-window-release", true, 120);
        let _terminal =
            crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_TERMINAL", "4242:777:/dev/pts/99");
        let started = std::time::Instant::now();
        assert_eq!(
            question_gate(question_payload()),
            json!({}),
            "the real dialog renders"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "not held");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (inject_window, tty): (Option<i64>, Option<String>) = conn
            .query_row(
                "SELECT inject_window, inject_tty FROM pending_questions WHERE thread_id = 'sess-q'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("row");
        assert_eq!(inject_window, Some(0));
        assert_eq!(tty.as_deref(), Some("/dev/pts/99"));
        // v0.2.29: a released question's phone window is the long one (the
        // configured hold timeout here is 120s).
        let (created, expires): (i64, i64) = conn
            .query_row(
                "SELECT created_at, expires_at FROM pending_questions WHERE thread_id = 'sess-q'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("window");
        assert_eq!(expires - created, 86_400_000);
    }

    /// The held path that remains (v0.2.27): a session whose pts is unknown
    /// (the GateEnv default) cannot have a phone answer typed into it, so
    /// the phone fills the answer while the gate holds.
    #[test]
    fn a_session_without_a_known_pts_lets_the_phone_fill_the_answer() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("no-window-holds", true, 120);
        // A tap lands from the phone after the gate is already holding.
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let id: String = conn
                .query_row(
                    "SELECT question_id FROM pending_questions WHERE thread_id = 'sess-q'",
                    [],
                    |row| row.get(0),
                )
                .expect("question row");
            crate::state::record_question_answer(&conn, &id, "Postgres", 2000).expect("tap");
        });
        let result = question_gate(question_payload());
        writer.join().expect("writer");

        assert!(
            result["systemMessage"]
                .as_str()
                .unwrap_or_default()
                .contains("已由手机作答"),
            "held path filled the answer from the phone: {result}"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (native, inject_window): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT native_attach, inject_window FROM pending_questions
                 WHERE thread_id = 'sess-q'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("row");
        assert_eq!(native, None, "never released");
        assert_eq!(inject_window, None, "never marked for XTEST");
    }

    /// v0.2.17 guard: an UNVERIFIED session (the /proc probe could not tell) is
    /// never released, even when a window was remembered for it earlier — we
    /// only XTEST into a terminal positively measured to be one. `!windowless`
    /// would have admitted this case; `== SessionWindow::Window` must not.
    #[test]
    fn an_unverified_session_with_a_remembered_window_still_holds() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("unverified-holds", true, 120);
        let _window =
            crate::state::EnvVarGuard::set("TINYCTB_TEST_SESSION_WINDOWLESS", "unverified");
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::set_session_terminal_window(&conn, "sess-q", 0x2a526d7, 1000)
            .expect("seed window");
        drop(conn);

        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(800));
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let id: String = conn
                .query_row(
                    "SELECT question_id FROM pending_questions WHERE thread_id = 'sess-q'",
                    [],
                    |row| row.get(0),
                )
                .expect("question row");
            crate::state::record_question_answer(&conn, &id, "Postgres", 2000).expect("tap");
        });
        let result = question_gate(question_payload());
        writer.join().expect("writer");

        assert!(
            result["systemMessage"]
                .as_str()
                .unwrap_or_default()
                .contains("已由手机作答"),
            "an unverified session keeps the held path: {result}"
        );
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (native, inject_window): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT native_attach, inject_window FROM pending_questions
                 WHERE thread_id = 'sess-q'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .expect("row");
        assert_eq!(native, None, "never released");
        assert_eq!(inject_window, None, "never marked for XTEST");
    }

    /// The fixture's isolation is itself a contract: every variable it
    /// touches must come back, panic or not. A leaked seam does not fail the
    /// test that leaked it — it silently rewrites what a LATER test measures
    /// (a window seam left unset once made two tests read the developer's own
    /// session and pass only on this machine).
    #[test]
    fn the_gate_fixture_restores_every_variable_it_touches() {
        let _guard = crate::state::test_env_lock();
        let watched = [
            "TINYCTB_STATE_DIR",
            crate::claude::BRIDGE_TURN_ENV,
            "TINYCTB_TEST_SESSION_WINDOWLESS",
            "TINYCTB_TEST_SESSION_TTY",
        ];
        let sentinels: Vec<_> = watched
            .iter()
            .map(|key| crate::state::EnvVarGuard::set(key, format!("sentinel-for-{key}")))
            .collect();
        {
            let _env = GateEnv::new("fixture-raii", true, 5);
            // Inside, the fixture's own values are in force.
            assert_eq!(
                std::env::var("TINYCTB_TEST_SESSION_WINDOWLESS").ok(),
                Some("0".to_string()),
                "the window probe must be pinned, never inherited"
            );
            assert!(std::env::var(crate::claude::BRIDGE_TURN_ENV).is_err());
            assert!(std::env::var("TINYCTB_TEST_SESSION_TTY").is_err());
        }
        for key in watched {
            assert_eq!(
                std::env::var(key).ok(),
                Some(format!("sentinel-for-{key}")),
                "{key} must be restored when the fixture drops"
            );
        }
        drop(sentinels);
    }

    /// Every status line the gate draws: saved cursor, row 1 cleared, the
    /// text in reverse video, cursor restored — and nothing else.
    fn assert_status_line(painted: &str, needle: &str) {
        assert!(!painted.is_empty(), "nothing drawn");
        for line in painted.split_inclusive("\u{1b}8") {
            assert!(
                line.starts_with("\u{1b}7\u{1b}[1;1H\u{1b}[2K\u{1b}[7m"),
                "{painted:?}"
            );
            assert!(line.ends_with("\u{1b}[0m\u{1b}8"), "{painted:?}");
            assert!(line.contains(needle), "{painted:?}");
            assert_eq!(
                line.matches('\u{1b}').count(),
                6,
                "only our own ANSI: {painted:?}"
            );
        }
    }

    /// v0.2.26: the status line never wraps — clipped to width - 1 cells,
    /// wide CJK cells counted as 2.
    #[test]
    fn the_status_line_is_clipped_to_the_terminal_width() {
        let bytes = status_line_bytes("等手机作答等手机作答", 12);
        let text = String::from_utf8(bytes).expect("utf8");
        let shown = text
            .trim_start_matches("\u{1b}7\u{1b}[1;1H\u{1b}[2K\u{1b}[7m")
            .trim_end_matches("\u{1b}[0m\u{1b}8");
        // " " + 5 wide chars = 11 cells = width - 1.
        assert_eq!(shown, " 等手机作答");
    }

    /// Sol v0.2.27 r2: a narrow terminal still shows how to take the
    /// question back — a shorter notice is chosen whole; only the question
    /// text is clipped.
    #[test]
    fn a_narrow_terminal_keeps_the_back_hint() {
        let notices = [
            "⏳ tinyCTB：有提问在等手机作答（/back 收回到本终端）· ",
            "⏳ 提问在等手机（/back 收回）· ",
            "⏳ 等手机 /back",
            "/back",
        ];
        for width in [8u16, 16, 20, 36, 50, 80, 120] {
            let text = fit_status_text(&notices, "Pick one", width);
            let line = String::from_utf8(status_line_bytes(&text, width)).expect("utf8");
            // A whole `/back`, never glued to the question (`/backPick`).
            assert!(
                line.contains("/back ") || line.contains("/back）"),
                "width {width}: {line:?}"
            );
        }
        let wide = fit_status_text(&notices, "题", 120);
        assert!(wide.starts_with("⏳ tinyCTB：有提问在等手机作答"), "{wide}");
    }

    /// Sol v0.2.26 r3: a hook ended by SIGTERM (a cancelled turn) still
    /// forces the repaint, and leaves the pty exactly its size. Run in a
    /// child process (the handler exits it) on a pty this test owns.
    #[test]
    fn a_signalled_hook_still_repaints_and_restores_the_size() {
        if let Ok(path) = std::env::var("TINYCTB_TEST_SIGNAL_CHILD") {
            // Child: arm on the given pty, say so, wait to be signalled.
            arm_redraw_on_signal(std::path::Path::new(&path));
            println!("armed");
            std::thread::sleep(Duration::from_secs(20));
            return;
        }
        let mut master: libc::c_int = 0;
        let mut slave: libc::c_int = 0;
        let size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        };
        assert_eq!(opened, 0, "openpty");
        let pts = fs::read_link(format!("/proc/self/fd/{slave}")).expect("pts path");
        let mut child = std::process::Command::new(std::env::current_exe().expect("exe"))
            .args([
                "--exact",
                "approvals::tests::a_signalled_hook_still_repaints_and_restores_the_size",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TINYCTB_TEST_SIGNAL_CHILD", &pts)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child");
        let mut out = std::io::BufReader::new(child.stdout.take().expect("stdout"));
        let mut line = String::new();
        loop {
            line.clear();
            let read = std::io::BufRead::read_line(&mut out, &mut line).expect("read");
            assert!(read > 0, "child ended before arming");
            if line.contains("armed") {
                break;
            }
        }
        unsafe {
            libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
        }
        let status = child.wait().expect("wait");
        assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), None);
        assert_eq!(status.code(), Some(128 + libc::SIGTERM), "the handler ran");
        let mut after: libc::winsize = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(slave, libc::TIOCGWINSZ, &mut after) },
            0
        );
        assert_eq!((after.ws_row, after.ws_col), (30, 100));
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
    }

    /// v0.2.25: the closing redraw narrows a real pty by one column and puts
    /// it back exactly — never leaves it a column short.
    #[test]
    fn the_closing_redraw_restores_the_pty_size() {
        let mut master: libc::c_int = 0;
        let mut slave: libc::c_int = 0;
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 100,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let opened = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                &size,
            )
        };
        assert_eq!(opened, 0, "openpty");
        let name = fs::read_link(format!("/proc/self/fd/{slave}")).expect("pts path");
        force_terminal_redraw(&name).expect("redraw");
        size = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::ioctl(slave, libc::TIOCGWINSZ, &mut size) },
            0
        );
        assert_eq!((size.ws_row, size.ws_col), (30, 100));
        unsafe {
            libc::close(master);
            libc::close(slave);
        }
        // Not a tty: an error, nothing else.
        let plain = std::env::temp_dir().join(format!("tinyctb-notty-{}", std::process::id()));
        fs::write(&plain, "").expect("file");
        assert!(force_terminal_redraw(&plain).is_err());
        let _ = fs::remove_file(&plain);
    }

    /// The user's law for the blocked window: the terminal must always show
    /// the question, never phone-only. While the hook blocks, Claude Code
    /// paints nothing, so the gate itself must paint — the question with its
    /// options at publish time; the receipt is the hook's `systemMessage`.
    #[test]
    fn a_blocked_question_shows_a_waiting_title_and_restores_it() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-banner", true, 30);
        let tty = _env.root.join("fake-tty.txt");
        fs::write(&tty, "").expect("fake tty");
        std::env::set_var("TINYCTB_TEST_SESSION_TTY", &tty);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    crate::state::record_question_answer(&conn, &question_id, "SQLite", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        let result = question_gate(question_payload());
        handle.join().expect("answering thread");

        // v0.2.26: one top status line, drawn without moving the cursor.
        let painted = fs::read_to_string(&tty).expect("painted tty");
        assert_status_line(&painted, "有提问在等手机作答（/back 收回到本终端）");
        // The durable receipt rides the hook reply itself.
        assert_eq!(
            result["systemMessage"], "tinyCTB：已由手机作答「SQLite」",
            "{result}"
        );
    }

    /// A `/back` hand-over exits with no opinion; the banner must close on
    /// the hand-over rather than a still-waiting promise.
    #[test]
    fn a_reclaimed_question_restores_the_title() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-handover", true, 30);
        let tty = _env.root.join("fake-tty.txt");
        fs::write(&tty, "").expect("fake tty");
        std::env::set_var("TINYCTB_TEST_SESSION_TTY", &tty);
        let returner = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(1200));
            write_away_marker_for_test(false).expect("back");
        });
        let started = std::time::Instant::now();
        let result = question_gate(question_payload());
        // Capture the gate's OWN duration before joining the returner — the
        // join would otherwise fold the returner's 1200ms sleep into the
        // measurement and make the timing assertion below vacuous.
        let gate_elapsed = started.elapsed();
        returner.join().expect("returner");
        assert_eq!(result, json!({}), "the hand-over must exit with no opinion");
        // It must have WAITED for /back, not handed over on the first poll.
        // With away still on and nobody answering, the gate holds; only the
        // /back at 1200ms releases it. A gate that handed back unconditionally
        // (the pre-2026-08-27 behavior) would return within a poll tick.
        assert!(
            gate_elapsed >= Duration::from_millis(1000),
            "the gate must hold until /back, not hand over while away is on: {gate_elapsed:?}"
        );
        // v0.2.25: the title shows the wait and is restored at the hand-over.
        let painted = fs::read_to_string(&tty).expect("painted tty");
        assert_status_line(&painted, "有提问在等手机作答（/back 收回到本终端）");
        // The settle stamp is wall-clock time, not the gate's start instant:
        // a stamp equal to `created_at` collapses "born" and "handed back"
        // into one millisecond and forensics can no longer order them
        // (exactly how the 2026-08-22 production autopsy went wrong).
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let (created, stamped): (i64, i64) = conn
            .query_row(
                "SELECT created_at, answered_at FROM pending_questions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("settled row");
        assert!(
            stamped > created,
            "settle must stamp real time ({stamped} vs created {created})"
        );
    }

    /// A windowless session has no terminal anyone watches: painting its
    /// hidden pty would be writing to nobody. The gate lets the fork's
    /// native single-select dialog render (no_opinion) and never touches
    /// the tty.
    #[test]
    fn a_windowless_session_paints_no_banner() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-windowless-banner", true, 30);
        let tty = _env.root.join("fake-tty.txt");
        fs::write(&tty, "").expect("fake tty");
        std::env::set_var("TINYCTB_TEST_SESSION_TTY", &tty);
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "1");
        let result = question_gate(question_payload());
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");
        assert_eq!(
            result,
            json!({}),
            "windowless single-select renders natively: {result}"
        );
        assert_eq!(
            fs::read_to_string(&tty).expect("fake tty"),
            "",
            "a windowless session must not paint"
        );
    }

    /// Not painting is only half of it: the phone must be TOLD that no
    /// terminal can show this question, or the reader assumes a dialog is
    /// waiting for them at the desk. Production 2026-08-23 — an M3d launch
    /// question from a background session read as "the terminal skipped it".
    /// The windowed case must keep saying the opposite, so the flag is a
    /// measurement rather than a decoration.
    #[test]
    fn a_question_push_carries_whether_any_terminal_can_show_it() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-windowless-flag", true, 30);
        let answer_from_phone = || {
            std::thread::spawn(|| {
                let conn = create_state_db(&state_db_path().expect("path")).expect("db");
                for _ in 0..100 {
                    std::thread::sleep(Duration::from_millis(100));
                    let Ok(question_id) = conn.query_row(
                        "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                        [],
                        |row| row.get::<_, String>(0),
                    ) else {
                        continue;
                    };
                    if matches!(
                        crate::state::record_question_answer(&conn, &question_id, "SQLite", 2000),
                        Ok(crate::state::ApprovalAnswer::Recorded)
                    ) {
                        return;
                    }
                }
                panic!("question row never appeared");
            })
        };
        let pushed_flag = || -> Value {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let payload: String = conn
                .query_row(
                    "SELECT payload_json FROM outbound_events WHERE event_type = 'question_request'",
                    [],
                    |row| row.get(0),
                )
                .expect("pushed question event");
            serde_json::from_str::<Value>(&payload).expect("event json")["terminalVisibility"]
                .clone()
        };

        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "1");
        let handle = answer_from_phone();
        question_gate(question_payload());
        handle.join().expect("answering thread");
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");
        assert_eq!(
            pushed_flag(),
            json!("background"),
            "a background session's push must say its terminal cannot show the question"
        );

        // Same gate, same phone, a session that DOES have a window: the
        // single-row query above is the assertion that the first push is
        // gone, so clear both tables before the second half.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        conn.execute("DELETE FROM outbound_events", [])
            .expect("clear pushes");
        conn.execute("DELETE FROM pending_questions", [])
            .expect("clear questions");
        drop(conn);
        let handle = answer_from_phone();
        question_gate(question_payload());
        handle.join().expect("answering thread");
        assert_eq!(
            pushed_flag(),
            json!("window"),
            "a windowed session's push must not claim to be terminal-less"
        );
    }

    /// The approval push needs the same fact for a sharper reason: the
    /// interactive hint promises "超时后回落到终端里的权限弹窗", and for a
    /// background session that fallback is a dialog nobody can see (measured
    /// 2026-08-17: 7h09m blocked behind exactly one of those).
    #[test]
    fn an_approval_push_carries_whether_any_terminal_can_show_it() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("approval-windowless-flag", true, 30);
        let answer_from_phone = || {
            std::thread::spawn(|| {
                let conn = create_state_db(&state_db_path().expect("path")).expect("db");
                for _ in 0..100 {
                    std::thread::sleep(Duration::from_millis(100));
                    let Ok(approval_id) = conn.query_row(
                        "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                        [],
                        |row| row.get::<_, String>(0),
                    ) else {
                        continue;
                    };
                    if matches!(
                        record_approval_decision(&conn, &approval_id, "allow", 2000),
                        Ok(crate::state::ApprovalAnswer::Recorded)
                    ) {
                        return;
                    }
                }
                panic!("approval row never appeared");
            })
        };
        let gate = || {
            let mut reader = std::io::Cursor::new(bash_payload().to_string());
            run_approval_gate(&mut reader, 1000).expect("gate")
        };
        let pushed_flag = || -> Value {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            let payload: String = conn
                .query_row(
                    "SELECT payload_json FROM outbound_events WHERE event_type = 'approval_request'",
                    [],
                    |row| row.get(0),
                )
                .expect("pushed approval event");
            serde_json::from_str::<Value>(&payload).expect("event json")["terminalVisibility"]
                .clone()
        };

        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "1");
        let handle = answer_from_phone();
        gate();
        handle.join().expect("answering thread");
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");
        assert_eq!(
            pushed_flag(),
            json!("background"),
            "a background session's approval must not promise a terminal fallback"
        );

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        conn.execute("DELETE FROM outbound_events", [])
            .expect("clear pushes");
        conn.execute("DELETE FROM pending_approvals", [])
            .expect("clear approvals");
        drop(conn);
        let handle = answer_from_phone();
        gate();
        handle.join().expect("answering thread");
        assert_eq!(
            pushed_flag(),
            json!("window"),
            "a windowed session's approval keeps its terminal-fallback hint"
        );
    }

    /// The probe can fail — no socket variable, unreadable /proc, a platform
    /// without one. The WAIT still follows the old policy (treat it like a
    /// session with a window: paint the banner, keep the configured window),
    /// but the message must publish the shrug rather than a fact nobody
    /// measured.
    #[test]
    fn an_unprobeable_session_publishes_the_shrug_but_keeps_the_old_policy() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-unverified", true, 30);
        let tty = _env.root.join("fake-tty.txt");
        fs::write(&tty, "").expect("fake tty");
        std::env::set_var("TINYCTB_TEST_SESSION_TTY", &tty);
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "unverified");
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    crate::state::record_question_answer(&conn, &question_id, "SQLite", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        question_gate(question_payload());
        handle.join().expect("answering thread");
        std::env::set_var("TINYCTB_TEST_SESSION_WINDOWLESS", "0");

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM outbound_events WHERE event_type = 'question_request'",
                [],
                |row| row.get(0),
            )
            .expect("pushed question event");
        let (expires_at, created_at): (i64, i64) = conn
            .query_row(
                "SELECT expires_at, created_at FROM pending_questions",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("question row");
        drop(conn);
        assert_eq!(
            serde_json::from_str::<Value>(&payload).expect("event json")["terminalVisibility"],
            json!("unverified"),
            "a failed probe must not be published as a measured window"
        );
        // Policy unchanged: the configured 30s window (not the day a
        // confirmed background session gets) and the banner still painted.
        assert_eq!(
            expires_at - created_at,
            30_000,
            "an unverified session keeps the configured window"
        );
        assert!(
            fs::read_to_string(&tty)
                .expect("fake tty")
                .contains("有提问在等手机作答"),
            "and still gets its status line"
        );
    }

    /// A headless turn never runs the probe: it has no terminal at all, and
    /// its own `headless` flag says so. The event must therefore CARRY NO
    /// window claim — an omitted field, not a fabricated "window".
    #[test]
    fn a_headless_approval_publishes_no_window_claim() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("headless-no-window-claim", false, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        enter_bridge_turn(&conn, "sess-headless");
        drop(conn);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(approval_id) = conn.query_row(
                    "SELECT approval_id FROM pending_approvals WHERE decision IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    record_approval_decision(&conn, &approval_id, "allow", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("approval row never appeared");
        });
        headless_gate(headless_payload());
        handle.join().expect("answering thread");

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let payload: String = conn
            .query_row(
                "SELECT payload_json FROM outbound_events WHERE event_type = 'approval_request'",
                [],
                |row| row.get(0),
            )
            .expect("pushed approval event");
        drop(conn);
        let event = serde_json::from_str::<Value>(&payload).expect("event json");
        assert_eq!(event["headless"], json!(true), "{event}");
        assert!(
            event.get("terminalVisibility").is_none(),
            "a gate that never probed must claim nothing: {event}"
        );
    }

    /// A pty whose output queue is already full: nobody reads the master,
    /// and junk written to the slave up-front leaves no room for more. Any
    /// further slave write blocks (or `WouldBlock`s) until someone drains
    /// the master — the shape a ^S/XOFF-paused or wedged terminal presents.
    /// The returned master must stay alive for the wedge to hold.
    #[cfg(target_os = "linux")]
    fn wedged_pty() -> (std::fs::File, std::path::PathBuf) {
        use std::os::unix::io::FromRawFd as _;
        unsafe {
            let master = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(master >= 0, "posix_openpt failed");
            assert_eq!(libc::grantpt(master), 0, "grantpt failed");
            assert_eq!(libc::unlockpt(master), 0, "unlockpt failed");
            let mut name = [0 as libc::c_char; 256];
            assert_eq!(
                libc::ptsname_r(master, name.as_mut_ptr(), name.len()),
                0,
                "ptsname_r failed"
            );
            let path = std::ffi::CStr::from_ptr(name.as_ptr())
                .to_string_lossy()
                .into_owned();
            let slave = libc::open(
                name.as_ptr(),
                libc::O_WRONLY | libc::O_NONBLOCK | libc::O_NOCTTY,
            );
            assert!(slave >= 0, "slave open failed");
            let junk = [b'x'; 1024];
            loop {
                if libc::write(slave, junk.as_ptr().cast(), junk.len()) <= 0 {
                    break;
                }
            }
            libc::close(slave);
            (
                std::fs::File::from_raw_fd(master),
                std::path::PathBuf::from(path),
            )
        }
    }

    /// An `Interrupted` storm never touches the `WouldBlock` arm, so a
    /// budget checked only there would spin forever. The top-of-lap check
    /// must end it — and the recv here, not a hung test binary, is what
    /// goes red if that check is lost.
    #[test]
    fn an_interrupt_storm_cannot_outlive_the_write_budget() {
        struct InterruptStorm;
        impl std::io::Write for InterruptStorm {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::Interrupted.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(write_all_within(
                InterruptStorm,
                b"banner",
                Duration::from_millis(200),
            ));
        });
        let outcome = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the budget must bound an Interrupted storm");
        assert_eq!(
            outcome.expect_err("storm must time out").kind(),
            std::io::ErrorKind::TimedOut
        );
    }

    /// One byte per lap passes every per-error check; only a strict
    /// top-of-lap budget stops a tty that dribbles without ever finishing.
    #[test]
    fn a_dribbling_tty_still_exhausts_the_budget() {
        struct Dribble;
        impl std::io::Write for Dribble {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_millis(20));
                Ok(1)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let outcome = write_all_within(Dribble, &[b'z'; 640], Duration::from_millis(200));
        assert_eq!(
            outcome.expect_err("dribble must time out").kind(),
            std::io::ErrorKind::TimedOut
        );
    }

    /// `Ok(0)` is a tty accepting nothing, forever — success here would
    /// silently drop the rest of the banner.
    #[test]
    fn a_zero_write_is_an_error_not_quiet_success() {
        struct Zero;
        impl std::io::Write for Zero {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Ok(0)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let outcome = write_all_within(Zero, b"banner", Duration::from_secs(5));
        assert_eq!(
            outcome.expect_err("zero write must fail").kind(),
            std::io::ErrorKind::WriteZero
        );
    }

    /// A blocking write would park the gate in the kernel with no error to
    /// catch. Against a wedged REAL pty the bounded write must come back
    /// within its budget and say so.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_wedged_tty_cannot_hang_a_banner_write() {
        let (_master, slave) = wedged_pty();
        let (tx, rx) = std::sync::mpsc::channel();
        let target = slave.clone();
        std::thread::spawn(move || {
            let _ = tx.send(write_bounded(
                &target,
                &[b'y'; 4096],
                Duration::from_millis(300),
            ));
        });
        // This recv IS the red path for a blocking regression: a writer
        // parked in the kernel never sends, and the assertion below — not a
        // hung test binary — is what fails.
        let outcome = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("write_bounded must return within its budget");
        let err = outcome.expect_err("a wedged tty must be reported, not ignored");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "{err}");
    }

    /// Sol's P1 scenario end-to-end: both banner writes (publish + receipt)
    /// hit a wedged tty, and the phone answer must still be consumed and
    /// returned. The banner is cosmetic; the answer is not.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_wedged_tty_still_lets_the_phone_answer_land() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-wedged-tty", true, 30);
        let (_master, slave) = wedged_pty();
        std::env::set_var("TINYCTB_TEST_SESSION_TTY", &slave);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    crate::state::record_question_answer(&conn, &question_id, "SQLite", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        // The gate runs on a WORKER thread with a recv_timeout around it: a
        // blocking-write regression parks the gate in the kernel, and an
        // elapsed assertion after the call would simply never run. The recv
        // is what goes red.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(question_gate(question_payload()));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the gate must return despite a wedged tty");
        handle.join().expect("answering thread");
        assert_eq!(
            result["hookSpecificOutput"]["updatedInput"]["answers"]["这个项目用哪个数据库？"],
            "SQLite",
            "{result}"
        );
    }

    /// Model-authored text is a terminal attack surface: a JSON-legal
    /// string can smuggle ESC/OSC/CSI/BEL/CR. Nothing of that may reach the
    /// tty — only the banner's own fixed ANSI — and the printable tails
    /// survive as harmless visible text.
    #[test]
    fn hostile_control_sequences_never_reach_the_tty() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-hostile", true, 30);
        let tty = _env.root.join("fake-tty.txt");
        fs::write(&tty, "").expect("fake tty");
        std::env::set_var("TINYCTB_TEST_SESSION_TTY", &tty);
        let payload = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "sess-hostile",
            "tool_name": "AskUserQuestion",
            "permission_mode": "default",
            "cwd": "/home/user/project",
            "tool_input": { "questions": [{
                "question": "扫\u{1b}]52;c;RXZpbA==\u{7}码",
                "options": [
                    {"label": "\u{1b}[2Jwipe", "description": "clears"},
                    {"label": "B\r\nrow", "description": "splits"}
                ]
            }]}
        });
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    crate::state::record_question_answer(
                        &conn,
                        &question_id,
                        "答\u{1b}[2J\u{7}案\r\n完",
                        2000
                    ),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        let result = question_gate(payload);
        handle.join().expect("answering thread");

        // v0.2.25: model-authored text never reaches the tty at all — only
        // the fixed title sequences do.
        let painted = fs::read_to_string(&tty).expect("painted tty");
        assert_status_line(&painted, "有提问在等手机作答（/back 收回到本终端）");
        // The display receipt is sanitized; the tool-contract copy is
        // byte-exact — both, deliberately.
        assert_eq!(
            result["systemMessage"],
            "tinyCTB：已由手机作答「答[2J案  完」"
        );
        assert_eq!(
            result["hookSpecificOutput"]["updatedInput"]["answers"]
                ["扫\u{1b}]52;c;RXZpbA==\u{7}码"],
            "答\u{1b}[2J\u{7}案\r\n完",
            "{result}"
        );
    }

    /// Tapping an option answers the blocked question; the choice reaches the
    /// model as the tool's own result.
    #[test]
    fn question_gate_returns_the_option_the_user_tapped() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-option", true, 30);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    crate::state::record_question_answer(&conn, &question_id, "SQLite", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        let result = question_gate(question_payload());
        handle.join().expect("answering thread");

        // The official contract: the call is allowed to complete with the
        // answer filled into the tool's own `answers` map, so the model
        // receives it as a tool result rather than inferring it from a
        // refusal message.
        let out = &result["hookSpecificOutput"];
        assert_eq!(out["permissionDecision"], "allow", "{result}");
        assert_eq!(
            out["updatedInput"]["answers"]["这个项目用哪个数据库？"], "SQLite",
            "{result}"
        );
        // The original questions must be passed through untouched.
        assert_eq!(
            out["updatedInput"]["questions"][0]["options"][1]["label"], "SQLite",
            "{result}"
        );

        // Single-select options live on the buttons only: repeating them in
        // the body made the buttons read as one more block of text.
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let payload: String = conn
            .query_row("SELECT payload_json FROM outbound_events", [], |row| {
                row.get(0)
            })
            .expect("outbound");
        assert!(payload.contains("question_request"), "{payload}");
        assert!(
            !payload.contains("\\nA. Postgres"),
            "options must not be duplicated in the body: {payload}"
        );
        // Each option carries a distinct, saturated colour marker — that is
        // what makes a row read as a button rather than as text.
        assert!(payload.contains("🔴A Postgres"), "{payload}");
        assert!(payload.contains("🟠B SQLite"), "{payload}");
        assert!(payload.contains("这个项目用哪个数据库？"));
    }

    /// The free-text path — the same one that carries an ordering like
    /// `3,1,2`, which is why phases 2 and 3 are one feature.
    #[test]
    fn question_gate_accepts_a_free_text_answer() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-text", true, 30);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                // Simulate the daemon matching a text reply to the message
                // that carries the question.
                crate::state::attach_question_message_id(&conn, &question_id, 4242)
                    .expect("attach");
                crate::state::record_dialog_message(
                    &conn,
                    "456",
                    4242,
                    "question",
                    &question_id,
                    1000,
                )
                .expect("dialog message");
                let (kind, matched) = crate::state::dialog_for_message(&conn, "456", 4242)
                    .expect("lookup")
                    .expect("dialog");
                assert_eq!(kind, "question");
                assert_eq!(matched, question_id);
                if matches!(
                    crate::state::record_question_answer(&conn, &matched, "3,1,2", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        let result = question_gate(question_payload());
        handle.join().expect("answering thread");
        assert_eq!(
            result["hookSpecificOutput"]["updatedInput"]["answers"]["这个项目用哪个数据库？"],
            "3,1,2",
            "a free-text answer rides the same contract: {result}"
        );
    }

    /// A tapped label reaches the model exactly as the tool wrote it. Labels
    /// are free text and commas are ordinary punctuation in them, so the
    /// letter-code shortcut must not treat one as a separator.
    #[test]
    fn a_label_containing_a_comma_survives_a_tap_unchanged() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-comma-label", true, 30);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    crate::state::record_question_answer(
                        &conn,
                        &question_id,
                        "Washington, D.C.",
                        2000
                    ),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        let mut payload = question_payload();
        payload["tool_input"]["questions"][0]["options"] =
            json!([{"label": "Washington, D.C."}, {"label": "Seattle"}]);
        let result = question_gate(payload);
        handle.join().expect("answering thread");

        assert_eq!(
            result["hookSpecificOutput"]["updatedInput"]["answers"]["这个项目用哪个数据库？"],
            "Washington, D.C.",
            "the label must arrive byte for byte, space included: {result}"
        );
    }

    /// Prose that merely opens with a letter is prose. Swapping that letter
    /// for an option label would put words in the user's mouth — and the
    /// qualifier ("but only locally") is the part that carries the meaning.
    #[test]
    fn free_text_starting_with_a_letter_is_not_rewritten() {
        let options = vec!["Postgres".to_string(), "SQLite".to_string()];
        assert_eq!(
            resolve_answer("A, but only locally", &options),
            "A, but only locally"
        );
        // Whole-answer letter codes still expand, single or multiple.
        assert_eq!(resolve_answer("a", &options), "Postgres");
        assert_eq!(resolve_answer(" A , b ", &options), "Postgres,SQLite");
        // A letter with no option behind it is not a code.
        assert_eq!(resolve_answer("Z", &options), "Z");
        // An ordering keeps its digits and its separators.
        assert_eq!(resolve_answer("3,1,2", &options), "3,1,2");
    }

    /// A multi-select question must not get one-tap buttons: the first tap
    /// would submit and silently drop the other choices. It is answered by a
    /// comma-separated reply, the shape the tool documents.
    #[test]
    fn multi_select_question_asks_for_a_comma_separated_reply() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-multi", true, 30);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                // The user replies with option letters.
                if matches!(
                    crate::state::record_question_answer(&conn, &question_id, "A,C", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        let mut payload = question_payload();
        payload["tool_input"]["questions"][0]["multiSelect"] = json!(true);
        payload["tool_input"]["questions"][0]["options"] = json!([
            {"label": "Postgres"}, {"label": "MySQL"}, {"label": "SQLite"}
        ]);
        let result = question_gate(payload);
        handle.join().expect("answering thread");

        // Letters are resolved to labels and joined the way the tool expects.
        assert_eq!(
            result["hookSpecificOutput"]["updatedInput"]["answers"]["这个项目用哪个数据库？"],
            "Postgres,SQLite",
            "{result}"
        );

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let payload_json: String = conn
            .query_row("SELECT payload_json FROM outbound_events", [], |row| {
                row.get(0)
            })
            .expect("outbound");
        let event: Value = serde_json::from_str(&payload_json).expect("json");
        // v0.2.21: no one-tap answer buttons — a poll (ticks on the phone,
        // one vote submits them) carries the options.
        assert_eq!(event["buttons"], json!([]), "{event}");
        assert_eq!(event["checkboxes"], false, "{event}");
        assert_eq!(
            event["poll"],
            json!({
                "question": "这个项目用哪个数据库？",
                "options": ["Postgres", "MySQL", "SQLite"]
            }),
            "{event}"
        );
    }

    /// The answers map is keyed by the question text exactly as the tool sent
    /// it — a trimmed key would not match `questions[].question`.
    #[test]
    fn answers_key_preserves_the_original_question_text() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-key", true, 30);
        let handle = std::thread::spawn(|| {
            let conn = create_state_db(&state_db_path().expect("path")).expect("db");
            for _ in 0..100 {
                std::thread::sleep(Duration::from_millis(100));
                let Ok(question_id) = conn.query_row(
                    "SELECT question_id FROM pending_questions WHERE answer IS NULL",
                    [],
                    |row| row.get::<_, String>(0),
                ) else {
                    continue;
                };
                if matches!(
                    crate::state::record_question_answer(&conn, &question_id, "SQLite", 2000),
                    Ok(crate::state::ApprovalAnswer::Recorded)
                ) {
                    return;
                }
            }
            panic!("question row never appeared");
        });
        let mut payload = question_payload();
        payload["tool_input"]["questions"][0]["question"] = json!("  带空白的问题  ");
        let result = question_gate(payload);
        handle.join().expect("answering thread");

        let answers = &result["hookSpecificOutput"]["updatedInput"]["answers"];
        assert_eq!(
            answers["  带空白的问题  "], "SQLite",
            "the key must be the raw question text: {result}"
        );
        assert!(
            answers.get("带空白的问题").is_none(),
            "a trimmed key would not match questions[].question: {result}"
        );
    }

    #[test]
    fn question_gate_stays_out_of_the_way() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-skip", true, 30);

        // Not the question tool.
        let mut other = question_payload();
        other["tool_name"] = json!("Bash");
        assert_eq!(question_gate(other), json!({}));

        // A bridge-started turn must not block on a question nobody sees.
        let mut bypass = question_payload();
        bypass["permission_mode"] = json!("bypassPermissions");
        assert_eq!(question_gate(bypass), json!({}));

        // Several questions at once would need several round trips; leave
        // those to the terminal dialog.
        let mut many = question_payload();
        many["tool_input"]["questions"] = json!([
            {"question": "一?", "options": []},
            {"question": "二?", "options": []}
        ]);
        assert_eq!(question_gate(many), json!({}));

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM pending_questions", [], |row| {
                row.get(0)
            })
            .expect("count");
        assert_eq!(rows, 0, "none of these may create a pending question");
    }

    /// Unanswered questions fall back to the terminal dialog, and a late tap
    /// is refused rather than reported as accepted.
    #[test]
    fn question_gate_timeout_falls_back_to_the_terminal() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("question-timeout", true, 5);
        let started = std::time::Instant::now();
        assert_eq!(question_gate(question_payload()), json!({}));
        assert!(started.elapsed() >= Duration::from_secs(4));

        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        let question_id: String = conn
            .query_row("SELECT question_id FROM pending_questions", [], |row| {
                row.get(0)
            })
            .expect("question");
        assert_eq!(
            crate::state::record_question_answer(&conn, &question_id, "SQLite", 9_000_000)
                .expect("late"),
            crate::state::ApprovalAnswer::Expired
        );
    }

    /// "Allow for this session" must stop asking on the next call, otherwise
    /// an agent doing many Bash calls needs one tap per call.
    #[test]
    fn session_scoped_allow_short_circuits_later_calls() {
        let _guard = crate::state::test_env_lock();
        let _env = GateEnv::new("session-allow", true, 30);
        let conn = create_state_db(&state_db_path().expect("path")).expect("db");
        crate::state::set_approval_auto_allow(&conn, "sess-gate", "Bash", 900).expect("auto allow");

        let started = std::time::Instant::now();
        let result = gate(bash_payload());
        assert_eq!(
            result["hookSpecificOutput"]["decision"]["behavior"],
            "allow"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "an already-approved tool must not wait for a new answer"
        );
        assert_eq!(
            crate::state::pending_outbound_count(&conn).expect("pending"),
            0,
            "and must not push another request"
        );
    }
}
